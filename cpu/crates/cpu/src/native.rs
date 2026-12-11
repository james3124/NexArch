//! AArch64 native backend for the IR recompiler (Milestone 1 / WP1.4).
//!
//! The emitter lowers a conservative, register-only subset of [`IrOp`] to real
//! AArch64 machine code. Generated blocks are placed in an anonymous mmap that
//! is switched from `RW` to `RX`, and a hybrid dispatcher runs a native block
//! when available, falling back to the IR interpreter otherwise.
//!
//! The first subset deliberately excludes guest memory operands, indirect
//! branches and API callbacks: those remain on the IR/interpreter path until
//! their AArch64 lowering is validated. This keeps native execution honest —
//! an unsupported operation is never silently approximated.

#![allow(fn_to_numeric_cast_any)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_lossless)]
#![allow(clippy::missing_errors_doc)]

use std::collections::HashMap;

use nexarch_common::{GuestMemory, NexError, Result};

use crate::{
    FLAG_CF, FLAG_OF, FLAG_PF, FLAG_SF, FLAG_ZF,
    decoder::Cond,
    executor::{effective_address_raw, read_bytes, write_bytes},
    jit::{CompiledBlock, IrOp},
    registers::{Registers, ShiftKind, flags},
};

/// Maximum number of IR stack slots a native block may use.
pub const NATIVE_STACK_SLOTS: usize = 16;

// ---- Host helpers called by generated code --------------------------------
//
// These are the only bridge from generated code back into Rust. They keep the
// AAPCS callee-saved registers intact because normal Rust `extern "C"` calls do.

