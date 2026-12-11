//! IR-based dynamic binary recompiler.
//!
//! A linear guest region is decoded once, lowered to a small stack IR
//! ([`IrOp`]), checksummed and memoized in the translation cache. Replaying the
//! IR uses exactly the same operand and flag helpers as the interpreter, so a
//! cached block and a fresh decode cannot silently drift apart. Native AArch64
//! machine-code emission is reserved for a future backend; this is the current
//! functional DBT path.
//!
//! Lowering is deliberately partial: instructions whose semantics depend on
//! specialised executor state (high-byte registers, `REP`, multiply/divide,
//! string and FPU/SIMD operations) return [`NexError::Unsupported`] instead of
//! producing an incorrect block. The interpreter remains authoritative for
//! those instructions.

use std::collections::HashMap;
use std::sync::Arc;

use nexarch_common::{GuestArch, GuestMemory, NexError, Result};

use crate::{
    cache::{BasicBlock, BlockKey, TranslationCache},
    decoder::{Cond, Decoder, Instruction, Mem, Opcode, Operand},
    executor::{cond_true, effective_address_raw, read_bytes, write_bytes},
    native::{NATIVE_STACK_SLOTS, NativeCache, NativeMemoryBridge, NativeOutcome},
    registers::{Gpr, Registers, ShiftKind, flags},
};

/// One operation in the recompiler's canonical IR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IrOp {
    /// Push `gpr[reg]` read at `width` bytes.
    LoadReg { reg: u8, width: u8 },
    /// Push an immediate.
    LoadImm(u64),
    /// Resolve an effective address and push the value read from it.
    LoadMem { mem: Mem, addr_width: u8 },
    /// Push an effective address.
    LoadAddr { mem: Mem, addr_width: u8 },
    /// Pop a value and write it to `gpr[reg]`.
    StoreReg { reg: u8, width: u8 },
    /// Pop an address, then a value, and write guest memory.
    StoreMem { size: u8 },
    /// Pop rhs then lhs, push `lhs + rhs` and set flags.
    Add { width: u8 },
    /// Pop rhs then lhs, push `lhs - rhs` and set flags (with borrow).
    Sub { width: u8, borrow: bool },
    /// Pop rhs then lhs, push `lhs & rhs`.
    And { width: u8 },
    /// Pop rhs then lhs, push `lhs | rhs`.
    Or { width: u8 },
    /// Pop rhs then lhs, push `lhs ^ rhs`.
    Xor { width: u8 },
    /// Pop rhs then lhs, set flags from `lhs - rhs`, push nothing.
    Cmp { width: u8 },
    /// Pop rhs then lhs, set flags from `lhs & rhs`, push nothing.
    Test { width: u8 },
    /// Pop one value, increment or decrement it, preserve CF.
    IncDec { width: u8, up: bool },
    /// Pop one value, negate it, push result.
    Neg { width: u8 },
    /// Pop one value, invert it (no flags).
    Not { width: u8 },
    /// Pop count then value, shift and set flags.
    Shift { width: u8, kind: ShiftKind },
    /// Pop one value, push it zero- or sign-extended to `dst_width`.
    Extend {
        src_width: u8,
        dst_width: u8,
        signed: bool,
    },
    /// Push a value onto the guest stack.
    Push { width: u8 },
    /// Pop a value from the guest stack.
    Pop { width: u8 },
    /// Transfer control when `cond` holds (`None` means unconditional).
    Branch { cond: Option<Cond>, target: u64 },
    /// Pop a target from the IR stack, push `return_address` on the guest
    /// stack, and transfer control to the target.
    CallIndirect { width: u8, return_address: u64 },
    /// Pop a return address from the guest stack and transfer control there.
    Ret { width: u8 },
    /// Register-register SIMD operation shared by IR and native paths.
    SimdRegReg { op: crate::SimdOp, dst: u8, src: u8 },
    /// Non-destructive VEX SIMD operation: `dst = op(src1, src2)`.
    ///
    /// `width` is 16 (VEX.128) or 32 (VEX.256). The native backend lowers this
    /// through the same [`crate::SimdOp`] helper as the IR replay path.
    SimdRegReg3 {
        op: crate::SimdOp,
        dst: u8,
        src1: u8,
        src2: u8,
        width: u8,
    },
    /// Non-destructive VEX SIMD op with a guest-memory second source:
    /// `dst = op(src1_reg, mem_src2)`. `mem.size` bytes are read (zero-filled
    /// to 32); `width` is 16 (VEX.128) or 32 (VEX.256). Effective address uses
    /// [`crate::executor::effective_address_raw`], shared with [`IrOp::LoadMem`].
    /// Conversion, scalar-merge and compare semantics match
    /// [`crate::simd::execute_rrr`]; shared execution is
    /// [`crate::simd::execute_mem3`].
    SimdMem3 {
        op: crate::SimdOp,
        dst: u8,
        src1: u8,
        mem: Mem,
        addr_width: u8,
        width: u8,
    },
    /// Non-destructive VEX SIMD op whose memory operand replaces `src1`
    /// (e.g. `VCVTSS2SI*` from memory; full-width `VMOV*` loads).
    /// Shared execution is [`crate::simd::execute_mem1`].
    SimdMem {
        op: crate::SimdOp,
        dst: u8,
        mem: Mem,
        addr_width: u8,
        width: u8,
    },
    /// VEX memory-store form `mem = src`: `mem.size` bytes are written, nothing
    /// is read back. Scalar `VMOVSS`/`VMOVSD` stores write only 4/8 bytes.
    /// Shared execution is [`crate::simd::execute_mem_store`].
    SimdStore { mem: Mem, addr_width: u8, src: u8 },
    /// Stop guest execution.
    Halt,
    /// No operation.
    Nop,
}

/// A cached lowering of one basic block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledBlock {
    /// First guest address of the block.
    pub start: u64,
    /// Address just past the last instruction.
    pub end: u64,
    /// Canonical IR in guest order.
    pub ops: Vec<IrOp>,
    /// FNV-1a checksum of the source bytes.
    pub checksum: u64,
    /// Cache key this block was compiled under.
    pub key: BlockKey,
}

impl CompiledBlock {
    /// Whether this block overlaps `address..address + len`.
    #[must_use]
    pub const fn overlaps_range(&self, address: u64, len: u64) -> bool {
        let block_len = self.end.wrapping_sub(self.start);
        let write_starts_in_block = address.wrapping_sub(self.start) < block_len;
        let block_starts_in_write = self.start.wrapping_sub(address) < len;
        len != 0 && block_len != 0 && (write_starts_in_block || block_starts_in_write)
    }
}

/// The dynamic recompiler and its block cache.
/// Which execution path ran a compiled block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionPath {
    /// The AArch64 backend executed the block.
    Native(NativeOutcome),
    /// The IR interpreter replayed the block.
    Ir { transferred: bool },
    /// A registered host API callback was dispatched by the hybrid executor.
    ApiCallback,
}

/// A host function invoked when guest RIP reaches a callback address.
pub type ApiCallbackFn = dyn Fn(&mut Registers, &mut dyn GuestMemory) -> u64 + Send + Sync;

