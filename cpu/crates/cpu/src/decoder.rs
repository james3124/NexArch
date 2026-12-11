//! x86/x64 instruction decoder.
//!
//! The decoder consumes only the bytes of one instruction and never inspects
//! guest memory itself. It recognises legacy prefixes (`66`, `67`, `f0`,
//! `f2`/`f3` and segment overrides), REX (`40`..`4f` in long mode), VEX2
//! (`c5`) and VEX3 (`c4`) prefixes, ModRM, SIB, displacement and immediate
//! sizing, and sign-extends relative branch targets into an absolute address
//! in `Operand::Imm`.
//!
//! VEX decoding preserves the exact instruction length (including both or all
//! three prefix bytes). Map 1 (`0f`) covers the supported AVX/AVX2 subset;
//! map 2 (`0f38`) and map 3 (`0f3a`) are recognised, have their ModRM tail
//! consumed for a correct length and are reported as `Opcode::Unknown`, which
//! the executor declines with `NexError::Unsupported`. Malformed or truncated
//! VEX encodings return `NexError::Decode`; no path can panic on guest bytes.
//!
//! Two details are deliberately out of band so that the public
//! [`Instruction`] layout stays exactly as specified in the contract:
//!
//! * High byte registers (`AH/CH/DH/BH`, and `SPL/BPL/SIL/DIL` without REX)
//!   are encoded as `Operand::Reg(Rsp..Rdi)` plus a private `reg8` marker.
//! * `Mem { scale: 0 }` means RIP-relative addressing: the displacement is
//!   relative to the address of the *next* instruction.
//!
//! An unrecognised opcode yields `Opcode::Unknown` with the length consumed so
//! far; malformed/truncated encodings yield `NexError::Decode`. Every path is
//! bounds checked, so arbitrary guest bytes cannot panic.

use nexarch_common::{GuestArch, NexError, Result};

use crate::{MAX_INSN_LEN, registers::Gpr};

/// Internal description of an 8-bit register operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reg8Encoding {
    /// `al/cl/dl/bl`, `spl/bpl/sil/dil` (with REX) or `r8b..r15b`.
    Low(u8),
    /// `ah/ch/dh/bh`: bits 8..15 of `rax/rcx/rdx/rbx`.
    High(u8),
}

/// A memory operand. `scale == 0` is the RIP-relative sentinel (see module
/// docs); other scales are 1, 2, 4 or 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mem {
    /// Base register, if any.
    pub base: Option<Gpr>,
    /// Index register, if any.
    pub index: Option<Gpr>,
    /// Index scale, or 0 for RIP-relative addressing.
    pub scale: u8,
    /// Signed displacement (or RIP-relative displacement when `scale == 0`).
    pub disp: i64,
    /// Access size in bytes (1, 2, 4 or 8).
    pub size: u8,
}

impl Mem {
    /// Construct a flat memory operand.
    #[must_use]
    pub const fn new(
        base: Option<Gpr>,
        index: Option<Gpr>,
        scale: u8,
        disp: i64,
        size: u8,
    ) -> Self {
        Self {
            base,
            index,
            scale,
            disp,
            size,
        }
    }
}

/// A decoded instruction operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operand {
    /// General-purpose register (width comes from `Instruction::width`).
    Reg(Gpr),
    /// SSE/AVX register (index 0..15), occupying the low 128 bits of a YMM
    /// register. Legacy SSE instructions preserve the unused upper half; VEX
    /// instructions with `L=0` clear it.
    Xmm(u8),
    /// AVX register (index 0..15), occupying all 256 bits (`VEX.L = 1`).
    Ymm(u8),
    /// Immediate, optionally sign-extended to 64 bits; relative branches store
    /// their absolute target here.
    Imm(u64),
    /// Memory operand.
    Mem(Mem),
}

/// Fields of a decoded VEX prefix.
///
/// `vvvv` is already inverted into the architectural register number (the
/// encoded field is the one's complement). `map` is 1, 2 or 3 for `0f`,
/// `0f38` and `0f3a` respectively; `pp` is 0 (none), 1 (`66`), 2 (`F3`) or
/// 3 (`F2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VexInfo {
    /// Non-destructive first source register (`!vvvv`), 0..15.
    pub vvvv: u8,
    /// VEX.W bit. Selects 64-bit integer/conversion operands where relevant.
    pub w: bool,
    /// VEX.L bit. `false` selects XMM (128-bit), `true` selects YMM (256-bit).
    pub l: bool,
    /// VEX.pp field: 0 = none, 1 = `66`, 2 = `F3`, 3 = `F2`.
    pub pp: u8,
    /// Opcode map: 1 = `0f`, 2 = `0f38`, 3 = `0f3a`.
    pub map: u8,
    /// EVEX vector length (0=128, 1=256, 2=512); 0 for plain VEX.
    pub evex_ll: u8,
    /// EVEX mask register index (aaa); 0 = unmasked.
    pub mask: u8,
    /// EVEX zeroing bit (z).
    pub zeroing: bool,
}

impl VexInfo {
    /// Register width in bytes selected by VEX.L.
    #[must_use]
    pub const fn width(self) -> u8 {
        if self.l { 32 } else { 16 }
    }
}

/// Condition code used by `Jcc`, `CMOVcc` and `SETcc`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cond {
    /// Equal / zero.
    E,
    /// Not equal / not zero.
    Ne,
    /// Less (signed).
    L,
    /// Greater or equal (signed).
    Ge,
    /// Less or equal (signed).
    Le,
    /// Greater (signed).
    G,
    /// Above (unsigned).
    A,
    /// Above or equal (unsigned).
    Ae,
    /// Below (unsigned).
    B,
    /// Below or equal (unsigned).
    Be,
    /// Sign set.
    S,
    /// Sign clear.
    Ns,
    /// Overflow set.
    O,
    /// Overflow clear.
    No,
    /// Parity set.
    P,
    /// Parity clear.
    Np,
}

