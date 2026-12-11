//! `nexarch-cpu` — the NexArch x86/x64 execution engine.
//!
//! This crate provides the four pieces the rest of NexArch builds on:
//!
//! * [`decoder`] turns guest bytes into a canonical [`Instruction`], handling
//!   legacy prefixes, REX, VEX2/VEX3 (AVX/AVX2), ModRM/SIB, displacements and
//!   immediates.
//! * [`registers`] holds the guest general-purpose register file, the 16
//!   XMM/YMM registers and the arithmetic/flag primitives shared by every
//!   execution path.
//! * [`executor`] interprets instructions against a [`GuestMemory`](nexarch_common::GuestMemory)
//!   view and exposes `step`, `run` and `run_basic_block`.
//! * [`simd`] is the single semantic definition of the SSE/AVX operations used
//!   by the interpreter, the IR replay path and the AArch64 helper calls.
//! * [`jit`] is an IR-based dynamic recompiler. It decodes a linear region,
//!   lowers it to a stack IR and memoizes the result in a translation cache.
//!   **Native AArch64 machine-code emission is future work**; the IR path is
//!   the current, fully functional DBT backend (see the `jit` module docs).
//! * [`cache`] implements the fixed-capacity, epoch-aware LRU block cache.
//!
//! Nothing here depends on a host CPU: guest code is always decoded and
//! interpreted/replayed explicitly. Malformed guest bytes produce
//! [`NexError::Decode`](nexarch_common::NexError::Decode) or an
//! [`Opcode::Unknown`] instruction with a correct length — never a panic.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::similar_names)]
#![allow(clippy::many_single_char_names)]
#![allow(clippy::too_many_arguments)]

pub mod cache;
pub mod decoder;
pub mod executor;
pub mod jit;
pub mod native;
pub mod registers;
pub mod simd;
pub mod threads;

pub use cache::{BasicBlock, BlockKey, CacheStats, TranslationCache};
pub use decoder::{Cond, Decoder, Instruction, Mem, Opcode, Operand, VexInfo};
pub use executor::{Executor, StepOutcome};
pub use jit::{ApiCallbackFn, CompiledBlock, ExecutionPath, IrOp, Jit};
pub use native::{
    ExecutableMemory, NativeBlock, NativeCache, NativeMemoryBridge, NativeMemoryVtable,
    NativeOutcome,
};
pub use registers::{Gpr, Registers, ShiftKind};
pub use simd::{SimdOp, execute_rr as execute_simd_rr};
pub use threads::{
    DEFAULT_THREAD_BUDGET, GuestScheduler, GuestThread, GuestThreadContext, GuestThreadState,
    TlsView,
};

/// Carry flag.
pub const FLAG_CF: u64 = 1 << 0;
/// Parity flag (even parity of the low result byte).
pub const FLAG_PF: u64 = 1 << 2;
/// Auxiliary carry flag.
pub const FLAG_AF: u64 = 1 << 4;
/// Zero flag.
pub const FLAG_ZF: u64 = 1 << 6;
/// Sign flag.
pub const FLAG_SF: u64 = 1 << 7;
/// Direction flag, used by `MOVSB`/`REP MOVSB`.
pub const FLAG_DF: u64 = 1 << 10;
/// Interrupt flag (kept for guest state completeness; no interrupts yet).
pub const FLAG_IF: u64 = 1 << 9;
/// Overflow flag.
pub const FLAG_OF: u64 = 1 << 11;

/// Maximum length of an x86 instruction.
pub const MAX_INSN_LEN: usize = 15;