pub struct Jit {
    /// Decoded blocks, indexed together with [`Self::cache`].
    pub cache: TranslationCache,
    /// Native translations for the supported IR subset.
    pub native: NativeCache,
    callbacks: HashMap<u64, Arc<ApiCallbackFn>>,
    blocks: Vec<CompiledBlock>,
}

impl Jit {
    /// Create a recompiler whose cache holds at most `capacity` blocks.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            cache: TranslationCache::new(capacity),
            native: NativeCache::new(),
            callbacks: HashMap::new(),
            blocks: Vec::new(),
        }
    }

    /// Lower the linear region at `address`, reusing a cached block when the
    /// epoch and checksum still match.
    pub fn compile(
        &mut self,
        address: u64,
        bytes: &[u8],
        mode: GuestArch,
    ) -> Result<&CompiledBlock> {
        if let Some(index) = self.blocks.iter().position(|b| {
            b.start == address && b.key.mode == mode && b.key.epoch == self.cache.current_epoch()
        }) {
            let key = self.blocks[index].key;
            if self.cache.get(key).is_none() {
                self.blocks.remove(index);
            } else {
                let checksum = fnv1a(bytes);
                if self.blocks[index].checksum == checksum {
                    return Ok(&self.blocks[index]);
                }
                self.invalidate_range(address, bytes.len() as u64);
            }
        }

        let key = BlockKey {
            address,
            mode,
            epoch: self.cache.current_epoch(),
        };
        let decoder = Decoder::new(mode);
        let mut ops = Vec::new();
        let mut cursor = 0usize;
        let mut end = address;
        loop {
            if cursor >= bytes.len() || decoder_is_truncated(bytes, cursor) {
                break;
            }
            let insn = decoder.decode(&bytes[cursor..], end)?;
            if insn.address != end {
                return Err(NexError::Decode { address: end });
            }
            lower(&insn, &mut ops)?;
            cursor += insn.length as usize;
            end = insn.next();
            if matches!(
                insn.op,
                Opcode::Jmp | Opcode::Jcc(_) | Opcode::Call | Opcode::Ret | Opcode::Hlt
            ) {
                break;
            }
            if ops.len() > 4096 {
                return Err(NexError::Unsupported("block too large"));
            }
        }
        if ops.is_empty() {
            return Err(NexError::Decode { address });
        }

        let block = CompiledBlock {
            start: address,
            end,
            ops,
            checksum: fnv1a(bytes),
            key,
        };
        self.cache.insert(BasicBlock {
            key,
            end,
            instructions: Vec::new(), // the canonical IR is authoritative here
            checksum: block.checksum,
        });
        self.blocks.push(block);
        Ok(self.blocks.last().expect("just pushed a block"))
    }

    /// Register a host callback at a guest address. The hybrid dispatcher
    /// invokes it before compiling or replaying a block at that address.
    pub fn register_callback(
        &mut self,
        address: u64,
        function: impl Fn(&mut Registers, &mut dyn GuestMemory) -> u64 + Send + Sync + 'static,
    ) {
        self.callbacks.insert(address, Arc::new(function));
    }

    /// Number of registered host callbacks.
    #[must_use]
    pub fn callback_count(&self) -> usize {
        self.callbacks.len()
    }

    /// Emit native code for a compiled block when it lies in the supported
    /// subset. Returns false when the IR interpreter must be used.
    pub fn compile_native(&mut self, block: &CompiledBlock) -> Result<bool> {
        self.native.compile(block)
    }

    /// Execute a block on the native backend when available, otherwise replay
    /// its IR. Both paths update `regs` identically for the supported subset.
    pub fn execute_hybrid<M: GuestMemory>(
        &self,
        block: &CompiledBlock,
        regs: &mut Registers,
        mem: &mut M,
    ) -> Result<ExecutionPath> {
        if let Some(callback) = self.callbacks.get(&regs.rip).cloned() {
            let width = block.key.mode.bytes();
            let sp = regs.read(crate::Gpr::Rsp, width);
            let return_address = if width == 8 {
                read_bytes(mem, sp, 8)?
            } else {
                read_bytes(mem, sp, 4)?
            };
            regs.write(crate::Gpr::Rsp, width, sp.wrapping_add(u64::from(width)));
            let result = callback(regs, mem);
            regs.write(crate::Gpr::Rax, width, result);
            regs.rip = return_address;
            return Ok(ExecutionPath::ApiCallback);
        }
        if self.native.has(block.start) {
            let mut stack = [0u64; NATIVE_STACK_SLOTS];
            let mut bridge = NativeMemoryBridge::new(mem);
            let outcome = self
                .native
                .execute(block.start, regs, &mut stack, &mut bridge)?;
            return Ok(ExecutionPath::Native(outcome));
        }
        let transferred = self.replay(block, regs, mem)?;
        Ok(ExecutionPath::Ir { transferred })
    }

    /// Invalidate compiled blocks and cache entries overlapping one address.
    /// Returns the number of compiled blocks removed.
    pub fn invalidate(&mut self, address: u64) -> usize {
        self.invalidate_range(address, 1)
    }

    /// Invalidate compiled blocks and cache entries overlapping
    /// `address..address + len`. Returns the number of compiled blocks removed.
    pub fn invalidate_range(&mut self, address: u64, len: u64) -> usize {
        let before = self.blocks.len();
        self.blocks
            .retain(|block| !block.overlaps_range(address, len));
        self.cache.invalidate_range(address, len);
        self.native.invalidate_range(address, len);
        before - self.blocks.len()
    }

    /// Replay a compiled block against a register file and guest memory.
    ///
    /// Returns `true` when control was transferred (branch/halt); the caller
    /// should then continue translation at `regs.rip`.
    pub fn replay<M: GuestMemory>(
        &self,
        block: &CompiledBlock,
        regs: &mut Registers,
        mem: &mut M,
    ) -> Result<bool> {
        let mut stack: Vec<u64> = Vec::with_capacity(16);
        macro_rules! pop {
            () => {
                stack
                    .pop()
                    .ok_or_else(|| NexError::Other("IR stack underflow".to_owned()))?
            };
        }
        for op in &block.ops {
            match *op {
                IrOp::LoadReg { reg, width } => stack.push(regs.read(Gpr::from_index(reg), width)),
                IrOp::LoadImm(value) => stack.push(value),
                IrOp::LoadMem { mem: m, addr_width } => {
                    let at = effective_address_raw(
                        regs,
                        idx(m.base),
                        idx(m.index),
                        m.scale,
                        m.disp,
                        addr_width,
                    )?;
                    stack.push(read_bytes(mem, at, m.size)?);
                }
                IrOp::LoadAddr { mem: m, addr_width } => {
                    stack.push(effective_address_raw(
                        regs,
                        idx(m.base),
                        idx(m.index),
                        m.scale,
                        m.disp,
                        addr_width,
                    )?);
                }
                IrOp::StoreReg { reg, width } => {
                    let value = pop!();
                    regs.write(Gpr::from_index(reg), width, value);
                }
                IrOp::StoreMem { size } => {
                    let addr = pop!();
                    let value = pop!();
                    write_bytes(mem, addr, value, size)?;
                }
                IrOp::Add { width } => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(flags::add(regs, a, b, width, false));
                }
                IrOp::Sub { width, borrow } => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(flags::sub(regs, a, b, width, borrow));
                }
                IrOp::And { width } => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(flags::logic(regs, a & b, width));
                }
                IrOp::Or { width } => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(flags::logic(regs, a | b, width));
                }
                IrOp::Xor { width } => {
                    let b = pop!();
                    let a = pop!();
                    stack.push(flags::logic(regs, a ^ b, width));
                }
                IrOp::Cmp { width } => {
                    let b = pop!();
                    let a = pop!();
                    let _ = flags::sub(regs, a, b, width, false);
                }
                IrOp::Test { width } => {
                    let b = pop!();
                    let a = pop!();
                    let _ = flags::logic(regs, a & b, width);
                }
                IrOp::IncDec { width, up } => {
                    let a = pop!();
                    stack.push(flags::inc_dec(regs, a, width, up));
                }
                IrOp::Neg { width } => {
                    let a = pop!();
                    stack.push(flags::neg(regs, a, width));
                }
                IrOp::Not { width } => {
                    let a = pop!();
                    stack.push(!a & flags::mask(width));
                }
                IrOp::Shift { width, kind } => {
                    let count = (pop!() & 0xff) as u32;
                    let value = pop!();
                    stack.push(flags::shift(regs, kind, value, count as u8, width));
                }
                IrOp::Extend {
                    src_width,
                    dst_width,
                    signed,
                } => {
                    let value = pop!() & flags::mask(src_width);
                    let extended = if signed {
                        flags::as_signed(value, src_width) as u64
                    } else {
                        value
                    };
                    stack.push(extended & flags::mask(dst_width));
                }
                IrOp::Push { width } => {
                    let value = pop!();
                    let sp = regs.read(Gpr::Rsp, width).wrapping_sub(u64::from(width));
                    regs.write(Gpr::Rsp, width, sp);
                    write_bytes(mem, sp, value, width)?;
                }
                IrOp::Pop { width } => {
                    let sp = regs.read(Gpr::Rsp, width);
                    let value = read_bytes(mem, sp, width)?;
                    regs.write(Gpr::Rsp, width, sp.wrapping_add(u64::from(width)));
                    stack.push(value);
                }
                IrOp::Branch { cond, target } => {
                    if cond.is_none_or(|c| cond_true(regs, c)) {
                        regs.rip = target;
                        return Ok(true);
                    }
                }
                IrOp::CallIndirect {
                    width,
                    return_address,
                } => {
                    let target = pop!();
                    let sp = regs
                        .read(crate::Gpr::Rsp, width)
                        .wrapping_sub(u64::from(width));
                    regs.write(crate::Gpr::Rsp, width, sp);
                    write_bytes(mem, sp, return_address, width)?;
                    regs.rip = target;
                    return Ok(true);
                }
                IrOp::SimdRegReg { op, dst, src } => {
                    crate::simd::execute_rr(regs, op, dst, src);
                }
                IrOp::SimdRegReg3 {
                    op,
                    dst,
                    src1,
                    src2,
                    width,
                } => {
                    crate::simd::execute_rrr(regs, op, dst, src1, src2, width);
                }
                IrOp::SimdMem3 {
                    op,
                    dst,
                    src1,
                    mem: m,
                    addr_width,
                    width,
                } => {
                    crate::simd::execute_mem3(regs, mem, op, dst, src1, &m, addr_width, width)?;
                }
                IrOp::SimdMem {
                    op,
                    dst,
                    mem: m,
                    addr_width,
                    width,
                } => {
                    crate::simd::execute_mem1(regs, mem, op, dst, &m, addr_width, width)?;
                }
                IrOp::SimdStore {
                    mem: m,
                    addr_width,
                    src,
                } => {
                    crate::simd::execute_mem_store(regs, mem, &m, addr_width, src)?;
                }
                IrOp::Ret { .. } => {
                    let target = pop!();
                    regs.rip = target;
                    return Ok(true);
                }
                IrOp::Halt => {
                    regs.rip = block.end;
                    return Ok(true);
                }
                IrOp::Nop => {}
            }
        }
        regs.rip = block.end;
        Ok(false)
    }

    /// Number of compiled blocks currently memoized.
    #[must_use]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Whether no block has been compiled.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