/// Supported instruction families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opcode {
    /// No operation.
    Nop,
    /// Halt guest execution.
    Hlt,
    /// Move.
    Mov,
    /// Move with zero extension.
    Movzx,
    /// Move with sign extension.
    Movsx,
    /// Load effective address.
    Lea,
    /// Add.
    Add,
    /// Add with carry.
    Adc,
    /// Subtract.
    Sub,
    /// Subtract with borrow.
    Sbb,
    /// Bitwise and.
    And,
    /// Bitwise or.
    Or,
    /// Bitwise xor.
    Xor,
    /// Compare (no destination write).
    Cmp,
    /// Test (no destination write).
    Test,
    /// Increment (carry preserved).
    Inc,
    /// Decrement (carry preserved).
    Dec,
    /// Two's-complement negate.
    Neg,
    /// One's-complement negate.
    Not,
    /// Unsigned multiply.
    Mul,
    /// Signed multiply.
    Imul,
    /// Unsigned divide.
    Div,
    /// Signed divide.
    Idiv,
    /// Shift left.
    Shl,
    /// Shift right (logical).
    Shr,
    /// Shift right (arithmetic).
    Sar,
    /// Rotate left.
    Rol,
    /// Rotate right.
    Ror,
    /// Push onto the guest stack.
    Push,
    /// Pop from the guest stack.
    Pop,
    /// Unconditional jump.
    Jmp,
    /// Conditional jump.
    Jcc(Cond),
    /// Call (pushes the return address).
    Call,
    /// Return.
    Ret,
    /// `mov rsp, rbp; pop rbp`.
    Leave,
    /// Set a byte to 0 or 1 from a condition.
    Setcc(Cond),
    /// Conditional move.
    Cmovcc(Cond),
    /// Exchange two operands.
    Xchg,
    /// Compare-and-exchange implicit accumulator with a memory/register
    /// destination (`LOCK CMPXCHG`).
    Cmpxchg,
    /// `CMPXCHG8B`/`CMPXCHG16B` (0F C7 /1) — 64/128-bit compare exchange.
    Cmpxchg16b,
    /// Exchange-add accumulator-source with destination (`LOCK XADD`).
    Xadd,
    /// Sign-extend EAX into EDX (or RAX into RDX with REX.W).
    Cdq,
    /// `PUSHF` — push flags register.
    Pushf,
    /// `POPF` — pop flags register.
    Popf,
    /// `FNINIT`/`FNCLEX` — x87 init/clear-exceptions (resets the x87
    /// stack modelled in [`crate::registers::Registers`]).
    Fninit,
    /// x87 escape instruction (`D8`..`DF`). The payload packs the escape
    /// opcode in bits 3..11 and the ModRM reg field in bits 0..3:
    /// `(escape << 3) | (reg & 7)`. A memory form carries one `Mem`
    /// operand; a register form carries one `Imm(ST(i))` operand.
    X87(u16),
    /// `BSWAP` — byte-swap register.
    Bswap,
    /// `CPUID` — query processor identification/features.
    Cpuid,
    /// `BT` — bit test into CF.
    Bt,
    /// `BTS` — bit test and set.
    Bts,
    /// `BTR` — bit test and reset.
    Btr,
    /// `BTC` — bit test and complement.
    Btc,
    /// `XGETBV` — read extended control register 0.
    Xgetbv,
    /// `RDTSCP` — read time-stamp counter and processor id.
    Rdtscp,
    /// Sign-extend AX into EAX (or EAX into RAX with REX.W).
    Cwde,
    /// Repeat `MOVSB` (one byte when no `F3` prefix was present).
    RepMovsb,
    /// `STOSB` / `STOSW` / `STOSD` / `STOSQ` — store accumulator to `[RDI]`.
    Stos,
    /// `LODSB` / `LODSW` / `LODSL` / `LODSQ` — load accumulator from `[RSI]`.
    Lods,
    /// `CMPSB` / `CMPSW` / `CMPSD` / `CMPSQ` — compare `[RSI]` with `[RDI]`.
    Cmps,
    /// `SCASB` / `SCASW` / `SCASD` / `SCASQ` — compare accumulator with `[RDI]`.
    Scas,
    /// Set the direction flag.
    Std,
    /// Clear the direction flag.
    Cld,
    /// `INT3` — breakpoint trap (raises a breakpoint exception).
    Int3,
    /// `UD2` — deliberate illegal instruction.
    Ud2,
    /// `WAIT` — x87/npx wait (no-op in this model).
    Wait,
    /// `EMMS`/`FEMMS` — MMX state exit (no-op in this model).
    Emms,
    /// `LAHF` — load AH from the low flags byte.
    Lahf,
    /// `SAHF` — store AH into the low flags byte.
    Sahf,
    /// `CLC` — clear carry flag.
    Clc,
    /// `STC` — set carry flag.
    Stc,
    /// `CMC` — complement carry flag.
    Cmc,
    /// `LOOP` — decrement RCX and jump while nonzero.
    Loop,
    /// `LOOPE` — decrement RCX and jump while nonzero and ZF set.
    Loope,
    /// `LOOPNE` — decrement RCX and jump while nonzero and ZF clear.
    Loopne,
    /// `JRCXZ`/`JECXZ`/`JCXZ` — jump when RCX is zero (no decrement).
    Jrcxz,
    /// `ENTER` — set up a stack frame (imm16 frame size, imm8 nesting).
    Enter,
    /// Far return (`RETF`/`RETF imm16`) — pops IP and CS.
    Retf,
    /// `IRET` — pop IP, CS, and flags.
    Iret,
    /// Software interrupt (`INT imm8`) — faults in this model.
    Int,
    /// `INTO` — interrupt if OF is set (faults when taken).
    Into,
    /// `XLATB` — table lookup via BX+AL.
    Xlatb,
    /// `AAM` — ASCII adjust after multiply (imm8 base).
    Aam,
    /// `AAD` — ASCII adjust before division (imm8 base).
    Aad,
    /// `SALC` — set AL to 0xFF if CF else 0x00 (undocumented).
    Salc,
    /// `SHLD` — double-precision shift left.
    Shld,
    /// `SHRD` — double-precision shift right.
    Shrd,
    /// `POPCNT` — count set bits (F3 0F B8).
    Popcnt,
    // ---- SSE / SSE2 (128-bit) --------------------------------------------
    /// `MOVAPS` / `MOVUPS` — aligned/unaligned packed single move.
    Movaps,
    /// `MOVDQA` / `MOVDQU` — aligned/unaligned packed integer move.
    Movdqa,
    /// `MOVD` between an XMM register and a GPR or memory.
    Movd,
    /// `MOVSS` — scalar single-precision move.
    Movss,
    /// `MOVSD` — scalar double-precision move (bit-preserving).
    Movsd,
    /// Bitwise XOR of two XMM registers.
    Pxor,
    /// Bitwise OR of two XMM registers.
    Por,
    /// Bitwise AND of two XMM registers.
    Pand,
    /// Packed 32-bit integer add.
    Paddd,
    /// Packed 32-bit integer subtract.
    Psubd,
    /// `PUNPCKLBW` — interleave low bytes.
    Punpcklbw,
    /// `PUNPCKLWD` — interleave low words.
    Punpcklwd,
    /// `PUNPCKLDQ` — interleave low dwords.
    Punpckldq,
    /// `PUNPCKLQDQ` — interleave low qwords.
    Punpcklqdq,
    /// `PUNPCKHBW` — interleave high bytes.
    Punpckhbw,
    /// `PUNPCKHWD` — interleave high words.
    Punpckhwd,
    /// `PUNPCKHDQ` — interleave high dwords.
    Punpckhdq,
    /// `PUNPCKHQDQ` — interleave high qwords.
    Punpckhqdq,
    /// `PACKSSWB` — signed saturating pack words to bytes.
    Packsswb,
    /// `PACKSSDW` — signed saturating pack dwords to words.
    Packssdw,
    /// `PACKUSWB` — unsigned saturating pack words to bytes.
    Packuswb,
    /// `PSHUFD`/`PSHUFHW`/`PSHUFLW` — dword shuffle by imm8.
    Pshufd,
    /// `PSHUFB` (SSSE3) — byte shuffle by control operand.
    Pshufb,
    /// `PSRLW` — packed logical shift right words (imm8 or by xmm).
    Psrlw,
    /// `PSRAW` — packed arithmetic shift right words.
    Psraw,
    /// `PSLLW` — packed logical shift left words.
    Psllw,
    /// `PSRLD` — packed logical shift right dwords.
    Psrld,
    /// `PSRAD` — packed arithmetic shift right dwords.
    Psrad,
    /// `PSLLD` — packed logical shift left dwords.
    Pslld,
    /// `PSRLQ` — packed logical shift right qwords.
    Psrlq,
    /// `PSLLQ` — packed logical shift left qwords.
    Psllq,
    /// `PSRLDQ` — packed byte shift right (imm8 form only).
    Psrldq,
    /// `PSLLDQ` — packed byte shift left (imm8 form only).
    Pslldq,
    /// Scalar single-precision add.
    Addss,
    /// Scalar single-precision subtract.
    Subss,
    /// Scalar single-precision multiply.
    Mulss,
    /// Scalar single-precision divide.
    Divss,
    /// Scalar single-precision square root.
    Sqrtss,
    /// Convert 32-bit integer to scalar single.
    Cvtsi2ss,
    /// Convert scalar single to 32-bit integer.
    Cvtss2si,
    /// Compare scalar single and set flags.
    Ucomiss,
    // ---- AVX / AVX2 (VEX) ---------------------------------------------------
    /// `VMOVAPS` — aligned packed single move (reg-reg or reg-mem).
    Vmovaps,
    /// `VMOVUPS` — unaligned packed single move.
    Vmovups,
    /// `VMOVDQA` — aligned packed integer move.
    Vmovdqa,
    /// `VMOVDQU` — unaligned packed integer move.
    Vmovdqu,
    /// `VMOVSS` — scalar single move / merge.
    Vmovss,
    /// `VMOVSD` — scalar double move / merge.
    Vmovsd,
    /// `VINSERTF128` — insert a 128-bit lane into a YMM register.
    Vinsertf128,
    /// `VEXTRACTF128` — extract a 128-bit lane from a YMM register.
    Vextractf128,
    /// `VZEROUPPER` (`VEX.L=0`) / `VZEROALL` (`VEX.L=1`).
    Vzeroupper,
    /// `VPCMPEQB` — packed byte equality.
    Vpcmpeqb,
    /// `VPCMPEQW` — packed word equality.
    Vpcmpeqw,
    /// `VPCMPEQD` — packed dword equality.
    Vpcmpeqd,
    /// `VPMOVMSKB` — extract sign bits into a GPR mask.
    Vpmovmskb,
    /// `VPUNPCKLQDQ` — unpack low qwords (VEX 66 0F6C).
    Vpunpcklqdq,
    /// `VPUNPCKHQDQ` — unpack high qwords (VEX 66 0F6D).
    Vpunpckhqdq,
    /// `VPSHUFB` — packed byte shuffle (VEX 66 0F38 00).
    Vpshufb,
    /// `VPCMPEQQ` — packed qword equality (VEX 66 0F38 29).
    Vpcmpeqq,
    /// `VPCMPGTQ` — packed qword greater-than (VEX 66 0F38 37).
    Vpcmpgtq,
    /// `PCMPEQB` — packed byte equality (legacy).
    Pcmpeqb,
    /// `PCMPEQW` — packed word equality (legacy).
    Pcmpeqw,
    /// `PCMPEQD` — packed dword equality (legacy).
    Pcmpeqd,
    /// `PCMPEQQ` — packed qword equality (SSE4.1, 66 0F38 29).
    Pcmpeqq,
    /// `PCMPGTQ` — packed qword greater-than (SSE4.1, 66 0F38 37).
    Pcmpgtq,
    /// `PMULDQ` — packed signed dword multiply (SSE4.1, 66 0F38 28).
    Pmuldq,
    /// `PACKUSDW` — pack unsigned signed-words (SSE4.1, 66 0F38 2B).
    Packusdw,
    /// `PMULLD` — packed signed dword multiply-low (SSE4.1, 66 0F38 40).
    Pmulld,
    /// `PABSB` — packed byte absolute value (SSSE3, 66 0F38 1C).
    Pabsb,
    /// `PABSW` — packed word absolute value (SSSE3, 66 0F38 1D).
    Pabsw,
    /// `PABSD` — packed dword absolute value (SSSE3, 66 0F38 1E).
    Pabsd,
    /// `PMINSB` / `PMINSD` / `PMINUW` / `PMINUD` — packed minima (SSE4.1).
    Pminsb,
    /// `PMINSD`.
    Pminsd,
    /// `PMINUW`.
    Pminuw,
    /// `PMINUD`.
    Pminud,
    /// `PMAXSB` / `PMAXSD` / `PMAXUW` / `PMAXUD` — packed maxima (SSE4.1).
    Pmaxsb,
    /// `PMAXSD`.
    Pmaxsd,
    /// `PMAXUW`.
    Pmaxuw,
    /// `PMAXUD`.
    Pmaxud,
    /// `TZCNT` — count trailing zeros (F3 0F BC).
    Tzcnt,
    /// `PMOVMSKB` — extract sign bits into a GPR mask (legacy).
    Pmovmskb,
    /// SSE2 packed integer arithmetic (66 0Fxx): padd/sub/mul families.
    Paddb,
    /// `PADDW`.
    Paddw,
    /// `PADDQ`.
    Paddq,
    /// `PSUBB`.
    Psubb,
    /// `PSUBW`.
    Psubw,
    /// `PSUBQ`.
    Psubq,
    /// `PADDSB` — saturating signed byte add.
    Paddsb,
    /// `PADDSW`.
    Paddsw,
    /// `PADDUSB` — saturating unsigned byte add.
    Paddusb,
    /// `PADDUSW`.
    Paddusw,
    /// `PSUBSB`.
    Psubsb,
    /// `PSUBSW`.
    Psubsw,
    /// `PSUBUSB`.
    Psubusb,
    /// `PSUBUSW`.
    Psubusw,
    /// `PMULHW` — signed high multiply.
    Pmulhw,
    /// `PMULHUW` — unsigned high multiply.
    Pmulhuw,
    /// `PMULLW` — signed low multiply.
    Pmullw,
    /// `PMADDWD` — multiply-add pairs.
    Pmaddwd,
    /// `PSADBW` — sum of absolute differences.
    Psadbw,
    /// `PAVGB` — average bytes.
    Pavgb,
    /// `PAVGW` — average words.
    Pavgw,
    /// `PANDN` — bitwise AND-NOT.
    Pandn,
    /// `PCMPGTB` — packed byte greater-than.
    Pcmpgtb,
    /// `PCMPGTW`.
    Pcmpgtw,
    /// `PCMPGTD`.
    Pcmpgtd,
    /// `PMINUB`.
    Pminub,
    /// `PMINSW`.
    Pminsw,
    /// `PMAXUB`.
    Pmaxub,
    /// `PMAXSW`.
    Pmaxsw,
    /// `PMULUDQ` — unsigned dword multiply to qword.
    Pmuludq,
    /// `BSF` — bit scan forward.
    Bsf,
    /// `BSR` — bit scan reverse.
    Bsr,
    /// `UNPCKLPS` — interleave low packed singles.
    Unpcklps,
    /// `UNPCKHPS` — interleave high packed singles.
    Unpckhps,
    /// `MOVLPS` load from memory (low 64 bits).
    MovlpsLoad,
    /// `MOVLPS` store to memory (low 64 bits).
    MovlpsStore,
    /// `MOVHLPS` — high-to-low scalar move.
    Movhlps,
    /// `MOVHPS` load from memory (high 64 bits).
    MovhpsLoad,
    /// `MOVHPS` store to memory (high 64 bits).
    MovhpsStore,
    /// `MOVLHPS` — low-to-high scalar move.
    Movlhps,
    /// `SHUFPS` — packed single shuffle by imm8.
    Shufps,
    /// `SHUFPD` — packed double shuffle by imm8 (66 0F C6).
    Shufpd,
    /// `MOVMSKPS` — extract sign bits of packed singles into a GPR.
    Movmskps,
    /// `MOVMSKPD` — extract sign bits of packed doubles into a GPR.
    Movmskpd,
    /// `PEXTRW` — extract a word lane from an XMM register to a GPR.
    Pextrw,
    /// `PINSRW` — insert a word into an XMM register lane.
    Pinsrw,
    /// `MOVSLDUP` — duplicate even packed-single lanes (F3 0F 12).
    Movsldup,
    /// `MOVSHDUP` — duplicate odd packed-single lanes (F3 0F 16).
    Movshdup,
    /// `MOVDDUP` — broadcast a double to both qword lanes (F2 0F 12).
    Movddup,
    /// `ADDSUBPS` — alternating vector subtract/add on singles (F2 0F D0).
    Addsubps,
    /// `ADDSUBPD` — alternating vector subtract/add on doubles (66 0F D0).
    Addsubpd,
    /// `HADDPS` — horizontal add on singles (F2 0F 7C).
    Haddps,
    /// `HADDPD` — horizontal add on doubles (66 0F 7C).
    Haddpd,
    /// `HSUBPS` — horizontal subtract on singles (F2 0F 7D).
    Hsubps,
    /// `HSUBPD` — horizontal subtract on doubles (66 0F 7D).
    Hsubpd,
    /// `PSHUFW` — MMX word shuffle (0F 70, no prefix).
    Pshufw,
    /// `PSHUFHW` — shuffle high words (F2 0F 70).
    Pshufhw,
    /// `PSHUFLW` — shuffle low words (F3 0F 70).
    Pshuflw,
    /// `MOVDQ2Q` — move low qword from XMM to MM register (0F D6 bare).
    Movdq2q,
    /// `MOVQ2DQ` — zero-extending move from MM register/memory (F3 0F D6).
    Movq2dq,
    /// MMX `MOVQ` load/store of the low 64 bits (0F 6F/7F/E7 bare forms).
    MovqMm,
    /// `LDMXCSR` — load MXCSR from memory (0F AE /2).
    Ldmxcsr,
    /// `STMXCSR` — store MXCSR to memory (0F AE /3).
    Stmxcsr,
    /// `RDTSC` — read the time-stamp counter into EDX:EAX (0F 31).
    Rdtsc,
    /// `RDRAND` — random bits with CF=1 on success (0F C7 /6).
    Rdrand,
    /// `RDSEED` — random bits with CF=1 on success (0F C7 /7).
    Rdseed,
    /// `RCL` — rotate through carry left.
    Rcl,
    /// `RCR` — rotate through carry right.
    Rcr,
    /// `PHADDW` — horizontal packed word add (SSSE3).
    Phaddw,
    /// `PHADDD` — horizontal packed dword add (SSSE3).
    Phaddd,
    /// `PHSUBW` — horizontal packed word subtract (SSSE3).
    Phsubw,
    /// `PHSUBD` — horizontal packed dword subtract (SSSE3).
    Phsubd,
    /// `PMADDUBSW` — multiply-add unsigned/signed bytes (SSSE3).
    Pmaddubsw,
    /// `PSIGNB` — byte sign-select negation (SSSE3).
    Psignb,
    /// `PSIGNW` — word sign-select negation (SSSE3).
    Psignw,
    /// `PSIGND` — dword sign-select negation (SSSE3).
    Psignd,
    /// `PMULHRSW` — rounding multiply high signed words (SSSE3).
    Pmulhrsw,
    /// `PBLENDVB` — variable byte blend (SSE4.1, 0F38 10).
    Pblendvb,
    /// `BLENDVPS` — variable single blend (SSE4.1, 0F38 14).
    Blendvps,
    /// `BLENDVPD` — variable double blend (SSE4.1, 0F38 15).
    Blendvpd,
    /// `PTEST` — test packed data against zero (SSE4.1, 0F38 17).
    Ptest,
    /// `PHMINPOSUW` — horizontal minimum of unsigned words (SSE4.1).
    Phminposuw,
    /// `MPSADBW` — absolute-difference byte sum (SSE4.1, 0F38 42).
    Mpsadbw,
    /// `MOVBE` — unaligned load/store with byte swap (0F38 F0/F1).
    Movbe,
    /// `CRC32` — CRC32C update of dest by src byte/word/dword/qword (F2 0F38 F0/F1).
    Crc32,
    /// `CRC32` byte-source form (F2 0F38 F0): dest updates by one byte.
    Crc32B,
    /// `ADCX` — unsigned add with carry (66 0F38 F6).
    Adcx,
    /// `ADOX` — unsigned add with overflow-carry (F3 0F38 F6).
    Adox,
    /// `PMOVSXBW` — sign-extend 8 bytes to words (SSE4.1).
    PmovsxBw,
    /// `PMOVSXBD` — sign-extend 4 bytes to dwords (SSE4.1).
    PmovsxBd,
    /// `PMOVSXBQ` — sign-extend 2 bytes to qwords (SSE4.1).
    PmovsxBq,
    /// `PMOVSXWD` — sign-extend 4 words to dwords (SSE4.1).
    PmovsxWd,
    /// `PMOVSXWQ` — sign-extend 2 words to qwords (SSE4.1).
    PmovsxWq,
    /// `PMOVSXDQ` — sign-extend 2 dwords to qwords (SSE4.1).
    PmovsxDq,
    /// `PMOVZXBW` — zero-extend 8 bytes to words (SSE4.1).
    PmovzxBw,
    /// `PMOVZXBD` — zero-extend 4 bytes to dwords (SSE4.1).
    PmovzxBd,
    /// `PMOVZXBQ` — zero-extend 2 bytes to qwords (SSE4.1).
    PmovzxBq,
    /// `PMOVZXWD` — zero-extend 4 words to dwords (SSE4.1).
    PmovzxWd,
    /// `PMOVZXWQ` — zero-extend 2 words to qwords (SSE4.1).
    PmovzxWq,
    /// `PMOVZXDQ` — zero-extend 2 dwords to qwords (SSE4.1).
    PmovzxDq,
    /// `ROUNDPS` — round packed singles (0F3A 08).
    Roundps,
    /// `ROUNDPD` — round packed doubles (0F3A 09).
    Roundpd,
    /// `ROUNDSS` — round scalar single (0F3A 0A).
    Roundss,
    /// `ROUNDSD` — round scalar double (0F3A 0B).
    Roundsd,
    /// `BLENDPS` — blend packed singles by imm8 (0F3A 0C).
    Blendps,
    /// `BLENDPD` — blend packed doubles by imm8 (0F3A 0D).
    Blendpd,
    /// `PBLENDW` — blend packed words by imm8 (0F3A 0E).
    Pblendw,
    /// `PALIGNR` — byte align right shift concatenating operands (0F3A 0F).
    Palignr,
    /// `PEXTRB` — extract byte to GPR/memory (0F3A 14).
    Pextrb,
    /// `PEXTRD` — extract dword to GPR/memory (0F3A 16).
    Pextrd,
    /// `PEXTRQ` — extract qword to GPR/memory (0F3A 17).
    Pextrq,
    /// `PINSRB` — insert byte from GPR/memory (0F3A 20).
    Pinsrb,
    /// `PINSRD` — insert dword from GPR/memory (0F3A 22).
    Pinsrd,
    /// `INSERTPS` — insert scalar single (0F3A 21).
    Insertps,
    /// `DPPS` — dot product of singles (0F3A 40).
    Dpps,
    /// `DPPD` — dot product of doubles (0F3A 41).
    Dppd,
    /// `AESENC` — one AES encryption round (66 0F38 DB).
    Aesenc,
    /// `AESENCLAST` — final AES encryption round (66 0F38 DC).
    Aesenclast,
    /// `AESDEC` — one AES decryption round (66 0F38 DD).
    Aesdec,
    /// `AESDECLAST` — final AES decryption round (66 0F38 DE).
    Aesdeclast,
    /// `AESIMC` — inverse mix columns transform of a round key (66 0F38 DF).
    Aesimc,
    /// `AESKEYGENASSIST` — key expansion assist (66 0F3A DF).
    Aeskeygenassist,
    /// `PCLMULQDQ` — carryless multiply of qword lanes (66 0F3A 44).
    Pclmulqdq,
    /// `VBROADCASTSS` — broadcast a dword to all lanes (VEX 0F38 18).
    VbroadcastSs,
    /// `VBROADCASTSD` — broadcast a qword to all lanes (VEX 0F38 19).
    VbroadcastSd,
    /// `VBROADCASTF128` — broadcast a 128-bit source to both halves (VEX 0F38 1A).
    VbroadcastF128,
    /// `VPBROADCASTB` — broadcast a byte to all lanes (VEX 0F38 78).
    VpbroadcastB,
    /// `VPBROADCASTW` — broadcast a word to all lanes (VEX 0F38 79).
    VpbroadcastW,
    /// `VPBROADCASTD` — broadcast a dword to all lanes (VEX 0F38 58).
    VpbroadcastD,
    /// `VPBROADCASTQ` — broadcast a qword to all lanes (VEX 0F38 59).
    VpbroadcastQ,
    /// `VPERM2I128` — select 128-bit lanes from two sources (VEX 0F3A 46).
    Vperm2i128,
    /// `VPERM2F128` — select 128-bit lanes from two FP sources (VEX 0F3A 06).
    Vperm2f128,
    /// `VUCOMISD` — unordered compare scalar double, VEX pp1 form.
    Vucomisd,
    /// `VCOMISD` — ordered compare scalar double, VEX pp1 form.
    Vcomisd,
    /// `BEXTR` — bit field extract (VEX BMI1, 0F38 F7 /7).
    Bextr,
    /// `BZHI` — zero high bits by index (VEX BMI2, 0F38 F5 /5).
    Bzhi,
    /// `BLSI` — isolate lowest set bit (VEX BMI1, 0F38 F3 /3).
    Blsi,
    /// `BLSMSK` — mask below lowest set bit (VEX BMI1, 0F38 F3 /2).
    Blsmsk,
    /// `BLSR` — clear lowest set bit (VEX BMI1, 0F38 F3 /1).
    Blsr,
    /// `MULX` — unsigned multiply producing high/low (VEX F2 0F38 F6 /1).
    Mulx,
    /// `SHLX` — shift left by count in vvvv (VEX 66 0F38 F7 /1).
    Shlx,
    /// `SHRX` — logical shift right by vvvv count (VEX F2 0F38 F7, pp=3).
    Shrx,
    /// `SARX` — arithmetic shift right by vvvv count (VEX F3 0F38 F7, pp=2).
    Sarx,
    /// `PDEP` — parallel deposit bits by mask in vvvv (VEX F3 0F38 F5, pp=3).
    Pdep,
    /// `PEXT` — parallel extract bits by mask in vvvv (VEX F3 0F38 F5, pp=2).
    Pext,
    /// `ANDN` — bitwise AND with NOT (VEX 0F38 F2, dest in VEX.vvvv).
    Andn,
    /// `UNPCKLPD` — interleave low doublewords (66 0F14, VEX pp=1 mirror).
    Unpcklpd,
    /// `UNPCKHPD` — interleave high doublewords (66 0F15, VEX pp=1 mirror).
    Unpckhpd,
    /// `CVTPI2PS` — packed ints in MMX reg to single FP (0F2A).
    Cvtpi2ps,
    /// `CVTPI2PD` — packed ints in MMX reg to double FP (66 0F2A).
    Cvtpi2pd,
    /// `CVTTPS2DQ` — packed singles to ints with truncation (F3 0F5B).
    Cvttps2dq,
    /// `VTESTPS` — test packed singles for zero overlap (0F38 0E pp=0).
    Vtestps,
    /// `VTESTPD` — test packed doubles for zero overlap (0F38 0E pp=66).
    Vtestpd,
    /// `VPERMILPS` — permute singles by index vector (0F38 0C pp=66).
    Vpermilps,
    /// `VPERMILPD` — permute doubles by index vector (0F38 0D pp=66).
    Vpermilpd,
    /// `VPERMILPS` (imm8 form, 0F3A 04 pp=66).
    VpermilpsImm,
    /// `VPERMILPD` (imm8 form, 0F3A 05 pp=66).
    VpermilpdImm,
    /// `VPBLENDD` — blend dwords by imm8 mask (0F3A 0C pp=66).
    Vpblendd,
    /// `PINSRQ` — insert qword into xmm lane (0F3A 22 pp=66 W=1).
    Pinsrq,
    /// `PEXTRW` to r/m16 store form (0F3A 15 pp=66).
    PextrwImm,
    /// `BOUND` — check register against two memory bounds (x86 62).
    Bound,
    /// `ARPL` — adjust r/m16 by signed comparison add (x86 63).
    Arpl,
    /// `SLDT` — store local descriptor table selector (0F00 /0).
    Sldt,
    /// `STR` — store task register selector (0F00 /1).
    Str,
    /// `SGDT` — store global descriptor table register zeros (0F01 /0).
    Sgdt,
    /// `SIDT` — store interrupt descriptor table register zeros (0F01 /1).
    Sidt,
    /// `SMSW` — store machine status word zero (0F01 /4).
    Smsw,
    /// `LAR` — load access rights (writes zero, ZF=0) (0F02).
    Lar,
    /// `LSL` — load segment limit (writes zero, ZF=0) (0F03).
    Lsl,
    /// Faulting trap for far call/jump and XOP forms (never executed by
    /// well-formed guest code in this flat model).
    FaultTrap,
    /// `SHA1RNDS4` — four SHA1 rounds (0F3A CC imm8).
    Sha1rnds4,
    /// `SHA1NEXTE` — next SHA1 E state (0F38 C8).
    Sha1nexte,
    /// `SHA1MSG1` — SHA1 message schedule intermediate (0F38 C9).
    Sha1msg1,
    /// `SHA1MSG2` — SHA1 message schedule final (0F38 CA).
    Sha1msg2,
    /// `SHA256RNDS2` — two SHA256 rounds, WK in xmm0 (0F38 CB).
    Sha256rnds2,
    /// `SHA256MSG1` — SHA256 message schedule intermediate (0F38 CC).
    Sha256msg1,
    /// `SHA256MSG2` — SHA256 message schedule final (0F38 CD).
    Sha256msg2,
    /// `PCMPESTRM` — compare strings, mask in xmm0 (66 0F3A 60 imm8).
    Pcmpestrm,
    /// `PCMPESTRI` — compare strings, index in ECX (66 0F3A 61 imm8).
    Pcmpestri,
    /// `PCMPSTRM` — compare strings with explicit lengths (66 0F3A 62).
    Pcmpistrm,
    /// `PCMPSTRI` — compare strings with explicit lengths (66 0F3A 63).
    Pcmpistri,
    /// 3DNow! packed-single ops (0F 0F modrm suffix): PFADD.
    Pfadd,
    /// `PFSUB` — packed single subtract.
    Pfsub,
    /// `PFSUBR` — packed single reverse subtract.
    Pfsubr,
    /// `PFMUL` — packed single multiply.
    Pfmul,
    /// `PFCMPGE` — packed compare >= (all-ones mask).
    Pfcmpge,
    /// `PFCMPGT` — packed compare >.
    Pfcmpgt,
    /// `PFCMPEQ` — packed compare ==.
    Pfcmpeq,
    /// `PFMIN` — packed single minimum.
    Pfmin,
    /// `PFMAX` — packed single maximum.
    Pfmax,
    /// `PFRCPT`/`PFRCPI` — packed reciprocal approximation (suffix 96).
    Pfrcp,
    /// `PFRSQRT` — packed reciprocal square root approximation (97).
    Pfrsqrt,
    /// `PFRCPIT1` — reciprocal iteration 1 (A6).
    Pfrcpit1,
    /// `PFRCPIT2` — reciprocal iteration 2 (B6).
    Pfrcpit2,
    /// `PFRSQIT1` — rsqrt iteration 1 (A7).
    Pfrsqit1,
    /// `PFACC` — packed accumulate add (AE).
    Pfacc,
    /// `PFNACC` — packed negative multiply-accumulate (8A).
    Pfnacc,
    /// `PFPNACC` — packed positive/negative multiply-accumulate (8E).
    Pfpnacc,
    /// `PFCMA` — packed fused multiply-add accumulate (8C).
    Pfcma,
    /// `PI2FW` — packed i32 to f32 convert (0C).
    Pi2fw,
    /// `PI2FD` — packed i32 to f64 convert (0D).
    Pi2fd,
    /// `PF2IW` — packed f32 to i32 truncating convert (1C).
    Pf2iw,
    /// `PF2ID` — packed f32 to i32 truncating convert (1D).
    Pf2id,
    /// `PAVGUSB` — packed average of unsigned bytes (BF).
    Pavgusb,
    /// `PSWAPD` — swap the two packed dwords (BB).
    Pswapd,
    /// `PMULHRW` — packed signed word multiply with rounding (B7).
    Pmulhrw,
    /// `VPTERNLOGD/Q` — bitwise ternary logic by imm8 (EVEX 0F3A 25).
    Vpternlogd,
    /// `VSHUFF32X4/VSHUF*64X2` — select 128-bit lanes by imm8 (EVEX 0F3A 07).
    Vshufx,
    /// `VBROADCASTI32X4` — broadcast 128-bit source to all lanes (EVEX 0F38 5A W0).
    VbroadcastI32x4,
    /// `VBROADCASTI64X2` — broadcast 2-qword source to all lanes (EVEX 0F38 5A W1).
    VbroadcastI64x2,
    /// `VPSRLV*` — variable-count packed shifts right (0F38 45, W selects D/Q).
    Vpsrlv,
    /// `VPSLLV*` — variable-count packed shifts left (0F38 47, W selects D/Q).
    Vpsllv,
    /// `VMASKMOVPS/PD` load — masked load (0F38 2C pp=66).
    VmaskmovLoad,
    /// `VMASKMOVPS/PD` store — masked store (0F38 2E pp=66).
    VmaskmovStore,
    /// `RORX` — rotate right by imm8 (VEX 66 0F3A F0).
    Rorx,
    /// `LZCNT` — count leading zeros (F3 0F BD).
    Lzcnt,
    /// FMA group (132/213/231 × add/sub/negated); packed vs scalar and
    /// PS/PD vs SS/SD are selected by VEX.W and `src_width` (1 = scalar).
    Fmadd132,
    /// `VFMSUB132` — a*b - c (132 form).
    Fmsub132,
    /// `VFNMADD132` — -(a*b) + c (132 form).
    Fnmadd132,
    /// `VFNMSUB132` — -(a*b) - c (132 form).
    Fnmsub132,
    /// `VFMADD213` — multiply/add (213 form).
    Fmadd213,
    /// `VFMSUB213` — multiply/subtract (213 form).
    Fmsub213,
    /// `VFNMADD213` — negated multiply/add (213 form).
    Fnmadd213,
    /// `VFNMSUB213` — negated multiply/subtract (213 form).
    Fnmsub213,
    /// `VFMADD231` — multiply/add (231 form).
    Fmadd231,
    /// `VFMSUB231` — multiply/subtract (231 form).
    Fmsub231,
    /// `VFNMADD231` — negated multiply/add (231 form).
    Fnmadd231,
    /// `VFNMSUB231` — negated multiply/subtract (231 form).
    Fnmsub231,
    /// `VPERMPS` — permute dwords by index vector (VEX 0F38 16).
    Vpermps,
    /// `VPERMPD` — permute qwords by index vector (VEX 0F38 17 W1).
    Vpermpd,
    /// `VPERMQ` — permute qwords by imm8 (VEX 0F3A 00).
    Vpermq,
    /// `VPERMPD` (imm form) — permute qwords by imm8 (VEX 0F3A 01).
    VpermpdImm,
    /// `PUSHA` — push all general registers (x86 only, 0x60).
    Pusha,
    /// `POPA` — pop all general registers (x86 only, 0x61).
    Popa,
    /// `DAA` — decimal adjust after addition (x86 only, 0x27).
    Daa,
    /// `DAS` — decimal adjust after subtraction (x86 only, 0x2F).
    Das,
    /// `AAA` — ASCII adjust after addition (x86 only, 0x37).
    Aaa,
    /// `AAS` — ASCII adjust after subtraction (x86 only, 0x3F).
    Aas,
    /// Port I/O (`IN`/`OUT`/`INS`/`OUTS`) — faults in this model.
    PortIo,
    /// `SYSCALL`/`SYSENTER`/`SYSEXIT`/`SYSRET`/RDMSR/WRMSR/RDPMC — fault.
    Syscall,
    /// RDMSR: EDX:EAX = MSR[ECX].
    Rdmsr,
    /// WRMSR: MSR[ECX] = EDX:EAX.
    Wrmsr,
    /// RDPMC: EDX:EAX = performance counter ECX (zero).
    Rdpmc,
    /// PUSH segment register (payload = segment index).
    PushSeg(u8),
    /// POP segment register (payload = segment index).
    PopSeg(u8),
    /// MOV register from control register (payload = CR number).
    MovFromCr(u8),
    /// MOV register to control register (payload = CR number).
    MovToCr(u8),
    /// MOV register from debug register (payload = DR number).
    MovFromDr(u8),
    /// MOV register to debug register (payload = DR number).
    MovToDr(u8),
    /// CLTS: clear CR0.TS.
    Clts,
    /// MASKMOVQ / MASKMOVDQU: store src bytes to DS:EDI where mask MSB set.
    Maskmovq,
    Maskmovdqu,
    /// FXSAVE to a 512-byte memory area.
    Fxsave,
    /// FXRSTOR from a 512-byte memory area.
    Fxrstr,
    /// XSAVE to memory.
    Xsave,
    /// XRSTOR from memory.
    Xrstor,
    /// XSAVEOPT to memory.
    Xsaveopt,
    /// CLFLUSH memory operand (cache hint; no-op).
    Clflush,
    /// Far pointer load LSS/LFS/LGS (payload = segment index).
    FarLoad(u8),
    /// Packed FP arithmetic category (legacy SSE, ps/pd forms).
    Sqrtps,
    /// `SQRTPS`.
    Sqrtpd,
    /// `RSQRTPS`.
    Rsqrtps,
    /// `RCPPS`.
    Rcpps,
    /// `RSQRTSS` scalar.
    Rsqrtss,
    /// `RCPSS` scalar.
    Rcpss,
    /// `ANDPS`.
    Andps,
    /// `ANDNPS`.
    Andnps,
    /// `ANDPD`.
    Andpd,
    /// `ANDNPD`.
    Andnpd,
    /// `ORPS`.
    Orps,
    /// `ORPD`.
    Orpd,
    /// `ADDPS`.
    Addps,
    /// `ADDPD`.
    Addpd,
    /// `SUBPS`.
    Subps,
    /// `SUBPD`.
    Subpd,
    /// `MULPS`.
    Mulps,
    /// `MULPD`.
    Mulpd,
    /// `DIVPS`.
    Divps,
    /// `DIVPD`.
    Divpd,
    /// `MINPS`.
    Minps,
    /// `MINPD`.
    Minpd,
    /// `MAXPS`.
    Maxps,
    /// `MAXPD`.
    Maxpd,
    /// `CVTPS2PD`.
    Cvtps2pd,
    /// `CVTPD2PS`.
    Cvtpd2ps,
    /// `CVTDQ2PS`.
    Cvtdq2ps,
    /// `CVTPS2DQ`.
    Cvtps2dq,
    /// `ADDSD` — scalar double add (F2 0F58).
    Addsd,
    /// `SUBSD` — scalar double subtract (F2 0F5C).
    Subsd,
    /// `MULSD` — scalar double multiply (F2 0F59).
    Mulsd,
    /// `DIVSD` — scalar double divide (F2 0F5E).
    Divsd,
    /// `MINSD` — scalar double minimum (F2 0F5D).
    Minsd,
    /// `MAXSD` — scalar double maximum (F2 0F5F).
    Maxsd,
    /// `SQRTSD` — scalar double sqrt (F2 0F51).
    Sqrtsd,
    /// `MINSS` — scalar single minimum (F3 0F5D).
    Minss,
    /// `MAXSS` — scalar single maximum (F3 0F5F).
    Maxss,
    /// `CVTSD2SS` — double to single (F2 0F5A).
    Cvtsd2ss,
    /// `CVTSS2SD` — single to double (F3 0F5A).
    Cvtss2sd,
    /// `CVTSI2SD` — int to double (F2 0F2A).
    Cvtsi2sd,
    /// `CVTTSS2SI` — truncating single to int (0F2C).
    Cvttss2si,
    /// `CVTSD2SI` — double to int, round-to-nearest (F2 0F2D).
    Cvtsd2si,
    /// `CVTTSD2SI` — truncating double to int (F2 0F2C).
    Cvttsd2si,
    /// `UCOMISD` — unordered double compare (66 0F2E).
    Ucomisd,
    /// `COMISD` — ordered double compare (66 0F2F).
    Comisd,
    /// `CVTPD2DQ` — packed doubles to ints (round-to-nearest).
    Cvtpd2dq,
    /// `CVTTPD2DQ` — packed doubles to ints (truncate).
    Cvttpd2dq,
    /// `CVTDQ2PD` — packed ints to doubles.
    Cvtdq2pd,
    /// `CMPPS` — packed single compare by imm8 predicate.
    Cmpps,
    /// `CMPPD` — packed double compare by imm8 predicate.
    Cmppd,
    /// `CMPSS` — scalar single compare by imm8 predicate.
    Cmpss,
    /// `CMPSD` — scalar double compare by imm8 predicate.
    Cmpsd,
    /// `VPXOR` (also bitwise `VXORPS`/`VXORPD`).
    Vpxor,
    /// `VPOR` (also `VORPS`/`VORPD`).
    Vpor,
    /// `VPAND` (also `VANDPS`/`VANDPD`).
    Vpand,
    /// `VPADDD` — packed 32-bit integer add.
    Vpaddd,
    /// `VPADDW` — packed 16-bit integer add.
    Vpaddw,
    /// `VPSUBD` — packed 32-bit integer subtract.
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
    /// `VCVTSI2SS` (32-bit integer source).
    Vcvtsi2ss,
    /// `VCVTSI2SS` with `W=1` (64-bit integer source).
    Vcvtsi2ss64,
    /// `VCVTSS2SI` (32-bit integer destination).
    Vcvtss2si,
    /// `VCVTSS2SI` with `W=1` (64-bit integer destination).
    Vcvtss2si64,
    /// `VUCOMISS`.
    Vucomiss,
    /// `VCOMISS`.
    Vcomiss,
    /// Decoded but not implemented.
    Unknown,
}

/// A canonical decoded instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Guest address of the first byte (including prefixes).
    pub address: u64,
    /// Length in bytes, including prefixes.
    pub length: u8,
    /// Data operand width in bytes (1, 2, 4 or 8).
    pub width: u8,
    /// Operation.
    pub op: Opcode,
    /// Up to four operands; unused slots are `Imm(0)`.
    pub operands: [Operand; 4],
    /// Number of meaningful entries in `operands`.
    pub operand_count: u8,
    /// Whether the `F0` lock prefix was present.
    pub lock: bool,
    // Out-of-band decode details shared with the executor and the lowering
    // pass. These do not change the public contract above.
    pub(crate) vex: Option<VexInfo>,
    pub(crate) reg8: [Option<Reg8Encoding>; 4],
    pub(crate) src_width: u8,
    pub(crate) addr_width: u8,
    pub(crate) rep: bool,
    pub(crate) rep_f2: bool,
    pub(crate) rep_f3: bool,
    pub(crate) segment: Option<u8>,
}

impl Instruction {
    /// Build an instruction with the default (no high-byte, no extension)
    /// decode details. Decoder-produced instructions carry the full details.
    #[must_use]
    pub fn new(
        address: u64,
        length: u8,
        width: u8,
        op: Opcode,
        operands: [Operand; 4],
        operand_count: u8,
        lock: bool,
    ) -> Self {
        Self {
            address,
            length,
            width,
            op,
            operands,
            operand_count,
            lock,
            vex: None,
            reg8: [None; 4],
            src_width: width,
            addr_width: if width == 8 { 8 } else { 4 },
            rep: false,
            rep_f2: false,
            rep_f3: false,
            segment: None,
        }
    }