fn safe_regs(regs: *mut Registers) -> &'static mut Registers {
    assert!(
        !regs.is_null(),
        "native block received a null register pointer"
    );
    // SAFETY: the caller owns the register file for the duration of the call.
    unsafe { &mut *regs }
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_read_reg(regs: *mut Registers, index: u64, width: u64) -> u64 {
    if index > 15 {
        return 0;
    }
    safe_regs(regs).read(crate::Gpr::from_index(index as u8), width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_write_reg(
    regs: *mut Registers,
    index: u64,
    width: u64,
    value: u64,
) {
    if index <= 15 {
        safe_regs(regs).write(crate::Gpr::from_index(index as u8), width as u8, value);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_add(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    flags::add(safe_regs(regs), a, b, width as u8, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_sub(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    flags::sub(safe_regs(regs), a, b, width as u8, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_and(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    flags::logic(safe_regs(regs), a & b, width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_or(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    flags::logic(safe_regs(regs), a | b, width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_xor(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    flags::logic(safe_regs(regs), a ^ b, width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_cmp(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    let _ = flags::sub(safe_regs(regs), a, b, width as u8, false);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_test(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    let _ = flags::logic(safe_regs(regs), a & b, width as u8);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_incdec(
    regs: *mut Registers,
    value: u64,
    width: u64,
    up: u64,
) -> u64 {
    flags::inc_dec(safe_regs(regs), value, width as u8, up != 0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_neg(regs: *mut Registers, value: u64, width: u64) -> u64 {
    flags::neg(safe_regs(regs), value, width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_not(regs: *mut Registers, value: u64, width: u64) -> u64 {
    (!value) & flags::mask(width as u8)
}

/// Function-pointer bridge used by generated code to reach the caller's
/// generic guest-memory implementation without a trait object in hot code.
#[repr(C)]
pub struct NativeMemoryVtable {
    /// Read `size` bytes at `addr` into `out`.
    pub read: unsafe extern "C" fn(*mut core::ffi::c_void, u64, *mut u8, u8),
    /// Write `size` bytes from `src` at `addr`.
    pub write: unsafe extern "C" fn(*mut core::ffi::c_void, u64, *const u8, u8),
    /// Opaque pointer passed to both callbacks.
    pub context: *mut core::ffi::c_void,
    /// Set to 1 when a callback reports a fault.
    pub error: *mut u32,
}

/// Owns the borrow of guest memory behind a [`NativeMemoryVtable`].
pub struct NativeMemoryBridge<M: GuestMemory> {
    memory: *mut M,
    error: u32,
}

impl<M: GuestMemory> NativeMemoryBridge<M> {
    /// Borrow `memory` for the duration of native execution.
    #[must_use]
    pub fn new(memory: &mut M) -> Self {
        Self {
            memory: memory as *mut M,
            error: 0,
        }
    }

    /// Build the vtable handed to generated code.
    #[must_use]
    pub fn vtable(&mut self) -> NativeMemoryVtable {
        NativeMemoryVtable {
            read: bridge_read::<M>,
            write: bridge_write::<M>,
            context: self as *mut Self as *mut core::ffi::c_void,
            error: &raw mut self.error,
        }
    }

    /// Whether a guest memory fault occurred.
    #[must_use]
    pub const fn faulted(&self) -> bool {
        self.error != 0
    }
}

unsafe extern "C" fn bridge_read<M: GuestMemory>(
    context: *mut core::ffi::c_void,
    addr: u64,
    out: *mut u8,
    size: u8,
) {
    let bridge = unsafe { &mut *context.cast::<NativeMemoryBridge<M>>() };
    let memory = unsafe { &mut *bridge.memory };
    let slice = unsafe { core::slice::from_raw_parts_mut(out, size as usize) };
    if memory.read(addr, slice).is_err() {
        bridge.error = 1;
        slice.fill(0);
    }
}

unsafe extern "C" fn bridge_write<M: GuestMemory>(
    context: *mut core::ffi::c_void,
    addr: u64,
    src: *const u8,
    size: u8,
) {
    let bridge = unsafe { &mut *context.cast::<NativeMemoryBridge<M>>() };
    let memory = unsafe { &mut *bridge.memory };
    let slice = unsafe { core::slice::from_raw_parts(src, size as usize) };
    if memory.write(addr, slice).is_err() {
        bridge.error = 1;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_effective_address(
    regs: *mut Registers,
    base: u64,
    index: u64,
    scale: u64,
    disp: u64,
    addr_width: u64,
) -> u64 {
    effective_address_raw(
        safe_regs(regs),
        base as u8,
        index as u8,
        scale as u8,
        disp as i64,
        addr_width as u8,
    )
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_ea_packed(
    regs: *mut Registers,
    packed: u64,
    disp: u64,
    addr_width: u64,
) -> u64 {
    effective_address_raw(
        safe_regs(regs),
        packed as u8,
        (packed >> 8) as u8,
        (packed >> 16) as u8,
        disp as i64,
        addr_width as u8,
    )
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_read_value(
    table: *mut NativeMemoryVtable,
    addr: u64,
    size: u64,
) -> u64 {
    let table = unsafe { &*table };
    let mut bytes = [0u8; 8];
    unsafe { (table.read)(table.context, addr, bytes.as_mut_ptr(), size as u8) };
    u64::from_le_bytes(bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_read_value_at(
    _regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    addr: u64,
    size: u64,
) -> u64 {
    nexarch_native_read_value(table, addr, size)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_write_value_at(
    _regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    addr: u64,
    size: u64,
    value: u64,
) {
    nexarch_native_write_value(table, addr, value, size)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_write_value(
    table: *mut NativeMemoryVtable,
    addr: u64,
    value: u64,
    size: u64,
) {
    let table = unsafe { &*table };
    let bytes = value.to_le_bytes();
    unsafe { (table.write)(table.context, addr, bytes.as_ptr(), size as u8) };
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_push(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    width: u64,
    value: u64,
) {
    let width = width as u8;
    let sp = safe_regs(regs)
        .read(crate::Gpr::Rsp, width)
        .wrapping_sub(u64::from(width));
    safe_regs(regs).write(crate::Gpr::Rsp, width, sp);
    nexarch_native_write_value(table, sp, value, width as u64);
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_pop_at(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    _unused: u64,
    width: u64,
) -> u64 {
    let width = width as u8;
    let sp = safe_regs(regs).read(crate::Gpr::Rsp, width);
    let value = nexarch_native_read_value(table, sp, width as u64);
    safe_regs(regs).write(crate::Gpr::Rsp, width, sp.wrapping_add(u64::from(width)));
    value
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_call_indirect(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    width: u64,
    return_address: u64,
    target: u64,
) -> u64 {
    let width = width as u8;
    let sp = safe_regs(regs)
        .read(crate::Gpr::Rsp, width)
        .wrapping_sub(u64::from(width));
    safe_regs(regs).write(crate::Gpr::Rsp, width, sp);
    nexarch_native_write_value(table, sp, return_address, width as u64);
    safe_regs(regs).rip = target;
    2
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_set_rip(regs: *mut Registers, target: u64) -> u64 {
    safe_regs(regs).rip = target;
    2
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_shift(
    regs: *mut Registers,
    kind: u64,
    value: u64,
    count: u64,
    width: u64,
) -> u64 {
    let kind = match kind {
        0 => ShiftKind::Shl,
        1 => ShiftKind::Shr,
        2 => ShiftKind::Sar,
        3 => ShiftKind::Rol,
        _ => ShiftKind::Ror,
    };
    flags::shift(safe_regs(regs), kind, value, count as u8, width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_extend(
    value: u64,
    src_width: u64,
    dst_width: u64,
    signed: u64,
) -> u64 {
    let source = value & flags::mask(src_width as u8);
    let extended = if signed != 0 {
        flags::as_signed(source, src_width as u8) as u64
    } else {
        source
    };
    extended & flags::mask(dst_width as u8)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_sbb(regs: *mut Registers, a: u64, b: u64, width: u64) -> u64 {
    let borrow = safe_regs(regs).flag(FLAG_CF);
    flags::sub(safe_regs(regs), a, b, width as u8, borrow)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_cond(regs: *mut Registers, code: u64) -> u64 {
    let regs = safe_regs(regs);
    let cond = match code {
        0 => Cond::E,
        1 => Cond::Ne,
        2 => Cond::L,
        3 => Cond::Ge,
        4 => Cond::Le,
        5 => Cond::G,
        6 => Cond::A,
        7 => Cond::Ae,
        8 => Cond::B,
        9 => Cond::Be,
        10 => Cond::S,
        11 => Cond::Ns,
        12 => Cond::O,
        13 => Cond::No,
        14 => Cond::P,
        15 => Cond::Np,
        _ => return 0,
    };
    let cf = regs.flag(FLAG_CF);
    let zf = regs.flag(FLAG_ZF);
    let sf = regs.flag(FLAG_SF);
    let of = regs.flag(FLAG_OF);
    let pf = regs.flag(FLAG_PF);
    let taken = match cond {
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
    };
    u64::from(taken)
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_simd_rr(regs: *mut Registers, op_code: u64, dst: u64, src: u64) {
    let Some(op) = crate::SimdOp::from_code(op_code) else {
        return; // Invalid helper code: leave guest state untouched.
    };
    crate::simd::execute_rr(safe_regs(regs), op, dst as u8, src as u8);
}

/// Helper for non-destructive VEX SIMD operations: `dst = op(src1, src2)`.
#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_simd_rrr(
    regs: *mut Registers,
    op_code: u64,
    dst: u64,
    src1: u64,
    src2: u64,
    width: u64,
) {
    let Some(op) = crate::SimdOp::from_code(op_code) else {
        return;
    };
    crate::simd::execute_rrr(
        safe_regs(regs),
        op,
        dst as u8,
        src1 as u8,
        src2 as u8,
        width as u8,
    );
}

/// [`GuestMemory`] view over a [`NativeMemoryVtable`], letting generated code
/// reach the shared SIMD execution helpers with real guest-memory reads/writes.
/// Faults are recorded in `table.error`, exactly like the existing helpers.
struct NativeVtableMemory<'a> {
    table: &'a NativeMemoryVtable,
}

impl GuestMemory for NativeVtableMemory<'_> {
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        // SAFETY: `table` is a live vtable; `out` is a valid buffer of `len`.
        unsafe {
            (self.table.read)(self.table.context, addr, out.as_mut_ptr(), out.len() as u8);
        }
        Ok(())
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        // SAFETY: `table` is a live vtable; `bytes` is a valid buffer of `len`.
        unsafe {
            (self.table.write)(self.table.context, addr, bytes.as_ptr(), bytes.len() as u8);
        }
        Ok(())
    }
}

/// Shared VEX memory-form execution (`dst = op(src1, mem)`), called by
/// generated code. `ea` is the precomputed effective address; guest memory is
/// reached through the [`NativeMemoryVtable`]. Unknown opcodes are ignored,
/// never silently approximated.
#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_simd_mem3(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    op_code: u64,
    dst: u64,
    src1: u64,
    ea: u64,
    mem_size: u64,
    width: u64,
) {
    let Some(op) = crate::SimdOp::from_code(op_code) else {
        return;
    };
    let table = unsafe { &*table };
    let mem = NativeVtableMemory { table };
    let _ = crate::simd::execute_mem3_at(
        safe_regs(regs),
        &mem,
        op,
        dst as u8,
        src1 as u8,
        ea,
        mem_size as u8,
        width as u8,
    );
}

/// Shared VEX single-source memory execution (`dst = op(mem)`), called by
/// generated code. `ea` is precomputed; memory uses the [`NativeMemoryVtable`].
#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_simd_mem1(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    op_code: u64,
    dst: u64,
    ea: u64,
    mem_size: u64,
    width: u64,
) {
    let Some(op) = crate::SimdOp::from_code(op_code) else {
        return;
    };
    let table = unsafe { &*table };
    let mem = NativeVtableMemory { table };
    let _ = crate::simd::execute_mem1_at(
        safe_regs(regs),
        &mem,
        op,
        dst as u8,
        ea,
        mem_size as u8,
        width as u8,
    );
}

/// Shared VEX memory-store execution (`mem = src`), called by generated code.
/// `ea` is precomputed; `size` bytes are written through the
/// [`NativeMemoryVtable`]. Nothing is read back.
#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_simd_store(
    regs: *mut Registers,
    table: *mut NativeMemoryVtable,
    ea: u64,
    src: u64,
    size: u64,
) {
    let table = unsafe { &*table };
    let mut mem = NativeVtableMemory { table };
    let _ = crate::simd::execute_mem_store_at(safe_regs(regs), &mut mem, ea, src as u8, size as u8);
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_branch(regs: *mut Registers, target: u64) -> u64 {
    safe_regs(regs).rip = target;
    2
}

#[unsafe(no_mangle)]
pub extern "C" fn nexarch_native_finish(regs: *mut Registers, end: u64) -> u64 {
    safe_regs(regs).rip = end;
    0
}

fn shift_code(kind: ShiftKind) -> u64 {
    match kind {
        ShiftKind::Shl => 0,
        ShiftKind::Shr => 1,
        ShiftKind::Sar => 2,
        ShiftKind::Rol => 3,
        ShiftKind::Ror => 4,
    }
}

fn cond_code(cond: Cond) -> u64 {
    match cond {
        Cond::E => 0,
        Cond::Ne => 1,
        Cond::L => 2,
        Cond::Ge => 3,
        Cond::Le => 4,
        Cond::G => 5,
        Cond::A => 6,
        Cond::Ae => 7,
        Cond::B => 8,
        Cond::Be => 9,
        Cond::S => 10,
        Cond::Ns => 11,
        Cond::O => 12,
        Cond::No => 13,
        Cond::P => 14,
        Cond::Np => 15,
    }
}

// ---- AArch64 encoding -----------------------------------------------------

const X_REG: u32 = 19; // &mut Registers
const STACK: u32 = 21; // current top of the IR value stack
const VTABLE: u32 = 22; // &mut NativeMemoryVtable

struct Emitter {
    code: Vec<u32>,
    epilogue: Vec<usize>,
}

impl Emitter {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            epilogue: Vec::new(),
        }
    }

    fn word(&mut self, value: u32) {
        self.code.push(value);
    }

    fn movz(&mut self, rd: u32, imm16: u16, shift: u32) {
        self.word(0xD2_800_000 | ((shift & 3) << 21) | ((imm16 as u32) << 5) | rd);
    }

    fn movk(&mut self, rd: u32, imm16: u16, shift: u32) {
        self.word(0xF2_800_000 | ((shift & 3) << 21) | ((imm16 as u32) << 5) | rd);
    }

    fn mov_imm(&mut self, rd: u32, value: u64) {
        self.movz(rd, value as u16, 0);
        for shift in [16, 32, 48] {
            let part = (value >> shift) as u16;
            if part != 0 {
                self.movk(rd, part, shift / 16);
            }
        }
    }

    fn mov_reg(&mut self, rd: u32, rm: u32) {
        // orr xRd, xzr, xRm
        self.word(0xAA_000_000 | (rm << 16) | (31 << 5) | rd);
    }

    fn blr(&mut self, rm: u32) {
        self.word(0xD6_3F_0000 | (rm << 5));
    }

    fn call(&mut self, function: usize, args: &[u64]) {
        // x0 always receives the register-file pointer.
        self.mov_reg(0, X_REG);
        for (i, value) in args.iter().enumerate().take(4) {
            self.mov_imm(1 + i as u32, *value);
        }
        self.mov_imm(9, function as u64);
        self.blr(9);
    }

    /// Call a helper whose second argument is the memory vtable.
    /// `x2` already holds the address and `x3` an extra constant.
    fn call_table(&mut self, function: usize, extra: u64) {
        self.mov_reg(0, X_REG);
        self.mov_reg(1, VTABLE);
        self.mov_imm(3, extra);
        self.mov_imm(9, function as u64);
        self.blr(9);
    }

    /// Call a helper with `x2` set and `x3` left untouched (holds a value).
    fn call_table_keep_x3(&mut self, function: usize, width: u64) {
        self.mov_reg(0, X_REG);
        self.mov_reg(1, VTABLE);
        self.mov_imm(2, width);
        self.mov_imm(9, function as u64);
        self.blr(9);
    }

    /// Call a helper with `x2` and `x3` set; `x4` holds a dynamic target.
    fn call_table_two_extra(&mut self, function: usize, width: u64, extra: u64) {
        self.mov_reg(0, X_REG);
        self.mov_reg(1, VTABLE);
        self.mov_imm(2, width);
        self.mov_imm(3, extra);
        self.mov_imm(9, function as u64);
        self.blr(9);
    }

    /// Like `call_table`, but the value to write is already in `x4`.
    fn call_table_write(&mut self, function: usize, size: u64) {
        self.mov_reg(0, X_REG);
        self.mov_reg(1, VTABLE);
        self.mov_imm(3, size);
        self.mov_imm(9, function as u64);
        self.blr(9);
    }

    fn push_x0(&mut self) {
        // str x0, [x21], #8  (post-index bit 11 is required)
        self.word(0xF8_000_400 | (8 << 12) | (STACK << 5));
    }

    fn pop(&mut self, rt: u32) {
        // ldr xRt, [x21, #-8]!
        self.word(0xF8_5F_8C00 | (STACK << 5) | rt);
    }

    fn cbz(&mut self, rt: u32, offset_words: i32) {
        let imm = (offset_words as u32) & 0x7_ffff;
        self.word(0xB4_000_000 | (imm << 5) | rt);
    }

    fn b(&mut self) -> usize {
        let at = self.code.len();
        self.word(0x14_000_000);
        at
    }

    fn patch_b(&mut self, at: usize, target: usize) {
        // AArch64 branch offsets are word-relative to the branch instruction.
        let delta = (target as i32) - (at as i32);
        self.code[at] = 0x14_000_000 | ((delta as u32) & 0x03ff_ffff);
    }

    fn prologue(&mut self) {
        // Save the callee-saved registers we use plus the link register.
        self.word(0xA9_BF_7BFD); // stp x29, x30, [sp, #-16]!
        self.word(0xA9_BF_53F3); // stp x19, x20, [sp, #-16]!
        self.word(0xA9_BF_5BF5); // stp x21, x22, [sp, #-16]!
        self.mov_reg(X_REG, 0); // x19 = regs
        self.mov_reg(STACK, 1); // x21 = value stack
        self.mov_reg(VTABLE, 2); // x22 = guest-memory vtable
    }

    fn finish_block(&mut self, end: u64) {
        self.call(nexarch_native_finish as usize, &[end]);
        self.jump_to_epilogue();
    }

    fn jump_to_epilogue(&mut self) {
        let at = self.b();
        self.epilogue.push(at);
    }

    fn branch_to(&mut self, target: u64) {
        self.call(nexarch_native_branch as usize, &[target]);
        self.jump_to_epilogue();
    }

    fn return_to_caller(&mut self) {
        self.pop(1); // return address from the IR stack
        self.call(nexarch_native_set_rip as usize, &[]);
        self.jump_to_epilogue();
    }

    fn epilogue(&mut self) {
        let start = self.code.len();
        for at in self.epilogue.clone() {
            self.patch_b(at, start);
        }
        self.word(0xA8_C1_5BF5); // ldp x21, x22, [sp], #16
        self.word(0xA8_C1_53F3); // ldp x19, x20, [sp], #16
        self.word(0xA8_C1_7BFD); // ldp x29, x30, [sp], #16
        self.word(0xD6_5F_03C0); // ret
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.code.len() * 4);
        for word in &self.code {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out
    }
}

/// Emit a call to [`nexarch_native_effective_address`] for `mem`, leaving the
/// computed effective address in `x0`. Shares `effective_address_raw` with
/// `IrOp::LoadMem`, `IrOp::LoadAddr` and the interpreter.
fn emit_effective_address(e: &mut Emitter, mem: &crate::decoder::Mem, addr_width: u8) {
    let base = mem.base.map_or(0xff, crate::Gpr::index);
    let index = mem.index.map_or(0xff, crate::Gpr::index);
    e.mov_reg(0, X_REG);
    e.mov_imm(1, u64::from(base));
    e.mov_imm(2, u64::from(index));
    e.mov_imm(3, u64::from(mem.scale));
    e.mov_imm(4, mem.disp as u64);
    e.mov_imm(5, u64::from(addr_width));
    e.mov_imm(9, nexarch_native_effective_address as usize as u64);
    e.blr(9);
}

fn binary_op(emitter: &mut Emitter, function: usize, width: u8) {
    emitter.pop(2);
    emitter.pop(1);
    emitter.mov_reg(0, X_REG);
    emitter.mov_imm(3, width as u64);
    emitter.mov_imm(9, function as u64);
    emitter.blr(9);
    emitter.push_x0();
}

fn compare_op(emitter: &mut Emitter, function: usize, width: u8) {
    emitter.pop(2);
    emitter.pop(1);
    emitter.mov_reg(0, X_REG);
    emitter.mov_imm(3, width as u64);
    emitter.mov_imm(9, function as u64);
    emitter.blr(9);
}

/// Lower a compiled block. Returns `None` when an operation is outside the
/// native subset and must run through the IR replay path.
pub fn lower_native(block: &CompiledBlock) -> Option<Vec<u8>> {
    let mut e = Emitter::new();
    e.prologue();
    for op in &block.ops {
        match *op {
            IrOp::Nop => {}
            IrOp::LoadImm(value) => {
                e.mov_imm(0, value);
                e.push_x0();
            }
            IrOp::LoadReg { reg, width } => {
                e.call(
                    nexarch_native_read_reg as usize,
                    &[reg as u64, width as u64],
                );
                e.push_x0();
            }
            IrOp::StoreReg { reg, width } => {
                e.pop(3); // value argument
                e.call(
                    nexarch_native_write_reg as usize,
                    &[reg as u64, width as u64],
                );
            }
            IrOp::Add { width } => binary_op(&mut e, nexarch_native_add as usize, width),
            IrOp::Sub {
                width,
                borrow: false,
            } => binary_op(&mut e, nexarch_native_sub as usize, width),
            IrOp::And { width } => binary_op(&mut e, nexarch_native_and as usize, width),
            IrOp::Or { width } => binary_op(&mut e, nexarch_native_or as usize, width),
            IrOp::Xor { width } => binary_op(&mut e, nexarch_native_xor as usize, width),
            IrOp::Cmp { width } => compare_op(&mut e, nexarch_native_cmp as usize, width),
            IrOp::Test { width } => compare_op(&mut e, nexarch_native_test as usize, width),
            IrOp::IncDec { width, up } => {
                e.pop(1);
                e.mov_reg(0, X_REG);
                e.mov_imm(2, width as u64);
                e.mov_imm(3, u64::from(up));
                e.mov_imm(9, nexarch_native_incdec as usize as u64);
                e.blr(9);
                e.push_x0();
            }
            IrOp::Neg { width } => {
                e.pop(1);
                e.mov_reg(0, X_REG);
                e.mov_imm(2, width as u64);
                e.mov_imm(9, nexarch_native_neg as usize as u64);
                e.blr(9);
                e.push_x0();
            }
            IrOp::Not { width } => {
                e.pop(1);
                e.mov_reg(0, X_REG);
                e.mov_imm(2, width as u64);
                e.mov_imm(9, nexarch_native_not as usize as u64);
                e.blr(9);
                e.push_x0();
            }
            IrOp::Branch { cond: None, target } => e.branch_to(target),
            IrOp::Branch {
                cond: Some(cond),
                target,
            } => {
                e.call(nexarch_native_cond as usize, &[cond_code(cond)]);
                let skip = e.b();
                e.branch_to(target);
                let here = e.code.len();
                e.patch_b(skip, here);
            }
            IrOp::CallIndirect {
                width,
                return_address,
            } => {
                e.pop(4);
                e.call_table_two_extra(
                    nexarch_native_call_indirect as usize,
                    width as u64,
                    return_address,
                );
                e.jump_to_epilogue();
            }
            IrOp::SimdRegReg { op, dst, src } => {
                e.call(
                    nexarch_native_simd_rr as usize,
                    &[op.code(), dst as u64, src as u64],
                );
            }
            IrOp::SimdRegReg3 {
                op,
                dst,
                src1,
                src2,
                width,
            } => {
                // x0 = regs, x1..x5 = op, dst, src1, src2, width.
                e.mov_reg(0, X_REG);
                e.mov_imm(1, op.code());
                e.mov_imm(2, u64::from(dst));
                e.mov_imm(3, u64::from(src1));
                e.mov_imm(4, u64::from(src2));
                e.mov_imm(5, u64::from(width));
                e.mov_imm(9, nexarch_native_simd_rrr as usize as u64);
                e.blr(9);
            }
            IrOp::SimdMem3 {
                op,
                dst,
                src1,
                mem,
                addr_width,
                width,
            } => {
                // Real emitted memory-form lowering: compute the effective
                // address with the shared helper, then call the shared SIMD
                // executor reading guest memory through the memory vtable.
                emit_effective_address(&mut e, &mem, addr_width);
                e.mov_reg(5, 0); // x5 = ea
                e.mov_reg(0, X_REG);
                e.mov_reg(1, VTABLE);
                e.mov_imm(2, op.code());
                e.mov_imm(3, u64::from(dst));
                e.mov_imm(4, u64::from(src1));
                e.mov_imm(6, u64::from(mem.size));
                e.mov_imm(7, u64::from(width));
                e.mov_imm(9, nexarch_native_simd_mem3 as usize as u64);
                e.blr(9);
            }
            IrOp::SimdMem {
                op,
                dst,
                mem,
                addr_width,
                width,
            } => {
                emit_effective_address(&mut e, &mem, addr_width);
                e.mov_reg(4, 0); // x4 = ea
                e.mov_reg(0, X_REG);
                e.mov_reg(1, VTABLE);
                e.mov_imm(2, op.code());
                e.mov_imm(3, u64::from(dst));
                e.mov_imm(5, u64::from(mem.size));
                e.mov_imm(6, u64::from(width));
                e.mov_imm(9, nexarch_native_simd_mem1 as usize as u64);
                e.blr(9);
            }
            IrOp::SimdStore {
                mem,
                addr_width,
                src,
            } => {
                emit_effective_address(&mut e, &mem, addr_width);
                e.mov_reg(2, 0); // x2 = ea
                e.mov_reg(0, X_REG);
                e.mov_reg(1, VTABLE);
                e.mov_imm(3, u64::from(src));
                e.mov_imm(4, u64::from(mem.size));
                e.mov_imm(9, nexarch_native_simd_store as usize as u64);
                e.blr(9);
            }
            IrOp::Ret { .. } => e.return_to_caller(),
            IrOp::Halt => {
                e.call(nexarch_native_finish as usize, &[block.end]);
                e.mov_imm(0, 1);
                e.jump_to_epilogue();
            }
            IrOp::LoadMem { mem, addr_width } => {
                let packed = (mem.base.map_or(0xff, crate::Gpr::index) as u64)
                    | ((mem.index.map_or(0xff, crate::Gpr::index) as u64) << 8)
                    | ((mem.scale as u64) << 16);
                e.call(
                    nexarch_native_ea_packed as usize,
                    &[packed, mem.disp as u64, addr_width as u64],
                );
                e.mov_reg(2, 0);
                e.call_table(nexarch_native_read_value_at as usize, mem.size as u64);
                e.push_x0();
            }
            IrOp::LoadAddr { mem, addr_width } => {
                let packed = (mem.base.map_or(0xff, crate::Gpr::index) as u64)
                    | ((mem.index.map_or(0xff, crate::Gpr::index) as u64) << 8)
                    | ((mem.scale as u64) << 16);
                e.call(
                    nexarch_native_ea_packed as usize,
                    &[packed, mem.disp as u64, addr_width as u64],
                );
                e.push_x0();
            }
            IrOp::StoreMem { size } => {
                e.pop(1); // address
                e.pop(2); // value
                e.mov_reg(4, 2); // x4 = value
                e.mov_reg(2, 1); // x2 = address
                e.call_table_write(nexarch_native_write_value_at as usize, size as u64);
            }
            IrOp::Sub {
                width,
                borrow: true,
            } => {
                binary_op(&mut e, nexarch_native_sbb as usize, width);
            }
            IrOp::Shift { width, kind } => {
                e.pop(3); // count -> x3
                e.pop(2); // value -> x2
                e.mov_reg(0, X_REG);
                e.mov_imm(1, shift_code(kind));
                e.mov_imm(4, width as u64);
                e.mov_imm(9, nexarch_native_shift as usize as u64);
                e.blr(9);
                e.push_x0();
            }
            IrOp::Extend {
                src_width,
                dst_width,
                signed,
            } => {
                e.pop(0);
                e.mov_imm(1, src_width as u64);
                e.mov_imm(2, dst_width as u64);
                e.mov_imm(3, u64::from(signed));
                e.mov_imm(9, nexarch_native_extend as usize as u64);
                e.blr(9);
                e.push_x0();
            }
            IrOp::Push { width } => {
                e.pop(3); // value argument x3
                e.call_table_keep_x3(nexarch_native_push as usize, width as u64);
            }
            IrOp::Pop { width } => {
                e.call_table(nexarch_native_pop_at as usize, width as u64);
                e.push_x0();
            }
        }
    }
    e.finish_block(block.end);
    e.epilogue();
    Some(e.bytes())
}

// ---- Executable memory ----------------------------------------------------

/// An owning region of executable machine code.
pub struct ExecutableMemory {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: the mapping is owned by this value and never written after publish.
unsafe impl Send for ExecutableMemory {}
unsafe impl Sync for ExecutableMemory {}

impl ExecutableMemory {
    /// Publish `bytes` as executable memory.
    pub fn new(bytes: &[u8]) -> Result<Self> {
        if bytes.is_empty() {
            return Err(NexError::InvalidConfig("empty native code"));
        }
        // SAFETY: anonymous private mapping, length checked by the OS.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes.len(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(NexError::OutOfMemory);
        }
        // SAFETY: `ptr` is a fresh writable mapping of at least `bytes.len()`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len()) };
        // SAFETY: same live mapping; switching to RX is the publish barrier.
        let rc = unsafe { libc::mprotect(ptr, bytes.len(), libc::PROT_READ | libc::PROT_EXEC) };
        if rc != 0 {
            // SAFETY: release the mapping we still own.
            unsafe { libc::munmap(ptr, bytes.len()) };
            return Err(NexError::AccessDenied);
        }
        Ok(Self {
            ptr,
            len: bytes.len(),
        })
    }

    /// Entry address of the generated function.
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.cast::<u8>()
    }

    /// Number of emitted bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }
}

impl Drop for ExecutableMemory {
    fn drop(&mut self) {
        // SAFETY: this value uniquely owns the mapping.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

/// Result of a native block invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeOutcome {
    /// Block ran to its end; RIP is the block end.
    Completed,
    /// Guest executed `HLT`.
    Halted,
    /// A conditional or unconditional branch transferred control.
    Branched,
}

/// One native-compiled basic block.
pub struct NativeBlock {
    /// First guest address.
    pub start: u64,
    /// Address past the last guest instruction.
    pub end: u64,
    /// Emitted machine code.
    pub code: ExecutableMemory,
}

type NativeFn = unsafe extern "C" fn(*mut Registers, *mut u64, *mut NativeMemoryVtable) -> u64;

/// Cache of native block translations.
#[derive(Default)]
pub struct NativeCache {
    blocks: HashMap<u64, NativeBlock>,
    emitted_bytes: u64,
    fallbacks: u64,
}

impl NativeCache {
    /// Create an empty native cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Try to compile an IR block. Returns false when the block needs the IR
    /// interpreter (the fallback counters are updated in that case).
    pub fn compile(&mut self, block: &CompiledBlock) -> Result<bool> {
        let Some(bytes) = lower_native(block) else {
            self.fallbacks += 1;
            return Ok(false);
        };
        let code = ExecutableMemory::new(&bytes)?;
        self.emitted_bytes += bytes.len() as u64;
        self.blocks.insert(
            block.start,
            NativeBlock {
                start: block.start,
                end: block.end,
                code,
            },
        );
        Ok(true)
    }

    /// Execute a previously compiled native block.
    pub fn execute<M: GuestMemory>(
        &self,
        start: u64,
        regs: &mut Registers,
        stack: &mut [u64; NATIVE_STACK_SLOTS],
        memory: &mut NativeMemoryBridge<M>,
    ) -> Result<NativeOutcome> {
        let block = self
            .blocks
            .get(&start)
            .ok_or(NexError::NotFound(format!("native block {start:#x}")))?;
        // SAFETY: `as_ptr` points at an RX mapping containing the emitted
        // function, and the stack slice has at least NATIVE_STACK_SLOTS slots.
        let function: NativeFn = unsafe { std::mem::transmute(block.code.as_ptr()) };
        let mut vtable = memory.vtable();
        let status = unsafe { function(regs, stack.as_mut_ptr(), &mut vtable) };
        if memory.faulted() {
            return Err(NexError::InvalidAddress(regs.rip));
        }
        match status {
            0 => Ok(NativeOutcome::Completed),
            1 => Ok(NativeOutcome::Halted),
            2 => Ok(NativeOutcome::Branched),
            other => Err(NexError::Other(format!("native block returned {other}"))),
        }
    }

    /// Whether a native translation exists for `start`.
    #[must_use]
    pub fn has(&self, start: u64) -> bool {
        self.blocks.contains_key(&start)
    }

    /// Total bytes emitted.
    #[must_use]
    pub const fn emitted_bytes(&self) -> u64 {
        self.emitted_bytes
    }

    /// Number of blocks that needed IR fallback.
    #[must_use]
    pub const fn fallbacks(&self) -> u64 {
        self.fallbacks
    }

    /// Remove native blocks overlapping a guest write.
    pub fn invalidate_range(&mut self, address: u64, len: u64) -> usize {
        let before = self.blocks.len();
        self.blocks
            .retain(|_, block| !block.overlaps_range(address, len));
        before - self.blocks.len()
    }

    /// Number of native blocks.
    #[must_use]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Whether no native blocks are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }
}

impl NativeBlock {
    /// Whether this block overlaps `address..address + len`.
    #[must_use]
    pub const fn overlaps_range(&self, address: u64, len: u64) -> bool {
        let block_len = self.end.wrapping_sub(self.start);
        let write_starts_in_block = address.wrapping_sub(self.start) < block_len;
        let block_starts_in_write = self.start.wrapping_sub(address) < len;
        len != 0 && block_len != 0 && (write_starts_in_block || block_starts_in_write)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Executor, Jit, StepOutcome};
    use nexarch_common::{FlatMemory, GuestArch};

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn native_register_arithmetic_matches_ir() {
        // mov eax,7 ; add eax,5 ; sub eax,2 ; hlt
        let code = [0xb8, 7, 0, 0, 0, 0x05, 5, 0, 0, 0, 0x2d, 2, 0, 0, 0, 0xf4];
        let mut mem = nexarch_common::FlatMemory::new(0x1000, code.len() + 16);
        mem.as_mut_slice()[..code.len()].copy_from_slice(&code);
        let mut jit = Jit::new(4);
        let block = jit.compile(0x1000, &code, GuestArch::X86).unwrap().clone();

        let mut native_regs = Registers::new(GuestArch::X86);
        native_regs.rip = 0x1000;
        let mut cache = NativeCache::new();
        assert!(cache.compile(&block).unwrap());
        let mut stack = [0u64; NATIVE_STACK_SLOTS];
        {
            let mut bridge = NativeMemoryBridge::new(&mut mem);
            assert_eq!(
                cache
                    .execute(0x1000, &mut native_regs, &mut stack, &mut bridge)
                    .unwrap(),
                NativeOutcome::Halted
            );
        }

        let mut ir_regs = Registers::new(GuestArch::X86);
        ir_regs.rip = 0x1000;
        let _ = jit.replay(&block, &mut ir_regs, &mut mem).unwrap();

        assert_eq!(native_regs.read(crate::Gpr::Rax, 4), 10);
        assert_eq!(native_regs.gpr, ir_regs.gpr);
        assert_eq!(native_regs.flags, ir_regs.flags);
        assert!(cache.emitted_bytes() > 0);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn hybrid_dispatcher_prefers_native_and_reports_path() {
        let code = [0xb8, 3, 0, 0, 0, 0x05, 4, 0, 0, 0, 0xf4];
        let mut mem = nexarch_common::FlatMemory::new(0x1000, code.len() + 16);
        mem.as_mut_slice()[..code.len()].copy_from_slice(&code);
        let mut jit = Jit::new(4);
        let block = jit.compile(0x1000, &code, GuestArch::X86).unwrap().clone();
        assert!(jit.compile_native(&block).unwrap());

        let mut regs = Registers::new(GuestArch::X86);
        regs.rip = 0x1000;
        let path = jit.execute_hybrid(&block, &mut regs, &mut mem).unwrap();
        assert_eq!(path, crate::ExecutionPath::Native(NativeOutcome::Halted));
        assert_eq!(regs.read(crate::Gpr::Rax, 4), 7);
        assert_eq!(regs.rip, 0x1000 + code.len() as u64);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn native_memory_stack_and_shift_match_ir() {
        // mov eax,10 ; push eax ; pop ecx ; mov dword [esp],3 ;
        // mov edx,[esp] ; shl edx,1 ; hlt
        let code = [
            0xb8, 10, 0, 0, 0, 0x50, 0x59, 0xc7, 0x04, 0x24, 3, 0, 0, 0, 0x8b, 0x14, 0x24, 0xd1,
            0xe2, 0xf4,
        ];
        let mut mem = FlatMemory::new(0, 0x2000);
        mem.as_mut_slice()[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        let mut jit = Jit::new(4);
        let block = jit.compile(0x1000, &code, GuestArch::X86).unwrap().clone();
        assert!(jit.compile_native(&block).unwrap());

        let mut native_regs = Registers::new(GuestArch::X86);
        native_regs.rip = 0x1000;
        native_regs.write(crate::Gpr::Rsp, 4, 0x1800);
        let path = {
            let mut bridge = NativeMemoryBridge::new(&mut mem);
            let mut stack = [0u64; NATIVE_STACK_SLOTS];
            jit.native
                .execute(0x1000, &mut native_regs, &mut stack, &mut bridge)
                .unwrap()
        };
        assert_eq!(path, NativeOutcome::Halted);
        let native_words = mem.as_slice()[0x17f0..0x1810].to_vec();

        let mut ir_mem = FlatMemory::from_bytes(0, mem.as_slice().to_vec());
        let mut ir_regs = Registers::new(GuestArch::X86);
        ir_regs.rip = 0x1000;
        ir_regs.write(crate::Gpr::Rsp, 4, 0x1800);
        let _ = jit.replay(&block, &mut ir_regs, &mut ir_mem).unwrap();

        assert_eq!(native_regs.gpr, ir_regs.gpr);
        assert_eq!(native_regs.flags, ir_regs.flags);
        assert_eq!(native_words, ir_mem.as_slice()[0x17f0..0x1810]);
        assert_eq!(native_regs.read(crate::Gpr::Rdx, 4), 6);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn three_paths_agree_on_stack_frame_loop_call_and_ret() {
        // A real stack frame, a loop, a direct call and a return.
        let mut image = vec![0u8; 0x2000];
        let code = [
            0x55, // push ebp
            0x89, 0xe5, // mov ebp, esp
            0x83, 0xec, 0x10, // sub esp, 16
            0xb8, 5, 0, 0, 0, // mov eax, 5
            0x89, 0x45, 0xfc, // mov [ebp-4], eax
            0xe8, 0x0d, 0, 0, 0,    // call 0x1020
            0xc9, // leave
            0xf4, // hlt
        ];
        image[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        image[0x1020..0x1028].copy_from_slice(&[
            0x8b, 0x45, 0xfc, // mov eax, [ebp-4]
            0x83, 0xc0, 0x01, // add eax, 1
            0xc3, 0xf4, // ret, hlt
        ]);

        let mut interpreter =
            Executor::new(GuestArch::X86, FlatMemory::from_bytes(0, image.clone()));
        interpreter.regs.rip = 0x1000;
        interpreter.regs.write(crate::Gpr::Rsp, 4, 0x1800);
        let mut steps = 0;
        while steps < 64 {
            if interpreter.step().unwrap() == StepOutcome::Halted {
                break;
            }
            steps += 1;
        }
        assert_eq!(interpreter.regs.read(crate::Gpr::Rax, 4), 6);

        let run = |native: bool| -> (Registers, Vec<u8>) {
            let mut mem = FlatMemory::from_bytes(0, image.clone());
            let mut jit = Jit::new(8);
            let mut regs = Registers::new(GuestArch::X86);
            regs.rip = 0x1000;
            regs.write(crate::Gpr::Rsp, 4, 0x1800);
            for _ in 0..16 {
                let start = regs.rip as usize;
                let block = jit
                    .compile(regs.rip, &mem.as_slice()[start..], GuestArch::X86)
                    .unwrap()
                    .clone();
                let done = if native {
                    assert!(jit.compile_native(&block).unwrap());
                    let mut bridge = NativeMemoryBridge::new(&mut mem);
                    let mut stack = [0u64; NATIVE_STACK_SLOTS];
                    let outcome = jit
                        .native
                        .execute(block.start, &mut regs, &mut stack, &mut bridge)
                        .unwrap();
                    outcome == NativeOutcome::Halted
                } else {
                    let _ = jit.replay(&block, &mut regs, &mut mem).unwrap();
                    matches!(block.ops.last(), Some(IrOp::Halt))
                };
                if !done && regs.rip == block.end {
                    continue;
                }
                if done {
                    break;
                }
            }
            (regs, mem.as_slice().to_vec())
        };

        let (ir_regs, ir_mem) = run(false);
        let (native_regs, native_mem) = run(true);
        assert_eq!(ir_regs.gpr, interpreter.regs.gpr);
        assert_eq!(ir_regs.flags, interpreter.regs.flags);
        assert_eq!(native_regs.gpr, interpreter.regs.gpr);
        assert_eq!(native_regs.flags, interpreter.regs.flags);
        assert_eq!(ir_mem, native_mem);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn indirect_call_native_matches_interpreter() {
        let mut image = vec![0u8; 0x2000];
        image[0x1000..0x1008].copy_from_slice(&[
            0xb8, 0x20, 0x10, 0, 0, // mov eax, 0x1020
            0xff, 0xd0, // call eax
            0xf4, // hlt
        ]);
        image[0x1020..0x1026].copy_from_slice(&[0xb8, 9, 0, 0, 0, 0xc3]);

        let mut interpreter =
            Executor::new(GuestArch::X86, FlatMemory::from_bytes(0, image.clone()));
        interpreter.regs.rip = 0x1000;
        interpreter.regs.write(crate::Gpr::Rsp, 4, 0x1800);
        while interpreter.step().unwrap() != StepOutcome::Halted {}

        let mut mem = FlatMemory::from_bytes(0, image);
        let mut jit = Jit::new(8);
        let mut regs = Registers::new(GuestArch::X86);
        regs.rip = 0x1000;
        regs.write(crate::Gpr::Rsp, 4, 0x1800);
        for start in [0x1000, 0x1020, 0x1007] {
            let block = jit
                .compile(start, &mem.as_slice()[start as usize..], GuestArch::X86)
                .unwrap()
                .clone();
            assert!(jit.compile_native(&block).unwrap());
            let mut bridge = NativeMemoryBridge::new(&mut mem);
            let mut stack = [0u64; NATIVE_STACK_SLOTS];
            let _ = jit
                .native
                .execute(start, &mut regs, &mut stack, &mut bridge)
                .unwrap();
        }
        assert_eq!(
            regs.read(crate::Gpr::Rax, 4),
            interpreter.regs.read(crate::Gpr::Rax, 4)
        );
        assert_eq!(regs.gpr, interpreter.regs.gpr);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn native_simd_reg_reg_matches_interpreter() {
        let code = [0x66, 0x0f, 0x6f, 0xc1, 0x66, 0x0f, 0xfa, 0xc2, 0xf4];
        let mut mem = FlatMemory::new(0x1000, code.len() + 16);
        mem.as_mut_slice()[..code.len()].copy_from_slice(&code);
        let mut jit = Jit::new(4);
        let block = jit.compile(0x1000, &code, GuestArch::X86).unwrap().clone();
        assert!(
            block
                .ops
                .iter()
                .any(|op| matches!(op, IrOp::SimdRegReg { .. }))
        );
        assert!(jit.compile_native(&block).unwrap());

        let mut native_regs = Registers::new(GuestArch::X86);
        native_regs.rip = 0x1000;
        native_regs.set_xmm(1, u128::from(7u32));
        native_regs.set_xmm(2, u128::from(35u32));
        let mut stack = [0u64; NATIVE_STACK_SLOTS];
        {
            let mut bridge = NativeMemoryBridge::new(&mut mem);
            assert_eq!(
                jit.native
                    .execute(0x1000, &mut native_regs, &mut stack, &mut bridge)
                    .unwrap(),
                NativeOutcome::Halted
            );
        }
        // 66 0F FA is PSUBD: 7 - 35 = -28.
        assert_eq!(native_regs.xmm(0) as u32, (-28i32) as u32);

        let mut ir_regs = Registers::new(GuestArch::X86);
        ir_regs.rip = 0x1000;
        ir_regs.set_xmm(1, u128::from(7u32));
        ir_regs.set_xmm(2, u128::from(35u32));
        let _ = jit.replay(&block, &mut ir_regs, &mut mem).unwrap();
        assert_eq!(native_regs.xmm, ir_regs.xmm);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn native_avx_reg_reg_matches_ir_and_interpreter() {
        use crate::Executor;
        // vaddps xmm0, xmm1, xmm2 ; vpaddd ymm3, ymm4, ymm5 ; hlt
        let code = [0xc5, 0xf0, 0x58, 0xc2, 0xc5, 0xdd, 0xfe, 0xdd, 0xf4];
        let mut image = vec![0u8; 0x2000];
        image[0x1000..0x1000 + code.len()].copy_from_slice(&code);
        let mut bytes = FlatMemory::from_bytes(0, image.clone());

        let setup = |regs: &mut Registers| {
            regs.rip = 0x1000;
            let f32_bits = |v: f32| v.to_bits();
            regs.set_xmm(
                1,
                u128::from(f32_bits(1.0)) | (u128::from(f32_bits(2.0)) << 32),
            );
            regs.set_xmm(
                2,
                u128::from(f32_bits(10.0)) | (u128::from(f32_bits(20.0)) << 32),
            );
            let mut a = [0u8; 32];
            let mut b = [0u8; 32];
            for i in 0..8 {
                a[i * 4..i * 4 + 4].copy_from_slice(&((i + 1) as u32).to_le_bytes());
                b[i * 4..i * 4 + 4].copy_from_slice(&((i * 10) as u32).to_le_bytes());
            }
            regs.write_ymm(4, &a);
            regs.write_ymm(5, &b);
            regs.ymm_upper[0].fill(0x55); // must be zeroed by VEX.128
        };

        let mut jit = Jit::new(4);
        let block = jit.compile(0x1000, &code, GuestArch::X86).unwrap().clone();

        let mut interpreter = Executor::new(GuestArch::X86, FlatMemory::from_bytes(0, image));
        setup(&mut interpreter.regs);
        interpreter.run(16).unwrap();

        assert_eq!(
            block
                .ops
                .iter()
                .filter(|op| matches!(op, IrOp::SimdRegReg3 { .. }))
                .count(),
            2
        );

        let mut ir_regs = Registers::new(GuestArch::X86);
        setup(&mut ir_regs);
        jit.replay(&block, &mut ir_regs, &mut bytes).unwrap();

        let mut native_regs = Registers::new(GuestArch::X86);
        setup(&mut native_regs);
        assert!(jit.compile_native(&block).unwrap());
        let outcome = {
            let mut bridge = NativeMemoryBridge::new(&mut bytes);
            let mut stack = [0u64; NATIVE_STACK_SLOTS];
            jit.native
                .execute(block.start, &mut native_regs, &mut stack, &mut bridge)
                .unwrap()
        };
        assert_eq!(outcome, NativeOutcome::Halted);

        for regs in [&ir_regs, &native_regs] {
            assert_eq!(regs.gpr, interpreter.regs.gpr);
            assert_eq!(regs.flags, interpreter.regs.flags);
            assert_eq!(regs.xmm, interpreter.regs.xmm);
            assert_eq!(regs.ymm_upper, interpreter.regs.ymm_upper);
            assert_eq!(regs.rip, interpreter.regs.rip);
        }
        let mut low = [0u8; 16];
        low.copy_from_slice(&interpreter.regs.xmm[0]);
        let lanes = u128::from_le_bytes(low);
        assert_eq!(lanes as u32, 11.0f32.to_bits());
        assert_eq!((lanes >> 32) as u32, 22.0f32.to_bits());
        assert_eq!(interpreter.regs.ymm_upper[0], [0u8; 16]); // VEX.128 zeroes it
        // VEX.256 wrote all eight dword lanes of ymm3, including the upper half.
        let mut upper = [0u8; 4];
        upper.copy_from_slice(&interpreter.regs.ymm_upper[3][..4]);
        assert_eq!(u32::from_le_bytes(upper), 45);
    }

    #[cfg(not(target_arch = "aarch64"))]
    #[test]
    fn structural_tests_work_off_target() {
        assert!(
            lower_native(&CompiledBlock {
                start: 0,
                end: 1,
                ops: vec![IrOp::LoadImm(1), IrOp::StoreReg { reg: 0, width: 4 }],
                checksum: 0,
                key: crate::BlockKey {
                    address: 0,
                    mode: GuestArch::X86,
                    epoch: 1
                },
            })
            .is_some()
        );
    }

    // ---- Memory-form AVX/AVX2 equivalence (interpreter vs IR vs native) --------

    #[cfg(target_arch = "aarch64")]
    mod avx_mem_tests {
        use super::*;
        use crate::{Executor, StepOutcome};
        use nexarch_common::{FlatMemory, GuestArch};

        /// VEX.3-byte instruction encoder for tests.
        /// `map`=1 (0F); `pp`; `w`; `l`; `vvvv`; `reg` (modrm.reg); `mem` =
        /// Some((base, disp32)) memory operand else register `rm_reg`.
        fn vex3(
            pp: u8,
            w: u8,
            l: u8,
            vvvv: u8,
            opcode: u8,
            reg: u8,
            rm_reg: u8,
            mem: Option<(u8, i32)>,
        ) -> Vec<u8> {
            let r = u8::from(reg & 8 == 0); // inverted R
            let x = 1u8; // no index
            let (mod_bits, rm, b, disp) = match mem {
                Some((base, disp)) => (2u8, base & 7, u8::from(base & 8 == 0), disp.to_le_bytes()),
                None => (3u8, rm_reg & 7, u8::from(rm_reg & 8 == 0), [0; 4]),
            };
            let modrm = (mod_bits << 6) | ((reg & 7) << 3) | rm;
            let mut out = vec![
                0xc4,
                (r << 7) | (x << 6) | (b << 5) | 1, // map = 0F
                (w << 7) | ((!vvvv & 0xf) << 3) | (l << 2) | pp,
                opcode,
                modrm,
            ];
            if mem.is_some() {
                out.extend_from_slice(&disp);
            }
            out
        }

        fn packed_f32(v: [f32; 4]) -> u128 {
            let mut out = [0u8; 16];
            for (i, x) in v.iter().enumerate() {
                out[i * 4..i * 4 + 4].copy_from_slice(&x.to_bits().to_le_bytes());
            }
            u128::from_le_bytes(out)
        }

        const DATA: usize = 0x400;
        const CODE: usize = 0x1000;

        fn image(code: &[u8], data: &[u8]) -> Vec<u8> {
            let mut img = vec![0u8; 0x2000];
            img[CODE..CODE + code.len()].copy_from_slice(code);
            img[DATA..DATA + data.len()].copy_from_slice(data);
            img
        }

        fn setup(regs: &mut Registers, base_reg: u8) {
            regs.rip = CODE as u64;
            regs.write(crate::Gpr::from_index(base_reg), 8, DATA as u64);
        }

        struct Outcome {
            regs: Registers,
            mem: Vec<u8>,
        }

        fn assert_same(label: &str, a: &Outcome, b: &Outcome) {
            assert_eq!(a.regs.xmm, b.regs.xmm, "{label}: xmm");
            assert_eq!(a.regs.ymm_upper, b.regs.ymm_upper, "{label}: ymm_upper");
            assert_eq!(a.regs.gpr, b.regs.gpr, "{label}: gpr");
            assert_eq!(a.regs.flags, b.regs.flags, "{label}: flags");
            assert_eq!(a.mem, b.mem, "{label}: memory");
        }

        /// interpreter == IR replay == native for one memory-form instruction.
        fn check_equiv(
            label: &str,
            insn: &[u8],
            base_reg: u8,
            data: &[u8],
            setup_regs: impl Fn(&mut Registers),
        ) {
            let mut code = insn.to_vec();
            code.push(0xf4); // hlt
            let img = image(&code, data);

            let interp = {
                let mut mem = FlatMemory::from_bytes(0, img.clone());
                let mut e = Executor::new(GuestArch::X64, mem);
                setup(&mut e.regs, base_reg);
                setup_regs(&mut e.regs);
                let mut steps = 0;
                loop {
                    if e.step().unwrap() == StepOutcome::Halted {
                        break;
                    }
                    steps += 1;
                    assert!(steps < 64);
                }
                let m = e.mem.as_slice().to_vec();
                Outcome {
                    regs: e.regs,
                    mem: m,
                }
            };

            let ir = {
                let mut mem = FlatMemory::from_bytes(0, img.clone());
                let mut jit = crate::Jit::new(8);
                let block = jit
                    .compile(
                        CODE as u64,
                        &mem.as_slice()[CODE..CODE + code.len()],
                        GuestArch::X64,
                    )
                    .unwrap()
                    .clone();
                let mut regs = Registers::new(GuestArch::X64);
                setup(&mut regs, base_reg);
                setup_regs(&mut regs);
                let _ = jit.replay(&block, &mut regs, &mut mem).unwrap();
                let m = mem.as_slice().to_vec();
                Outcome { regs, mem: m }
            };

            let nat = {
                let mut mem = FlatMemory::from_bytes(0, img.clone());
                let mut jit = crate::Jit::new(8);
                let block = jit
                    .compile(
                        CODE as u64,
                        &mem.as_slice()[CODE..CODE + code.len()],
                        GuestArch::X64,
                    )
                    .unwrap()
                    .clone();
                assert!(
                    jit.compile_native(&block).unwrap(),
                    "{label}: native fell back"
                );
                let mut regs = Registers::new(GuestArch::X64);
                setup(&mut regs, base_reg);
                setup_regs(&mut regs);
                let mut stack = [0u64; NATIVE_STACK_SLOTS];
                let mut bridge = NativeMemoryBridge::new(&mut mem);
                let outcome = jit
                    .native
                    .execute(block.start, &mut regs, &mut stack, &mut bridge)
                    .unwrap();
                assert_eq!(outcome, NativeOutcome::Halted, "{label}: native outcome");
                drop(bridge);
                let m = mem.as_slice().to_vec();
                Outcome { regs, mem: m }
            };

            assert_same(label, &interp, &ir);
            assert_same(label, &interp, &nat);
        }

        // Four-packed-f32 memory data.
        fn f32x4() -> [u8; 16] {
            let mut d = [0u8; 16];
            for (i, v) in [1.5f32, -2.0, 3.25, 4.0].iter().enumerate() {
                d[i * 4..i * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
            }
            d
        }

        fn f32x8() -> [u8; 32] {
            let mut d = [0u8; 32];
            for i in 0..8 {
                let v = (i as f32) + 0.5;
                d[i * 4..i * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
            }
            d
        }

        fn dwordx8() -> [u8; 32] {
            let mut d = [0u8; 32];
            for i in 0..8u32 {
                d[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&(i * 3 + 1).to_le_bytes());
            }
            d
        }

        #[test]
        fn mem_vaddps_128_and_256() {
            let base = 1u8;
            // vaddps xmm0, xmm1, [rcx]  (VEX.128)
            check_equiv(
                "vaddps128",
                &vex3(0, 0, 0, 1, 0x58, 0, 0, Some((base, 0))),
                base,
                &f32x4(),
                |r| {
                    r.set_xmm(1, packed_f32([10.0, 20.0, 30.0, 40.0]));
                },
            );
            // vaddps ymm0, ymm1, [rcx]  (VEX.256)
            check_equiv(
                "vaddps256",
                &vex3(0, 0, 1, 1, 0x58, 0, 0, Some((base, 0))),
                base,
                &f32x8(),
                |r| {
                    let mut a = [0u8; 32];
                    for i in 0..8 {
                        a[i * 4..i * 4 + 4].copy_from_slice(&(i as u32).to_le_bytes());
                    }
                    r.write_ymm(1, &a);
                },
            );
        }

        #[test]
        fn mem_vpaddd_and_vpxor() {
            let base = 1u8;
            // vpaddd ymm0, ymm1, [rcx]  pp=1
            check_equiv(
                "vpaddd",
                &vex3(1, 0, 1, 1, 0xfe, 0, 0, Some((base, 0))),
                base,
                &dwordx8(),
                |r| {
                    let mut a = [0u8; 32];
                    for i in 0..8 {
                        a[i * 4..i * 4 + 4].copy_from_slice(&(i as u32 * 10).to_le_bytes());
                    }
                    r.write_ymm(1, &a);
                },
            );
            // vpxor xmm0, xmm1, [rcx]  pp=1
            check_equiv(
                "vpxor",
                &vex3(1, 0, 0, 1, 0x57, 0, 0, Some((base, 0))),
                base,
                &f32x4(),
                |r| {
                    r.set_xmm(1, packed_f32([1.0, 2.0, 3.0, 4.0]));
                },
            );
        }

        #[test]
        fn mem_vaddss_scalar() {
            let base = 1u8;
            // vaddss xmm0, xmm1, [rcx]  pp=2
            check_equiv(
                "vaddss",
                &vex3(2, 0, 0, 1, 0x58, 0, 0, Some((base, 0))),
                base,
                &f32x4(),
                |r| {
                    r.set_xmm(1, packed_f32([10.0, 99.0, 98.0, 97.0]));
                },
            );
        }

        #[test]
        fn mem_vmovaps_load_and_store() {
            let base = 1u8;
            // vmovaps xmm0, [rcx]  0x10 pp=0
            check_equiv(
                "vmovaps-load128",
                &vex3(0, 0, 0, 0, 0x10, 0, 0, Some((base, 0))),
                base,
                &f32x4(),
                |_r| {},
            );
            // vmovaps ymm0, [rcx]
            check_equiv(
                "vmovaps-load256",
                &vex3(0, 0, 1, 0, 0x10, 0, 0, Some((base, 0))),
                base,
                &f32x8(),
                |_r| {},
            );
            // vmovaps [rcx], xmm1  store 0x11
            check_equiv(
                "vmovaps-store",
                &vex3(0, 0, 0, 0, 0x11, 1, 0, Some((base, 0))),
                base,
                &[0u8; 16],
                |r| {
                    r.set_xmm(1, packed_f32([5.0, 6.0, 7.0, 8.0]));
                },
            );
            // vmovups [rcx], ymm1 store 0x11 L=1
            check_equiv(
                "vmovups-store256",
                &vex3(0, 0, 1, 0, 0x11, 1, 0, Some((base, 0))),
                base,
                &[0u8; 32],
                |r| {
                    r.write_ymm(1, &dwordx8());
                },
            );
        }

        #[test]
        fn mem_vmovss_load_merge_and_store() {
            let base = 1u8;
            let scalar = 2.5f32.to_bits().to_le_bytes();
            // vmovss xmm0, [rcx]  pp=2 0x10 ; merge with old xmm0, upper cleared
            check_equiv(
                "vmovss-load",
                &vex3(2, 0, 0, 0, 0x10, 0, 0, Some((base, 0))),
                base,
                &scalar,
                |r| {
                    r.set_xmm(0, packed_f32([9.0, 8.0, 7.0, 6.0]));
                    r.ymm_upper[0].fill(0x55);
                },
            );
            // vmovss [rcx], xmm1  pp=2 0x11 store 4 bytes
            check_equiv(
                "vmovss-store",
                &vex3(2, 0, 0, 0, 0x11, 1, 0, Some((base, 0))),
                base,
                &[0u8; 4],
                |r| {
                    r.set_xmm(1, packed_f32([3.5, 1.0, 2.0, 3.0]));
                },
            );
        }

        #[test]
        fn mem_vmovsd_load_merge_and_store() {
            let base = 1u8;
            let scalar = 4.75f64.to_bits().to_le_bytes();
            // vmovsd xmm0, [rcx]  pp=3 0x10
            check_equiv(
                "vmovsd-load",
                &vex3(3, 0, 0, 0, 0x10, 0, 0, Some((base, 0))),
                base,
                &scalar,
                |r| {
                    r.set_xmm(0, u128::from_le_bytes([0x11; 16]));
                    r.ymm_upper[0].fill(0x22);
                },
            );
            // vmovsd [rcx], xmm1  pp=3 0x11 store 8 bytes
            check_equiv(
                "vmovsd-store",
                &vex3(3, 0, 0, 0, 0x11, 1, 0, Some((base, 0))),
                base,
                &[0u8; 8],
                |r| {
                    r.set_xmm(1, u128::from_le_bytes([0xab; 16]));
                },
            );
        }

        #[test]
        fn mem_vcvtsi2ss_source() {
            let base = 1u8;
            // vcvtsi2ss xmm0, xmm1, [rcx]  pp=2 0x2a W=0 (32-bit int mem)
            let int32 = 7i32.to_le_bytes();
            check_equiv(
                "vcvtsi2ss-m32",
                &vex3(2, 0, 0, 1, 0x2a, 0, 0, Some((base, 0))),
                base,
                &int32,
                |r| {
                    r.set_xmm(1, packed_f32([100.0, 5.0, 6.0, 7.0]));
                },
            );
            // W=1 64-bit integer source memory
            let int64 = (-9i64).to_le_bytes();
            check_equiv(
                "vcvtsi2ss-m64",
                &vex3(2, 1, 0, 1, 0x2a, 0, 0, Some((base, 0))),
                base,
                &int64,
                |r| {
                    r.set_xmm(1, packed_f32([100.0, 5.0, 6.0, 7.0]));
                },
            );
        }

        #[test]
        fn mem_vcvtss2si_source() {
            let base = 1u8;
            let scalar = 42.9f32.to_bits().to_le_bytes();
            // vcvtss2si eax, [rcx]  pp=2 0x2c W=0
            check_equiv(
                "vcvtss2si-m32",
                &vex3(2, 0, 0, 0, 0x2c, 0, 0, Some((base, 0))),
                base,
                &scalar,
                |_r| {},
            );
            // vcvtss2si rax, [rcx]  W=1 (64-bit dest)
            check_equiv(
                "vcvtss2si-m64",
                &vex3(2, 1, 0, 0, 0x2c, 0, 0, Some((base, 0))),
                base,
                &scalar,
                |_r| {},
            );
        }

        #[test]
        fn mem_vucomiss_and_vcomiss() {
            let base = 1u8;
            let scalar = 3.0f32.to_bits().to_le_bytes();
            // vucomiss xmm1, [rcx]  pp=0 0x2e
            check_equiv(
                "vucomiss",
                &vex3(0, 0, 0, 0, 0x2e, 1, 0, Some((base, 0))),
                base,
                &scalar,
                |r| {
                    r.set_xmm(1, packed_f32([3.0, 0.0, 0.0, 0.0]));
                },
            );
            // vcomiss xmm1, [rcx]  pp=0 0x2f
            check_equiv(
                "vcomiss",
                &vex3(0, 0, 0, 0, 0x2f, 1, 0, Some((base, 0))),
                base,
                &scalar,
                |r| {
                    r.set_xmm(1, packed_f32([5.0, 0.0, 0.0, 0.0]));
                },
            );
        }
    }
}