fn idx(reg: Option<Gpr>) -> u8 {
    reg.map_or(0xff, Gpr::index)
}

fn decoder_is_truncated(bytes: &[u8], cursor: usize) -> bool {
    cursor >= bytes.len() || bytes[cursor] == 0
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn vec_index(op: &Operand) -> Option<u8> {
    match op {
        Operand::Xmm(index) | Operand::Ymm(index) => Some(*index),
        _ => None,
    }
}

/// Lower a VEX-encoded instruction.
///
/// Register-register, register-memory and memory-store forms are all lowered
/// to shared IR ops (no memory-form fallback to the interpreter). Memory
/// operands reuse [`IrOp::SimdMem3`] / [`IrOp::SimdMem`] / [`IrOp::SimdStore`]
/// with effective addresses computed exactly like [`IrOp::LoadMem`]. Only
/// genuinely unsupported opcodes return [`NexError::Unsupported`].
fn lower_vex(insn: &Instruction, ops: &[Operand], out: &mut Vec<IrOp>) -> Result<()> {
    let width = insn.vector_width();
    let addr_width = insn.address_width();
    let vreg = |slot: usize| -> Result<u8> {
        ops.get(slot)
            .copied()
            .and_then(|op| vec_index(&op))
            .ok_or(NexError::Unsupported("AVX vector operand required"))
    };
    let simd = crate::executor::vex_simd_op(insn.op)
        .ok_or(NexError::Unsupported("unsupported VEX opcode"))?;
    // Emit `dst = op(src1, src2)`, choosing register or memory `src2`.
    let push_binary =
        |op: crate::SimdOp, dst: u8, src1: u8, src2: &Operand, out: &mut Vec<IrOp>| -> Result<()> {
            match src2 {
                Operand::Mem(mem) => out.push(IrOp::SimdMem3 {
                    op,
                    dst,
                    src1,
                    mem: *mem,
                    addr_width,
                    width,
                }),
                _ => out.push(IrOp::SimdRegReg3 {
                    op,
                    dst,
                    src1,
                    src2: vec_index(src2).ok_or(NexError::Unsupported("AVX source operand"))?,
                    width,
                }),
            }
            Ok(())
        };
    match insn.op {
        Opcode::Vmovaps | Opcode::Vmovups | Opcode::Vmovdqa | Opcode::Vmovdqu => {
            let dst = ops.first();
            let src = ops.get(1);
            match (dst, src) {
                (Some(Operand::Mem(mem)), Some(src_op)) => {
                    // Memory-store form `mem = src`, `mem.size` bytes written.
                    let src = vec_index(src_op).ok_or(NexError::Unsupported("AVX store source"))?;
                    out.push(IrOp::SimdStore {
                        mem: *mem,
                        addr_width,
                        src,
                    });
                }
                (Some(dst_op), Some(Operand::Mem(mem))) => {
                    // Memory-load form `dst = mem`, full width.
                    let dst =
                        vec_index(dst_op).ok_or(NexError::Unsupported("AVX load destination"))?;
                    out.push(IrOp::SimdMem {
                        op: simd,
                        dst,
                        mem: *mem,
                        addr_width,
                        width,
                    });
                }
                (Some(dst_op), Some(src_op)) => {
                    let dst =
                        vec_index(dst_op).ok_or(NexError::Unsupported("AVX move destination"))?;
                    let src = vec_index(src_op).ok_or(NexError::Unsupported("AVX move source"))?;
                    out.push(IrOp::SimdRegReg3 {
                        op: simd,
                        dst,
                        src1: dst,
                        src2: src,
                        width,
                    });
                }
                _ => return Err(NexError::Unsupported("AVX move operand count")),
            }
        }
        Opcode::Vmovss | Opcode::Vmovsd => {
            if ops.len() >= 3 {
                // Non-destructive merge: low scalar from src2, rest from src1.
                let dst = vreg(0)?;
                let src1 = vreg(1)?;
                let src2 = ops
                    .get(2)
                    .ok_or(NexError::Unsupported("AVX scalar operand count"))?;
                push_binary(simd, dst, src1, src2, out)?;
            } else {
                let dst = ops.first();
                let src = ops.get(1);
                match (dst, src) {
                    (Some(Operand::Mem(mem)), Some(src_op)) => {
                        // Scalar memory store: only `scalar` bytes written.
                        let src = vec_index(src_op)
                            .ok_or(NexError::Unsupported("AVX scalar store source"))?;
                        out.push(IrOp::SimdStore {
                            mem: *mem,
                            addr_width,
                            src,
                        });
                    }
                    (Some(dst_op), Some(Operand::Mem(mem))) => {
                        // Scalar memory load merge: `scalar` bytes from memory,
                        // remaining low-vector bytes from `dst`, upper cleared.
                        let dst = vec_index(dst_op)
                            .ok_or(NexError::Unsupported("AVX scalar load destination"))?;
                        out.push(IrOp::SimdMem3 {
                            op: simd,
                            dst,
                            src1: dst,
                            mem: *mem,
                            addr_width,
                            width,
                        });
                    }
                    (Some(dst_op), Some(src_op)) => {
                        // Register-destination store: two-operand scalar merge.
                        let dst = vec_index(dst_op)
                            .ok_or(NexError::Unsupported("AVX scalar merge destination"))?;
                        let src = vec_index(src_op)
                            .ok_or(NexError::Unsupported("AVX scalar merge source"))?;
                        out.push(IrOp::SimdRegReg3 {
                            op: simd,
                            dst,
                            src1: dst,
                            src2: src,
                            width,
                        });
                    }
                    _ => return Err(NexError::Unsupported("AVX scalar operand count")),
                }
            }
        }
        Opcode::Vcvtsi2ss | Opcode::Vcvtsi2ss64 => {
            let dst = vreg(0)?;
            let src1 = vreg(1)?;
            let src2 = ops
                .get(2)
                .ok_or(NexError::Unsupported("VCVTSI2SS operand count"))?;
            match src2 {
                Operand::Reg(reg) => out.push(IrOp::SimdRegReg3 {
                    op: simd,
                    dst,
                    src1,
                    src2: reg.index(),
                    width,
                }),
                Operand::Mem(mem) => out.push(IrOp::SimdMem3 {
                    op: simd,
                    dst,
                    src1,
                    mem: *mem,
                    addr_width,
                    width,
                }),
                _ => return Err(NexError::Unsupported("VCVTSI2SS integer source")),
            }
        }
        Opcode::Vcvtss2si | Opcode::Vcvtss2si64 => {
            let dst = match ops.first() {
                Some(Operand::Reg(reg)) => reg.index(),
                _ => return Err(NexError::Unsupported("AVX conversion destination")),
            };
            let src1 = ops
                .get(1)
                .ok_or(NexError::Unsupported("VCVTSS2SI operand count"))?;
            match src1 {
                Operand::Mem(mem) => out.push(IrOp::SimdMem {
                    op: simd,
                    dst,
                    mem: *mem,
                    addr_width,
                    width,
                }),
                _ => out.push(IrOp::SimdRegReg3 {
                    op: simd,
                    dst,
                    src1: vec_index(src1).ok_or(NexError::Unsupported("VCVTSS2SI source"))?,
                    src2: 0,
                    width,
                }),
            }
        }
        Opcode::Vucomiss | Opcode::Vcomiss => {
            let src1 = vreg(0)?;
            let src2 = ops
                .get(1)
                .ok_or(NexError::Unsupported("AVX compare operand count"))?;
            // Compares do not write a register; `dst` is unused.
            match src2 {
                Operand::Mem(mem) => out.push(IrOp::SimdMem3 {
                    op: simd,
                    dst: 0,
                    src1,
                    mem: *mem,
                    addr_width,
                    width,
                }),
                _ => out.push(IrOp::SimdRegReg3 {
                    op: simd,
                    dst: 0,
                    src1,
                    src2: vec_index(src2).ok_or(NexError::Unsupported("AVX compare source"))?,
                    width,
                }),
            }
        }
        _ => {
            let dst = vreg(0)?;
            let src1 = vreg(1)?;
            let src2 = ops
                .get(2)
                .ok_or(NexError::Unsupported("AVX operand count"))?;
            push_binary(simd, dst, src1, src2, out)?;
        }
    }
    Ok(())
}

fn lower(insn: &Instruction, out: &mut Vec<IrOp>) -> Result<()> {
    let ops = &insn.operands[..usize::from(insn.operand_count)];
    let width = insn.width;
    let addr_width = insn.address_width();

    // High-byte registers and repeat prefixes need the interpreter's private
    // decode state; do not pretend the canonical IR can represent them.
    if (0..ops.len()).any(|i| insn.high_byte_reg(i).is_some())
        || insn.repeat_prefix()
        || insn.segment_override().is_some()
    {
        return Err(NexError::Unsupported(
            "instruction encoding needs the interpreter",
        ));
    }
    if insn.is_vex() {
        return lower_vex(insn, ops, out);
    }

    let emit_read = |slot: usize, out: &mut Vec<IrOp>| -> Result<()> {
        match &ops[slot] {
            Operand::Reg(reg) => out.push(IrOp::LoadReg {
                reg: reg.index(),
                width,
            }),
            Operand::Xmm(_) | Operand::Ymm(_) => {
                return Err(NexError::Unsupported("SIMD operand needs the interpreter"));
            }
            Operand::Imm(value) => out.push(IrOp::LoadImm(*value)),
            Operand::Mem(mem) => out.push(IrOp::LoadMem {
                mem: *mem,
                addr_width,
            }),
        }
        Ok(())
    };
    let emit_store = |slot: usize, out: &mut Vec<IrOp>| -> Result<()> {
        match &ops[slot] {
            Operand::Reg(reg) => out.push(IrOp::StoreReg {
                reg: reg.index(),
                width,
            }),
            Operand::Mem(mem) => {
                out.push(IrOp::LoadAddr {
                    mem: *mem,
                    addr_width,
                });
                out.push(IrOp::StoreMem { size: mem.size });
            }
            Operand::Xmm(_) | Operand::Ymm(_) => {
                return Err(NexError::Unsupported("SIMD operand needs the interpreter"));
            }
            Operand::Imm(_) => return Err(NexError::Unsupported("immediate destination")),
        }
        Ok(())
    };

    match insn.op {
        Opcode::Nop => out.push(IrOp::Nop),
        Opcode::Hlt => out.push(IrOp::Halt),
        Opcode::Mov => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("mov operand count"));
            }
            emit_read(1, out)?;
            emit_store(0, out)?;
        }
        Opcode::Movzx | Opcode::Movsx => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("extend operand count"));
            }
            let src_width = insn.source_width().max(1);
            emit_read(1, out)?;
            out.push(IrOp::Extend {
                src_width,
                dst_width: width,
                signed: insn.op == Opcode::Movsx,
            });
            emit_store(0, out)?;
        }
        Opcode::Lea => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("lea operand count"));
            }
            match ops[1] {
                Operand::Mem(mem) => {
                    out.push(IrOp::LoadAddr { mem, addr_width });
                    emit_store(0, out)?;
                }
                _ => return Err(NexError::Unsupported("lea source is not memory")),
            }
        }
        Opcode::Add | Opcode::Sub | Opcode::And | Opcode::Or | Opcode::Xor => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("binary operand count"));
            }
            emit_read(0, out)?;
            emit_read(1, out)?;
            match insn.op {
                Opcode::Add => out.push(IrOp::Add { width }),
                Opcode::Sub => out.push(IrOp::Sub {
                    width,
                    borrow: false,
                }),
                Opcode::And => out.push(IrOp::And { width }),
                Opcode::Or => out.push(IrOp::Or { width }),
                Opcode::Xor => out.push(IrOp::Xor { width }),
                _ => unreachable!("matched arm"),
            }
            emit_store(0, out)?;
        }
        Opcode::Cmp | Opcode::Test => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("compare operand count"));
            }
            emit_read(0, out)?;
            emit_read(1, out)?;
            if insn.op == Opcode::Cmp {
                out.push(IrOp::Cmp { width });
            } else {
                out.push(IrOp::Test { width });
            }
        }
        Opcode::Inc | Opcode::Dec => {
            if ops.is_empty() {
                return Err(NexError::Unsupported("inc/dec operand count"));
            }
            emit_read(0, out)?;
            out.push(IrOp::IncDec {
                width,
                up: insn.op == Opcode::Inc,
            });
            emit_store(0, out)?;
        }
        Opcode::Neg | Opcode::Not => {
            if ops.is_empty() {
                return Err(NexError::Unsupported("unary operand count"));
            }
            emit_read(0, out)?;
            if insn.op == Opcode::Neg {
                out.push(IrOp::Neg { width });
            } else {
                out.push(IrOp::Not { width });
            }
            emit_store(0, out)?;
        }
        Opcode::Shl | Opcode::Shr | Opcode::Sar | Opcode::Rol | Opcode::Ror => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("shift operand count"));
            }
            emit_read(0, out)?;
            emit_read(1, out)?;
            let kind = match insn.op {
                Opcode::Shl => ShiftKind::Shl,
                Opcode::Shr => ShiftKind::Shr,
                Opcode::Sar => ShiftKind::Sar,
                Opcode::Rol => ShiftKind::Rol,
                Opcode::Ror => ShiftKind::Ror,
                _ => unreachable!("matched arm"),
            };
            out.push(IrOp::Shift { width, kind });
            emit_store(0, out)?;
        }
        Opcode::Push => {
            if ops.is_empty() {
                return Err(NexError::Unsupported("push operand count"));
            }
            emit_read(0, out)?;
            out.push(IrOp::Push { width });
        }
        Opcode::Pop => {
            if ops.is_empty() {
                return Err(NexError::Unsupported("pop operand count"));
            }
            out.push(IrOp::Pop { width });
            emit_store(0, out)?;
        }
        Opcode::Jmp | Opcode::Jcc(_) => {
            let target = ops
                .first()
                .and_then(|op| match op {
                    Operand::Imm(value) => Some(*value),
                    _ => None,
                })
                .ok_or(NexError::Unsupported("indirect branch"))?;
            let cond = match insn.op {
                Opcode::Jcc(cond) => Some(cond),
                _ => None,
            };
            out.push(IrOp::Branch { cond, target });
        }
        Opcode::Leave => {
            // mov rsp, rbp ; pop rbp
            out.push(IrOp::LoadReg {
                reg: Gpr::Rbp.index(),
                width,
            });
            out.push(IrOp::StoreReg {
                reg: Gpr::Rsp.index(),
                width,
            });
            out.push(IrOp::Pop { width });
            out.push(IrOp::StoreReg {
                reg: Gpr::Rbp.index(),
                width,
            });
        }
        Opcode::Unknown => {
            return Err(NexError::Decode {
                address: insn.address,
            });
        }
        Opcode::X87(_) => {
            return Err(NexError::Unsupported("x87 needs the interpreter"));
        }
        Opcode::Call => match ops.first() {
            Some(Operand::Imm(target)) => {
                out.push(IrOp::LoadImm(insn.next()));
                out.push(IrOp::Push { width });
                out.push(IrOp::Branch {
                    cond: None,
                    target: *target,
                });
            }
            Some(_) => {
                emit_read(0, out)?;
                out.push(IrOp::CallIndirect {
                    width,
                    return_address: insn.next(),
                });
            }
            None => return Err(NexError::Unsupported("call operand count")),
        },
        Opcode::Ret => {
            out.push(IrOp::Pop { width });
            out.push(IrOp::Ret { width });
        }
        Opcode::Movaps
        | Opcode::Movdqa
        | Opcode::Movss
        | Opcode::Movsd
        | Opcode::Punpcklbw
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
        | Opcode::Pshufb
        | Opcode::Psrlw
        | Opcode::Psraw
        | Opcode::Psllw
        | Opcode::Psrld
        | Opcode::Psrad
        | Opcode::Pslld
        | Opcode::Psrlq
        | Opcode::Psllq
        | Opcode::Psrldq
        | Opcode::Pslldq
        | Opcode::Vpmovmskb
        | Opcode::Pcmpeqb
        | Opcode::Pcmpeqw
        | Opcode::Pcmpeqd
        | Opcode::Pmovmskb
        | Opcode::Bsf
        | Opcode::Bsr
        | Opcode::Unpcklps
        | Opcode::Unpckhps
        | Opcode::MovlpsLoad
        | Opcode::MovlpsStore
        | Opcode::Movhlps
        | Opcode::MovhpsLoad
        | Opcode::MovhpsStore
        | Opcode::Movlhps
        | Opcode::Shufps
        | Opcode::Shufpd
        // Batch B SSE/misc ops: interpreter fallback.
        | Opcode::Movmskps
        | Opcode::Movmskpd
        | Opcode::Pextrw
        | Opcode::Pinsrw
        | Opcode::Movsldup
        | Opcode::Movshdup
        | Opcode::Movddup
        | Opcode::Addsubps
        | Opcode::Addsubpd
        | Opcode::Haddps
        | Opcode::Haddpd
        | Opcode::Hsubps
        | Opcode::Hsubpd
        | Opcode::Pshufw
        | Opcode::Pshufhw
        | Opcode::Pshuflw
        | Opcode::Movdq2q
        | Opcode::Movq2dq
        | Opcode::MovqMm
        | Opcode::Ldmxcsr
        | Opcode::Stmxcsr
        | Opcode::Rdtsc
        | Opcode::Rdrand
        | Opcode::Rdseed
        | Opcode::Rcl
        | Opcode::Rcr
        // Batch C SSSE3/SSE4.1 legacy ops: interpreter fallback.
        | Opcode::Phaddw
        | Opcode::Phaddd
        | Opcode::Phsubw
        | Opcode::Phsubd
        | Opcode::Pmaddubsw
        | Opcode::Psignb
        | Opcode::Psignw
        | Opcode::Psignd
        | Opcode::Pmulhrsw
        | Opcode::Pblendvb
        | Opcode::Blendvps
        | Opcode::Blendvpd
        | Opcode::Ptest
        | Opcode::Phminposuw
        | Opcode::Mpsadbw
        | Opcode::Movbe
        | Opcode::Adcx
        | Opcode::Adox
        | Opcode::PmovsxBw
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
        | Opcode::Roundps
        | Opcode::Roundpd
        | Opcode::Roundss
        | Opcode::Roundsd
        | Opcode::Blendps
        | Opcode::Blendpd
        | Opcode::Pblendw
        | Opcode::Palignr
        | Opcode::Pextrb
        | Opcode::Pextrd
        | Opcode::Pextrq
        | Opcode::Pinsrb
        | Opcode::Pinsrd
        | Opcode::Insertps
        | Opcode::Dpps
        | Opcode::Dppd
        // Batch D crypto ops: interpreter fallback.
        | Opcode::Aesenc
        | Opcode::Aesenclast
        | Opcode::Aesdec
        | Opcode::Aesdeclast
        | Opcode::Aesimc
        | Opcode::Aeskeygenassist
        | Opcode::Pclmulqdq
        // Batch E VEX broadcast/permute/compare ops: interpreter fallback.
        | Opcode::VbroadcastSs
        | Opcode::VbroadcastSd
        | Opcode::VbroadcastF128
        | Opcode::VpbroadcastB
        | Opcode::VpbroadcastW
        | Opcode::VpbroadcastD
        | Opcode::VpbroadcastQ
        | Opcode::Vperm2i128
        | Opcode::Vperm2f128
        | Opcode::Vucomisd
        | Opcode::Vcomisd
        // Batch F BMI/FMA/permute + legacy leftovers: interpreter fallback.
        | Opcode::Bextr
        | Opcode::Bzhi
        | Opcode::Blsi
        | Opcode::Blsmsk
        | Opcode::Blsr
        | Opcode::Mulx
        | Opcode::Shlx
        | Opcode::Shrx
        | Opcode::Sarx
        | Opcode::Rorx
        | Opcode::Pdep
        | Opcode::Pext
        | Opcode::Lzcnt
        | Opcode::Fmadd132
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
        | Opcode::Vpermps
        | Opcode::Vpermpd
        | Opcode::Vpermq
        | Opcode::VpermpdImm
        | Opcode::Pusha
        | Opcode::Popa
        | Opcode::Daa
        | Opcode::Das
        | Opcode::Aaa
        | Opcode::Aas
        | Opcode::PortIo
        | Opcode::Syscall
        | Opcode::Rdmsr
        | Opcode::Wrmsr
        | Opcode::Rdpmc
        | Opcode::PushSeg(_)
        | Opcode::PopSeg(_)
        | Opcode::MovFromCr(_)
        | Opcode::MovToCr(_)
        | Opcode::MovFromDr(_)
        | Opcode::MovToDr(_)
        | Opcode::Fxsave
        | Opcode::Fxrstr
        | Opcode::Xsave
        | Opcode::Xrstor
        | Opcode::Xsaveopt
        | Opcode::Clflush
        | Opcode::FarLoad(_)
        | Opcode::Clts
        | Opcode::Maskmovq
        | Opcode::Maskmovdqu
        | Opcode::Crc32
        | Opcode::Crc32B
        // Batch G1 leftovers: interpreter fallback.
        | Opcode::Andn
        | Opcode::Unpcklpd
        | Opcode::Unpckhpd
        | Opcode::Cvtpi2ps
        | Opcode::Cvtpi2pd
        | Opcode::Cvttps2dq
        | Opcode::Vtestps
        | Opcode::Vtestpd
        | Opcode::Vpermilps
        | Opcode::Vpermilpd
        | Opcode::VpermilpsImm
        | Opcode::VpermilpdImm
        | Opcode::Vpblendd
        | Opcode::Pinsrq
        | Opcode::PextrwImm
        | Opcode::Bound
        | Opcode::Arpl
        | Opcode::Sldt
        | Opcode::Str
        | Opcode::Sgdt
        | Opcode::Sidt
        | Opcode::Smsw
        | Opcode::Lar
        | Opcode::Lsl
        | Opcode::FaultTrap
        // Batch G2 SHA/SSE4.2-string/3DNow: interpreter fallback.
        | Opcode::Sha1rnds4
        | Opcode::Sha1nexte
        | Opcode::Sha1msg1
        | Opcode::Sha1msg2
        | Opcode::Sha256rnds2
        | Opcode::Sha256msg1
        | Opcode::Sha256msg2
        | Opcode::Pcmpestrm
        | Opcode::Pcmpestri
        | Opcode::Pcmpistrm
        | Opcode::Pcmpistri
        | Opcode::Pfadd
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
        | Opcode::Pmulhrw
        // Batch G3 EVEX-only forms: interpreter fallback.
        | Opcode::Vpternlogd
        | Opcode::Vshufx
        | Opcode::VbroadcastI32x4
        | Opcode::VbroadcastI64x2
        // Batch G5 leftovers: interpreter fallback.
        | Opcode::Vpsrlv
        | Opcode::Vpsllv
        | Opcode::VmaskmovLoad
        | Opcode::VmaskmovStore
        | Opcode::Sqrtps
        | Opcode::Sqrtpd
        | Opcode::Rsqrtps
        | Opcode::Rcpps
        | Opcode::Rsqrtss
        | Opcode::Rcpss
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
        | Opcode::Cvtpd2dq
        | Opcode::Pcmpeqq
        | Opcode::Pcmpgtq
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
        | Opcode::Pmaxud
        | Opcode::Tzcnt
        | Opcode::Vpunpcklqdq
        | Opcode::Vpunpckhqdq
        | Opcode::Vpshufb
        | Opcode::Vpcmpeqq
        | Opcode::Vpcmpgtq
        | Opcode::Addsd
        | Opcode::Subsd
        | Opcode::Mulsd
        | Opcode::Divsd
        | Opcode::Minsd
        | Opcode::Maxsd
        | Opcode::Sqrtsd
        | Opcode::Minss
        | Opcode::Maxss
        | Opcode::Cvtsd2ss
        | Opcode::Cvtss2sd
        | Opcode::Cvtsi2sd
        | Opcode::Cvttss2si
        | Opcode::Cvtsd2si
        | Opcode::Cvttsd2si
        | Opcode::Ucomisd
        | Opcode::Comisd
        | Opcode::Paddb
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
        | Opcode::Pmuludq
        | Opcode::Cvttpd2dq
        | Opcode::Cvtdq2pd
        | Opcode::Cmpps
        | Opcode::Cmppd
        | Opcode::Cmpss
        | Opcode::Cmpsd
        | Opcode::Cmpxchg16b
        | Opcode::Pushf
        | Opcode::Popf
        | Opcode::Fninit
        | Opcode::Bswap
        | Opcode::Pxor
        | Opcode::Por
        | Opcode::Pand
        | Opcode::Paddd
        | Opcode::Psubd
        | Opcode::Addss
        | Opcode::Subss
        | Opcode::Mulss
        | Opcode::Divss
        | Opcode::Sqrtss
        | Opcode::Ucomiss => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("SIMD operand count"));
            }
            let (dst, src) = match (&ops[0], &ops[1]) {
                (Operand::Xmm(dst), Operand::Xmm(src)) => (*dst, *src),
                _ => {
                    return Err(NexError::Unsupported(
                        "SIMD memory operand needs the interpreter",
                    ));
                }
            };
            let op = match insn.op {
                Opcode::Movaps | Opcode::Movdqa | Opcode::Movss | Opcode::Movsd => {
                    crate::SimdOp::Move
                }
                Opcode::Pxor => crate::SimdOp::Pxor,
                Opcode::Por => crate::SimdOp::Por,
                Opcode::Pand => crate::SimdOp::Pand,
                Opcode::Paddd => crate::SimdOp::Paddd,
                Opcode::Psubd => crate::SimdOp::Psubd,
                Opcode::Addss => crate::SimdOp::Addss,
                Opcode::Subss => crate::SimdOp::Subss,
                Opcode::Mulss => crate::SimdOp::Mulss,
                Opcode::Divss => crate::SimdOp::Divss,
                Opcode::Sqrtss => crate::SimdOp::Sqrtss,
                _ => crate::SimdOp::Ucomiss,
            };
            out.push(IrOp::SimdRegReg { op, dst, src });
        }
        Opcode::Cvtsi2ss => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("cvtsi2ss operand count"));
            }
            match (&ops[0], &ops[1]) {
                (Operand::Xmm(dst), Operand::Reg(src)) => out.push(IrOp::SimdRegReg {
                    op: crate::SimdOp::Cvtsi2ss,
                    dst: *dst,
                    src: src.index(),
                }),
                _ => return Err(NexError::Unsupported("cvtsi2ss memory operand")),
            }
        }
        Opcode::Cvtss2si => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("cvtss2si operand count"));
            }
            match (&ops[0], &ops[1]) {
                (Operand::Reg(dst), Operand::Xmm(src)) => out.push(IrOp::SimdRegReg {
                    op: crate::SimdOp::Cvtss2si,
                    dst: dst.index(),
                    src: *src,
                }),
                _ => return Err(NexError::Unsupported("cvtss2si memory operand")),
            }
        }
        Opcode::Movd => {
            if ops.len() < 2 {
                return Err(NexError::Unsupported("movd operand count"));
            }
            match (&ops[0], &ops[1]) {
                (Operand::Xmm(dst), Operand::Reg(src)) => out.push(IrOp::SimdRegReg {
                    op: crate::SimdOp::MovFromGpr,
                    dst: *dst,
                    src: src.index(),
                }),
                (Operand::Reg(dst), Operand::Xmm(src)) => out.push(IrOp::SimdRegReg {
                    op: crate::SimdOp::MovToGpr,
                    dst: dst.index(),
                    src: *src,
                }),
                _ => return Err(NexError::Unsupported("movd memory operand")),
            }
        }
        Opcode::Adc
        | Opcode::Sbb
        | Opcode::Mul
        | Opcode::Imul
        | Opcode::Div
        | Opcode::Idiv
        | Opcode::Xchg
        | Opcode::Cmpxchg
        | Opcode::Xadd
        | Opcode::Cdq
        | Opcode::Bt
        | Opcode::Bts
        | Opcode::Btr
        | Opcode::Btc
        | Opcode::Cpuid
        | Opcode::Xgetbv
        | Opcode::Rdtscp
        | Opcode::Cwde
        | Opcode::Setcc(_)
        | Opcode::Cmovcc(_)
        | Opcode::RepMovsb
        | Opcode::Stos
        | Opcode::Lods
        | Opcode::Cmps
        | Opcode::Scas
        | Opcode::Std
        | Opcode::Cld
        // Interpreter-only legacy control/flag ops (Batch: int3/ud2/shld/
        // shrd/popcnt/loop/enter/retf/iret/lahf/sahf/aam/aad/xlatb...).
        // The JIT falls back to the interpreter for these, which executes
        // them with full semantics (including trap exceptions).
        | Opcode::Int3
        | Opcode::Ud2
        | Opcode::Wait
        | Opcode::Emms
        | Opcode::Lahf
        | Opcode::Sahf
        | Opcode::Clc
        | Opcode::Stc
        | Opcode::Cmc
        | Opcode::Loop
        | Opcode::Loope
        | Opcode::Loopne
        | Opcode::Jrcxz
        | Opcode::Enter
        | Opcode::Retf
        | Opcode::Iret
        | Opcode::Int
        | Opcode::Into
        | Opcode::Xlatb
        | Opcode::Aam
        | Opcode::Aad
        | Opcode::Salc
        | Opcode::Shld
        | Opcode::Shrd
        | Opcode::Popcnt => {
            return Err(NexError::Unsupported("instruction needs the interpreter"));
        }
        // VEX instructions are handled by `lower_vex` above; reaching this arm
        // means an unsupported AVX encoding must stay on the interpreter.
        Opcode::Vinsertf128
        | Opcode::Vextractf128
        | Opcode::Vzeroupper
        | Opcode::Vmovaps
        | Opcode::Vmovups
        | Opcode::Vmovdqa
        | Opcode::Vmovdqu
        | Opcode::Vmovss
        | Opcode::Vmovsd
        | Opcode::Vpxor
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
        | Opcode::Vcvtsi2ss
        | Opcode::Vcvtsi2ss64
        | Opcode::Vcvtss2si
        | Opcode::Vcvtss2si64
        | Opcode::Vucomiss
        | Opcode::Vcomiss
        | Opcode::Vpcmpeqb
        | Opcode::Vpcmpeqw
        | Opcode::Vpcmpeqd => {
            return Err(NexError::Unsupported(
                "AVX instruction needs the interpreter",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    fn region(code: &[u8]) -> (Jit, FlatMemory, u64) {
        let mut mem = FlatMemory::new(0x1000, code.len() + 64);
        mem.as_mut_slice()[..code.len()].copy_from_slice(code);
        (Jit::new(8), mem, 0x1000)
    }

    #[test]
    fn lowers_arithmetic_and_replays_like_the_interpreter() {
        // mov eax, 7 ; add eax, 5 ; sub eax, 2 ; hlt
        let code = [0xb8, 7, 0, 0, 0, 0x05, 5, 0, 0, 0, 0x2d, 2, 0, 0, 0, 0xf4];
        let (mut jit, mut memory, base) = region(&code);
        let block = jit.compile(base, &code, GuestArch::X86).unwrap().clone();
        assert!(block.ops.iter().any(|op| matches!(op, IrOp::Add { .. })));
        assert!(block.ops.last().is_some_and(|op| matches!(op, IrOp::Halt)));

        let mut regs = Registers::new(GuestArch::X86);
        regs.rip = base;
        let stopped = jit.replay(&block, &mut regs, &mut memory).unwrap();
        assert!(stopped);
        assert_eq!(regs.read(Gpr::Rax, 4), 10);

        // Second lookup is served by the translation cache.
        let again = jit.compile(base, &code, GuestArch::X86).unwrap();
        assert_eq!(again, &block);
        assert!(jit.cache.stats().hits >= 1);
    }

    #[test]
    fn api_callback_is_dispatched_by_hybrid_executor() {
        let code = [0xb8, 1, 0, 0, 0, 0xf4];
        let (mut jit, mut memory, base) = region(&code);
        let block = jit.compile(base, &code, GuestArch::X86).unwrap().clone();
        jit.register_callback(base, |_regs, _mem| 99);

        let mut regs = Registers::new(GuestArch::X86);
        regs.rip = base;
        regs.write(Gpr::Rsp, 4, 0x1020);
        memory.write_u32(0x1020, 0xabcd).unwrap();
        let path = jit.execute_hybrid(&block, &mut regs, &mut memory).unwrap();
        assert_eq!(path, ExecutionPath::ApiCallback);
        assert_eq!(regs.read(Gpr::Rax, 4), 99);
        assert_eq!(regs.rip, 0xabcd);
        assert_eq!(jit.callback_count(), 1);
    }

    #[test]
    fn rejects_unsupported_encodings_instead_of_guessing() {
        let code = [0xf7, 0xe8]; // imul eax
        let (mut jit, _mem, base) = region(&code);
        assert!(matches!(
            jit.compile(base, &code, GuestArch::X86),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn invalidates_overlapping_compiled_blocks() {
        let code = [0x90, 0x90, 0xf4];
        let (mut jit, _mem, base) = region(&code);
        jit.compile(base, &code, GuestArch::X86).unwrap();
        jit.compile(base + 1, &code[1..], GuestArch::X86).unwrap();
        assert_eq!(jit.len(), 2);

        assert_eq!(jit.invalidate(base + 1), 2);
        assert_eq!(jit.len(), 0);
        assert_eq!(jit.cache.stats().entries, 0);
    }

    #[test]
    fn external_cache_invalidation_forces_recompilation() {
        let code = [0xb8, 1, 0, 0, 0, 0xf4];
        let (mut jit, _mem, base) = region(&code);
        jit.compile(base, &code, GuestArch::X86).unwrap();
        assert_eq!(jit.cache.invalidate(base), 1);

        let rebuilt = jit.compile(base, &code, GuestArch::X86).unwrap();
        assert_eq!(rebuilt.start, base);
        assert_eq!(jit.len(), 1);
        assert_eq!(jit.cache.stats().entries, 1);
    }

    #[test]
    fn invalidates_on_checksum_change() {
        let code = [0xb8, 1, 0, 0, 0, 0xf4];
        let (mut jit, _mem, base) = region(&code);
        jit.compile(base, &code, GuestArch::X86).unwrap();
        let mut changed = code;
        changed[1] = 9;
        let rebuilt = jit.compile(base, &changed, GuestArch::X86).unwrap();
        assert_ne!(rebuilt.checksum, fnv1a(&code));
        assert_eq!(jit.len(), 1);
    }

    #[test]
    fn lowers_vex_three_operand_ops_and_replays_like_the_interpreter() {
        use crate::Executor;
        // vaddps xmm0, xmm1, xmm2 ; hlt
        let code = [0xc5, 0xf0, 0x58, 0xc2, 0xf4];
        let (mut jit, mut memory, base) = region(&code);
        let block = jit.compile(base, &code, GuestArch::X64).unwrap().clone();
        assert!(
            block
                .ops
                .iter()
                .any(|op| matches!(op, IrOp::SimdRegReg3 { width: 16, .. }))
        );

        let f32_bits = |v: f32| v.to_bits();
        let setup = |regs: &mut Registers| {
            regs.set_xmm(
                1,
                u128::from(f32_bits(1.0)) | (u128::from(f32_bits(2.0)) << 32),
            );
            regs.set_xmm(
                2,
                u128::from(f32_bits(10.0)) | (u128::from(f32_bits(20.0)) << 32),
            );
            regs.ymm_upper[0].fill(0xaa);
        };

        let mut ir_regs = Registers::new(GuestArch::X64);
        ir_regs.rip = base;
        setup(&mut ir_regs);
        assert!(jit.replay(&block, &mut ir_regs, &mut memory).unwrap());

        let mut image = vec![0u8; 0x2000];
        image[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        let mut interpreter = Executor::new(
            GuestArch::X64,
            nexarch_common::FlatMemory::from_bytes(0, image),
        );
        interpreter.regs.rip = base;
        setup(&mut interpreter.regs);
        interpreter.run(8).unwrap();

        assert_eq!(ir_regs.xmm, interpreter.regs.xmm);
        assert_eq!(ir_regs.ymm_upper, interpreter.regs.ymm_upper);
        assert_eq!(
            ir_regs.xmm(0),
            u128::from(f32_bits(11.0)) | (u128::from(f32_bits(22.0)) << 32)
        );
        assert_eq!(ir_regs.ymm_upper[0], [0u8; 16]);
    }

    #[test]
    fn vex_memory_forms_lower_without_interpreter_fallback() {
        // vmovss xmm0, [rbx+0x10] ; hlt
        let code = [0xc5, 0xfa, 0x10, 0x43, 0x10, 0xf4];
        let (mut jit, _mem, base) = region(&code);
        let block = jit.compile(base, &code, GuestArch::X64).unwrap();
        assert!(
            block
                .ops
                .iter()
                .any(|op| matches!(op, IrOp::SimdMem3 { .. }))
        );
        assert!(
            !block
                .ops
                .iter()
                .any(|op| matches!(op, IrOp::SimdRegReg3 { .. }))
        );
    }
}