    /// Address of the byte after this instruction.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.address.wrapping_add(u64::from(self.length))
    }

    /// High-byte register marker (`ah`/`ch`/`dh`/`bh`) for operand `slot`.
    ///
    /// The recompiler uses this to reject or preserve encodings that cannot
    /// be represented by the public [`Operand::Reg`] form.
    #[must_use]
    pub fn high_byte_reg(&self, slot: usize) -> Option<u8> {
        match self.reg8.get(slot).copied().flatten() {
            Some(Reg8Encoding::High(byte)) => Some(byte),
            _ => None,
        }
    }

    /// Width of the source operand when it differs from [`Self::width`].
    #[must_use]
    pub const fn source_width(&self) -> u8 {
        self.src_width
    }

    /// Effective-address width in bytes (2, 4 or 8).
    #[must_use]
    pub const fn address_width(&self) -> u8 {
        self.addr_width
    }

    /// Whether an `F3`/`F2` repeat prefix was present.
    #[must_use]
    pub const fn repeat_prefix(&self) -> bool {
        self.rep
    }

    /// Segment override prefix byte (`0x64` = FS, `0x65` = GS), if present.
    #[must_use]
    pub const fn segment_override(&self) -> Option<u8> {
        self.segment
    }

    /// VEX prefix details, or `None` for a legacy-encoded instruction.
    #[must_use]
    pub const fn vex_info(&self) -> Option<VexInfo> {
        self.vex
    }

    /// Whether this instruction used a VEX prefix.
    #[must_use]
    pub const fn is_vex(&self) -> bool {
        self.vex.is_some()
    }

    /// Vector register width in bytes: 16 for legacy SSE/VEX.128, 32 for
    /// VEX.256.
    #[must_use]
    pub const fn vector_width(&self) -> u8 {
        match self.vex {
            Some(vex) => vex.width(),
            None => 16,
        }
    }
}

/// Bounds-checked cursor over one instruction's bytes.
struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    limit: usize,
    address: u64,
}

impl<'a> Cursor<'a> {
    /// Number of decoded bytes consumed so far.
    fn pos(&self) -> usize {
        self.pos
    }

    fn new(bytes: &'a [u8], address: u64) -> Self {
        Self {
            bytes,
            pos: 0,
            limit: bytes.len().min(MAX_INSN_LEN),
            address,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes
            .get(self.pos)
            .copied()
            .filter(|_| self.pos < self.limit)
    }

    fn byte(&mut self) -> Result<u8> {
        if self.pos >= self.limit {
            return Err(NexError::Decode {
                address: self.address,
            });
        }
        let b = self.bytes[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn uint(&mut self, n: usize) -> Result<u64> {
        let mut v = 0u64;
        for i in 0..n {
            v |= u64::from(self.byte()?) << (8 * i);
        }
        Ok(v)
    }

    fn i8(&mut self) -> Result<i8> {
        Ok(self.byte()? as i8)
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(self.uint(4)? as i32)
    }

    /// Absolute target of a relative branch whose displacement was just read.
    fn target(&self, disp: i64) -> u64 {
        self.address
            .wrapping_add(self.pos as u64)
            .wrapping_add(disp as u64)
    }
}

#[derive(Clone, Copy, Default)]
struct Prefixes {
    op16: bool,
    addr_override: bool,
    lock: bool,
    rep: bool,
    rep_f2: bool,
    rep_f3: bool,
    segment: Option<u8>,
    rex: u8,
    vex: Option<VexInfo>,
    /// EVEX prefix was present (x64 `0x62`); `vex` carries the shared
    /// fields and the length bits live here (512-bit forms execute on
    /// the low 256 bits in this model).
    evex: bool,
    evex_ll: u8,
    evex_b: bool,
}

/// Accumulates operands while an instruction is decoded.
struct Builder {
    address: u64,
    width: u8,
    op: Opcode,
    operands: [Operand; 4],
    reg_idx: [Option<u8>; 4],
    count: u8,
    lock: bool,
    rep: bool,
    rep_f2: bool,
    rep_f3: bool,
    segment: Option<u8>,
    src_width: u8,
    addr_width: u8,
    mode: GuestArch,
    rex: u8,
    vex: Option<VexInfo>,
}

impl Builder {
    fn new(
        address: u64,
        op: Opcode,
        width: u8,
        addr_width: u8,
        p: Prefixes,
        mode: GuestArch,
    ) -> Self {
        Self {
            address,
            width,
            op,
            operands: [Operand::Imm(0); 4],
            reg_idx: [None; 4],
            count: 0,
            lock: p.lock,
            rep: p.rep,
            rep_f2: p.rep_f2,
            rep_f3: p.rep_f3,
            segment: p.segment,
            src_width: width,
            addr_width,
            mode,
            rex: p.rex,
            vex: p.vex,
        }
    }

    fn push(&mut self, operand: Operand, reg8_idx: Option<u8>) {
        if self.count < 4 {
            let slot = self.count as usize;
            self.operands[slot] = operand;
            self.reg_idx[slot] = reg8_idx;
            self.count += 1;
        }
    }

    fn reg(&mut self, idx: u8, width: u8) {
        self.push(
            Operand::Reg(Gpr::from_index(idx)),
            (width == 1).then_some(idx),
        );
    }

    /// Push `Xmm` or `Ymm` according to `vex.l`.
    fn vec(&mut self, index: u8, vex: VexInfo) {
        self.push(
            if vex.l {
                Operand::Ymm(index)
            } else {
                Operand::Xmm(index)
            },
            None,
        );
    }

    fn mem(&mut self, mem: Mem) {
        self.push(Operand::Mem(mem), None);
    }

    fn imm(&mut self, value: u64) {
        self.push(Operand::Imm(value), None);
    }

    fn build(self, length: usize) -> Instruction {
        let mut insn = Instruction::new(
            self.address,
            length as u8,
            self.width,
            self.op,
            self.operands,
            self.count,
            self.lock,
        );
        insn.vex = self.vex;
        insn.src_width = self.src_width;
        insn.addr_width = self.addr_width;
        insn.rep = self.rep;
        insn.rep_f2 = self.rep_f2;
        insn.rep_f3 = self.rep_f3;
        insn.segment = self.segment;
        for (slot, idx) in self.reg_idx.into_iter().enumerate() {
            if let Some(idx) = idx {
                insn.reg8[slot] = Some(encode_reg8(idx, self.mode, self.rex));
            }
        }
        insn
    }
}

fn encode_reg8(idx: u8, mode: GuestArch, rex: u8) -> Reg8Encoding {
    if idx >= 8 || (mode == GuestArch::X64 && rex != 0) || idx < 4 {
        Reg8Encoding::Low(idx)
    } else {
        Reg8Encoding::High(idx - 4)
    }
}

fn group1(reg: u8) -> Opcode {
    match reg & 7 {
        0 => Opcode::Add,
        1 => Opcode::Or,
        2 => Opcode::Adc,
        3 => Opcode::Sbb,
        4 => Opcode::And,
        5 => Opcode::Sub,
        6 => Opcode::Xor,
        _ => Opcode::Cmp,
    }
}

fn group2(reg: u8) -> Option<Opcode> {
    match reg & 7 {
        0 => Some(Opcode::Rol),
        1 => Some(Opcode::Ror),
        2 => Some(Opcode::Rcl),
        3 => Some(Opcode::Rcr),
        4 | 6 => Some(Opcode::Shl),
        5 => Some(Opcode::Shr),
        _ => Some(Opcode::Sar),
    }
}

/// Group 3: 0 = TEST imm, 2 = NOT, 3 = NEG, 4 = MUL, 5 = IMUL,
/// 6 = DIV, 7 = IDIV.
fn group3(reg: u8) -> Option<u8> {
    match reg & 7 {
        0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 => Some(reg & 7),
        _ => None,
    }
}

fn cond_from(code: u8) -> Cond {
    match code & 0x0f {
        0 => Cond::O,
        1 => Cond::No,
        2 => Cond::B,
        3 => Cond::Ae,
        4 => Cond::E,
        5 => Cond::Ne,
        6 => Cond::Be,
        7 => Cond::A,
        8 => Cond::S,
        9 => Cond::Ns,
        10 => Cond::P,
        11 => Cond::Np,
        12 => Cond::L,
        13 => Cond::Ge,
        14 => Cond::Le,
        _ => Cond::G,
    }
}

/// Immediate whose size follows the operand width. 64-bit immediates are the
/// sign-extended imm32 form used in long mode.
fn immediate(c: &mut Cursor<'_>, width: u8) -> Result<u64> {
    match width {
        1 => Ok(u64::from(c.byte()?)),
        2 => Ok(c.uint(2)?),
        4 => Ok(c.uint(4)?),
        8 => Ok(i64::from(c.i32()?) as u64),
        _ => Err(NexError::Decode { address: c.address }),
    }
}

fn imm8_sext(c: &mut Cursor<'_>) -> Result<u64> {
    Ok(i64::from(c.i8()?) as u64)
}

/// Legacy + REX prefix scanner and opcode dispatcher.
#[derive(Clone, Copy, Debug)]
pub struct Decoder {
    /// Guest mode; affects REX, default widths and RIP-relative addressing.
    pub mode: GuestArch,
}

impl Decoder {
    /// Create a decoder for `mode`.
    #[must_use]
    pub const fn new(mode: GuestArch) -> Self {
        Self { mode }
    }

    /// Decode one instruction from the start of `bytes`.
    pub fn decode(&self, bytes: &[u8], address: u64) -> Result<Instruction> {
        let mut c = Cursor::new(bytes, address);
        let mut p = Prefixes::default();

        while let Some(b) = c.peek() {
            match b {
                0x66 => {
                    p.op16 = true;
                    c.byte()?;
                    p.rex = 0; // REX must be the last prefix.
                }
                0x67 => {
                    p.addr_override = true;
                    c.byte()?;
                    p.rex = 0;
                }
                0xf0 => {
                    p.lock = true;
                    c.byte()?;
                    p.rex = 0;
                }
                0xf2 | 0xf3 => {
                    p.rep = true;
                    if b == 0xf2 {
                        p.rep_f2 = true;
                    } else {
                        p.rep_f3 = true;
                    }
                    c.byte()?;
                    p.rex = 0;
                }
                // FS/GS overrides are recorded (the executor adds the
                // register-file segment base, normally the guest TEB).
                // Other segment overrides are accepted and ignored: guest
                // memory is flat, so their bases are zero.
                0x64 | 0x65 => {
                    p.segment = Some(b);
                    c.byte()?;
                    p.rex = 0;
                }
                0x2e | 0x36 | 0x3e | 0x26 => {
                    c.byte()?;
                    p.rex = 0;
                }
                0x40..=0x4f if self.mode == GuestArch::X64 => {
                    p.rex = b;
                    c.byte()?;
                }
                0x62 if self.mode == GuestArch::X64 => {
                    // EVEX prefix: 62 P0 P1 P2. Payload bit 3 of P0 must
                    // be clear for this to be EVEX (vs BOUND in x86 mode).
                    c.byte()?;
                    let b0 = c.byte()?;
                    if b0 & 0x08 != 0 {
                        return Err(NexError::Decode { address });
                    }
                    let map = b0 & 0x03;
                    if map == 0 {
                        return Err(NexError::Decode { address });
                    }
                    let b1 = c.byte()?;
                    let b2 = c.byte()?;
                    p.rex = u8::from(b0 & 0x80 == 0) << 2
                        | u8::from(b0 & 0x40 == 0) << 1
                        | u8::from(b0 & 0x20 == 0);
                    let ll = (b2 >> 5) & 0x03;
                    let vvvv = ((!(b1 >> 3)) & 0x0f) | (u8::from(b2 & 0x08 == 0) << 4);
                    p.evex = true;
                    p.evex_ll = ll;
                    p.evex_b = b2 & 0x10 != 0;
                    p.vex = Some(VexInfo {
                        vvvv,
                        w: b1 & 0x80 != 0,
                        l: ll == 1,
                        pp: b1 & 0x03,
                        map,
                        evex_ll: ll,
                        mask: b2 & 0x07,
                        zeroing: b2 & 0x80 != 0,
                    });
                    break;
                }
                0xc5 | 0xc4 => {
                    // LES/LDS in 32-bit mode: the following byte is a
                    // ModRM with mod != 3, which cannot be a VEX payload.
                    // Leave C4/C5 for the opcode dispatch below.
                    if self.mode == GuestArch::X86 {
                        let next = c.bytes.get(c.pos + 1).copied();
                        if !matches!(next, Some(x) if x & 0xc0 == 0xc0) {
                            break;
                        }
                    }
                    c.byte()?;
                    if !self.parse_vex(&mut c, b, &mut p)? {
                        // In 32-bit mode C4/C5 can still be the legacy LES/LDS
                        // opcodes. They are outside the supported subset: keep
                        // the one-byte length instead of guessing VEX payloads.
                        return Ok(
                            Builder::new(address, Opcode::Unknown, 4, 4, p, self.mode).build(1)
                        );
                    }
                    break; // VEX is the last prefix; the next byte is the opcode.
                }
                _ => break,
            }
            if c.pos >= MAX_INSN_LEN {
                return Err(NexError::Decode { address });
            }
        }

        let opcode = c.byte()?;
        let rex = p.rex;
        let width = if let Some(vex) = p.vex {
            vex.width()
        } else if self.mode == GuestArch::X64 {
            if rex & 0x08 != 0 {
                8
            } else if p.op16 {
                2
            } else {
                4
            }
        } else if p.op16 {
            2
        } else {
            4
        };
        let addr_width = match self.mode {
            GuestArch::X86 => {
                if p.addr_override {
                    2
                } else {
                    4
                }
            }
            GuestArch::X64 => {
                if p.addr_override {
                    4
                } else {
                    8
                }
            }
        };
        let ptr_width = self.mode.bytes();
        let stack_width = if p.op16 { 2 } else { ptr_width };

        if let Some(vex) = p.vex {
            if p.evex {
                return self.decode_evex(&mut c, opcode, p, vex, addr_width, address);
            }
            return self.decode_vex(&mut c, opcode, p, vex, width, addr_width, address);
        }

        // XOP prefix (AMD): 8F with a map field >= 8 in the next byte.
        // Length-decode and fault (the forms are not executed here).
        if opcode == 0x8f && matches!(c.bytes.get(c.pos), Some(b) if b & 0x1f >= 8) {
            let b1 = c.byte()?;
            let _b2 = c.byte()?;
            let xrex = u8::from(b1 & 0x80 == 0) << 2
                | u8::from(b1 & 0x40 == 0) << 1
                | u8::from(b1 & 0x20 == 0);
            let op2 = c.byte()?;
            let _ = self.modrm(&mut c, xrex, 16, addr_width)?;
            if (0x80..=0x83).contains(&op2) {
                let _ = c.byte()?;
            }
            return Ok(
                Builder::new(address, Opcode::FaultTrap, width, addr_width, p, self.mode)
                    .build(c.pos()),
            );
        }

        // ---- one-byte arithmetic: ADD/OR/ADC/SBB/AND/SUB/XOR/CMP ---------
        if opcode & 0x07 <= 0x05 && (opcode & 0xf8) <= 0x38 {
            let op = group1(opcode >> 3);
            // Forms +0/+2/+4 are the byte-sized encodings; +1/+3/+5 use
            // the full operand width.
            let w = if matches!(opcode & 7, 0 | 2 | 4) {
                1
            } else {
                width
            };
            let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
            match opcode & 7 {
                0 | 1 => {
                    let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                    match mem {
                        Some(m) => {
                            b.mem(m);
                            b.reg(reg, w);
                        }
                        None => {
                            b.reg(rm, w);
                            b.reg(reg, w);
                        }
                    }
                }
                2 | 3 => {
                    let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                    b.reg(reg, w);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.reg(rm, w),
                    }
                }
                4 => {
                    b.push(Operand::Reg(Gpr::Rax), Some(0));
                    b.imm(u64::from(c.byte()?));
                }
                _ => {
                    b.push(Operand::Reg(Gpr::Rax), None);
                    b.imm(immediate(&mut c, width)?);
                }
            }
            return Ok(b.build(c.pos()));
        }

        match opcode {
            // ---- INC/DEC (32-bit mode only; 40..4f are REX in long mode) --
            0x40..=0x47 if self.mode == GuestArch::X86 => {
                let idx = opcode & 7;
                let mut b = Builder::new(address, Opcode::Inc, width, addr_width, p, self.mode);
                b.reg(idx, width);
                Ok(b.build(c.pos()))
            }
            0x48..=0x4f if self.mode == GuestArch::X86 => {
                let idx = opcode & 7;
                let mut b = Builder::new(address, Opcode::Dec, width, addr_width, p, self.mode);
                b.reg(idx, width);
                Ok(b.build(c.pos()))
            }

            // ---- stack ----------------------------------------------------
            0x50..=0x57 => {
                let idx = (opcode & 7) | if rex & 1 != 0 { 8 } else { 0 };
                let mut b =
                    Builder::new(address, Opcode::Push, stack_width, addr_width, p, self.mode);
                b.reg(idx, width);
                Ok(b.build(c.pos()))
            }
            0x58..=0x5f => {
                let idx = (opcode & 7) | if rex & 1 != 0 { 8 } else { 0 };
                let mut b =
                    Builder::new(address, Opcode::Pop, stack_width, addr_width, p, self.mode);
                b.reg(idx, width);
                Ok(b.build(c.pos()))
            }
            0x68 => {
                let mut b =
                    Builder::new(address, Opcode::Push, stack_width, addr_width, p, self.mode);
                b.imm(immediate(&mut c, stack_width)?);
                Ok(b.build(c.pos()))
            }
            0x6a => {
                let mut b =
                    Builder::new(address, Opcode::Push, stack_width, addr_width, p, self.mode);
                b.imm(imm8_sext(&mut c)?);
                Ok(b.build(c.pos()))
            }

            // ---- MOVSXD (long mode) ---------------------------------------
            0x63 if self.mode == GuestArch::X64 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 4, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movsx, width, addr_width, p, self.mode);
                b.src_width = 4;
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 4),
                }
                Ok(b.build(c.pos()))
            }

            // ---- IMUL immediate forms -------------------------------------
            0x69 | 0x6b => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Imul, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                if opcode == 0x69 {
                    b.imm(immediate(&mut c, width)?);
                } else {
                    b.imm(imm8_sext(&mut c)?);
                }
                Ok(b.build(c.pos()))
            }

            // ---- Jcc rel8 --------------------------------------------------
            0x70..=0x7f => {
                let disp = i64::from(c.i8()?);
                let target = c.target(disp);
                let mut b = Builder::new(
                    address,
                    Opcode::Jcc(cond_from(opcode)),
                    ptr_width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.imm(target);
                Ok(b.build(c.pos()))
            }

            // ---- group 1: r/m, imm ----------------------------------------
            0x80 | 0x81 | 0x82 | 0x83 => {
                let w = if opcode == 0x80 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, group1(reg), w, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                if opcode == 0x83 {
                    b.imm(imm8_sext(&mut c)?);
                } else {
                    b.imm(immediate(&mut c, w)?);
                }
                Ok(b.build(c.pos()))
            }

            // ---- TEST / XCHG / MOV / LEA ----------------------------------
            0x84 | 0x85 => {
                let w = if opcode == 0x84 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Test, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => {
                        b.mem(m);
                        b.reg(reg, w);
                    }
                    None => {
                        b.reg(rm, w);
                        b.reg(reg, w);
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x86 | 0x87 => {
                let w = if opcode == 0x86 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Xchg, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => {
                        b.mem(m);
                        b.reg(reg, w);
                    }
                    None => {
                        b.reg(rm, w);
                        b.reg(reg, w);
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x88 | 0x89 | 0x8a | 0x8b => {
                let w = if opcode & 1 == 0 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Mov, w, addr_width, p, self.mode);
                if opcode & 2 == 0 {
                    // r/m <- reg
                    match mem {
                        Some(m) => {
                            b.mem(m);
                            b.reg(reg, w);
                        }
                        None => {
                            b.reg(rm, w);
                            b.reg(reg, w);
                        }
                    }
                } else {
                    // reg <- r/m
                    b.reg(reg, w);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.reg(rm, w),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x8c => {
                // MOV r/m16, Sreg. Segment selection is not modelled, so the
                // canonical Windows selectors are reported (FS is 0).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let selector = match reg & 7 {
                    1 => 0x33, // CS
                    4 => 0x00, // FS
                    6 | 7 => {
                        return Ok(
                            Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                                .build(c.pos()),
                        );
                    }
                    _ => 0x2b, // DS/ES/SS/GS
                };
                let mut b = Builder::new(address, Opcode::Mov, 2, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 2),
                }
                b.imm(selector);
                Ok(b.build(c.pos()))
            }
            0x8e => {
                // MOV Sreg, r/m16: segment loads are ignored in the flat model.
                let _ = self.modrm(&mut c, rex, 2, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x8d => {
                let (reg, mem, _) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Lea, width, addr_width, p, self.mode);
                b.reg(reg, width);
                if let Some(m) = mem {
                    b.mem(m);
                } else {
                    // LEA with a register source is meaningless. Keep the
                    // length correct; the executor reports the error.
                    b.mem(Mem::new(None, None, 1, 0, width));
                }
                Ok(b.build(c.pos()))
            }

            0x90..=0x97 => {
                let idx = opcode & 7;
                if idx == 0 && !(self.mode == GuestArch::X64 && rex & 1 != 0) {
                    Ok(
                        Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                            .build(c.pos()),
                    )
                } else {
                    let mut b =
                        Builder::new(address, Opcode::Xchg, width, addr_width, p, self.mode);
                    b.reg(0, width);
                    b.reg(idx, width);
                    Ok(b.build(c.pos()))
                }
            }
            0x98 => {
                let w = if rex & 8 != 0 {
                    8
                } else if p.op16 {
                    2
                } else {
                    4
                };
                Ok(Builder::new(address, Opcode::Cwde, w, addr_width, p, self.mode).build(c.pos()))
            }
            0x99 => {
                let w = if rex & 8 != 0 {
                    8
                } else if p.op16 {
                    2
                } else {
                    4
                };
                Ok(Builder::new(address, Opcode::Cdq, w, addr_width, p, self.mode).build(c.pos()))
            }
            0xd8..=0xdf => {
                // x87 ESC opcodes. FNINIT (DB E3) / FNCLEX (DB E2) keep
                // their dedicated opcode; the remaining forms decode as
                // `Opcode::X87` with the ModRM reg field packed into the
                // payload. Memory operand sizes follow the architectural
                // form for each escape/reg combination; architecturally
                // bad memory encodings stay `Unknown`.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                if opcode == 0xdb && mem.is_none() && (reg & 7) == 4 && (rm & 7 == 2 || rm & 7 == 3)
                {
                    return Ok(Builder::new(
                        address,
                        Opcode::Fninit,
                        width,
                        addr_width,
                        p,
                        self.mode,
                    )
                    .build(c.pos()));
                }
                let regf = reg & 7;
                let code = ((u16::from(opcode)) << 3) | u16::from(regf);
                let mut b = Builder::new(address, Opcode::X87(code), 8, addr_width, p, self.mode);
                match mem {
                    Some(mut m) => {
                        let size = match (opcode, regf) {
                            (0xd8, _) => 4,
                            (0xd9, 0 | 2 | 3) => 4,
                            (0xd9, 4 | 6) => 28,
                            (0xd9, 5 | 7) => 2,
                            (0xd9, _) => {
                                return Ok(Builder::new(
                                    address,
                                    Opcode::Unknown,
                                    width,
                                    addr_width,
                                    p,
                                    self.mode,
                                )
                                .build(c.pos()));
                            }
                            (0xda, _) => 4,
                            (0xdb, 0 | 1 | 2 | 3) => 4,
                            (0xdb, 5 | 7) => 10,
                            (0xdb, _) => {
                                return Ok(Builder::new(
                                    address,
                                    Opcode::Unknown,
                                    width,
                                    addr_width,
                                    p,
                                    self.mode,
                                )
                                .build(c.pos()));
                            }
                            (0xdc, _) => 8,
                            (0xdd, 0 | 1 | 2 | 3) => 8,
                            (0xdd, 4 | 6) => 108,
                            (0xdd, 7) => 2,
                            (0xdd, _) => {
                                return Ok(Builder::new(
                                    address,
                                    Opcode::Unknown,
                                    width,
                                    addr_width,
                                    p,
                                    self.mode,
                                )
                                .build(c.pos()));
                            }
                            (0xde, _) => 2,
                            (0xdf, 0 | 1 | 2 | 3) => 2,
                            (0xdf, 4 | 6) => 10,
                            (0xdf, 5 | 7) => 8,
                            _ => 8,
                        };
                        m.size = size;
                        b.width = size.min(8).max(1);
                        b.mem(m);
                    }
                    None => {
                        b.imm(u64::from(rm & 7));
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x9c | 0x9d => {
                // Operand size: 16 with 66 prefix; otherwise the mode
                // default (32-bit in x86 mode, 64-bit in x64 mode).
                let w = if p.op16 {
                    2
                } else if self.mode == GuestArch::X64 {
                    8
                } else {
                    4
                };
                let op = if opcode == 0x9c {
                    Opcode::Pushf
                } else {
                    Opcode::Popf
                };
                Ok(Builder::new(address, op, w, addr_width, p, self.mode).build(c.pos()))
            }

            // ---- MOVSB and accumulator/imm tests ---------------------------
            0x60 if self.mode == GuestArch::X86 => {
                Ok(
                    Builder::new(address, Opcode::Pusha, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x61 if self.mode == GuestArch::X86 => {
                Ok(
                    Builder::new(address, Opcode::Popa, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            // ---- x86 segment push/pop (flat model: selectors are 0) -----
            0x06 | 0x0e | 0x16 | 0x1e if self.mode == GuestArch::X86 => {
                let mut b =
                    Builder::new(address, Opcode::Push, ptr_width, addr_width, p, self.mode);
                b.imm(0);
                Ok(b.build(c.pos()))
            }
            0x07 | 0x17 | 0x1f if self.mode == GuestArch::X86 => {
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            // ---- BOUND (x86) ----------------------------------------------
            0x62 if self.mode == GuestArch::X86 => {
                let mem_w = if p.op16 { 4 } else { 8 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Bound, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            // ---- ARPL (x86; MOVSXD in long mode) ---------------------------
            0x63 if self.mode == GuestArch::X86 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let mut b = Builder::new(address, Opcode::Arpl, 2, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 2),
                }
                b.reg(reg, 2);
                Ok(b.build(c.pos()))
            }
            // ---- MOV to/from segment registers (x86) -----------------------
            0x8c if self.mode == GuestArch::X86 => {
                // Store a zero selector (flat model), same shape as SLDT.
                let (_reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let mut b = Builder::new(address, Opcode::Sldt, 2, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 2),
                }
                Ok(b.build(c.pos()))
            }
            0x8e if self.mode == GuestArch::X86 => {
                // Load segment register: flat model ignores it (NOP).
                let _ = self.modrm(&mut c, rex, 2, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            // ---- LES/LDS (x86): load offset part only ----------------------
            0xc4 | 0xc5 if self.mode == GuestArch::X86 => {
                let mem_w = if p.op16 { 2 } else { 4 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Mov, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            // ---- far CALL/JMP (x86): consume ptr, fault --------------------
            0x9a | 0xea if self.mode == GuestArch::X86 => {
                let n = if p.op16 { 4 } else { 6 };
                for _ in 0..n {
                    c.byte()?;
                }
                Ok(
                    Builder::new(address, Opcode::FaultTrap, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x27 if self.mode == GuestArch::X86 => {
                Ok(Builder::new(address, Opcode::Daa, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0x2f if self.mode == GuestArch::X86 => {
                Ok(Builder::new(address, Opcode::Das, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0x37 if self.mode == GuestArch::X86 => {
                Ok(Builder::new(address, Opcode::Aaa, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0x3f if self.mode == GuestArch::X86 => {
                Ok(Builder::new(address, Opcode::Aas, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xe4..=0xe7 => {
                // IN/OUT immediate port: consume imm8, fault at execute.
                let _ = c.byte()?;
                Ok(
                    Builder::new(address, Opcode::PortIo, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0xec..=0xef | 0x6c..=0x6f => {
                Ok(
                    Builder::new(address, Opcode::PortIo, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0xf1 => {
                Ok(Builder::new(address, Opcode::Int3, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xfc => {
                Ok(Builder::new(address, Opcode::Cld, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xfd => {
                Ok(Builder::new(address, Opcode::Std, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0x9b => Ok(
                Builder::new(address, Opcode::Wait, width, addr_width, p, self.mode).build(c.pos()),
            ),
            0x9e => {
                Ok(Builder::new(address, Opcode::Lahf, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0x9f => {
                Ok(Builder::new(address, Opcode::Sahf, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xf5 => {
                Ok(Builder::new(address, Opcode::Cmc, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xf8 => {
                Ok(Builder::new(address, Opcode::Clc, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xf9 => {
                Ok(Builder::new(address, Opcode::Stc, 1, addr_width, p, self.mode).build(c.pos()))
            }
            // CLI/STI are no-ops for a ring-3 guest in this model.
            0xfa | 0xfb => {
                Ok(Builder::new(address, Opcode::Nop, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xcc => {
                Ok(Builder::new(address, Opcode::Int3, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xcd => {
                let mut b = Builder::new(address, Opcode::Int, 1, addr_width, p, self.mode);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xce => {
                Ok(Builder::new(address, Opcode::Into, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xcf => {
                let w = if p.op16 {
                    2
                } else if self.mode == GuestArch::X64 {
                    if rex & 8 != 0 { 8 } else { 4 }
                } else {
                    4
                };
                Ok(Builder::new(address, Opcode::Iret, w, addr_width, p, self.mode).build(c.pos()))
            }
            0xca | 0xcb => {
                let w = if p.op16 {
                    2
                } else if self.mode == GuestArch::X64 {
                    if rex & 8 != 0 { 8 } else { 4 }
                } else {
                    4
                };
                let mut b = Builder::new(address, Opcode::Retf, w, addr_width, p, self.mode);
                if opcode == 0xca {
                    b.imm(c.uint(2)?);
                }
                Ok(b.build(c.pos()))
            }
            0xc8 => {
                let mut b =
                    Builder::new(address, Opcode::Enter, ptr_width, addr_width, p, self.mode);
                b.imm(c.uint(2)?);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xe0..=0xe3 => {
                let disp = i64::from(c.i8()?);
                let target = c.target(disp);
                let op = match opcode {
                    0xe0 => Opcode::Loopne,
                    0xe1 => Opcode::Loope,
                    0xe2 => Opcode::Loop,
                    _ => Opcode::Jrcxz,
                };
                let mut b = Builder::new(address, op, ptr_width, addr_width, p, self.mode);
                b.imm(target);
                Ok(b.build(c.pos()))
            }
            0xd4 => {
                let mut b = Builder::new(address, Opcode::Aam, 1, addr_width, p, self.mode);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xd5 => {
                let mut b = Builder::new(address, Opcode::Aad, 1, addr_width, p, self.mode);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xd6 => {
                Ok(Builder::new(address, Opcode::Salc, 1, addr_width, p, self.mode).build(c.pos()))
            }
            0xd7 => Ok(
                Builder::new(address, Opcode::Xlatb, 1, addr_width, p, self.mode).build(c.pos()),
            ),
            0x8f => {
                let w = if p.op16 {
                    2
                } else if self.mode == GuestArch::X64 {
                    8
                } else {
                    4
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let op = if reg & 7 == 0 {
                    Opcode::Pop
                } else {
                    Opcode::Unknown
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                Ok(b.build(c.pos()))
            }
            0xa0..=0xa3 => {
                let w = if opcode & 1 == 0 { 1 } else { width };
                let addr = c.uint(addr_width as usize)?;
                let mem = Mem::new(None, None, 1, addr as i64, w);
                let mut b = Builder::new(address, Opcode::Mov, w, addr_width, p, self.mode);
                if opcode & 2 == 0 {
                    b.reg(0, w);
                    b.mem(mem);
                } else {
                    b.mem(mem);
                    b.reg(0, w);
                }
                Ok(b.build(c.pos()))
            }
            0xa4..=0xa7 | 0xaa..=0xaf => {
                let w = if opcode & 1 == 0 { 1 } else { width };
                let op = match opcode {
                    0xa4 | 0xa5 => Opcode::RepMovsb,
                    0xa6 | 0xa7 => Opcode::Cmps,
                    0xaa | 0xab => Opcode::Stos,
                    0xac | 0xad => Opcode::Lods,
                    _ => Opcode::Scas,
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                // Width of RCX/ECX/CX used as the repeat count.
                b.src_width = stack_width;
                Ok(b.build(c.pos()))
            }
            0xa8 => {
                let mut b = Builder::new(address, Opcode::Test, 1, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::Rax), Some(0));
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xa9 => {
                let mut b = Builder::new(address, Opcode::Test, width, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::Rax), None);
                b.imm(immediate(&mut c, width)?);
                Ok(b.build(c.pos()))
            }

            // ---- MOV r, imm ------------------------------------------------
            0xb0..=0xb7 => {
                let idx = (opcode & 7) | if rex & 1 != 0 { 8 } else { 0 };
                let mut b = Builder::new(address, Opcode::Mov, 1, addr_width, p, self.mode);
                b.reg(idx, 1);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xb8..=0xbf => {
                let idx = (opcode & 7) | if rex & 1 != 0 { 8 } else { 0 };
                let mut b = Builder::new(address, Opcode::Mov, width, addr_width, p, self.mode);
                b.reg(idx, width);
                let imm = if width == 8 && self.mode == GuestArch::X64 {
                    c.uint(8)?
                } else {
                    immediate(&mut c, width)?
                };
                b.imm(imm);
                Ok(b.build(c.pos()))
            }

            // ---- group 2: shifts / rotates --------------------------------
            0xc0 | 0xc1 | 0xd0 | 0xd1 | 0xd2 | 0xd3 => {
                let byte_op = opcode == 0xc0 || opcode == 0xd0 || opcode == 0xd2;
                let w = if byte_op { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(
                    address,
                    group2(reg).unwrap_or(Opcode::Unknown),
                    w,
                    addr_width,
                    p,
                    self.mode,
                );
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                match opcode {
                    0xc0 | 0xc1 => b.imm(u64::from(c.byte()?)),
                    0xd2 | 0xd3 => b.push(Operand::Reg(Gpr::Rcx), None),
                    _ => b.imm(1),
                }
                Ok(b.build(c.pos()))
            }

            // ---- RET / MOV imm / LEAVE ------------------------------------
            0xc2 => {
                let adj = c.uint(2)?;
                let mut b = Builder::new(address, Opcode::Ret, ptr_width, addr_width, p, self.mode);
                b.imm(adj);
                Ok(b.build(c.pos()))
            }
            0xc3 => Ok(
                Builder::new(address, Opcode::Ret, ptr_width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0xc6 | 0xc7 => {
                let w = if opcode == 0xc6 { 1 } else { width };
                let (_, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                // MOV r/m, imm uses the `/0` encoding only; other reg values
                // are still decoded with the correct length.
                let mut b = Builder::new(address, Opcode::Mov, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                b.imm(immediate(&mut c, w)?);
                Ok(b.build(c.pos()))
            }
            0xc9 => Ok(
                Builder::new(address, Opcode::Leave, ptr_width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),

            // ---- branches --------------------------------------------------
            0xe8 | 0xe9 => {
                let disp = i64::from(c.i32()?);
                let target = c.target(disp);
                let op = if opcode == 0xe8 {
                    Opcode::Call
                } else {
                    Opcode::Jmp
                };
                let mut b = Builder::new(address, op, ptr_width, addr_width, p, self.mode);
                b.imm(target);
                Ok(b.build(c.pos()))
            }
            0xeb => {
                let disp = i64::from(c.i8()?);
                let target = c.target(disp);
                let mut b = Builder::new(address, Opcode::Jmp, ptr_width, addr_width, p, self.mode);
                b.imm(target);
                Ok(b.build(c.pos()))
            }
            0xf4 => Ok(
                Builder::new(address, Opcode::Hlt, width, addr_width, p, self.mode).build(c.pos()),
            ),

            // ---- group 3 / 4 / 5 ------------------------------------------
            0xf6 | 0xf7 => {
                let w = if opcode == 0xf6 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let (op, has_imm) = match group3(reg) {
                    Some(0 | 1) => (Opcode::Test, true),
                    Some(2) => (Opcode::Not, false),
                    Some(3) => (Opcode::Neg, false),
                    Some(4) => (Opcode::Mul, false),
                    Some(5) => (Opcode::Imul, false),
                    Some(6) => (Opcode::Div, false),
                    Some(7) => (Opcode::Idiv, false),
                    _ => (Opcode::Unknown, false),
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                if has_imm {
                    b.imm(immediate(&mut c, w)?);
                }
                Ok(b.build(c.pos()))
            }
            0xfe => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 1, addr_width)?;
                let op = match reg & 7 {
                    0 => Opcode::Inc,
                    1 => Opcode::Dec,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, 1, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 1),
                }
                Ok(b.build(c.pos()))
            }
            0xff => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let sub = reg & 7;
                let (op, w) = match sub {
                    0 => (Opcode::Inc, width),
                    1 => (Opcode::Dec, width),
                    2 => (Opcode::Call, ptr_width),
                    // Far CALL/JMP m16:ptr: the selector is ignored in the
                    // flat model, the offset is read at the operand size.
                    3 => (Opcode::Call, ptr_width),
                    4 => (Opcode::Jmp, ptr_width),
                    5 => (Opcode::Jmp, ptr_width),
                    6 => (Opcode::Push, stack_width),
                    _ => (Opcode::Unknown, width),
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                match mem {
                    Some(mut m) => {
                        m.size = w;
                        b.mem(m);
                    }
                    None => b.reg(rm, w),
                }
                Ok(b.build(c.pos()))
            }

            // ---- two-byte opcodes -----------------------------------------
            0x0f => self.decode_0f(&mut c, p, width, addr_width, ptr_width, address),

            // Anything else: keep the bytes we consumed and report Unknown.
            _ => Ok(
                Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
        }
    }

    /// Consume the VEX payload after `c4`/`c5`. Returns `false` when the byte
    /// pair is actually legacy LES/LDS in 32-bit mode (the payload byte is
    /// left as the next opcode by returning a one-byte `Unknown`).
    fn parse_vex(&self, c: &mut Cursor<'_>, first: u8, p: &mut Prefixes) -> Result<bool> {
        if first == 0xc5 {
            let b1 = c.byte()?;
            // In 32-bit mode LDS is distinguished from VEX2 by the ModRM-style
            // `mod == 3` pattern in the payload byte (bits 7:6 == 11).
            if self.mode == GuestArch::X86 && b1 & 0xc0 != 0xc0 {
                return Ok(false);
            }
            // VEX.R/X/B bits are stored inverted relative to REX.R/X/B.
            p.rex = u8::from(b1 & 0x80 == 0) << 2;
            p.vex = Some(VexInfo {
                vvvv: (!(b1 >> 3)) & 0x0f,
                w: false,
                l: b1 & 0x04 != 0,
                pp: b1 & 0x03,
                map: 1,
                evex_ll: 0,
                mask: 0,
                zeroing: false,
            });
        } else {
            let b1 = c.byte()?;
            // Likewise LES is distinguished from VEX3 by bits 7:6 == 11.
            if self.mode == GuestArch::X86 && b1 & 0xc0 != 0xc0 {
                return Ok(false);
            }
            let b2 = c.byte()?;
            let map = b1 & 0x1f;
            if !(1..=3).contains(&map) {
                return Err(NexError::Decode { address: c.address });
            }
            // VEX.R/X/B are the ones' complements of REX.R/X/B.
            p.rex = u8::from(b1 & 0x20 == 0)
                | u8::from(b1 & 0x40 == 0) << 1
                | u8::from(b1 & 0x80 == 0) << 2;
            p.vex = Some(VexInfo {
                vvvv: (!(b2 >> 3)) & 0x0f,
                w: b2 & 0x80 != 0,
                l: b2 & 0x04 != 0,
                pp: b2 & 0x03,
                map,
                evex_ll: 0,
                mask: 0,
                zeroing: false,
            });
        }
        Ok(true)
    }

    /// Dispatch a VEX opcode by its opcode map.
    fn decode_vex(
        &self,
        c: &mut Cursor<'_>,
        opcode: u8,
        p: Prefixes,
        vex: VexInfo,
        width: u8,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        match vex.map {
            1 => self.decode_vex_map1(c, opcode, p, vex, width, addr_width, address),
            3 => self.decode_vex_map3(c, opcode, p, vex, width, addr_width, address),
            // VEX 0F38 map: packed compare/shuffle subset used by
            // optimized CRT/memcpy routines (VPCMPEQQ etc.).
            2 => {
                // VEX BMI1/BMI2 GPR forms (F2/F3/F5/F6/F7 groups).
                if matches!(opcode, 0xf2 | 0xf3 | 0xf5 | 0xf6 | 0xf7) {
                    return self.decode_vex_bmi_map2(c, opcode, p, vex, addr_width, address);
                }
                let op = match opcode {
                    0x00 if vex.pp == 1 => Some(Opcode::Vpshufb),
                    0x01 if vex.pp == 1 => Some(Opcode::Phaddw),
                    0x02 if vex.pp == 1 => Some(Opcode::Phaddd),
                    0x04 if vex.pp == 1 => Some(Opcode::Pmaddubsw),
                    0x05 if vex.pp == 1 => Some(Opcode::Phsubw),
                    0x06 if vex.pp == 1 => Some(Opcode::Phsubd),
                    0x08 if vex.pp == 1 => Some(Opcode::Psignb),
                    0x09 if vex.pp == 1 => Some(Opcode::Psignw),
                    0x0a if vex.pp == 1 => Some(Opcode::Psignd),
                    0x0b if vex.pp == 1 => Some(Opcode::Pmulhrsw),
                    0x0c if vex.pp == 1 => Some(Opcode::Vpermilps),
                    0x0d if vex.pp == 1 => Some(Opcode::Vpermilpd),
                    0x0e if vex.pp == 0 => Some(Opcode::Vtestps),
                    0x0f if vex.pp == 1 => Some(Opcode::Vtestpd),
                    0x0e if vex.pp == 1 => Some(Opcode::Vtestpd),
                    0x1c if vex.pp == 1 => Some(Opcode::Pabsb),
                    0x1d if vex.pp == 1 => Some(Opcode::Pabsw),
                    0x1e if vex.pp == 1 => Some(Opcode::Pabsd),
                    0x2b if vex.pp == 1 => Some(Opcode::Packusdw),
                    0x28 if vex.pp == 1 => Some(Opcode::Pmuldq),
                    0x40 if vex.pp == 1 => Some(Opcode::Pmulld),
                    0x38 if vex.pp == 1 => Some(Opcode::Pminsb),
                    0x39 if vex.pp == 1 => Some(Opcode::Pminsd),
                    0x3a if vex.pp == 1 => Some(Opcode::Pminuw),
                    0x3b if vex.pp == 1 => Some(Opcode::Pminud),
                    0x3c if vex.pp == 1 => Some(Opcode::Pmaxsb),
                    0x3d if vex.pp == 1 => Some(Opcode::Pmaxsd),
                    0x3e if vex.pp == 1 => Some(Opcode::Pmaxuw),
                    0x3f if vex.pp == 1 => Some(Opcode::Pmaxud),
                    0x45 if vex.pp == 1 => Some(Opcode::Vpsrlv),
                    0x47 if vex.pp == 1 => Some(Opcode::Vpsllv),
                    0x2c if vex.pp == 1 => Some(Opcode::VmaskmovLoad),
                    0x2e if vex.pp == 1 => Some(Opcode::VmaskmovStore),
                    0x41 if vex.pp == 1 => Some(Opcode::Phminposuw),
                    0x66 if vex.pp == 1 => Some(Opcode::Pcmpgtb),
                    0x67 if vex.pp == 1 => Some(Opcode::Pcmpgtw),
                    0x68 if vex.pp == 1 => Some(Opcode::Pcmpgtd),
                    0xdb if vex.pp == 1 => Some(Opcode::Aesimc),
                    0xdc if vex.pp == 1 => Some(Opcode::Aesenc),
                    0xdd if vex.pp == 1 => Some(Opcode::Aesenclast),
                    0xde if vex.pp == 1 => Some(Opcode::Aesdec),
                    0xdf if vex.pp == 1 => Some(Opcode::Aesdeclast),
                    0x16 if vex.pp == 1 => Some(Opcode::Vpermps),
                    // VPERMD is the integer form of VPERMPS (same dword lane
                    // selection), so it shares the executor path.
                    0x36 if vex.pp == 1 => Some(Opcode::Vpermps),
                    0x17 if vex.pp == 1 && vex.w => Some(Opcode::Vpermpd),
                    0x17 if vex.pp == 1 => Some(Opcode::Ptest),
                    0x20 if vex.pp == 1 => Some(Opcode::PmovsxBw),
                    0x21 if vex.pp == 1 => Some(Opcode::PmovsxBd),
                    0x22 if vex.pp == 1 => Some(Opcode::PmovsxBq),
                    0x23 if vex.pp == 1 => Some(Opcode::PmovsxWd),
                    0x24 if vex.pp == 1 => Some(Opcode::PmovsxWq),
                    0x25 if vex.pp == 1 => Some(Opcode::PmovsxDq),
                    0x29 if vex.pp == 1 => Some(Opcode::Vpcmpeqq),
                    0x30 if vex.pp == 1 => Some(Opcode::PmovzxBw),
                    0x31 if vex.pp == 1 => Some(Opcode::PmovzxBd),
                    0x32 if vex.pp == 1 => Some(Opcode::PmovzxBq),
                    0x33 if vex.pp == 1 => Some(Opcode::PmovzxWd),
                    0x34 if vex.pp == 1 => Some(Opcode::PmovzxWq),
                    0x35 if vex.pp == 1 => Some(Opcode::PmovzxDq),
                    0x37 if vex.pp == 1 => Some(Opcode::Vpcmpgtq),
                    0x18 if vex.pp == 1 => Some(Opcode::VbroadcastSs),
                    0x19 if vex.pp == 1 => Some(Opcode::VbroadcastSd),
                    0x1a if vex.pp == 1 => Some(Opcode::VbroadcastF128),
                    0x58 if vex.pp == 1 => Some(Opcode::VpbroadcastD),
                    0x59 if vex.pp == 1 => Some(Opcode::VpbroadcastQ),
                    0x78 if vex.pp == 1 => Some(Opcode::VpbroadcastB),
                    0x79 if vex.pp == 1 => Some(Opcode::VpbroadcastW),
                    0x5a if vex.pp == 1 => Some(Opcode::VbroadcastF128),
                    0x2a if vex.pp == 1 => Some(Opcode::Movdqa),
                    0x96 if vex.pp == 1 => Some(Opcode::Fmadd132),
                    0x97 if vex.pp == 1 => Some(Opcode::Fmadd132),
                    0x98 if vex.pp == 1 => Some(Opcode::Fmsub132),
                    0x99 if vex.pp == 1 => Some(Opcode::Fmsub132),
                    0x9a if vex.pp == 1 => Some(Opcode::Fnmadd132),
                    0x9b if vex.pp == 1 => Some(Opcode::Fnmadd132),
                    0x9c if vex.pp == 1 => Some(Opcode::Fnmsub132),
                    0x9d if vex.pp == 1 => Some(Opcode::Fnmsub132),
                    0xa6 if vex.pp == 1 => Some(Opcode::Fmadd213),
                    0xa7 if vex.pp == 1 => Some(Opcode::Fmadd213),
                    0xa8 if vex.pp == 1 => Some(Opcode::Fmsub213),
                    0xa9 if vex.pp == 1 => Some(Opcode::Fmsub213),
                    0xaa if vex.pp == 1 => Some(Opcode::Fnmadd213),
                    0xab if vex.pp == 1 => Some(Opcode::Fnmadd213),
                    0xac if vex.pp == 1 => Some(Opcode::Fnmsub213),
                    0xad if vex.pp == 1 => Some(Opcode::Fnmsub213),
                    0xb6 if vex.pp == 1 => Some(Opcode::Fmadd231),
                    0xb7 if vex.pp == 1 => Some(Opcode::Fmadd231),
                    0xb8 if vex.pp == 1 => Some(Opcode::Fmsub231),
                    0xb9 if vex.pp == 1 => Some(Opcode::Fmsub231),
                    0xba if vex.pp == 1 => Some(Opcode::Fnmadd231),
                    0xbb if vex.pp == 1 => Some(Opcode::Fnmadd231),
                    0xbc if vex.pp == 1 => Some(Opcode::Fnmsub231),
                    0xbd if vex.pp == 1 => Some(Opcode::Fnmsub231),
                    _ => None,
                };
                match op {
                    Some(
                        op @ (Opcode::VbroadcastSs
                        | Opcode::VbroadcastSd
                        | Opcode::VbroadcastF128
                        | Opcode::VpbroadcastB
                        | Opcode::VpbroadcastW
                        | Opcode::VpbroadcastD
                        | Opcode::VpbroadcastQ
                        | Opcode::Vtestps
                        | Opcode::Vtestpd
                        | Opcode::Movdqa),
                    ) => {
                        // Broadcasts, VMOVNTDQA and VTESTPS/PD are two-operand.
                        let src_w = match op {
                            Opcode::VbroadcastSs | Opcode::VpbroadcastD => 4,
                            Opcode::VbroadcastSd | Opcode::VpbroadcastQ => 8,
                            Opcode::VbroadcastF128 => 16,
                            Opcode::VpbroadcastB => 1,
                            Opcode::Movdqa | Opcode::Vtestps | Opcode::Vtestpd => width,
                            _ => 2,
                        };
                        let (reg, mem, rm) = self.vex_modrm(c, p, width, src_w, addr_width)?;
                        let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                        b.vec(reg, vex);
                        match mem {
                            Some(m) => b.mem(m),
                            None => b.vec(rm, vex),
                        }
                        Ok(b.build(c.pos()))
                    }
                    Some(op) => {
                        if matches!(
                            op,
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
                                | Opcode::PmovzxDq
                        ) {
                            // PMOVSX/PMOVZX: narrow memory source sizes.
                            let src_w = match opcode & 0x0f {
                                0x0 | 0x3 | 0x5 => 8,
                                0x1 | 0x4 => 4,
                                _ => 2,
                            };
                            let (reg, mem, rm) = self.vex_modrm(c, p, width, src_w, addr_width)?;
                            let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                            b.vec(reg, vex);
                            b.vec(vex.vvvv, vex);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.vec(rm, vex),
                            }
                            Ok(b.build(c.pos()))
                        } else if matches!(
                            op,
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
                                | Opcode::Fnmsub231
                        ) {
                            // FMA: odd opcode bytes are the scalar (SS/SD)
                            // forms, recorded in src_width.
                            let scalar = opcode & 1 == 1;
                            let mem_size = if scalar {
                                if vex.w { 8 } else { 4 }
                            } else {
                                width
                            };
                            let mut insn = self
                                .vex_binary(c, p, vex, op, width, mem_size, addr_width, address)?;
                            insn.src_width = if scalar { 1 } else { 0 };
                            Ok(insn)
                        } else {
                            self.vex_binary(c, p, vex, op, width, width, addr_width, address)
                        }
                    }
                    None => {
                        let _ = self.modrm(c, p.rex, width, addr_width)?;
                        Ok(
                            Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                                .build(c.pos()),
                        )
                    }
                }
            }
            _ => Err(NexError::Decode { address }),
        }
    }

    /// Decode an EVEX-prefixed instruction. Common forms reuse the VEX
    /// decoders with a synthesized `VexInfo` (512-bit vectors execute on
    /// the low 256 bits; writemask/broadcast controls are length-decoded
    /// but not applied). EVEX-only forms are handled here.
    fn decode_evex(
        &self,
        c: &mut Cursor<'_>,
        opcode: u8,
        p: Prefixes,
        vex: VexInfo,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        // 512-bit forms run on the low 256 bits in this model.
        let width = if p.evex_ll == 0 { 16 } else { 32 };
        match (vex.map, opcode, vex.pp) {
            (3, 0x25, 1) => {
                // VPTERNLOGD (W=0) / VPTERNLOGQ (W=1): dst, vvvv, r/m, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::Vpternlogd, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            (3, 0x43, 1) => {
                // VSHUFI64X2: same lane-shuffle model as VSHUF*64X2 below.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Vshufx, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            (3, 0x3a, 1) => {
                // VINSERTI64X4: 256-bit lane insert, modelled as a 128-bit
                // lane insert because 512-bit halves are truncated here.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::Vinsertf128, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            (3, 0x07, 1) => {
                // VSHUFF32X4 / VSHUF*64X2: dst, r/m, imm8 lane selects.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Vshufx, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            (2, 0x5a, 1) => {
                // VBROADCASTI32X4 (W=0) / VBROADCASTI64X2 (W=1): 128-bit src.
                let op = if vex.w {
                    Opcode::VbroadcastI64x2
                } else {
                    Opcode::VbroadcastI32x4
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 16, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            (2, 0x90..=0x97 | 0xa2 | 0xa3, _) => {
                // Gathers/scatters (VSIB operands): length-decode, fault.
                let _ = self.modrm(c, p.rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::FaultTrap, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            _ => self.decode_vex(c, opcode, p, vex, width, addr_width, address),
        }
    }

    /// Decode VEX BMI1/BMI2 GPR forms in the 0F38 map (F3/F5/F6/F7 groups).
    /// Operand shapes: F3 group dest is in VEX.vvvv (ModRM.reg is the
    /// opcode extension); F5/F6/F7 groups put the destination in
    /// ModRM.reg and the second GPR operand (index/count/control, or
    /// MULX low) in VEX.vvvv.
    fn decode_vex_bmi_map2(
        &self,
        c: &mut Cursor<'_>,
        opcode: u8,
        p: Prefixes,
        vex: VexInfo,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        let w = if vex.w { 8 } else { 4 };
        let (reg, mem, rm) = self.vex_modrm(c, p, w, w, addr_width)?;
        let ext = reg & 7;
        // F3 group: ModRM.reg is the opcode extension, dest is vvvv.
        // F5/F6/F7 groups: ModRM.reg is the destination register; the
        // instruction is selected by opcode byte + VEX.pp.
        let op = match (opcode, ext, vex.pp) {
            (0xf2, _, 0) => Opcode::Andn,
            (0xf3, 1, _) => Opcode::Blsr,
            (0xf3, 2, _) => Opcode::Blsmsk,
            (0xf3, 3, _) => Opcode::Blsi,
            (0xf5, _, 0) => Opcode::Bzhi,
            (0xf5, _, 3) => Opcode::Pdep,
            (0xf5, _, 2) => Opcode::Pext,
            (0xf6, _, 3) => Opcode::Mulx,
            (0xf7, _, 0) => Opcode::Bextr,
            (0xf7, _, 1) => Opcode::Shlx,
            (0xf7, _, 3) => Opcode::Shrx,
            (0xf7, _, 2) => Opcode::Sarx,
            _ => Opcode::Unknown,
        };
        let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
        if op != Opcode::Unknown {
            if opcode == 0xf3 {
                // BLSR/BLSMSK/BLSI: dest is the VEX.vvvv GPR field.
                b.push(Operand::Reg(Gpr::from_index(vex.vvvv)), None);
            } else if opcode == 0xf2 {
                // ANDN: dest = VEX.vvvv, inverted src = ModRM.reg.
                b.push(Operand::Reg(Gpr::from_index(vex.vvvv)), None);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
            } else {
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                b.push(Operand::Reg(Gpr::from_index(vex.vvvv)), None);
            }
            match mem {
                Some(m) => b.mem(m),
                None => b.reg(rm, w),
            }
        }
        Ok(b.build(c.pos()))
    }

    /// ModRM parse for VEX operands with an explicit memory access size.
    fn vex_modrm(
        &self,
        c: &mut Cursor<'_>,
        p: Prefixes,
        vec_width: u8,
        mem_size: u8,
        addr_width: u8,
    ) -> Result<(u8, Option<Mem>, u8)> {
        let (reg, mem, rm) = self.modrm(c, p.rex, vec_width, addr_width)?;
        Ok((
            reg,
            mem.map(|mut m| {
                m.size = mem_size;
                m
            }),
            rm,
        ))
    }

    /// Two-operand VEX move (full-width, `vvvv` unused).
    fn vex_move(
        &self,
        c: &mut Cursor<'_>,
        p: Prefixes,
        vex: VexInfo,
        op: Opcode,
        width: u8,
        addr_width: u8,
        store: bool,
        address: u64,
    ) -> Result<Instruction> {
        let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
        let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
        if store {
            match mem {
                Some(m) => b.mem(m),
                None => b.vec(rm, vex),
            }
            b.vec(reg, vex);
        } else {
            b.vec(reg, vex);
            match mem {
                Some(m) => b.mem(m),
                None => b.vec(rm, vex),
            }
        }
        Ok(b.build(c.pos()))
    }

    /// Three-operand VEX operation: `reg = vvvv op r/m`.
    fn vex_binary(
        &self,
        c: &mut Cursor<'_>,
        p: Prefixes,
        vex: VexInfo,
        op: Opcode,
        width: u8,
        mem_size: u8,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_size, addr_width)?;
        let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
        b.vec(reg, vex);
        b.vec(vex.vvvv, vex);
        match mem {
            Some(m) => b.mem(m),
            None => b.vec(rm, vex),
        }
        Ok(b.build(c.pos()))
    }

    /// Two-operand VEX compare (`vvvv` is unused by UCOMIS(S/D)/COMIS(S/D)).
    fn vex_compare(
        &self,
        c: &mut Cursor<'_>,
        p: Prefixes,
        vex: VexInfo,
        op: Opcode,
        width: u8,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        let (reg, mem, rm) = self.vex_modrm(c, p, width, 4, addr_width)?;
        let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
        b.vec(reg, vex);
        match mem {
            Some(m) => b.mem(m),
            None => b.vec(rm, vex),
        }
        Ok(b.build(c.pos()))
    }

    /// Decode a VEX map-3 (`0f3a`) opcode (lane insert/extract subset).
    fn decode_vex_map3(
        &self,
        c: &mut Cursor<'_>,
        op2: u8,
        p: Prefixes,
        vex: VexInfo,
        width: u8,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        match op2 {
            0x18 => {
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 16, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Vinsertf128,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x19 => {
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 32, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Vextractf128,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xf0 => {
                // RORX r32/64, r/m, imm8: rotate right without touching flags.
                let w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, w, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Rorx, w, addr_width, p, self.mode);
                b.reg(reg, w);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x06 | 0x46 if vex.pp == 1 => {
                // VPERM2F128 (0x06) / VPERM2I128 (0x46): dst, vvvv, src, imm8.
                let op = if op2 == 0x06 {
                    Opcode::Vperm2f128
                } else {
                    Opcode::Vperm2i128
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x38 if vex.pp == 1 => {
                // VINSERTI128: same operand shape as VINSERTF128.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 16, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Vinsertf128,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x39 if vex.pp == 1 => {
                // VEXTRACTI128: same operand shape as VEXTRACTF128.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 16, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Vextractf128,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x00 if vex.pp == 1 => {
                // VPERMQ (W=1 imm form): permute qwords of src by imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Vpermq, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x01 if vex.pp == 1 => {
                // VPERMPD (imm form).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::VpermpdImm, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x04 if vex.pp == 1 => {
                // VPERMILPS (imm8 form): dst, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::VpermilpsImm,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x05 if vex.pp == 1 => {
                // VPERMILPD (imm8 form): dst, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::VpermilpdImm,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x08 | 0x09 | 0x0a | 0x0b if vex.pp == 1 => {
                // VROUNDPS/PD/SS/SD: dst, vvvv (unused), src, imm8.
                let op = match op2 {
                    0x08 => Opcode::Roundps,
                    0x09 => Opcode::Roundpd,
                    0x0a => Opcode::Roundss,
                    _ => Opcode::Roundsd,
                };
                let mem_w = match op2 {
                    0x0a => 4,
                    0x0b => 8,
                    _ => width,
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_w, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x0c if vex.pp == 1 => {
                // VBLENDPS: dst, vvvv, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Blendps, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x02 if vex.pp == 1 => {
                // VPBLENDD: dst, vvvv, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::Vpblendd, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x4a | 0x4b | 0x4c if vex.pp == 1 => {
                // VBLENDVPS/PD, VPBLENDVB: dst, vvvv, src, mask in imm8[7:4].
                let op = match op2 {
                    0x4a => Opcode::Blendvps,
                    0x4b => Opcode::Blendpd,
                    _ => Opcode::Pblendvb,
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x0e if vex.pp == 1 => {
                // VPBLENDW: dst, vvvv, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pblendw, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x0f if vex.pp == 1 => {
                // VPALIGNR: dst, vvvv, src, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Palignr, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x14 if vex.pp == 1 => {
                // VPEXTRB: dest r/m8, src xmm, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 1, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pextrb, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.vec(reg, vex);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x15 if vex.pp == 1 => {
                // VPEXTRW: dest r/m16, src xmm, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 2, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::PextrwImm, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.vec(reg, vex);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x17 if vex.pp == 1 => {
                // VEXTRACTPS: dest r/m32, src xmm, imm8 (same extraction as
                // PEXTRD; the value is the raw dword bit pattern).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 4, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pextrd, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.vec(reg, vex);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x16 if vex.pp == 1 => {
                // VPEXTRD (W=0) / VPEXTRQ (W=1): dest r/m, src xmm, imm8.
                let (op, mem_w) = if vex.w {
                    (Opcode::Pextrq, 8u8)
                } else {
                    (Opcode::Pextrd, 4u8)
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_w, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.vec(reg, vex);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x20 | 0x21 | 0x22 if vex.pp == 1 => {
                // VPINSRB / VINSERTPS / VPINSRD/Q: dst, vvvv, src2, imm8.
                let (op, mem_w) = match op2 {
                    0x20 => (Opcode::Pinsrb, 1u8),
                    0x21 => (Opcode::Insertps, 4u8),
                    _ => {
                        if vex.w {
                            (Opcode::Pinsrq, 8u8)
                        } else {
                            (Opcode::Pinsrd, 4u8)
                        }
                    }
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_w, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => {
                        if op2 == 0x21 {
                            b.vec(rm, vex)
                        } else {
                            b.push(Operand::Reg(Gpr::from_index(rm)), None)
                        }
                    }
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x40 | 0x41 | 0x42 | 0x44 if vex.pp == 1 => {
                // VDPPS / VDPPD / VMPSADBW / VPCLMULQDQ: dst, vvvv, src, imm8.
                let op = match op2 {
                    0x40 => Opcode::Dpps,
                    0x41 => Opcode::Dppd,
                    0x42 => Opcode::Mpsadbw,
                    _ => Opcode::Pclmulqdq,
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xdf if vex.pp == 1 => {
                // VAESKEYGENASSIST: dst, src, imm8 (vvvv unused).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Aeskeygenassist,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xf0 if vex.pp == 1 => {
                // RORX r, r/m, imm8 (BMI2).
                let w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, w, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Rorx, w, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            _ => {
                let _ = self.modrm(c, p.rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
        }
    }

    /// Decode a VEX map-1 (`0f`) opcode.
    fn decode_vex_map1(
        &self,
        c: &mut Cursor<'_>,
        op2: u8,
        p: Prefixes,
        vex: VexInfo,
        width: u8,
        addr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        let pp = vex.pp;
        match op2 {
            0x10 | 0x11 if pp == 0 || pp == 1 => {
                // VMOVUPS / VMOVAPS (pp is ignored by the supported moves).
                let op = if op2 & 0x08 == 0 {
                    Opcode::Vmovups
                } else {
                    Opcode::Vmovaps
                };
                self.vex_move(c, p, vex, op, width, addr_width, op2 == 0x11, address)
            }
            0x28 | 0x29 if pp <= 1 => self.vex_move(
                c,
                p,
                vex,
                Opcode::Vmovaps,
                width,
                addr_width,
                op2 == 0x29,
                address,
            ),
            0x54 | 0x55 | 0x56 => {
                // VANDPS/PD, VANDNPS/PD, VORPS/PD (pp 0 = ps, 1 = pd).
                let op = match (op2, pp) {
                    (0x54, 1) => Opcode::Andpd,
                    (0x54, _) => Opcode::Andps,
                    (0x55, 1) => Opcode::Andnpd,
                    (0x55, _) => Opcode::Andnps,
                    (0x56, 1) => Opcode::Orpd,
                    _ => Opcode::Orps,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x7c | 0x7d if pp == 1 || pp == 3 => {
                // VHADDPS/PD (0F 7C), VHSUBPS/PD (0F 7D).
                let op = match (op2, pp) {
                    (0x7c, 3) => Opcode::Haddps,
                    (0x7c, _) => Opcode::Haddpd,
                    (0x7d, 3) => Opcode::Hsubps,
                    _ => Opcode::Hsubpd,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x12 | 0x13 | 0x16 | 0x17 if pp == 1 => {
                // VMOVLPD/VMOVHPD and VMOVHLPS/VMOVLHPS (mod=3).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let store = matches!(op2, 0x13 | 0x17);
                let op = match (op2, mem.is_some()) {
                    (0x12, false) => Opcode::Movhlps,
                    (0x12, true) => Opcode::MovlpsLoad,
                    (0x13, _) => Opcode::MovlpsStore,
                    (0x16, false) => Opcode::Movlhps,
                    (0x16, true) => Opcode::MovhpsLoad,
                    _ => Opcode::MovhpsStore,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if store {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                    b.push(Operand::Xmm(reg), None);
                } else {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0xae if pp == 0 => {
                // VLDMXCSR / VSTMXCSR (ModRM.reg 2/3, memory operand).
                let (reg, mem, _rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let op = match (reg & 7, mem) {
                    (2, Some(_)) => Opcode::Ldmxcsr,
                    (3, Some(_)) => Opcode::Stmxcsr,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if let Some(m) = mem {
                    if matches!(op, Opcode::Ldmxcsr | Opcode::Stmxcsr) {
                        b.mem(m);
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x6c | 0x6d if pp == 1 => {
                let op = if op2 == 0x6c {
                    Opcode::Vpunpcklqdq
                } else {
                    Opcode::Vpunpckhqdq
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x6f | 0x7f | 0xe7 if pp == 1 || pp == 2 || pp == 3 => {
                // pp=3 is EVEX VMOVDQU8/16 (byte move); it shares the
                // unaligned-move path.
                let op = if pp == 1 {
                    Opcode::Vmovdqa
                } else {
                    Opcode::Vmovdqu
                };
                self.vex_move(c, p, vex, op, width, addr_width, op2 != 0x6f, address)
            }
            0xd6 if pp == 1 => {
                // VMOVQ xmm/m64, xmm (store low qword).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movd, 8, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.vec(reg, vex);
                Ok(b.build(c.pos()))
            }
            0x6e if pp == 1 || pp == 2 => {
                // VMOVD/VMOVQ xmm, r/m (GPR source): W selects 32/64-bit.
                let w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movd, w, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                Ok(b.build(c.pos()))
            }
            0x7e if pp == 1 || pp == 2 => {
                // 66: VMOVD/Q r/m, xmm (store). F3: VMOVQ xmm, r/m64 (load).
                let w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movd, w, addr_width, p, self.mode);
                if pp == 2 {
                    b.vec(reg, vex);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.reg(rm, w),
                    }
                } else {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.reg(rm, w),
                    }
                    b.vec(reg, vex);
                }
                Ok(b.build(c.pos()))
            }
            0x77 => Ok(
                Builder::new(address, Opcode::Vzeroupper, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0x92 | 0x93 => {
                // KMOVW/B/D/Q k-register moves: mask registers are not
                // modelled; consume the ModRM and execute as NOP.
                let _ = self.modrm(c, p.rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x10 | 0x11 if pp == 2 || pp == 3 => {
                // VMOVSS/VMOVSD. Register form of opcode 10 and the whole 51
                // form are non-destructive (dst, vvvv, r/m); memory form 10 and
                // store form 11 have two operands.
                let (op, scalar) = if pp == 2 {
                    (Opcode::Vmovss, 4u8)
                } else {
                    (Opcode::Vmovsd, 8u8)
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, scalar, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                let mod3 = mem.is_none();
                if op2 == 0x10 && mod3 {
                    b.vec(reg, vex);
                    b.vec(vex.vvvv, vex);
                    b.vec(rm, vex);
                } else if op2 == 0x10 {
                    b.vec(reg, vex);
                    b.mem(mem.expect("checked above"));
                } else if mod3 {
                    // Register-destination store is a two-operand scalar merge.
                    b.vec(rm, vex);
                    b.vec(reg, vex);
                } else {
                    b.mem(mem.expect("checked above"));
                    b.vec(reg, vex);
                }
                Ok(b.build(c.pos()))
            }
            0x51 if pp == 2 || pp == 3 => {
                // VSQRTSS (pp2) / VSQRTSD (pp3) via the legacy scalar
                // opcodes (three-operand VEX layout handled in the
                // executor's scalar arms).
                let op = if pp == 2 {
                    Opcode::Sqrtss
                } else {
                    Opcode::Sqrtsd
                };
                let mem_size = if pp == 2 { 4 } else { 8 };
                self.vex_binary(c, p, vex, op, width, mem_size, addr_width, address)
            }
            0x74 | 0x75 | 0x76 if pp == 1 => {
                let op = match op2 {
                    0x74 => Opcode::Vpcmpeqb,
                    0x75 => Opcode::Vpcmpeqw,
                    _ => Opcode::Vpcmpeqd,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0xd7 if pp == 1 => {
                let gpr_w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::Vpmovmskb, gpr_w, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            0x57 | 0xeb | 0xdb | 0xef if pp <= 1 => {
                let op = match op2 {
                    0x57 | 0xef => Opcode::Vpxor,
                    0xeb => Opcode::Vpor,
                    _ => Opcode::Vpand,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0xfa | 0xfd | 0xfe if pp == 1 => {
                // VEX packed dword/word add/sub.
                let op = match op2 {
                    0xfa => Opcode::Vpsubd,
                    0xfd => Opcode::Vpaddw,
                    _ => Opcode::Vpaddd,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x58 | 0x59 | 0x5c | 0x5e => {
                let op = match (op2, pp) {
                    (0x58, 0) => Opcode::Vaddps,
                    (0x59, 0) => Opcode::Vmulps,
                    (0x5c, 0) => Opcode::Vsubps,
                    (0x5e, 0) => Opcode::Vdivps,
                    (0x58, 1) => Opcode::Vaddpd,
                    (0x59, 1) => Opcode::Vmulpd,
                    (0x5c, 1) => Opcode::Vsubpd,
                    (0x5e, 1) => Opcode::Vdivpd,
                    (0x58, 2) => Opcode::Vaddss,
                    (0x59, 2) => Opcode::Vmulss,
                    (0x5c, 2) => Opcode::Vsubss,
                    (0x5e, 2) => Opcode::Vdivss,
                    // Scalar double forms reuse the legacy SD opcodes
                    // (three-operand VEX layout handled in the executor).
                    (0x58, 3) => Opcode::Addsd,
                    (0x59, 3) => Opcode::Mulsd,
                    (0x5c, 3) => Opcode::Subsd,
                    (0x5e, 3) => Opcode::Divsd,
                    _ => {
                        // Consume ModRM so an unsupported pp combination still
                        // reports the true instruction length.
                        let _ = self.vex_modrm(c, p, width, width, addr_width)?;
                        return Ok(Builder::new(
                            address,
                            Opcode::Unknown,
                            width,
                            addr_width,
                            p,
                            self.mode,
                        )
                        .build(c.pos()));
                    }
                };
                let mem_size = match pp {
                    2 => 4,
                    3 => 8,
                    _ => width,
                };
                self.vex_binary(c, p, vex, op, width, mem_size, addr_width, address)
            }
            0x2a if pp == 2 => {
                let src_w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, src_w, addr_width)?;
                let op = if vex.w {
                    Opcode::Vcvtsi2ss64
                } else {
                    Opcode::Vcvtsi2ss
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.src_width = src_w;
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                Ok(b.build(c.pos()))
            }
            0x2c | 0x2d if pp == 2 || pp == 3 => {
                // 2C = truncating converts, 2D = rounding converts;
                // pp2 = SS forms, pp3 = SD forms.
                let gpr_w = if vex.w { 8 } else { 4 };
                let mem_w = if pp == 3 { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_w, addr_width)?;
                let op = match (op2, pp) {
                    (0x2c, 2) => {
                        if vex.w {
                            Opcode::Vcvtss2si64
                        } else {
                            Opcode::Vcvtss2si
                        }
                    }
                    (0x2c, 3) => Opcode::Cvttsd2si,
                    (0x2d, 2) => Opcode::Cvtss2si,
                    _ => Opcode::Cvtsd2si,
                };
                let mut b = Builder::new(address, op, gpr_w, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            0x2e if pp == 0 => {
                self.vex_compare(c, p, vex, Opcode::Vucomiss, width, addr_width, address)
            }
            0x2f if pp == 0 => {
                self.vex_compare(c, p, vex, Opcode::Vcomiss, width, addr_width, address)
            }
            0x2e if pp == 1 => {
                self.vex_compare(c, p, vex, Opcode::Vucomisd, width, addr_width, address)
            }
            0x2f if pp == 1 => {
                self.vex_compare(c, p, vex, Opcode::Vcomisd, width, addr_width, address)
            }
            0x50 if pp == 0 || pp == 1 => {
                // VMOVMSKPS (pp0) / VMOVMSKPD (pp1): legacy opcode, GPR dest.
                let op = if pp == 1 {
                    Opcode::Movmskpd
                } else {
                    Opcode::Movmskps
                };
                let gpr_w = if vex.w { 8 } else { 4 };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, gpr_w, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            0x64 | 0x65 | 0x66 | 0xd4 | 0xd5 | 0xd8 | 0xd9 | 0xda | 0xdc | 0xdd | 0xde | 0xdf
            | 0xe0 | 0xe3 | 0xe4 | 0xe5 | 0xe8 | 0xe9 | 0xea | 0xec | 0xed | 0xee | 0xf4 | 0xf5
            | 0xf6 | 0xf8 | 0xf9 | 0xfb | 0xfc
                if pp == 1 =>
            {
                // AVX2 packed-integer mirrors of the legacy SSE2 ops.
                let op = match op2 {
                    0x64 => Opcode::Pcmpgtb,
                    0x65 => Opcode::Pcmpgtw,
                    0x66 => Opcode::Pcmpgtd,
                    0xd4 => Opcode::Paddq,
                    0xd5 => Opcode::Pmullw,
                    0xd8 => Opcode::Psubusb,
                    0xd9 => Opcode::Psubusw,
                    0xda => Opcode::Pminub,
                    0xdc => Opcode::Paddusb,
                    0xdd => Opcode::Paddusw,
                    0xde => Opcode::Pmaxub,
                    0xdf => Opcode::Pandn,
                    0xe0 => Opcode::Pavgb,
                    0xe3 => Opcode::Pavgw,
                    0xe4 => Opcode::Pmulhuw,
                    0xe5 => Opcode::Pmulhw,
                    0xe8 => Opcode::Psubsb,
                    0xe9 => Opcode::Psubsw,
                    0xea => Opcode::Pminsw,
                    0xec => Opcode::Paddsb,
                    0xed => Opcode::Paddsw,
                    0xee => Opcode::Pmaxsw,
                    0xf4 => Opcode::Pmuludq,
                    0xf5 => Opcode::Pmaddwd,
                    0xf6 => Opcode::Psadbw,
                    0xf8 => Opcode::Psubb,
                    0xf9 => Opcode::Psubw,
                    0xfa => Opcode::Psubd,
                    0xfb => Opcode::Psubq,
                    0xfc => Opcode::Paddb,
                    0xfd => Opcode::Paddw,
                    _ => Opcode::Paddd,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x60 | 0x61 | 0x62 | 0x63 | 0x67 | 0x68 | 0x69 | 0x6a | 0x6b if pp == 1 => {
                // VPUNPCK*/VPACK* mirrors of the legacy shuffle ops.
                let op = match op2 {
                    0x60 => Opcode::Punpcklbw,
                    0x61 => Opcode::Punpcklwd,
                    0x62 => Opcode::Punpckldq,
                    0x63 => Opcode::Packsswb,
                    0x67 => Opcode::Packuswb,
                    0x68 => Opcode::Punpckhbw,
                    0x69 => Opcode::Punpckhwd,
                    0x6a => Opcode::Punpckhdq,
                    _ => Opcode::Packssdw,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0xd1 | 0xd2 | 0xd3 | 0xe1 | 0xe2 | 0xf1 | 0xf2 | 0xf3 if pp == 1 => {
                // Variable packed shifts by xmm/m64 count.
                let op = match op2 {
                    0xd1 => Opcode::Psrlw,
                    0xd2 => Opcode::Psrld,
                    0xd3 => Opcode::Psrlq,
                    0xe1 => Opcode::Psraw,
                    0xe2 => Opcode::Psrad,
                    0xf1 => Opcode::Psllw,
                    0xf2 => Opcode::Pslld,
                    _ => Opcode::Psllq,
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x71 | 0x72 | 0x73 if pp == 1 => {
                // Packed shifts by imm8: dest is ModRM.rm, src is vvvv.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let op = match (op2, reg & 7) {
                    (0x71, 2) => Opcode::Psrlw,
                    (0x71, 4) => Opcode::Psraw,
                    (0x71, 6) => Opcode::Psllw,
                    (0x72, 2) => Opcode::Psrld,
                    (0x72, 4) => Opcode::Psrad,
                    (0x72, 6) => Opcode::Pslld,
                    (0x73, 2) => Opcode::Psrlq,
                    (0x73, 3) => Opcode::Psrldq,
                    (0x73, 6) => Opcode::Psllq,
                    (0x73, 7) => Opcode::Pslldq,
                    _ => Opcode::Unknown,
                };
                let imm = u64::from(c.byte()?);
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.vec(rm, vex),
                    }
                    b.vec(vex.vvvv, vex);
                    b.imm(imm);
                }
                Ok(b.build(c.pos()))
            }
            0xc6 if pp == 0 || pp == 1 => {
                // VSHUFPS (pp0) / VSHUFPD (pp1) with imm8.
                let op = if pp == 1 {
                    Opcode::Shufpd
                } else {
                    Opcode::Shufps
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x70 if pp == 1 || pp == 2 || pp == 3 => {
                // VPSHUFD (66) / VPSHUFLW (F3) / VPSHUFHW (F2) with imm8.
                let op = match pp {
                    1 => Opcode::Pshufd,
                    2 => Opcode::Pshuflw,
                    _ => Opcode::Pshufhw,
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0x12 if pp == 2 => self.vex_move(
                c,
                p,
                vex,
                Opcode::Movsldup,
                width,
                addr_width,
                false,
                address,
            ),
            0x12 if pp == 3 => self.vex_move(
                c,
                p,
                vex,
                Opcode::Movddup,
                width,
                addr_width,
                false,
                address,
            ),
            0x16 if pp == 2 => self.vex_move(
                c,
                p,
                vex,
                Opcode::Movshdup,
                width,
                addr_width,
                false,
                address,
            ),
            0x5d | 0x5f if pp == 3 => {
                // VMINSD / VMAXSD via the legacy scalar opcodes.
                let op = if op2 == 0x5d {
                    Opcode::Minsd
                } else {
                    Opcode::Maxsd
                };
                self.vex_binary(c, p, vex, op, width, 8, addr_width, address)
            }
            0x5d | 0x5f if pp == 2 => {
                // VMINSS / VMAXSS via the legacy scalar opcodes.
                let op = if op2 == 0x5d {
                    Opcode::Minss
                } else {
                    Opcode::Maxss
                };
                self.vex_binary(c, p, vex, op, width, 4, addr_width, address)
            }
            0x51 if pp == 0 || pp == 1 => {
                // VSQRTPS (pp0) / VSQRTPD (pp1) via the legacy opcodes.
                let op = if pp == 1 {
                    Opcode::Sqrtpd
                } else {
                    Opcode::Sqrtps
                };
                self.vex_binary(c, p, vex, op, width, width, addr_width, address)
            }
            0x12 if pp == 0 => {
                // VMOVLPS load (mem64 merge into low qword) or VMOVHLPS
                // (register form: dst[31:0] = src[63:32]).
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let op = if mem.is_some() {
                    Opcode::MovlpsLoad
                } else {
                    Opcode::Movhlps
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            0x16 if pp == 0 => {
                // VMOVHPS load (mem64 merge into high qword) or VMOVLHPS.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let op = if mem.is_some() {
                    Opcode::MovhpsLoad
                } else {
                    Opcode::Movlhps
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }
            0x13 if pp == 0 => {
                // VMOVLPS store: mem64 = low qword of reg.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::MovlpsStore,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.vec(reg, vex);
                Ok(b.build(c.pos()))
            }
            0x17 if pp == 0 => {
                // VMOVHPS store: mem64 = high qword of reg.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::MovhpsStore,
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.vec(reg, vex);
                Ok(b.build(c.pos()))
            }
            0x14 if pp == 0 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Unpcklps,
                width,
                width,
                addr_width,
                address,
            ),
            0x15 if pp == 0 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Unpckhps,
                width,
                width,
                addr_width,
                address,
            ),
            0x14 if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Unpcklpd,
                width,
                width,
                addr_width,
                address,
            ),
            0x15 if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Unpckhpd,
                width,
                width,
                addr_width,
                address,
            ),
            0x54 if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Andps, width, width, addr_width, address)
            }
            0x54 if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Andpd, width, width, addr_width, address)
            }
            0x55 if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Andnps, width, width, addr_width, address)
            }
            0x55 if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Andnpd, width, width, addr_width, address)
            }
            0x5d if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Minps, width, width, addr_width, address)
            }
            0x5f if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Maxps, width, width, addr_width, address)
            }
            0x5d if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Minpd, width, width, addr_width, address)
            }
            0x5f if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Maxpd, width, width, addr_width, address)
            }
            0x5a if pp == 0 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtps2pd,
                width,
                if width == 32 { 16 } else { 8 },
                addr_width,
                address,
            ),
            0x5a if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtpd2ps,
                width,
                width,
                addr_width,
                address,
            ),
            0x5a if pp == 2 => {
                self.vex_binary(c, p, vex, Opcode::Cvtss2sd, width, 4, addr_width, address)
            }
            0x5a if pp == 3 => {
                self.vex_binary(c, p, vex, Opcode::Cvtsd2ss, width, 8, addr_width, address)
            }
            0x5b if pp == 0 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtdq2ps,
                width,
                width,
                addr_width,
                address,
            ),
            0x5b if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtps2dq,
                width,
                width,
                addr_width,
                address,
            ),
            0x5b if pp == 2 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvttps2dq,
                width,
                width,
                addr_width,
                address,
            ),
            0xe6 if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvttpd2dq,
                width,
                width,
                addr_width,
                address,
            ),
            0xe6 if pp == 2 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtdq2pd,
                width,
                if width == 32 { 16 } else { 8 },
                addr_width,
                address,
            ),
            0xe6 if pp == 3 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Cvtpd2dq,
                width,
                width,
                addr_width,
                address,
            ),
            0xc2 if pp <= 3 => {
                // VCMPPS/PD/SS/SD with imm8 predicate via legacy opcodes.
                let op = match pp {
                    0 => Opcode::Cmpps,
                    1 => Opcode::Cmppd,
                    2 => Opcode::Cmpss,
                    _ => Opcode::Cmpsd,
                };
                let mem_w = match pp {
                    0 | 1 => width,
                    2 => 4,
                    _ => 8,
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, mem_w, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xc4 if pp == 1 => {
                // VPINSRW: dst = reg, src1 = vvvv, src2 = r/m16, imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 2, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pinsrw, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                b.vec(vex.vvvv, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xc5 if pp == 1 => {
                // VPEXTRW: dest GPR = word from xmm lane imm8.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pextrw, width, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xae if pp == 1 => {
                // VLDMXCSR (reg=2) / VSTMXCSR (reg=3): legacy opcodes
                // with a single memory operand.
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 4, addr_width)?;
                let op = match reg & 7 {
                    2 => Opcode::Ldmxcsr,
                    3 => Opcode::Stmxcsr,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.vec(rm, vex),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0xf0 if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Haddps, width, width, addr_width, address)
            }
            0xf0 if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Haddpd, width, width, addr_width, address)
            }
            0xf1 if pp == 0 => {
                self.vex_binary(c, p, vex, Opcode::Hsubps, width, width, addr_width, address)
            }
            0xf1 if pp == 1 => {
                self.vex_binary(c, p, vex, Opcode::Hsubpd, width, width, addr_width, address)
            }
            0xd0 if pp == 3 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Addsubps,
                width,
                width,
                addr_width,
                address,
            ),
            0xd0 if pp == 1 => self.vex_binary(
                c,
                p,
                vex,
                Opcode::Addsubpd,
                width,
                width,
                addr_width,
                address,
            ),
            0x2a if pp == 0 || pp == 1 => {
                // VCVTPI2PS / VCVTPI2PD: MMX source (low 64 bits of xmm reg).
                let op = if pp == 1 {
                    Opcode::Cvtpi2pd
                } else {
                    Opcode::Cvtpi2ps
                };
                let (reg, mem, rm) = self.vex_modrm(c, p, width, 8, addr_width)?;
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.vec(reg, vex);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.vec(rm, vex),
                }
                Ok(b.build(c.pos()))
            }

            _ => {
                // Consume the ModRM so unsupported map-1 forms still
                // report the true instruction length.
                let _ = self.modrm(c, p.rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
        }
    }

    /// Decode the second opcode byte of an `0f` escape.
    fn decode_0f(
        &self,
        mut c: &mut Cursor<'_>,
        p: Prefixes,
        width: u8,
        addr_width: u8,
        ptr_width: u8,
        address: u64,
    ) -> Result<Instruction> {
        let rex = p.rex;
        let op2 = c.byte()?;
        match op2 {
            0xa2 => Ok(
                Builder::new(address, Opcode::Cpuid, 4, addr_width, p, self.mode).build(c.pos()),
            ),
            0xa6 | 0xa7 => {
                // XCRYPT/XSTORE (VIA PadLock): length-decode, fault.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::FaultTrap, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x01 => {
                match c.peek() {
                    Some(0xd0) => {
                        c.byte()?;
                        Ok(
                            Builder::new(address, Opcode::Xgetbv, width, addr_width, p, self.mode)
                                .build(c.pos()),
                        )
                    }
                    Some(0xf9) => {
                        c.byte()?;
                        Ok(
                            Builder::new(address, Opcode::Rdtscp, width, addr_width, p, self.mode)
                                .build(c.pos()),
                        )
                    }
                    // MONITOR/MWAIT/MONITORX/MWAITX/SWAPGS: hint-like in
                    // this model, execute as NOP.
                    Some(0xc8 | 0xc9 | 0xee | 0xef | 0xf8) => {
                        c.byte()?;
                        Ok(
                            Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                                .build(c.pos()),
                        )
                    }
                    _ => {
                        // SGDT/SIDT/LGDT/LIDT/SMSW/LMSW group.
                        let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                        let op = match reg & 7 {
                            0 => Opcode::Sgdt,
                            1 => Opcode::Sidt,
                            4 => Opcode::Smsw,
                            _ => Opcode::Nop, // LGDT/LIDT/LMSW and friends
                        };
                        let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                        if op != Opcode::Nop {
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, width),
                            }
                        }
                        Ok(b.build(c.pos()))
                    }
                }
            }
            0x06 => Ok(
                Builder::new(address, Opcode::Clts, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0x19..=0x1d => {
                // Hint NOP / RDSSPQ space: consume ModRM, execute as NOP.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x24..=0x27 => {
                // MOV to/from test registers (obsolete): consume ModRM as NOP.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x78 | 0x79 | 0xaa => {
                // VMREAD/VMWRITE/RSM: consume ModRM; execution faults like
                // the other privileged transfers.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Syscall, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0xf7 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let op = if p.op16 {
                    Opcode::Maskmovdqu
                } else {
                    Opcode::Maskmovq
                };
                let mut b = Builder::new(
                    address,
                    op,
                    if p.op16 { 16 } else { 8 },
                    addr_width,
                    p,
                    self.mode,
                );
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x00 => {
                // SLDT/STR store selector zeros; LLDT/LTR/VERR/VERW are
                // consumed as NOPs (all length-correct).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let op = match reg & 7 {
                    0 => Opcode::Sldt,
                    1 => Opcode::Str,
                    _ => Opcode::Nop,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if op != Opcode::Nop {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.reg(rm, width),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x02 | 0x03 => {
                // LAR/LSL: descriptor reads return zero with ZF=0 here.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let op = if op2 == 0x02 {
                    Opcode::Lar
                } else {
                    Opcode::Lsl
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0x30 => Ok(
                Builder::new(address, Opcode::Wrmsr, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0x32 => Ok(
                Builder::new(address, Opcode::Rdmsr, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0x33 => Ok(
                Builder::new(address, Opcode::Rdpmc, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
            0x05 | 0x07 | 0x34 | 0x35 | 0x37 => {
                // SYSCALL/SYSRET/SYSENTER/SYSEXIT/GETSEC:
                // privileged transfers fault in this model.
                Ok(
                    Builder::new(address, Opcode::Syscall, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x20..=0x23 => {
                // MOV to/from CR/DR: the GPR operand rides in rm, the
                // CR/DR number (REX.R-extended via modrm) in the opcode.
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let number = (reg & 0xf) as u8;
                let op = match op2 {
                    0x20 => Opcode::MovFromCr(number),
                    0x21 => Opcode::MovFromDr(number),
                    0x22 => Opcode::MovToCr(number),
                    _ => Opcode::MovToDr(number),
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                if mem.is_none() {
                    b.reg(rm, width);
                }
                Ok(b.build(c.pos()))
            }
            0xa0 => {
                let mut b =
                    Builder::new(address, Opcode::PushSeg(4), ptr_width, addr_width, p, self.mode);
                Ok(b.build(c.pos()))
            }
            0xa8 => {
                let mut b =
                    Builder::new(address, Opcode::PushSeg(5), ptr_width, addr_width, p, self.mode);
                Ok(b.build(c.pos()))
            }
            0xa1 | 0xa9 => {
                let seg = if op2 == 0xa1 { 4 } else { 5 };
                Ok(Builder::new(address, Opcode::PopSeg(seg), ptr_width, addr_width, p, self.mode)
                    .build(c.pos()))
            }
            0xb2 | 0xb4 | 0xb5 => {
                // LSS/LFS/LGS: far pointer load (offset + selector).
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let seg = match op2 {
                    0xb2 => 0,
                    0xb4 => 4,
                    _ => 5,
                };
                let mut b =
                    Builder::new(address, Opcode::FarLoad(seg), width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0x1f => {
                // Multi-byte NOP: parse the ModRM so the length is right.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x0b | 0xb9 | 0xff => Ok(
                // UD2/UD1/UD0 all raise #UD in this model.
                Builder::new(address, Opcode::Ud2, width, addr_width, p, self.mode).build(c.pos()),
            ),
            // FEMMS (0F 0E) shares the EMMS exit-state semantics.
            0x0e | 0x77 => Ok(
                Builder::new(address, Opcode::Emms, width, addr_width, p, self.mode).build(c.pos()),
            ),
            0x0f => {
                // 3DNow! escape: ModRM then an imm8 opcode suffix.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let suffix = c.byte()?;
                let op = match suffix {
                    0x0c => Opcode::Pi2fw,
                    0x0d => Opcode::Pi2fd,
                    0x1c => Opcode::Pf2iw,
                    0x1d => Opcode::Pf2id,
                    0x8a => Opcode::Pfnacc,
                    0x8c => Opcode::Pfcma,
                    0x8e => Opcode::Pfpnacc,
                    0x90 => Opcode::Pfcmpge,
                    0x94 => Opcode::Pfmin,
                    0x96 => Opcode::Pfrcp,
                    0x97 => Opcode::Pfrsqrt,
                    0x9a => Opcode::Pfsub,
                    0x9e => Opcode::Pfadd,
                    0xa0 => Opcode::Pfcmpgt,
                    0xa4 => Opcode::Pfmax,
                    0xa6 => Opcode::Pfrcpit1,
                    0xa7 => Opcode::Pfrsqit1,
                    0xaa => Opcode::Pfsubr,
                    0xae => Opcode::Pfacc,
                    0xb0 => Opcode::Pfcmpeq,
                    0xb4 => Opcode::Pfmul,
                    0xb6 => Opcode::Pfrcpit2,
                    0xb7 => Opcode::Pmulhrw,
                    0xbb => Opcode::Pswapd,
                    0xbf => Opcode::Pavgusb,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, 8, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x1e => {
                // ENDBR / hint-NOP space: consume the ModRM, execute as NOP.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x18 | 0x0d => {
                // PREFETCH / PREFETCHh: hint only, consume the ModRM.
                let _ = self.modrm(&mut c, rex, width, addr_width)?;
                Ok(
                    Builder::new(address, Opcode::Nop, width, addr_width, p, self.mode)
                        .build(c.pos()),
                )
            }
            0x31 => Ok(
                Builder::new(address, Opcode::Rdtsc, 4, addr_width, p, self.mode).build(c.pos()),
            ),
            0xae => {
                let (reg, mem, _rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let sub = reg & 7;
                let op = match (sub, mem.is_none()) {
                    (5 | 6 | 7, true) => Opcode::Nop, // LFENCE/MFENCE/SFENCE
                    (2, false) => Opcode::Ldmxcsr,
                    (3, false) => Opcode::Stmxcsr,
                    (0, false) => Opcode::Fxsave,
                    (1, false) => Opcode::Fxrstr,
                    (4, false) => Opcode::Xsave,
                    (5, false) => Opcode::Xrstor,
                    (6, false) => Opcode::Xsaveopt,
                    (7, false) => Opcode::Clflush,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                match (sub, mem) {
                    (0 | 1 | 2 | 3 | 4 | 5 | 6 | 7, Some(m)) => b.mem(m),
                    _ => {}
                }
                Ok(b.build(c.pos()))
            }
            0xa4 | 0xa5 | 0xac | 0xad => {
                // SHLD/SHRD: dst = r/m, src = reg, count = imm8 or CL.
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let op = if op2 & 0x08 != 0 {
                    Opcode::Shrd
                } else {
                    Opcode::Shld
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                b.reg(reg, width);
                if op2 & 1 != 0 {
                    b.push(Operand::Reg(Gpr::Rcx), None);
                } else {
                    b.imm(u64::from(c.byte()?));
                }
                Ok(b.build(c.pos()))
            }
            0xb8 if p.rep_f3 => {
                // POPCNT (F3 0F B8).
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Popcnt, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0x40..=0x4f => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Cmovcc(cond_from(op2)),
                    width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0x80..=0x8f => {
                let disp = i64::from(c.i32()?);
                let target = c.target(disp);
                let mut b = Builder::new(
                    address,
                    Opcode::Jcc(cond_from(op2)),
                    ptr_width,
                    addr_width,
                    p,
                    self.mode,
                );
                b.imm(target);
                Ok(b.build(c.pos()))
            }
            0x90..=0x9f => {
                let (_, mem, rm) = self.modrm(&mut c, rex, 1, addr_width)?;
                let mut b = Builder::new(
                    address,
                    Opcode::Setcc(cond_from(op2)),
                    1,
                    addr_width,
                    p,
                    self.mode,
                );
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 1),
                }
                Ok(b.build(c.pos()))
            }
            0xaf => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Imul, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0xa3 | 0xab | 0xb3 | 0xbb => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let op = match op2 {
                    0xa3 => Opcode::Bt,
                    0xab => Opcode::Bts,
                    0xb3 => Opcode::Btr,
                    _ => Opcode::Btc,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                b.reg(reg, 4);
                Ok(b.build(c.pos()))
            }
            0xba => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let op = match reg & 7 {
                    4 => Opcode::Bt,
                    5 => Opcode::Bts,
                    6 => Opcode::Btr,
                    7 => Opcode::Btc,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xb0 | 0xb1 | 0xc0 | 0xc1 => {
                let w = if op2 & 1 == 0 { 1 } else { width };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let op = if matches!(op2, 0xb0 | 0xb1) {
                    Opcode::Cmpxchg
                } else {
                    Opcode::Xadd
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, w),
                }
                b.reg(reg, w);
                Ok(b.build(c.pos()))
            }
            0xb6 | 0xb7 | 0xbe | 0xbf => {
                let src_w = if op2 & 1 == 0 { 1 } else { 2 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, src_w, addr_width)?;
                let op = if op2 & 0x08 == 0 {
                    Opcode::Movzx
                } else {
                    Opcode::Movsx
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.src_width = src_w;
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, src_w),
                }
                Ok(b.build(c.pos()))
            }
            0x38 => {
                let op3 = c.byte()?;
                // ADCX/ADOX selector prefixes (66/F3) do not shrink the
                // operand: width is REX.W ? 8 : 4 regardless.
                let opw = if rex & 8 != 0 { 8 } else { 4 };
                // Memory operand width: PMOVSX/ZX sources are narrow.
                let mem_w = match op3 {
                    0x20 | 0x30 | 0x23 | 0x33 | 0x25 | 0x35 => 8,
                    0x21 | 0x31 | 0x24 | 0x34 => 4,
                    0x22 | 0x32 => 2,
                    0xf0 | 0xf1 => width,
                    0xf6 => opw,
                    _ => 16,
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = match op3 {
                    0x00 => Opcode::Pshufb,
                    0x01 => Opcode::Phaddw,
                    0x02 => Opcode::Phaddd,
                    0x04 => Opcode::Pmaddubsw,
                    0x05 => Opcode::Phsubw,
                    0x06 => Opcode::Phsubd,
                    0x08 => Opcode::Psignb,
                    0x09 => Opcode::Psignw,
                    0x0a => Opcode::Psignd,
                    0x0b => Opcode::Pmulhrsw,
                    0x10 => Opcode::Pblendvb,
                    0x14 => Opcode::Blendvps,
                    0x15 => Opcode::Blendvpd,
                    0x17 => Opcode::Ptest,
                    0x1c => Opcode::Pabsb,
                    0x1d => Opcode::Pabsw,
                    0x1e => Opcode::Pabsd,
                    0x20 => Opcode::PmovsxBw,
                    0x21 => Opcode::PmovsxBd,
                    0x22 => Opcode::PmovsxBq,
                    0x23 => Opcode::PmovsxWd,
                    0x24 => Opcode::PmovsxWq,
                    0x25 => Opcode::PmovsxDq,
                    0x28 => Opcode::Pmuldq,
                    0x29 => Opcode::Pcmpeqq,
                    0x2a => Opcode::Movdqa,
                    0x2b => Opcode::Packusdw,
                    0x30 => Opcode::PmovzxBw,
                    0x31 => Opcode::PmovzxBd,
                    0x32 => Opcode::PmovzxBq,
                    0x33 => Opcode::PmovzxWd,
                    0x34 => Opcode::PmovzxWq,
                    0x35 => Opcode::PmovzxDq,
                    0x37 => Opcode::Pcmpgtq,
                    0x38 => Opcode::Pminsb,
                    0x39 => Opcode::Pminsd,
                    0x3a => Opcode::Pminuw,
                    0x3b => Opcode::Pminud,
                    0x3c => Opcode::Pmaxsb,
                    0x3d => Opcode::Pmaxsd,
                    0x3e => Opcode::Pmaxuw,
                    0x3f => Opcode::Pmaxud,
                    0x40 => Opcode::Pmulld,
                    0xdb => Opcode::Aesimc,
                    0xdc => Opcode::Aesenc,
                    0xdd => Opcode::Aesenclast,
                    0xde => Opcode::Aesdec,
                    0xdf => Opcode::Aesdeclast,
                    0x41 => Opcode::Phminposuw,
                    0x42 => Opcode::Mpsadbw,
                    0xc8 => Opcode::Sha1nexte,
                    0xc9 => Opcode::Sha1msg1,
                    0xca => Opcode::Sha1msg2,
                    0xcb => Opcode::Sha256rnds2,
                    0xcc => Opcode::Sha256msg1,
                    0xcd => Opcode::Sha256msg2,
                    0xf0 if p.rep_f2 => Opcode::Crc32B,
                    0xf1 if p.rep_f2 => Opcode::Crc32,
                    0xf0 | 0xf1 => Opcode::Movbe,
                    0xf6 if p.op16 => Opcode::Adcx,
                    0xf6 if p.rep_f3 => Opcode::Adox,
                    _ => Opcode::Unknown,
                };
                // Bare SSSE3 forms are the 64-bit MMX variants.
                let mmx64 = !p.op16
                    && matches!(
                        op3,
                        0x01 | 0x02 | 0x04 | 0x05 | 0x06 | 0x08 | 0x09 | 0x0a | 0x0b
                    );
                let bw = if matches!(op, Opcode::Adcx | Opcode::Adox) {
                    opw
                } else if matches!(op, Opcode::Movbe) {
                    width
                } else if matches!(op, Opcode::Crc32 | Opcode::Crc32B) {
                    width
                } else if mmx64 {
                    8
                } else {
                    16
                };
                let mut b = Builder::new(address, op, bw, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    match op {
                        Opcode::Crc32 | Opcode::Crc32B => {
                            b.reg(reg, width);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, width),
                            }
                        }
                        Opcode::Movbe if op3 == 0xf0 => {
                            b.reg(reg, width);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, width),
                            }
                        }
                        Opcode::Movbe => {
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, width),
                            }
                            b.reg(reg, width);
                        }
                        Opcode::Adcx | Opcode::Adox => {
                            b.reg(reg, opw);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, opw),
                            }
                        }
                        _ => {
                            b.push(Operand::Xmm(reg), None);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.push(Operand::Xmm(rm), None),
                            }
                        }
                    }
                    if op3 == 0x42 {
                        b.imm(u64::from(c.byte()?));
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x3a => {
                // Legacy 0F3A map (SSE4.1): every form ends with imm8.
                let op3 = c.byte()?;
                let op = match op3 {
                    0x08 => Opcode::Roundps,
                    0x09 => Opcode::Roundpd,
                    0x0a => Opcode::Roundss,
                    0x0b => Opcode::Roundsd,
                    0x0c => Opcode::Blendps,
                    0x0d => Opcode::Blendpd,
                    0x0e => Opcode::Pblendw,
                    0x0f => Opcode::Palignr,
                    0x14 => Opcode::Pextrb,
                    0x15 => Opcode::PextrwImm,
                    0x16 => Opcode::Pextrd,
                    0x17 => Opcode::Pextrq,
                    0x42 => Opcode::Mpsadbw,
                    0x20 => Opcode::Pinsrb,
                    0x21 => Opcode::Insertps,
                    0x22 => Opcode::Pinsrd,
                    0x40 => Opcode::Dpps,
                    0x41 => Opcode::Dppd,
                    0x44 => Opcode::Pclmulqdq,
                    0x60 => Opcode::Pcmpestrm,
                    0x61 => Opcode::Pcmpestri,
                    0x62 => Opcode::Pcmpistrm,
                    0x63 => Opcode::Pcmpistri,
                    0xcc => Opcode::Sha1rnds4,
                    0xdf => Opcode::Aeskeygenassist,
                    _ => Opcode::Unknown,
                };
                // Source/destination memory widths differ for extract and
                // insert forms.
                let mem_w = match op {
                    Opcode::Pextrb | Opcode::Pinsrb => 1,
                    Opcode::PextrwImm => 2,
                    Opcode::Pextrd | Opcode::Pinsrd | Opcode::Insertps => 4,
                    Opcode::Pextrq => 8,
                    _ => 16,
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let imm = u64::from(c.byte()?);
                // Bare PALIGNR is the 64-bit MMX form.
                let bw = if op == Opcode::Palignr && !p.op16 {
                    8
                } else {
                    16
                };
                let mut b = Builder::new(address, op, bw, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    match op {
                        Opcode::Pextrb | Opcode::PextrwImm | Opcode::Pextrd | Opcode::Pextrq => {
                            // Dest is r/m (GPR or narrow memory), src is XMM.
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, mem_w),
                            }
                            b.push(Operand::Xmm(reg), None);
                        }
                        Opcode::Pinsrb | Opcode::Pinsrd => {
                            b.push(Operand::Xmm(reg), None);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.reg(rm, mem_w),
                            }
                        }
                        _ => {
                            b.push(Operand::Xmm(reg), None);
                            match mem {
                                Some(m) => b.mem(m),
                                None => b.push(Operand::Xmm(rm), None),
                            }
                        }
                    }
                    b.imm(imm);
                }
                Ok(b.build(c.pos()))
            }
            0x60 | 0x61 | 0x62 | 0x63 | 0x67 | 0x68 | 0x69 | 0x6a | 0x6b | 0x6c | 0x6d => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = match op2 {
                    0x60 => Opcode::Punpcklbw,
                    0x61 => Opcode::Punpcklwd,
                    0x62 => Opcode::Punpckldq,
                    0x63 => Opcode::Packsswb,
                    0x67 => Opcode::Packuswb,
                    0x68 => Opcode::Punpckhbw,
                    0x69 => Opcode::Punpckhwd,
                    0x6a => Opcode::Punpckhdq,
                    0x6b => Opcode::Packssdw,
                    0x6c => Opcode::Punpcklqdq,
                    _ => Opcode::Punpckhqdq,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x70 => {
                // 66 = PSHUFD, F2 = PSHUFHW, F3 = PSHUFLW, bare = PSHUFW.
                let mem_w = if !p.op16 && !p.rep_f2 && !p.rep_f3 {
                    8
                } else {
                    16
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if p.rep_f3 {
                    Opcode::Pshuflw
                } else if p.rep_f2 {
                    Opcode::Pshufhw
                } else if p.op16 {
                    Opcode::Pshufd
                } else {
                    Opcode::Pshufw
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            // ---- SSE / SSE2 ------------------------------------------------
            0x10 | 0x11 | 0x28 | 0x29 | 0x2b => {
                // 0F 2B (MOVNTPS/MOVNTPD store) shares the packed-move
                // operand layout with MOVAPS stores.
                let store = matches!(op2, 0x11 | 0x29 | 0x2b);
                let packed = matches!(op2, 0x28 | 0x29 | 0x2b) || !p.rep_f3 && !p.rep_f2;
                let scalar_width = if p.rep_f2 { 8 } else { 4 };
                let w = if packed { 16 } else { scalar_width };
                let op = if packed {
                    Opcode::Movaps
                } else if p.rep_f2 {
                    Opcode::Movsd
                } else {
                    Opcode::Movss
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                if store {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                    b.push(Operand::Xmm(reg), None);
                } else {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x6f | 0x7f | 0xe7 => {
                let store = op2 != 0x6f;
                // Bare forms are the MMX MOVQ/MOVNTQ (64-bit); 66/F3/F2
                // forms are the 128-bit MOVDQA/MOVDQU/MOVNTDQ.
                let mmx = !p.op16 && !p.rep_f3 && !p.rep_f2;
                let mem_w = if mmx { 8 } else { 16 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if mmx { Opcode::MovqMm } else { Opcode::Movdqa };
                let mut b = Builder::new(address, op, mem_w, addr_width, p, self.mode);
                if store {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                    b.push(Operand::Xmm(reg), None);
                } else {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x6e | 0x7e => {
                // 0F 6E: MOVD xmm, r/m (`66`/`F3` forms keep the legacy
                // width selection). 0F 7E: F3 = MOVQ xmm, r/m64 (load);
                // 66 = MOVQ r/m64, xmm (store); bare = MOVD r/m, xmm.
                let w = if op2 == 0x7e && (p.rep_f3 || p.op16) {
                    8
                } else if p.rep_f3 && self.mode == GuestArch::X64 {
                    8
                } else {
                    4
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movd, w, addr_width, p, self.mode);
                if op2 == 0x6e || p.rep_f3 {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                    }
                } else {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                    }
                    b.push(Operand::Xmm(reg), None);
                }
                Ok(b.build(c.pos()))
            }
            0xd6 if p.rep_f2 => {
                // F2 0F D6: MOVDQ2Q mm, xmm (dest is r/m, source is reg).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movdq2q, 16, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.push(Operand::Xmm(reg), None);
                Ok(b.build(c.pos()))
            }
            0xd6 if p.rep_f3 => {
                // F3 0F D6: MOVQ2DQ xmm, mm/m64 (zero-extending load).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movq2dq, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xd6 if !p.op16 && !p.rep_f3 && !p.rep_f2 => {
                // Bare 0F D6: MOVDQ2Q mm, xmm/m64 (low qword).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movdq2q, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xd6 if p.op16 => {
                // 66 0F D6: MOVQ r/m64, xmm (store low qword).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movd, 8, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                }
                b.push(Operand::Xmm(reg), None);
                Ok(b.build(c.pos()))
            }
            0xd0 if p.op16 || p.rep_f2 => {
                // ADDSUBPD (66) / ADDSUBPS (F2).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = if p.op16 {
                    Opcode::Addsubpd
                } else {
                    Opcode::Addsubps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x7c | 0x7d if p.op16 || p.rep_f2 => {
                // HADDPS/HSUBPS (F2) and HADDPD/HSUBPD (66).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = match (op2, p.op16) {
                    (0x7c, true) => Opcode::Haddpd,
                    (0x7c, false) => Opcode::Haddps,
                    (_, true) => Opcode::Hsubpd,
                    _ => Opcode::Hsubps,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xf0 if p.rep_f2 => {
                // LDDQU: unaligned load, same operand layout as MOVDQU load.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let mut b = Builder::new(address, Opcode::Movdqa, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x64 | 0x65 | 0x66 | 0xd4 | 0xd5 | 0xd8 | 0xd9 | 0xda | 0xdc | 0xdd | 0xde | 0xdf
            | 0xe0 | 0xe3 | 0xe4 | 0xe5 | 0xe8 | 0xe9 | 0xea | 0xec | 0xed | 0xee | 0xf4 | 0xf5
            | 0xf6 | 0xf8 | 0xf9 | 0xfa | 0xfb | 0xfc | 0xfd | 0xfe =>
            {
                // Packed integer arithmetic: 66-prefixed XMM forms and the bare
                // MMX forms (same opcodes, low 64 bits).
                let w = if p.op16 { 16 } else { 8 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let op = match op2 {
                    0x64 => Opcode::Pcmpgtb,
                    0x65 => Opcode::Pcmpgtw,
                    0x66 => Opcode::Pcmpgtd,
                    0xd4 => Opcode::Paddq,
                    0xd5 => Opcode::Pmullw,
                    0xd8 => Opcode::Psubusb,
                    0xd9 => Opcode::Psubusw,
                    0xda => Opcode::Pminub,
                    0xdc => Opcode::Paddusb,
                    0xdd => Opcode::Paddusw,
                    0xde => Opcode::Pmaxub,
                    0xdf => Opcode::Pandn,
                    0xe0 => Opcode::Pavgb,
                    0xe3 => Opcode::Pavgw,
                    0xe4 => Opcode::Pmulhuw,
                    0xe5 => Opcode::Pmulhw,
                    0xe8 => Opcode::Psubsb,
                    0xe9 => Opcode::Psubsw,
                    0xea => Opcode::Pminsw,
                    0xec => Opcode::Paddsb,
                    0xed => Opcode::Paddsw,
                    0xee => Opcode::Pmaxsw,
                    0xf4 => Opcode::Pmuludq,
                    0xf5 => Opcode::Pmaddwd,
                    0xf6 => Opcode::Psadbw,
                    0xf8 => Opcode::Psubb,
                    0xf9 => Opcode::Psubw,
                    0xfa => Opcode::Psubd,
                    0xfb => Opcode::Psubq,
                    0xfc => Opcode::Paddb,
                    0xfd => Opcode::Paddw,
                    _ => Opcode::Paddd,
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x57 | 0xeb | 0xdb | 0xef => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = match op2 {
                    0x57 | 0xef => Opcode::Pxor,
                    0xeb => Opcode::Por,
                    _ => Opcode::Pand,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x51 | 0x52 | 0x53 | 0x54 | 0x55 | 0x56 | 0x58 | 0x59 | 0x5a | 0x5b | 0x5c | 0x5d
            | 0x5e | 0x5f => {
                // Packed FP: no prefix = *PS, 66 prefix = *PD, F3/F2 = scalar
                // (the pre-existing scalar subset stays on the *SS opcodes).
                let scalar = p.rep_f3 || p.rep_f2;
                let mem_w = if matches!(op2, 0x5a) && !scalar {
                    8 // CVTPS2PD reads two singles
                } else if scalar {
                    if p.rep_f2 { 8 } else { 4 }
                } else {
                    16
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if scalar {
                    if p.rep_f2 {
                        match op2 {
                            0x51 => Opcode::Sqrtsd,
                            0x58 => Opcode::Addsd,
                            0x59 => Opcode::Mulsd,
                            0x5a => Opcode::Cvtsd2ss,
                            0x5c => Opcode::Subsd,
                            0x5d => Opcode::Minsd,
                            0x5e => Opcode::Divsd,
                            0x5f => Opcode::Maxsd,
                            _ => Opcode::Unknown,
                        }
                    } else {
                        match op2 {
                            0x51 => Opcode::Sqrtss,
                            0x52 => Opcode::Rsqrtss,
                            0x53 => Opcode::Rcpss,
                            0x58 => Opcode::Addss,
                            0x59 => Opcode::Mulss,
                            0x5a => Opcode::Cvtss2sd,
                            0x5b => Opcode::Cvttps2dq,
                            0x5c => Opcode::Subss,
                            0x5d => Opcode::Minss,
                            0x5e => Opcode::Divss,
                            0x5f => Opcode::Maxss,
                            _ => Opcode::Unknown,
                        }
                    }
                } else if p.op16 {
                    match op2 {
                        0x51 => Opcode::Sqrtpd,
                        0x54 => Opcode::Andpd,
                        0x55 => Opcode::Andnpd,
                        0x56 => Opcode::Orpd,
                        0x58 => Opcode::Addpd,
                        0x59 => Opcode::Mulpd,
                        0x5a => Opcode::Cvtpd2ps,
                        0x5b => Opcode::Cvtps2dq,
                        0x5c => Opcode::Subpd,
                        0x5d => Opcode::Minpd,
                        0x5e => Opcode::Divpd,
                        0x5f => Opcode::Maxpd,
                        _ => Opcode::Unknown,
                    }
                } else {
                    match op2 {
                        0x51 => Opcode::Sqrtps,
                        0x52 => Opcode::Rsqrtps,
                        0x53 => Opcode::Rcpps,
                        0x54 => Opcode::Andps,
                        0x55 => Opcode::Andnps,
                        0x56 => Opcode::Orps,
                        0x58 => Opcode::Addps,
                        0x59 => Opcode::Mulps,
                        0x5a => Opcode::Cvtps2pd,
                        0x5b => Opcode::Cvtdq2ps,
                        0x5c => Opcode::Subps,
                        0x5d => Opcode::Minps,
                        0x5e => Opcode::Divps,
                        0x5f => Opcode::Maxps,
                        _ => Opcode::Cvtps2dq,
                    }
                };
                let mut b = Builder::new(address, op, mem_w, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xe6 => {
                // Packed double/int conversions: 66 = CVTTPD2DQ, F3 =
                // CVTDQ2PD (m64 -> 2 doubles), F2 = CVTPD2DQ, bare invalid.
                let (op, mem_w) = if p.op16 {
                    (Opcode::Cvttpd2dq, 16)
                } else if p.rep_f3 {
                    (Opcode::Cvtdq2pd, 8)
                } else if p.rep_f2 {
                    (Opcode::Cvtpd2dq, 16)
                } else {
                    (Opcode::Unknown, 16)
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let mut b = Builder::new(address, op, mem_w, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x2a if !p.rep_f3 && !p.rep_f2 => {
                // CVTPI2PS (bare 0F2A) / CVTPI2PD (66 0F2A): packed MMX
                // integers in the low 64 bits to FP in xmm.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let op = if p.op16 {
                    Opcode::Cvtpi2pd
                } else {
                    Opcode::Cvtpi2ps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x2a | 0x2c | 0x2d => {
                // Scalar int<->float conversions. Source width: CVTSI2*
                // reads a GPR/memory int of operand width (REX.W = 64);
                // CVT*2SI sources are xmm/m32 (SS forms) or m64 (SD forms).
                let src_w = if op2 == 0x2a {
                    if rex & 8 != 0 { 8 } else { 4 }
                } else if p.rep_f2 {
                    8
                } else {
                    4
                };
                let (reg, mem, rm) = self.modrm(&mut c, rex, src_w, addr_width)?;
                let op = match op2 {
                    0x2a => {
                        if p.rep_f2 {
                            Opcode::Cvtsi2sd
                        } else {
                            Opcode::Cvtsi2ss
                        }
                    }
                    0x2c => {
                        if p.rep_f2 {
                            Opcode::Cvttsd2si
                        } else {
                            Opcode::Cvttss2si
                        }
                    }
                    _ => {
                        if p.rep_f2 {
                            Opcode::Cvtsd2si
                        } else {
                            Opcode::Cvtss2si
                        }
                    }
                };
                let dest_w = if rex & 8 != 0 { 8 } else { 4 };
                let mut b = Builder::new(address, op, dest_w, addr_width, p, self.mode);
                b.src_width = src_w;
                if op2 == 0x2a {
                    b.push(Operand::Xmm(reg), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Reg(Gpr::from_index(rm)), None),
                    }
                } else {
                    b.push(Operand::Reg(Gpr::from_index(reg)), None);
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                }
                Ok(b.build(c.pos()))
            }
            0x2e | 0x2f => {
                let w = if p.op16 { 8 } else { 4 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, w, addr_width)?;
                let op = if p.op16 {
                    if op2 == 0x2e {
                        Opcode::Ucomisd
                    } else {
                        Opcode::Comisd
                    }
                } else {
                    Opcode::Ucomiss
                };
                let mut b = Builder::new(address, op, w, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x71 | 0x72 | 0x73 => {
                // Packed shift-by-imm8 groups; ModRM.reg is the opcode ext.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let ext = reg & 7;
                let op = match (op2, ext) {
                    (0x71, 2) => Opcode::Psrlw,
                    (0x71, 4) => Opcode::Psraw,
                    (0x71, 6) => Opcode::Psllw,
                    (0x72, 2) => Opcode::Psrld,
                    (0x72, 4) => Opcode::Psrad,
                    (0x72, 6) => Opcode::Pslld,
                    (0x73, 2) => Opcode::Psrlq,
                    (0x73, 3) => Opcode::Psrldq,
                    (0x73, 6) => Opcode::Psllq,
                    (0x73, 7) => Opcode::Pslldq,
                    _ => Opcode::Unknown,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                if op != Opcode::Unknown {
                    match mem {
                        Some(m) => b.mem(m),
                        None => b.push(Operand::Xmm(rm), None),
                    }
                    b.imm(u64::from(c.byte()?));
                } else {
                    let _ = c.byte();
                }
                Ok(b.build(c.pos()))
            }
            0xd1 | 0xd2 | 0xd3 | 0xe1 | 0xe2 | 0xf1 | 0xf2 | 0xf3 => {
                // Packed shifts by the low 64 bits of the source operand.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = match op2 {
                    0xd1 => Opcode::Psrlw,
                    0xd2 => Opcode::Psrld,
                    0xd3 => Opcode::Psrlq,
                    0xe1 => Opcode::Psraw,
                    0xe2 => Opcode::Psrad,
                    0xf1 => Opcode::Psllw,
                    0xf2 => Opcode::Pslld,
                    _ => Opcode::Psllq,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x74 | 0x75 | 0x76 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = match op2 {
                    0x74 => Opcode::Pcmpeqb,
                    0x75 => Opcode::Pcmpeqw,
                    _ => Opcode::Pcmpeqd,
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xd7 => {
                let gpr_w = if rex & 8 != 0 { 8 } else { 4 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::Pmovmskb, gpr_w, addr_width, p, self.mode);
                b.push(Operand::Reg(Gpr::from_index(reg)), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0xbc | 0xbd => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let op = if op2 == 0xbc {
                    // F3 0F BC is TZCNT (BMI1); rep prefix checked here.
                    if p.rep_f3 { Opcode::Tzcnt } else { Opcode::Bsf }
                } else if p.rep_f3 {
                    // F3 0F BD is LZCNT (BMI1), not BSR.
                    Opcode::Lzcnt
                } else {
                    Opcode::Bsr
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.reg(reg, width);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                Ok(b.build(c.pos()))
            }
            0x14 | 0x15 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                let op = if p.op16 {
                    if op2 == 0x14 {
                        Opcode::Unpcklpd
                    } else {
                        Opcode::Unpckhpd
                    }
                } else if op2 == 0x14 {
                    Opcode::Unpcklps
                } else {
                    Opcode::Unpckhps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x12 => {
                // F3 0F 12 = MOVSLDUP, F2 0F 12 = MOVDDUP; the bare forms
                // are MOVLPS load (memory) / MOVHLPS (register).
                let mem_w = if p.rep_f3 { 16 } else { 8 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if p.rep_f3 {
                    Opcode::Movsldup
                } else if p.rep_f2 {
                    Opcode::Movddup
                } else if mem.is_some() {
                    Opcode::MovlpsLoad
                } else {
                    Opcode::Movhlps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x13 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::MovlpsStore, 16, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.push(Operand::Xmm(reg), None);
                Ok(b.build(c.pos()))
            }
            0x16 => {
                // F3 0F 16 = MOVSHDUP; bare/F2 forms load the high qword
                // (MOVHPS load / MOVHPD load share the layout).
                let mem_w = if p.rep_f3 { 16 } else { 8 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if p.rep_f3 {
                    Opcode::Movshdup
                } else if mem.is_some() {
                    Opcode::MovhpsLoad
                } else {
                    Opcode::Movlhps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                Ok(b.build(c.pos()))
            }
            0x17 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 8, addr_width)?;
                let mut b =
                    Builder::new(address, Opcode::MovhpsStore, 16, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.push(Operand::Xmm(reg), None);
                Ok(b.build(c.pos()))
            }
            0x50 => {
                // MOVMSKPS (bare) / MOVMSKPD (66): sign bits into a GPR.
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                if mem.is_some() {
                    return Ok(Builder::new(
                        address,
                        Opcode::Unknown,
                        16,
                        addr_width,
                        p,
                        self.mode,
                    )
                    .build(c.pos()));
                }
                let op = if p.op16 {
                    Opcode::Movmskpd
                } else {
                    Opcode::Movmskps
                };
                let mut b = Builder::new(address, op, width, addr_width, p, self.mode);
                b.reg(reg, width);
                b.push(Operand::Xmm(rm), None);
                Ok(b.build(c.pos()))
            }
            0xc5 if !p.rep_f2 && !p.rep_f3 => {
                // PEXTRW r32/r64, xmm/mm, imm8 (66 or bare MMX form).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                if mem.is_some() {
                    let _ = c.byte()?;
                    return Ok(Builder::new(
                        address,
                        Opcode::Unknown,
                        16,
                        addr_width,
                        p,
                        self.mode,
                    )
                    .build(c.pos()));
                }
                let mut b = Builder::new(address, Opcode::Pextrw, width, addr_width, p, self.mode);
                b.reg(reg, width);
                b.push(Operand::Xmm(rm), None);
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xc4 if !p.rep_f2 && !p.rep_f3 => {
                // PINSRW xmm/mm, r/m16, imm8 (66 or bare MMX form).
                let (reg, mem, rm) = self.modrm(&mut c, rex, 2, addr_width)?;
                let mut b = Builder::new(address, Opcode::Pinsrw, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, 2),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xc3 => {
                // MOVNTI r/m, r32/r64: non-temporal store, MOV layout.
                let (reg, mem, rm) = self.modrm(&mut c, rex, width, addr_width)?;
                let mut b = Builder::new(address, Opcode::Mov, width, addr_width, p, self.mode);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.reg(rm, width),
                }
                b.reg(reg, width);
                Ok(b.build(c.pos()))
            }
            0xc2 => {
                let scalar_w = if p.rep_f2 { 8 } else { 4 };
                let mem_w = if p.rep_f3 || p.rep_f2 { scalar_w } else { 16 };
                let (reg, mem, rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if p.rep_f3 {
                    Opcode::Cmpss
                } else if p.rep_f2 {
                    Opcode::Cmpsd
                } else if p.op16 {
                    Opcode::Cmppd
                } else {
                    Opcode::Cmpps
                };
                let mut b = Builder::new(address, op, mem_w, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            0xc8..=0xcf => {
                let reg = (op2 & 7) | if rex & 1 != 0 { 8 } else { 0 };
                let w = if rex & 8 != 0 { 8 } else { 4 };
                let mut b = Builder::new(address, Opcode::Bswap, w, addr_width, p, self.mode);
                b.reg(reg, w);
                Ok(b.build(c.pos()))
            }
            0xc7 => {
                // CMPXCHG8B/16B is /1; other reg fields are unrelated system
                // instructions outside the supported subset (length only).
                let mem_w = if rex & 8 != 0 { 16 } else { 8 };
                let (reg, mem, _rm) = self.modrm(&mut c, rex, mem_w, addr_width)?;
                let op = if (reg & 7) == 1 && mem.is_some() {
                    Opcode::Cmpxchg16b
                } else if (reg & 7) == 6 && mem.is_none() {
                    Opcode::Rdrand
                } else if (reg & 7) == 7 && mem.is_none() {
                    Opcode::Rdseed
                } else {
                    Opcode::Unknown
                };
                let mut b = Builder::new(address, op, mem_w, addr_width, p, self.mode);
                if op == Opcode::Cmpxchg16b {
                    b.mem(mem.expect("checked above"));
                } else if matches!(op, Opcode::Rdrand | Opcode::Rdseed) {
                    b.reg(_rm, width);
                }
                Ok(b.build(c.pos()))
            }
            0xc6 => {
                let (reg, mem, rm) = self.modrm(&mut c, rex, 16, addr_width)?;
                // 66 0F C6 is SHUFPD; plain 0F C6 is SHUFPS. (VEX pp=1 is
                // the 66-prefixed form.)
                let is_pd = p.vex.is_some_and(|v| v.pp == 1) || (p.vex.is_none() && p.op16);
                let op = if is_pd {
                    Opcode::Shufpd
                } else {
                    Opcode::Shufps
                };
                let mut b = Builder::new(address, op, 16, addr_width, p, self.mode);
                b.push(Operand::Xmm(reg), None);
                match mem {
                    Some(m) => b.mem(m),
                    None => b.push(Operand::Xmm(rm), None),
                }
                b.imm(u64::from(c.byte()?));
                Ok(b.build(c.pos()))
            }
            _ => Ok(
                Builder::new(address, Opcode::Unknown, width, addr_width, p, self.mode)
                    .build(c.pos()),
            ),
        }
    }

    /// Parse a ModRM byte (and optional SIB/displacements).
    ///
    /// Returns `(reg_field | REX.R, optional memory operand, raw rm field)`.
    /// A `None` memory operand means `mod == 3` (register direct).
    fn modrm(
        &self,
        c: &mut Cursor<'_>,
        rex: u8,
        width: u8,
        addr_width: u8,
    ) -> Result<(u8, Option<Mem>, u8)> {
        let m = c.byte()?;
        let mod_bits = m >> 6;
        let reg = ((m >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
        let rm = m & 7;
        if mod_bits == 3 {
            // Register-direct: REX.B extends the r/m register (e.g. `41 89 c4`
            // is `mov r12d, eax`, not `mov esp, eax`).
            let rm = rm | if rex & 1 != 0 { 8 } else { 0 };
            return Ok((reg, None, rm));
        }

        // 16-bit addressing (x86 with 0x67): map the legacy table onto
        // 32-bit register indexes; the executor truncates to 16 bits.
        if addr_width == 2 {
            let (base, index) = match rm {
                0 => (Gpr::Rbx, Some(Gpr::Rsi)),
                1 => (Gpr::Rbx, Some(Gpr::Rdi)),
                2 => (Gpr::Rbp, Some(Gpr::Rsi)),
                3 => (Gpr::Rbp, Some(Gpr::Rdi)),
                4 => (Gpr::Rsi, None),
                5 => (Gpr::Rdi, None),
                6 => (Gpr::Rbx, None), // disp16 absolute below
                _ => (Gpr::Rbx, None),
            };
            let disp = match mod_bits {
                0 if rm == 6 => i64::from(c.uint(2)? as i16),
                0 => 0,
                1 => i64::from(c.i8()?),
                _ => i64::from(c.uint(2)? as i16),
            };
            let base = if mod_bits == 0 && rm == 6 {
                None
            } else {
                Some(base)
            };
            return Ok((reg, Some(Mem::new(base, index, 1, disp, width)), rm));
        }

        let mut base = None;
        let mut index = None;
        let mut scale = 1u8;
        let mut disp = 0i64;

        if rm == 4 {
            let sib = c.byte()?;
            scale = 1u8 << (sib >> 6);
            let idx_bits = (sib >> 3) & 7;
            if idx_bits != 4 || rex & 2 != 0 {
                index = Some(Gpr::from_index(idx_bits | if rex & 2 != 0 { 8 } else { 0 }));
            }
            let base_bits = sib & 7;
            if mod_bits == 0 && base_bits == 5 {
                // No base register: a disp32 follows (absolute addressing;
                // the GS/FS segment base is added by the executor).
                disp = i64::from(c.i32()?);
            } else {
                base = Some(Gpr::from_index(
                    base_bits | if rex & 1 != 0 { 8 } else { 0 },
                ));
            }
        } else if mod_bits == 0 && rm == 5 {
            if self.mode == GuestArch::X64 && addr_width == 8 {
                scale = 0; // RIP-relative sentinel.
            }
            disp = i64::from(c.i32()?);
        } else {
            base = Some(Gpr::from_index(rm | if rex & 1 != 0 { 8 } else { 0 }));
        }

        match mod_bits {
            1 => disp = i64::from(c.i8()?),
            2 => disp = i64::from(c.i32()?),
            _ => {}
        }
        Ok((reg, Some(Mem::new(base, index, scale, disp, width)), rm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_lengths_and_immediates() {
        let d = Decoder::new(GuestArch::X64);
        let i = d.decode(&[0x90], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Nop);
        assert_eq!(i.length, 1);
        let i = d.decode(&[0xb8, 0x78, 0x56, 0x34, 0x12], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Mov);
        assert_eq!(i.width, 4);
        assert_eq!(i.operands[1], Operand::Imm(0x1234_5678));
        assert_eq!(i.length, 5);
        let i = d
            .decode(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8], 0x1000)
            .unwrap();
        assert_eq!(i.width, 8);
        assert_eq!(i.operands[0], Operand::Reg(Gpr::Rax));
        assert_eq!(i.operands[1], Operand::Imm(0x0807_0605_0403_0201));
        assert_eq!(i.length, 10);
        let i = d.decode(&[0x66, 0x83, 0xc0, 0xff], 0x1000).unwrap();
        assert_eq!(i.width, 2);
        assert_eq!(i.op, Opcode::Add);
        assert_eq!(i.operands[1], Operand::Imm(u64::MAX));
        assert_eq!(i.length, 4);
    }

    #[test]
    fn modrm_sib_and_rip_relative() {
        let d = Decoder::new(GuestArch::X64);
        // add rax, [rbx + rcx*4 + 0x10]
        let i = d.decode(&[0x48, 0x03, 0x44, 0x8b, 0x10], 0x1000).unwrap();
        assert_eq!(i.length, 5);
        match i.operands[1] {
            Operand::Mem(m) => {
                assert_eq!(m.base, Some(Gpr::Rbx));
                assert_eq!(m.index, Some(Gpr::Rcx));
                assert_eq!(m.scale, 4);
                assert_eq!(m.disp, 0x10);
                assert_eq!(m.size, 8);
            }
            _ => panic!("expected memory operand"),
        }
        // mov eax, [rip+0x10]; next rip is 0x1007, target 0x1017
        let i = d
            .decode(&[0x8b, 0x05, 0x10, 0x00, 0x00, 0x00], 0x1000)
            .unwrap();
        match i.operands[1] {
            Operand::Mem(m) => {
                assert_eq!(m.scale, 0);
                assert_eq!(m.base, None);
                assert_eq!(m.disp, 0x10);
            }
            _ => panic!("expected memory operand"),
        }
        // mov rax, gs:[0x30] — SIB base=101/mod=00 carries a disp32.
        let i = d
            .decode(
                &[0x65, 0x48, 0x8b, 0x04, 0x25, 0x30, 0x00, 0x00, 0x00],
                0x4011b4,
            )
            .unwrap();
        assert_eq!(i.length, 9);
        assert_eq!(i.segment_override(), Some(0x65));
        match i.operands[1] {
            Operand::Mem(m) => {
                assert_eq!(m.base, None);
                assert_eq!(m.index, None);
                assert_eq!(m.disp, 0x30);
            }
            _ => panic!("expected memory operand"),
        }
        // REX.B extends the base to r13 and mod=01 gives disp8.
        let i = d.decode(&[0x49, 0x8b, 0x45, 0xf8], 0x1000).unwrap();
        match i.operands[1] {
            Operand::Mem(m) => {
                assert_eq!(m.base, Some(Gpr::R13));
                assert_eq!(m.disp, -8);
            }
            _ => panic!("expected memory operand"),
        }
    }

    #[test]
    fn relative_branches_sign_extend() {
        let d = Decoder::new(GuestArch::X64);
        let i = d.decode(&[0xeb, 0xfe], 0x1000).unwrap(); // jmp $ (rel -2)
        assert_eq!(i.op, Opcode::Jmp);
        assert_eq!(i.operands[0], Operand::Imm(0x1000));
        let i = d
            .decode(&[0x0f, 0x84, 0x10, 0x00, 0x00, 0x00], 0x2000)
            .unwrap();
        assert_eq!(i.op, Opcode::Jcc(Cond::E));
        assert_eq!(i.length, 6);
        assert_eq!(i.operands[0], Operand::Imm(0x2016));
    }

    #[test]
    fn high_bytes_and_prefixes() {
        let d = Decoder::new(GuestArch::X86);
        let i = d.decode(&[0x88, 0xe0], 0).unwrap(); // mov al, ah
        assert_eq!(i.reg8[0], Some(Reg8Encoding::Low(0)));
        assert_eq!(i.reg8[1], Some(Reg8Encoding::High(0)));
        let d64 = Decoder::new(GuestArch::X64);
        let i = d64.decode(&[0x40, 0x88, 0xe0], 0).unwrap(); // mov al, spl
        assert_eq!(i.reg8[1], Some(Reg8Encoding::Low(4)));
        let i = d64
            .decode(&[0xf0, 0x2e, 0x48, 0x0f, 0xaf, 0xc1], 0)
            .unwrap();
        assert!(i.lock);
        assert_eq!(i.op, Opcode::Imul);
        assert_eq!(i.width, 8);
        assert_eq!(i.length, 6);
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let d64 = Decoder::new(GuestArch::X64);
        let d32 = Decoder::new(GuestArch::X86);
        for b in 0u8..=255 {
            for d in [d64, d32] {
                let _ = d.decode(&[b], 0x1000);
                let _ = d.decode(&[b, 0xff, 0xff], 0x1000);
            }
        }
        assert!(d64.decode(&[], 0).is_err());
        assert!(d64.decode(&[0x8b, 0x05], 0).is_err());
        assert!(d64.decode(&[0x66; MAX_INSN_LEN], 0).is_err());
        let i = d64.decode(&[0xd8, 0x00], 0).unwrap();
        // FADD m32real [rax] now decodes as an x87 instruction.
        assert_eq!(i.op, Opcode::X87(0xd8 << 3));
        assert_eq!(i.length, 2);
    }

    #[test]
    fn movq_load_and_store_decode() {
        // F3 0F 7E 40 10 = MOVQ xmm0, [eax+0x10] (load);
        // 66 0F D6 05 <disp32> = MOVQ [disp32], xmm0 (store).
        let d32 = Decoder::new(GuestArch::X86);
        let load = d32.decode(&[0xf3, 0x0f, 0x7e, 0x40, 0x10], 0x1000).unwrap();
        assert_eq!(load.op, Opcode::Movd);
        assert_eq!(load.width, 8);
        assert_eq!(load.length, 5);
        assert_eq!(load.operands[0], Operand::Xmm(0));
        let store = d32
            .decode(&[0x66, 0x0f, 0xd6, 0x05, 0x44, 0x46, 0x85, 0x10], 0x1000)
            .unwrap();
        assert_eq!(store.op, Opcode::Movd);
        assert_eq!(store.width, 8);
        assert_eq!(store.length, 8);
        assert_eq!(store.operands[1], Operand::Xmm(0));
    }

    #[test]
    fn cvttpd2dq_and_cvtdq2pd_decode() {
        let d32 = Decoder::new(GuestArch::X86);
        // 66 0F E6 C0 = CVTTPD2DQ xmm0, xmm0.
        let i = d32.decode(&[0x66, 0x0f, 0xe6, 0xc0], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Cvttpd2dq);
        assert_eq!(i.length, 4);
        // F2 0F E6 C1 = CVTPD2DQ xmm0, xmm1.
        let i = d32.decode(&[0xf2, 0x0f, 0xe6, 0xc1], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Cvtpd2dq);
        // F3 0F E6 C0 = CVTDQ2PD xmm0, xmm0 (m64 source).
        let i = d32.decode(&[0xf3, 0x0f, 0xe6, 0xc0], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Cvtdq2pd);
        assert_eq!(i.width, 8);
        // Bare 0F E6 is invalid.
        let i = d32.decode(&[0x0f, 0xe6, 0xc0], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Unknown);
    }

    #[test]
    fn fnclex_and_fninit_decode_as_noops() {
        // DB E2 = FNCLEX, DB E3 = FNINIT (CRT startup uses both).
        let d32 = Decoder::new(GuestArch::X86);
        for bytes in [[0xdb, 0xe2], [0xdb, 0xe3]] {
            let i = d32.decode(&bytes, 0x1000).unwrap();
            assert_eq!(i.op, Opcode::Fninit);
            assert_eq!(i.length, 2);
        }
    }

    #[test]
    #[test]
    fn rex_b_extends_register_direct_rm_operand() {
        let d = Decoder::new(GuestArch::X64);
        // 41 89 c4 = mov r12d, eax (REX.B set, mod=3, rm=4)
        let i = d.decode(&[0x41, 0x89, 0xc4], 0x4016bb).unwrap();
        assert_eq!(i.op, Opcode::Mov);
        assert_eq!(i.operands[0], Operand::Reg(Gpr::R12));
        assert_eq!(i.operands[1], Operand::Reg(Gpr::Rax));
        assert_eq!(i.length, 3);
    }

    #[test]
    fn vex2_three_operand_and_width() {
        let d = Decoder::new(GuestArch::X64);
        // vaddps xmm0, xmm1, xmm2
        let i = d.decode(&[0xc5, 0xf0, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vaddps);
        assert_eq!(i.length, 4);
        assert_eq!(i.width, 16);
        assert!(i.is_vex());
        assert_eq!(i.vex_info().unwrap().vvvv, 1);
        assert!(!i.vex_info().unwrap().w);
        assert!(!i.vex_info().unwrap().l);
        assert_eq!(i.vex_info().unwrap().pp, 0);
        assert_eq!(
            &i.operands[..3],
            [Operand::Xmm(0), Operand::Xmm(1), Operand::Xmm(2)]
        );

        // vaddps ymm0, ymm1, ymm2 (VEX.L=1)
        let i = d.decode(&[0xc5, 0xf4, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.width, 32);
        assert_eq!(i.vector_width(), 32);
        assert_eq!(i.operands[0], Operand::Ymm(0));
        assert_eq!(i.operands[1], Operand::Ymm(1));
        assert_eq!(i.operands[2], Operand::Ymm(2));

        // vaddss xmm0, xmm1, xmm2 (pp=F3) keeps vector width 16.
        let i = d.decode(&[0xc5, 0xf2, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vaddss);
        assert_eq!(i.operands[2], Operand::Xmm(2));
    }

    #[test]
    fn vex3_prefix_fields_and_lengths() {
        let d = Decoder::new(GuestArch::X64);
        // vaddpd ymm0, ymm1, ymm2 — R'=X'=B'=1, map=0x0f, W=1, L=1, pp=66.
        let i = d.decode(&[0xc4, 0xe1, 0xf5, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vaddpd);
        assert_eq!(i.length, 5);
        let vex = i.vex_info().unwrap();
        assert_eq!(vex.map, 1);
        assert!(vex.w);
        assert!(vex.l);
        assert_eq!(vex.pp, 1);
        assert_eq!(vex.vvvv, 1);

        // VMOVUPS ymm0, [rbx+rcx*4+0x10]: VEX3 with B'=1 extending the base.
        let i = d
            .decode(&[0xc4, 0xc1, 0xf4, 0x10, 0x44, 0x8b, 0x10], 0x1000)
            .unwrap();
        assert_eq!(i.op, Opcode::Vmovups);
        assert_eq!(i.length, 7);
        match i.operands[1] {
            Operand::Mem(m) => {
                assert_eq!(m.base, Some(Gpr::R11));
                assert_eq!(m.index, Some(Gpr::Rcx));
                assert_eq!(m.scale, 4);
                assert_eq!(m.disp, 0x10);
                assert_eq!(m.size, 32);
            }
            _ => panic!("expected memory operand"),
        }

        // VEX map 2 opcode 0x00 with 66 prefix is VPSHUFB; map 3 opcode
        // 0x00 stays length-decoded Unknown.
        let bytes = [0xc4, 0xe0 | 2, 0x01, 0x00, 0xc2];
        let i = d.decode(&bytes, 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vpshufb);
        assert_eq!(i.length, 5);
        assert_eq!(i.vex_info().unwrap().map, 2);
        // Map 3 opcode 0x00 with 66 prefix is VPERMQ (needs imm8; the
        // truncated form without it is a decode error).
        let bytes = [0xc4, 0xe0 | 3, 0x01, 0x00, 0xc2];
        assert!(d.decode(&bytes, 0x1000).is_err());
        let bytes = [0xc4, 0xe0 | 3, 0x01, 0x00, 0xc2, 0x1b];
        let i = d.decode(&bytes, 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vpermq);
        assert_eq!(i.length, 6);
        assert_eq!(i.vex_info().unwrap().map, 3);
    }

    #[test]
    fn vex_scalar_moves_conversions_and_compares() {
        let d = Decoder::new(GuestArch::X64);
        // vaddss xmm0, xmm1, xmm2
        let i = d.decode(&[0xc5, 0xf2, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vaddss);
        // vmovss xmm0, xmm1, xmm2 (register merge form)
        let i = d.decode(&[0xc5, 0xf2, 0x10, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vmovss);
        assert_eq!(i.operand_count, 3);
        assert_eq!(i.operands[1], Operand::Xmm(1));
        // vmovss xmm0, [rbx+0x10] (memory load, m32)
        let i = d.decode(&[0xc5, 0xfa, 0x10, 0x43, 0x10], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vmovss);
        assert_eq!(i.length, 5);
        assert_eq!(i.operand_count, 2);
        match i.operands[1] {
            Operand::Mem(m) => assert_eq!(m.size, 4),
            _ => panic!("expected memory operand"),
        }
        // vsqrtsd xmm0, xmm1, xmm2 via opcode 51
        let i = d.decode(&[0xc5, 0xf3, 0x51, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Sqrtsd);
        assert_eq!(i.operand_count, 3);
        // vcvtsi2ss xmm0, xmm1, ecx
        let i = d.decode(&[0xc5, 0xf2, 0x2a, 0xc1], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vcvtsi2ss);
        assert_eq!(i.src_width, 4);
        assert_eq!(i.operands[2], Operand::Reg(Gpr::Rcx));
        // vcvtss2si eax, xmm1
        let i = d.decode(&[0xc5, 0xf2, 0x2c, 0xc1], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Vcvtss2si);
        assert_eq!(i.width, 4);
        assert_eq!(i.operands[0], Operand::Reg(Gpr::Rax));
        // vucomiss / vcomiss ignore vvvv and keep two operands.
        for (opcode, op) in [(0x2eu8, Opcode::Vucomiss), (0x2f, Opcode::Vcomiss)] {
            let i = d.decode(&[0xc5, 0xf8, opcode, 0xca], 0x1000).unwrap();
            assert_eq!(i.op, op);
            assert_eq!(i.operand_count, 2);
            assert_eq!(&i.operands[..2], &[Operand::Xmm(1), Operand::Xmm(2)]);
        }
    }

    #[test]
    fn vex_truncated_and_unsupported_forms() {
        let d = Decoder::new(GuestArch::X64);
        assert!(d.decode(&[0xc5], 0).is_err());
        assert!(d.decode(&[0xc4], 0).is_err());
        assert!(d.decode(&[0xc4, 0xe1], 0).is_err());
        assert!(d.decode(&[0xc5, 0xf0, 0x58], 0).is_err());
        assert!(d.decode(&[0xc4, 0xe1, 0xf4, 0x10, 0x44, 0x8b], 0).is_err());
        // Invalid opcode map.
        assert!(d.decode(&[0xc4, 0xe0, 0x74, 0x58, 0xc2], 0).is_err());
        // VSQRTSS (opcode 51, pp=F3) with a memory source decodes.
        let i = d.decode(&[0xc5, 0xfa, 0x51, 0x43, 0x10], 0).unwrap();
        assert_eq!(i.op, Opcode::Sqrtss);
        assert_eq!(i.length, 5);
        // VADDSD (pp=F2) decodes to the legacy scalar-double opcode.
        let i = d.decode(&[0xc5, 0xf3, 0x58, 0xc2], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Addsd);
        assert_eq!(i.length, 4);
    }

    #[test]
    fn vex_32_bit_ambiguity_is_not_misread() {
        let d = Decoder::new(GuestArch::X86);
        // LDS r32, m32 / LES r32, m32 are still the one-byte opcodes:
        // decoded as offset loads (Mov) with the segment ignored.
        let i = d.decode(&[0xc5, 0x00, 0x00], 0).unwrap();
        assert_eq!(i.op, Opcode::Mov);
        assert_eq!(i.length, 2);
        let i = d.decode(&[0xc4, 0x00, 0x00], 0).unwrap();
        assert_eq!(i.op, Opcode::Mov);
        assert_eq!(i.length, 2);
        // R'=X'=1 selects VEX3 even in 32-bit mode.
        let i = d.decode(&[0xc4, 0xe1, 0xf0, 0x58, 0xc2], 0).unwrap();
        assert_eq!(i.op, Opcode::Vaddps);
        assert_eq!(i.length, 5);
        // R'=1 selects VEX2.
        let i = d.decode(&[0xc5, 0xf0, 0x58, 0xc2], 0).unwrap();
        assert_eq!(i.op, Opcode::Vaddps);
    }

    #[test]
    fn vex_bmi_rorx_decodes() {
        let d = Decoder::new(GuestArch::X64);
        // rorx eax, ecx, 5
        let i = d.decode(&[0xc4, 0xe3, 0x78, 0xf0, 0xc1, 0x05], 0x1000).unwrap();
        assert_eq!(i.op, Opcode::Rorx);
        assert_eq!(i.length, 6);
        assert_eq!(i.operands[0], Operand::Reg(Gpr::Rax));
        assert_eq!(i.operands[1], Operand::Reg(Gpr::Rcx));
        assert_eq!(i.operands[2], Operand::Imm(5));
    }

    #[test]
    fn packed_integer_opcode_families_map_correctly() {
        let d = Decoder::new(GuestArch::X64);
        let cases: &[(&[u8], Opcode)] = &[
            (&[0x0f, 0xdc, 0xc1], Opcode::Paddusb),
            (&[0x0f, 0xdd, 0xc1], Opcode::Paddusw),
            (&[0x0f, 0xec, 0xc1], Opcode::Paddsb),
            (&[0x0f, 0xed, 0xc1], Opcode::Paddsw),
            (&[0x0f, 0xda, 0xc1], Opcode::Pminub),
            (&[0x0f, 0xdf, 0xc1], Opcode::Pandn),
            (&[0x0f, 0xfa, 0xc1], Opcode::Psubd),
            (&[0x0f, 0xfb, 0xc1], Opcode::Psubq),
            (&[0x0f, 0xfc, 0xc1], Opcode::Paddb),
            (&[0x0f, 0xfd, 0xc1], Opcode::Paddw),
            (&[0x0f, 0xfe, 0xc1], Opcode::Paddd),
            (&[0x66, 0x0f, 0xfe, 0xc1], Opcode::Paddd),
            (&[0xc5, 0xf1, 0xfd, 0xc2], Opcode::Vpaddw),
            (&[0xc5, 0xf1, 0xfe, 0xc2], Opcode::Vpaddd),
        ];
        for (bytes, expected) in cases {
            let i = d.decode(bytes, 0x1000).unwrap();
            assert_eq!(i.op, *expected, "bytes {bytes:02x?}");
        }
    }

    #[test]
    fn three_dnow_remaining_suffixes() {
        let d = Decoder::new(GuestArch::X64);
        for (suffix, op) in [
            (0xb7, Opcode::Pmulhrw),
            (0xbb, Opcode::Pswapd),
            (0xbf, Opcode::Pavgusb),
        ] {
            let i = d.decode(&[0x0f, 0x0f, 0xc1, suffix], 0x1000).unwrap();
            assert_eq!(i.op, op, "suffix {suffix:#x}");
            assert_eq!(i.length, 4);
            assert_eq!(i.operands[0], Operand::Xmm(0));
            assert_eq!(i.operands[1], Operand::Xmm(1));
        }
    }

    #[test]
    fn vex_bytes_never_panic_on_arbitrary_input() {
        let d = Decoder::new(GuestArch::X64);
        for b in 0u8..=255 {
            for tail in [
                &[][..],
                &[b][..],
                &[b, 0xff][..],
                &[b, 0xff, 0xff][..],
                &[b, 0xff, 0xff, 0xff, 0xff, 0xff][..],
            ] {
                let mut bytes = [0u8; 6];
                bytes[0] = b;
                bytes[1..1 + tail.len().min(1)].copy_from_slice(&tail[..tail.len().min(1)]);
                let _ = d.decode(&bytes[..1 + tail.len().min(5)], 0x1000);
            }
            let _ = d.decode(&[0xc5, b], 0x1000);
            let _ = d.decode(&[0xc4, b, 0xff, 0x58, 0xc2], 0x1000);
            let _ = d.decode(&[0xc4, 0xe1, b, 0x58, 0xc2], 0x1000);
        }
    }
}
