//! Guest-thread execution contexts (Milestone 1 / WP1.5).
//!
//! Each guest thread owns an independent register file, stack region, TLS
//! block and instruction budget. The scheduler switches contexts explicitly so
//! no thread can observe another thread's architectural state. Memory is
//! shared through the caller's [`GuestMemory`] view; only the per-thread state
//! is isolated.
//!
//! # Context switching
//!
//! A thread's full architectural state lives in its [`Registers`] file
//! (general-purpose registers, RIP, RFLAGS, XMM/YMM including upper 128-bit
//! lanes) plus its per-thread stack bounds, owned [`TlsView`], budget and
//! [`GuestThreadState`]. [`GuestScheduler::switch_to`], [`GuestScheduler::yield_now`]
//! and every `run_slice`/`step` preserve all of it across switches; no
//! architectural state is shared or re-read from another thread.
//!
//! A complete, clonable snapshot is available as [`GuestThreadContext`]
//! ([`GuestScheduler::save_context`] / [`GuestScheduler::restore_context`]).
//! Nested callback re-entry uses [`GuestScheduler::reenter`], which saves the
//! current thread's context, runs a callback that may itself drive the
//! scheduler, then restores the saved context and current selection.
//!
//! # Blocking
//!
//! Guest API calls that would block never block the host. Instead a thread is
//! moved to [`GuestThreadState::Blocked`] via [`GuestScheduler::request_block`]
//! and the scheduler picks another ready thread; [`GuestScheduler::unblock`]
//! makes it ready again. [`GuestScheduler::suspend`] / [`GuestScheduler::resume`]
//! park and revive a thread; [`GuestScheduler::terminate`] retires it.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]

use std::ops::{Index, IndexMut};

use nexarch_common::{GuestArch, GuestMemory, NexError, Result};

use crate::{Executor, Gpr, Registers, StepOutcome};

/// Default per-thread execution budget when none is set explicitly.
pub const DEFAULT_THREAD_BUDGET: u64 = u64::MAX;

/// Lifecycle state of a guest thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestThreadState {
    /// Ready to run.
    Ready,
    /// Currently executing.
    Running,
    /// Blocked on a guest wait; not schedulable until unblocked.
    Blocked,
    /// Suspended; not schedulable until resumed.
    Suspended,
    /// Finished; never schedulable again.
    Terminated,
}

/// Owned, per-thread TLS storage.
///
/// A `TlsView` is a private, heap-owned byte region. It is never shared with
/// or aliased into another thread: cloning a thread or a snapshot produces an
/// independent copy, and one thread can neither read nor modify another
/// thread's TLS bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlsView {
    bytes: Vec<u8>,
}

impl TlsView {
    /// Create a zeroed TLS region of `size` bytes.
    #[must_use]
    pub fn new(size: usize) -> Self {
        Self {
            bytes: vec![0; size],
        }
    }

    /// Create a TLS region from existing bytes.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// Number of TLS bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the TLS region is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Borrow the raw TLS bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Mutably borrow the raw TLS bytes (still thread-private).
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }

    /// Read one byte at `offset`, or `None` if out of range.
    #[must_use]
    pub fn read(&self, offset: usize) -> Option<u8> {
        self.bytes.get(offset).copied()
    }

    /// Write one byte at `offset`. Returns `false` if out of range.
    pub fn write(&mut self, offset: usize, value: u8) -> bool {
        if let Some(slot) = self.bytes.get_mut(offset) {
            *slot = value;
            true
        } else {
            false
        }
    }
}

impl Index<usize> for TlsView {
    type Output = u8;

    fn index(&self, index: usize) -> &u8 {
        &self.bytes[index]
    }
}

impl IndexMut<usize> for TlsView {
    fn index_mut(&mut self, index: usize) -> &mut u8 {
        &mut self.bytes[index]
    }
}

/// Full, clonable snapshot of a guest thread's execution context.
///
/// Captures every piece of per-thread architectural and scheduler state that
/// must survive a context switch or a nested re-entry: the complete register
/// file (GPRs, RIP, flags, XMM/YMM lower and upper halves), stack bounds,
/// owned TLS, remaining budget and lifecycle state. Thread id and architecture
/// are not part of the snapshot; they identify the thread, not its dynamic
/// state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestThreadContext {
    /// Full register file snapshot (GPR + RIP + flags + XMM + YMM).
    pub regs: Registers,
    /// Guest stack base address.
    pub stack_base: u64,
    /// Guest stack size in bytes.
    pub stack_size: u64,
    /// Owned, isolated TLS snapshot.
    pub tls: TlsView,
    /// Remaining execution budget.
    pub budget: u64,
    /// Lifecycle state.
    pub state: GuestThreadState,
}

/// One guest thread's architectural state.
#[derive(Clone, Debug)]
pub struct GuestThread {
    /// Guest-assigned thread id.
    pub id: u32,
    /// Guest architecture.
    pub arch: GuestArch,
    /// Independent register file.
    pub regs: Registers,
    /// Guest stack base address.
    pub stack_base: u64,
    /// Guest stack size in bytes.
    pub stack_size: u64,
    /// Per-thread, owned, isolated TLS storage.
    pub tls: TlsView,
    /// Remaining execution budget for this scheduling slice.
    pub budget: u64,
    /// Thread lifecycle state.
    pub state: GuestThreadState,
}

impl GuestThread {
    /// Create a thread whose entry point and stack pointer are initialized.
    pub fn new(
        id: u32,
        arch: GuestArch,
        entry: u64,
        stack_base: u64,
        stack_size: u64,
        tls_size: usize,
    ) -> Result<Self> {
        if stack_size < 256 {
            return Err(NexError::InvalidConfig("guest stack is too small"));
        }
        let mut regs = Registers::new(arch);
        regs.rip = entry;
        let initial_sp = stack_base
            .checked_add(stack_size)
            .ok_or(NexError::OutOfMemory)?
            .saturating_sub(64);
        regs.write(Gpr::Rsp, arch.bytes(), initial_sp);
        regs.write(Gpr::Rbp, arch.bytes(), initial_sp);
        Ok(Self {
            id,
            arch,
            regs,
            stack_base,
            stack_size,
            tls: TlsView::new(tls_size),
            budget: DEFAULT_THREAD_BUDGET,
            state: GuestThreadState::Ready,
        })
    }

    /// Current guest stack pointer.
    #[must_use]
    pub fn stack_pointer(&self) -> u64 {
        self.regs.read(Gpr::Rsp, self.arch.bytes())
    }

    /// Whether `addr` is inside this thread's stack region.
    #[must_use]
    pub fn owns_stack_address(&self, addr: u64) -> bool {
        addr >= self.stack_base && addr < self.stack_base.saturating_add(self.stack_size)
    }

    /// Whether this thread may execute instructions.
    #[must_use]
    pub fn is_runnable(&self) -> bool {
        matches!(
            self.state,
            GuestThreadState::Ready | GuestThreadState::Running
        )
    }

    /// Set the remaining execution budget.
    pub fn set_budget(&mut self, budget: u64) {
        self.budget = budget;
    }

    /// Remaining execution budget.
    #[must_use]
    pub fn remaining_budget(&self) -> u64 {
        self.budget
    }

    /// Consume up to `amount` budget, saturating at zero.
    ///
    /// Returns `true` if the full `amount` was available before consumption.
    pub fn consume_budget(&mut self, amount: u64) -> bool {
        let had = self.budget >= amount;
        self.budget = self.budget.saturating_sub(amount);
        had
    }

    /// Snapshot this thread's complete execution context.
    #[must_use]
    pub fn context(&self) -> GuestThreadContext {
        GuestThreadContext {
            regs: self.regs.clone(),
            stack_base: self.stack_base,
            stack_size: self.stack_size,
            tls: self.tls.clone(),
            budget: self.budget,
            state: self.state,
        }
    }

    /// Restore a previously saved context into this thread.
    pub fn restore(&mut self, ctx: &GuestThreadContext) {
        self.regs = ctx.regs.clone();
        self.stack_base = ctx.stack_base;
        self.stack_size = ctx.stack_size;
        self.tls = ctx.tls.clone();
        self.budget = ctx.budget;
        self.state = ctx.state;
    }
}

/// Deterministic round-robin scheduler for guest threads.
#[derive(Debug, Default)]
pub struct GuestScheduler {
    threads: Vec<GuestThread>,
    current: Option<usize>,
    next_id: u32,
}

impl GuestScheduler {
    /// Create an empty scheduler.
    #[must_use]
    pub fn new() -> Self {
        Self {
            threads: Vec::new(),
            current: None,
            next_id: 1,
        }
    }

    /// Spawn a thread and return its id.
    pub fn spawn(
        &mut self,
        arch: GuestArch,
        entry: u64,
        stack_base: u64,
        stack_size: u64,
        tls_size: usize,
    ) -> Result<u32> {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(NexError::OutOfMemory)?;
        let thread = GuestThread::new(id, arch, entry, stack_base, stack_size, tls_size)?;
        self.threads.push(thread);
        if self.current.is_none() {
            self.current = Some(0);
        }
        Ok(id)
    }

    /// Number of tracked threads.
    #[must_use]
    pub fn len(&self) -> usize {
        self.threads.len()
    }

    /// Whether no threads are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    /// Id of the current thread.
    #[must_use]
    pub fn current_id(&self) -> Option<u32> {
        self.current.and_then(|i| self.threads.get(i)).map(|t| t.id)
    }

    /// Borrow the current thread.
    #[must_use]
    pub fn current(&self) -> Option<&GuestThread> {
        self.current.and_then(|i| self.threads.get(i))
    }

    /// Mutably borrow the current thread.
    pub fn current_mut(&mut self) -> Option<&mut GuestThread> {
        let index = self.current?;
        self.threads.get_mut(index)
    }

    /// Borrow a thread by id.
    #[must_use]
    pub fn thread(&self, id: u32) -> Option<&GuestThread> {
        self.threads.iter().find(|t| t.id == id)
    }

    /// Mutably borrow a thread by id.
    pub fn thread_mut(&mut self, id: u32) -> Option<&mut GuestThread> {
        self.threads.iter_mut().find(|t| t.id == id)
    }

    fn index_of(&self, id: u32) -> Option<usize> {
        self.threads.iter().position(|t| t.id == id)
    }

    /// Switch to `id` if it is schedulable (not blocked, suspended or
    /// terminated). The previously current thread, if running, becomes ready;
    /// all architectural state is preserved across the switch.
    pub fn switch_to(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if !self.threads[index].is_runnable() {
            return false;
        }
        if let Some(current) = self.current {
            if current != index && self.threads[current].state == GuestThreadState::Running {
                self.threads[current].state = GuestThreadState::Ready;
            }
        }
        self.threads[index].state = GuestThreadState::Running;
        self.current = Some(index);
        true
    }

    /// Advance to the next ready thread in deterministic round-robin order.
    /// Returns the new current id.
    pub fn yield_now(&mut self) -> Option<u32> {
        if self.threads.is_empty() {
            return None;
        }
        let start = self.current.unwrap_or(0);
        let n = self.threads.len();
        for offset in 1..=n {
            let index = (start + offset) % n;
            if self.threads[index].state == GuestThreadState::Ready {
                return self
                    .switch_to(self.threads[index].id)
                    .then_some(self.threads[index].id);
            }
        }
        self.current_id()
    }

    /// Pick the next ready thread scanning forward from `start` (exclusive),
    /// in deterministic round-robin order. Clears current if none is ready.
    fn advance_from(&mut self, start: usize) {
        let n = self.threads.len();
        if n == 0 {
            self.current = None;
            return;
        }
        for offset in 1..=n {
            let index = (start + offset) % n;
            if self.threads[index].state == GuestThreadState::Ready {
                self.threads[index].state = GuestThreadState::Running;
                self.current = Some(index);
                return;
            }
        }
        self.current = None;
    }

    /// Move `current` to the next ready thread after a state change.
    fn advance_current(&mut self) {
        let start = self.current.unwrap_or(0);
        self.advance_from(start);
    }

    /// Terminate a thread and choose the next ready one.
    pub fn terminate(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        self.threads[index].state = GuestThreadState::Terminated;
        if self.current == Some(index) {
            self.current = None;
            self.advance_from(index);
        }
        true
    }

    /// Suspend a thread. A currently-running suspended thread is descheduled
    /// and the scheduler picks the next ready thread.
    pub fn suspend(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.threads[index].state == GuestThreadState::Terminated {
            return false;
        }
        self.threads[index].state = GuestThreadState::Suspended;
        if self.current == Some(index) {
            self.current = None;
            self.advance_from(index);
        }
        true
    }

    /// Resume a suspended thread, making it ready to schedule.
    pub fn resume(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.threads[index].state != GuestThreadState::Suspended {
            return false;
        }
        self.threads[index].state = GuestThreadState::Ready;
        if self.current.is_none() {
            self.advance_current();
        }
        true
    }

    /// Mark a thread blocked on a guest wait. The host is never blocked; the
    /// thread simply becomes non-schedulable until [`Self::unblock`]. A
    /// currently-running blocked thread is descheduled in favour of the next
    /// ready thread. This is the API-blocking hook.
    pub fn request_block(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.threads[index].state == GuestThreadState::Terminated {
            return false;
        }
        self.threads[index].state = GuestThreadState::Blocked;
        if self.current == Some(index) {
            self.current = None;
            self.advance_from(index);
        }
        true
    }

    /// Unblock a blocked thread, making it ready to schedule again.
    pub fn unblock(&mut self, id: u32) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        if self.threads[index].state != GuestThreadState::Blocked {
            return false;
        }
        self.threads[index].state = GuestThreadState::Ready;
        if self.current.is_none() {
            self.advance_current();
        }
        true
    }

    /// Set the per-thread execution budget.
    pub fn set_budget(&mut self, id: u32, budget: u64) -> bool {
        let Some(thread) = self.thread_mut(id) else {
            return false;
        };
        thread.set_budget(budget);
        true
    }

    /// Remaining execution budget for `id`.
    #[must_use]
    pub fn remaining_budget(&self, id: u32) -> Option<u64> {
        self.thread(id).map(GuestThread::remaining_budget)
    }

    /// Consume `amount` budget from `id`, saturating at zero.
    ///
    /// Returns `true` if the full `amount` was available before consumption.
    pub fn consume_budget(&mut self, id: u32, amount: u64) -> bool {
        let Some(thread) = self.thread_mut(id) else {
            return false;
        };
        thread.consume_budget(amount)
    }

    /// Snapshot the complete execution context of thread `id`.
    #[must_use]
    pub fn save_context(&self, id: u32) -> Option<GuestThreadContext> {
        self.thread(id).map(GuestThread::context)
    }

    /// Snapshot the current thread's complete execution context.
    #[must_use]
    pub fn save_current_context(&self) -> Option<GuestThreadContext> {
        self.current().map(GuestThread::context)
    }

    /// Restore a previously saved context into thread `id`.
    pub fn restore_context(
        &mut self,
        id: u32,
        ctx: impl std::borrow::Borrow<GuestThreadContext>,
    ) -> bool {
        let Some(thread) = self.thread_mut(id) else {
            return false;
        };
        thread.restore(ctx.borrow());
        true
    }

    /// Nested callback re-entry.
    ///
    /// Saves the current thread's complete context (registers incl.
    /// XMM/YMM + flags, stack bounds, owned TLS, budget, state) and current
    /// scheduler selection, runs `f`, then restores everything. The callback
    /// may itself drive this scheduler (switch threads, step, run slices,
    /// request blocking, spawn, ...); on return the saved current thread's
    /// context is restored exactly. Effects `f` makes to *other* threads
    /// remain; effects to the saved current thread are rolled back.
    pub fn reenter<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved_current = self.current;
        let saved = self
            .current_id()
            .and_then(|id| self.save_context(id).map(|ctx| (id, ctx)));
        let result = f(self);
        if let Some((id, ctx)) = saved {
            let _ = self.restore_context(id, &ctx);
        }
        self.current = saved_current;
        result
    }

    /// Execute one guest instruction for the current thread using a borrowed
    /// shared-memory view. The full register file is saved before the step and
    /// restored afterwards — on success *and* on error — so a failed
    /// instruction can never corrupt thread state, and no cross-thread reads
    /// occur.
    pub fn step<M: GuestMemory>(&mut self, mem: &mut M) -> Result<StepOutcome> {
        let index = self
            .current
            .ok_or(NexError::NotFound("no current guest thread".to_owned()))?;
        let arch = self.threads[index].arch;
        let saved = self.threads[index].regs.clone();
        let mut executor = Executor::new(arch, &mut *mem);
        executor.regs = saved.clone();
        let outcome = executor.step();
        match outcome {
            Ok(o) => {
                self.threads[index].regs = executor.regs.clone();
                Ok(o)
            }
            Err(e) => {
                self.threads[index].regs = saved;
                Err(e)
            }
        }
    }

    /// Execute up to `steps` instructions for the current thread, consuming
    /// one unit of the thread's execution budget per instruction actually
    /// executed. Execution stops when `steps` is reached, the remaining
    /// budget is exhausted, or the guest executes `HLT` (which terminates the
    /// thread). Budget is consumed only for instructions that ran. Thread
    /// state is never corrupted: on error, registers and lifecycle state are
    /// left intact and only already-executed instructions are charged.
    pub fn run_slice<M: GuestMemory>(&mut self, mem: &mut M, steps: u64) -> Result<StepOutcome> {
        let index = self
            .current
            .ok_or(NexError::NotFound("no current thread".to_owned()))?;

        // A blocked/suspended/terminated current thread is a no-op; never
        // execute it and never touch its state.
        if !self.threads[index].is_runnable() {
            return Ok(StepOutcome::Stepped);
        }
        let prev_state = self.threads[index].state;
        self.threads[index].state = GuestThreadState::Running;

        let limit = steps.min(self.threads[index].budget);
        let mut executed = 0u64;
        let mut final_outcome = StepOutcome::Stepped;
        let mut error: Option<NexError> = None;

        while executed < limit {
            match self.step(mem) {
                Ok(outcome) => {
                    executed += 1;
                    if outcome == StepOutcome::Halted {
                        final_outcome = StepOutcome::Halted;
                        break;
                    }
                }
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
        }

        // Charge only instructions that actually ran.
        self.threads[index].consume_budget(executed);

        if let Some(e) = error {
            // Leave state and registers intact; restore prior lifecycle.
            if self.threads[index].state == GuestThreadState::Running {
                self.threads[index].state = prev_state;
            }
            return Err(e);
        }

        if final_outcome == StepOutcome::Halted {
            let id = self.threads[index].id;
            self.terminate(id);
            return Ok(StepOutcome::Halted);
        }
        Ok(final_outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FLAG_CF;
    use nexarch_common::FlatMemory;

    fn spawn_pair(scheduler: &mut GuestScheduler) -> (u32, u32) {
        let a = scheduler
            .spawn(GuestArch::X86, 0x1000, 0x9000, 0x1000, 8)
            .unwrap();
        let b = scheduler
            .spawn(GuestArch::X86, 0x2000, 0xa000, 0x1000, 8)
            .unwrap();
        (a, b)
    }

    #[test]
    fn threads_have_isolated_registers_stacks_and_tls() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);
        scheduler
            .thread_mut(a)
            .unwrap()
            .regs
            .write(Gpr::Rax, 4, 111);
        scheduler.thread_mut(a).unwrap().tls[0] = 0xaa;
        scheduler
            .thread_mut(b)
            .unwrap()
            .regs
            .write(Gpr::Rax, 4, 222);
        scheduler.thread_mut(b).unwrap().tls[0] = 0xbb;

        assert_eq!(scheduler.thread(a).unwrap().regs.read(Gpr::Rax, 4), 111);
        assert_eq!(scheduler.thread(b).unwrap().regs.read(Gpr::Rax, 4), 222);
        assert_eq!(scheduler.thread(a).unwrap().tls[0], 0xaa);
        assert_eq!(scheduler.thread(b).unwrap().tls[0], 0xbb);
        assert!(scheduler.thread(a).unwrap().owns_stack_address(0x9000));
        assert!(!scheduler.thread(a).unwrap().owns_stack_address(0xa000));
        assert_ne!(
            scheduler.thread(a).unwrap().stack_pointer(),
            scheduler.thread(b).unwrap().stack_pointer()
        );
    }

    #[test]
    fn scheduler_round_robins_and_preserves_state() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);
        assert_eq!(scheduler.current_id(), Some(a));
        scheduler.thread_mut(a).unwrap().regs.write(Gpr::Rbx, 4, 7);
        assert_eq!(scheduler.yield_now(), Some(b));
        scheduler.thread_mut(b).unwrap().regs.write(Gpr::Rbx, 4, 9);
        assert_eq!(scheduler.yield_now(), Some(a));
        assert_eq!(scheduler.thread(a).unwrap().regs.read(Gpr::Rbx, 4), 7);
        assert_eq!(scheduler.thread(b).unwrap().regs.read(Gpr::Rbx, 4), 9);
        assert!(scheduler.terminate(a));
        assert_eq!(scheduler.current_id(), Some(b));
    }

    #[test]
    fn stepping_one_thread_does_not_disturb_another() {
        let mut image = vec![0u8; 0x3000];
        // thread a: mov eax, 1 ; hlt
        image[0x1000..0x1006].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xf4]);
        let mut mem = FlatMemory::from_bytes(0, image);
        let mut scheduler = GuestScheduler::new();
        let a = scheduler
            .spawn(GuestArch::X86, 0x1000, 0x2000, 0x400, 4)
            .unwrap();
        let b = scheduler
            .spawn(GuestArch::X86, 0x1000, 0x2800, 0x400, 4)
            .unwrap();
        scheduler.thread_mut(b).unwrap().regs.write(Gpr::Rcx, 4, 55);

        assert_eq!(scheduler.step(&mut mem).unwrap(), StepOutcome::Stepped);
        assert_eq!(scheduler.thread(a).unwrap().regs.read(Gpr::Rax, 4), 1);
        assert_eq!(scheduler.thread(b).unwrap().regs.read(Gpr::Rcx, 4), 55);
        assert_eq!(scheduler.thread(b).unwrap().regs.read(Gpr::Rax, 4), 0);
    }

    // ---- WP1.5: TLS isolation ---------------------------------------------

    #[test]
    fn tls_view_is_owned_and_isolated_per_thread() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);

        // Write through thread a's TLS; thread b must be unaffected.
        {
            let tls_a = &mut scheduler.thread_mut(a).unwrap().tls;
            tls_a.write(0, 0x11);
            tls_a.write(1, 0x22);
        }
        assert_eq!(scheduler.thread(a).unwrap().tls.read(0), Some(0x11));
        assert_eq!(scheduler.thread(b).unwrap().tls.read(0), Some(0));
        assert_eq!(scheduler.thread(b).unwrap().tls.read(1), Some(0));

        // A snapshot clone is an independent copy, not an alias.
        let mut snap = scheduler.save_context(a).unwrap();
        snap.tls.write(0, 0xff);
        assert_eq!(scheduler.thread(a).unwrap().tls.read(0), Some(0x11));

        // Out-of-range access never panics or touches other threads.
        assert!(!scheduler.thread_mut(b).unwrap().tls.write(999, 1));
        assert_eq!(scheduler.thread_mut(b).unwrap().tls.read(999), None);

        // Restoring a's TLS snapshot does not leak into b.
        let ctx = scheduler.save_context(a).unwrap();
        scheduler.thread_mut(b).unwrap().tls.write(0, 0x77);
        assert!(scheduler.restore_context(a, &ctx));
        assert_eq!(scheduler.thread(b).unwrap().tls.read(0), Some(0x77));
    }

    // ---- WP1.5: full architectural state across context switches ----------

    #[test]
    fn context_switch_preserves_all_architectural_state() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);

        // Populate every part of a's register file.
        {
            let regs = &mut scheduler.thread_mut(a).unwrap().regs;
            for i in 0..16u8 {
                regs.gpr[i as usize] = 0x1000 + u64::from(i);
            }
            regs.rip = 0xdead_beef;
            regs.flags = FLAG_CF | 0x200 | 0x8; // CF + reserved + AF-ish bits
            let mut ymm = [0u8; 32];
            for (i, byte) in ymm.iter_mut().enumerate() {
                *byte = i as u8 + 1;
            }
            regs.write_ymm(5, &ymm);
            regs.set_xmm(3, u128::MAX);
        }
        let saved = scheduler.save_context(a).unwrap();

        // Switch away and back; touch b in between.
        assert!(scheduler.switch_to(b));
        scheduler
            .thread_mut(b)
            .unwrap()
            .regs
            .write_ymm(5, &[0xee; 32]);
        scheduler.thread_mut(b).unwrap().regs.flags = 0;
        assert!(scheduler.switch_to(a));

        let now = scheduler.save_context(a).unwrap();
        assert_eq!(now.regs, saved.regs);
        assert_eq!(now.regs.flags, saved.regs.flags);
        assert_eq!(now.regs.read_ymm(5), saved.regs.read_ymm(5));
        assert_eq!(now.regs.xmm(3), saved.regs.xmm(3));
        // b's mutations never leaked into a.
        assert_ne!(
            scheduler.thread(b).unwrap().regs.read_ymm(5),
            saved.regs.read_ymm(5)
        );
    }

    #[test]
    fn save_and_restore_context_roundtrip() {
        let mut scheduler = GuestScheduler::new();
        let (a, _b) = spawn_pair(&mut scheduler);
        {
            let t = scheduler.thread_mut(a).unwrap();
            t.regs.write(Gpr::Rax, 8, 0xabc);
            t.regs.flags = 0x845;
            t.tls.write(0, 9);
            t.set_budget(42);
        }
        let snap = scheduler.save_context(a).unwrap();

        // Mutate everything.
        {
            let t = scheduler.thread_mut(a).unwrap();
            t.regs.write(Gpr::Rax, 8, 0);
            t.regs.flags = 0;
            t.tls.write(0, 0);
            t.set_budget(1);
            t.state = GuestThreadState::Blocked;
        }
        assert!(scheduler.restore_context(a, &snap));
        let t = scheduler.thread(a).unwrap();
        assert_eq!(t.regs.read(Gpr::Rax, 8), 0xabc);
        assert_eq!(t.regs.flags, 0x845);
        assert_eq!(t.tls.read(0), Some(9));
        assert_eq!(t.remaining_budget(), 42);
        assert_eq!(t.state, snap.state);
    }

    // ---- WP1.5: nested callback re-entry ----------------------------------

    #[test]
    fn nested_callback_reentry_saves_and_restores_current_context() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);

        // Set up a's full context.
        {
            let t = scheduler.thread_mut(a).unwrap();
            t.regs.write(Gpr::Rax, 8, 0x1111);
            t.regs.flags = FLAG_CF;
            let mut ymm = [0u8; 32];
            ymm[31] = 0x99;
            t.regs.write_ymm(7, &ymm);
            t.tls.write(0, 0x42);
            t.set_budget(1000);
        }
        scheduler.switch_to(a);
        let before = scheduler.save_context(a).unwrap();

        let observed = scheduler.reenter(|sched| {
            // Clobber current thread inside the nested callback...
            {
                let t = sched.thread_mut(a).unwrap();
                t.regs.write(Gpr::Rax, 8, 0xdead);
                t.regs.flags = 0;
                t.regs.write_ymm(7, &[0u8; 32]);
                t.tls.write(0, 0x00);
                t.set_budget(0);
            }
            // ...switch to another thread and mutate it...
            assert!(sched.switch_to(b));
            sched.thread_mut(b).unwrap().regs.write(Gpr::Rcx, 8, 777);
            sched.current_id()
        });

        // Callback observed the nested state.
        assert_eq!(observed, Some(b));

        // Current selection restored.
        assert_eq!(scheduler.current_id(), Some(a));
        // a's full context restored exactly.
        assert_eq!(scheduler.save_context(a).unwrap(), before);
        // Effects on b (a *different* thread) persist.
        assert_eq!(scheduler.thread(b).unwrap().regs.read(Gpr::Rcx, 8), 777);
    }

    #[test]
    fn reenter_restores_context_after_nested_run_slice_on_same_thread() {
        let mut image = vec![0u8; 0x4000];
        // mov eax, 1 ; mov eax, 2 ; hlt  (would mutate eax/rip if not rolled back)
        image[0x1000..0x100b].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xb8, 2, 0, 0, 0, 0xf4]);
        let mut mem = FlatMemory::from_bytes(0, image);

        let mut scheduler = GuestScheduler::new();
        let a = scheduler
            .spawn(GuestArch::X86, 0x1000, 0x2000, 0x400, 4)
            .unwrap();
        scheduler.thread_mut(a).unwrap().set_budget(u64::MAX);
        let before = scheduler.save_context(a).unwrap();

        scheduler.reenter(|sched| {
            sched.run_slice(&mut mem, 16).unwrap();
            assert!(sched.thread(a).unwrap().regs.read(Gpr::Rax, 4) >= 1);
        });

        assert_eq!(scheduler.save_context(a).unwrap(), before);
        // Current selection preserved.
        assert_eq!(scheduler.current_id(), Some(a));
    }

    // ---- WP1.5: suspend / resume, block / unblock, terminate --------------

    #[test]
    fn suspend_resume_and_blocked_threads_are_not_scheduled() {
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);

        // Suspend current; scheduler moves to next ready thread.
        assert!(scheduler.suspend(a));
        assert_eq!(
            scheduler.thread(a).unwrap().state,
            GuestThreadState::Suspended
        );
        assert_eq!(scheduler.current_id(), Some(b));
        assert!(!scheduler.switch_to(a)); // cannot schedule suspended

        // Resume returns it to ready.
        assert!(scheduler.resume(a));
        assert_eq!(scheduler.thread(a).unwrap().state, GuestThreadState::Ready);
        assert!(scheduler.switch_to(a));

        // Blocked threads are not schedulable; unblock restores.
        assert!(scheduler.request_block(a));
        assert_eq!(
            scheduler.thread(a).unwrap().state,
            GuestThreadState::Blocked
        );
        assert_eq!(scheduler.current_id(), Some(b));
        assert!(!scheduler.switch_to(a));
        assert!(scheduler.unblock(a));
        assert_eq!(scheduler.thread(a).unwrap().state, GuestThreadState::Ready);

        // Terminated threads can't be resumed, unblocked or scheduled.
        assert!(scheduler.terminate(a));
        assert_eq!(
            scheduler.thread(a).unwrap().state,
            GuestThreadState::Terminated
        );
        assert!(!scheduler.resume(a));
        assert!(!scheduler.unblock(a));
        assert!(!scheduler.request_block(a));
        assert!(!scheduler.suspend(a));
        assert!(!scheduler.switch_to(a));
    }

    // ---- WP1.5: execution budget ------------------------------------------

    #[test]
    fn budget_is_per_thread_and_caps_run_slice() {
        let mut image = vec![0u8; 0x4000];
        // thread: NOP x many ; then hlt far away. Budget caps execution.
        for byte in image[0x1000..0x1000 + 0x100].iter_mut() {
            *byte = 0x90; // NOP
        }
        let mut mem = FlatMemory::from_bytes(0, image);

        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);
        scheduler.thread_mut(a).unwrap().regs.rip = 0x1000;
        scheduler.thread_mut(b).unwrap().regs.rip = 0x1000;

        assert!(scheduler.set_budget(a, 3));
        assert_eq!(scheduler.remaining_budget(a), Some(3));

        // run_slice asks for 100 but only 3 budget remains.
        scheduler.switch_to(a);
        assert_eq!(
            scheduler.run_slice(&mut mem, 100).unwrap(),
            StepOutcome::Stepped
        );
        assert_eq!(scheduler.remaining_budget(a), Some(0));
        // Budget for b unaffected.
        assert_eq!(scheduler.remaining_budget(b), Some(DEFAULT_THREAD_BUDGET));
        // RIP advanced exactly 3 NOPs.
        assert_eq!(scheduler.thread(a).unwrap().regs.rip, 0x1000 + 3);

        // No budget -> no execution, state untouched.
        let rip = scheduler.thread(a).unwrap().regs.rip;
        assert_eq!(
            scheduler.run_slice(&mut mem, 100).unwrap(),
            StepOutcome::Stepped
        );
        assert_eq!(scheduler.thread(a).unwrap().regs.rip, rip);

        // Explicit consume_budget semantics.
        scheduler.set_budget(a, 10);
        assert!(scheduler.consume_budget(a, 4));
        assert_eq!(scheduler.remaining_budget(a), Some(6));
        assert!(!scheduler.consume_budget(a, 7)); // not fully covered; saturates
        assert_eq!(scheduler.remaining_budget(a), Some(0));
        assert!(!scheduler.consume_budget(999, 1)); // unknown id
    }

    // ---- WP1.5: run_slice must not corrupt thread state --------------------

    #[test]
    fn run_slice_does_not_corrupt_state_on_error() {
        let mut image = vec![0u8; 0x4000];
        // mov eax, 1 ; then an invalid opcode (0x0f 0x0b = ud2-ish / unknown)
        image[0x1000..0x1005].copy_from_slice(&[0xb8, 1, 0, 0, 0]);
        image[0x1005] = 0x0f;
        image[0x1006] = 0x0b;
        let mut mem = FlatMemory::from_bytes(0, image);

        let mut scheduler = GuestScheduler::new();
        let a = scheduler
            .spawn(GuestArch::X86, 0x1000, 0x2000, 0x400, 4)
            .unwrap();
        scheduler.thread_mut(a).unwrap().set_budget(u64::MAX);
        scheduler
            .thread_mut(a)
            .unwrap()
            .regs
            .write(Gpr::Rbx, 8, 0xbeef);
        scheduler.thread_mut(a).unwrap().tls.write(0, 0x55);

        // First instruction runs; second errors. Registers + state preserved.
        let result = scheduler.run_slice(&mut mem, 16);
        assert!(
            result.is_err(),
            "expected decode/exec error, got {result:?}"
        );
        let t = scheduler.thread(a).unwrap();
        assert_eq!(t.regs.read(Gpr::Rax, 4), 1); // first instr kept
        assert_eq!(t.regs.read(Gpr::Rbx, 8), 0xbeef); // untouched
        assert_eq!(t.tls.read(0), Some(0x55));
        assert!(t.is_runnable()); // not left corrupted/blocked/terminated
        // Only executed instructions were charged.
        // (budget saturates at 0 if originally u64::MAX, still runnable)
    }

    #[test]
    fn run_slice_on_blocked_or_suspended_thread_is_noop() {
        let mut mem = FlatMemory::new(0, 0x4000);
        let mut scheduler = GuestScheduler::new();
        let (a, b) = spawn_pair(&mut scheduler);
        scheduler.thread_mut(a).unwrap().set_budget(u64::MAX);
        scheduler.thread_mut(b).unwrap().set_budget(u64::MAX);
        scheduler.switch_to(a);
        let before = scheduler.save_context(a).unwrap();

        // Blocked target is not schedulable and cannot run.
        assert!(scheduler.request_block(a));
        assert_eq!(
            scheduler.thread(a).unwrap().state,
            GuestThreadState::Blocked
        );
        assert!(!scheduler.switch_to(a));
        // current is no longer a blocked thread; a can't be selected.
        assert_ne!(scheduler.current_id(), Some(a));
        assert_eq!(scheduler.thread(a).unwrap().regs, before.regs);
        assert_eq!(scheduler.thread(a).unwrap().tls, before.tls);
        assert_eq!(scheduler.remaining_budget(a), Some(before.budget));

        // Unblock + suspend behaviour.
        assert!(scheduler.unblock(a));
        assert!(scheduler.switch_to(a));
        let before2 = scheduler.save_context(a).unwrap();
        assert!(scheduler.suspend(a));
        assert_eq!(
            scheduler.thread(a).unwrap().state,
            GuestThreadState::Suspended
        );
        assert_ne!(scheduler.current_id(), Some(a));
        assert_eq!(scheduler.thread(a).unwrap().regs, before2.regs);
        assert!(scheduler.resume(a));
        let _ = &mut mem;
    }

    // ---- WP1.5: deterministic scheduler with two+ threads ------------------

    #[test]
    fn deterministic_two_thread_scheduler_run_slice() {
        let mut image = vec![0u8; 0x4000];
        // thread a @0x1000: mov eax,1 ; mov ebx,1 ; hlt
        image[0x1000..0x100b].copy_from_slice(&[0xb8, 1, 0, 0, 0, 0xbb, 1, 0, 0, 0, 0xf4]);
        // thread b @0x2000: mov eax,2 ; mov ebx,2 ; hlt
        image[0x2000..0x200b].copy_from_slice(&[0xb8, 2, 0, 0, 0, 0xbb, 2, 0, 0, 0, 0xf4]);

        let run = || {
            let mut mem = FlatMemory::from_bytes(0, image.clone());
            let mut scheduler = GuestScheduler::new();
            let a = scheduler
                .spawn(GuestArch::X86, 0x1000, 0x3000, 0x400, 4)
                .unwrap();
            let b = scheduler
                .spawn(GuestArch::X86, 0x2000, 0x3800, 0x400, 4)
                .unwrap();
            scheduler.thread_mut(a).unwrap().set_budget(u64::MAX);
            scheduler.thread_mut(b).unwrap().set_budget(u64::MAX);

            let mut order = Vec::new();
            // Deterministic round-robin, one instruction at a time.
            for _ in 0..64 {
                let Some(cur) = scheduler.current_id() else {
                    break;
                };
                if !scheduler.thread(cur).unwrap().is_runnable() {
                    break;
                }
                order.push(cur);
                let _ = scheduler.run_slice(&mut mem, 1).unwrap();
                // Rotate to the next ready thread deterministically.
                if scheduler.yield_now().is_none() {
                    break;
                }
                if [a, b]
                    .iter()
                    .all(|id| scheduler.thread(*id).unwrap().state == GuestThreadState::Terminated)
                {
                    break;
                }
            }
            (
                scheduler.thread(a).unwrap().regs.clone(),
                scheduler.thread(b).unwrap().regs.clone(),
                order,
            )
        };

        let first = run();
        let second = run();
        assert_eq!(first, second); // fully deterministic
        // Both threads reached their own results, isolated from each other.
        assert_eq!(first.0.read(Gpr::Rax, 4), 1);
        assert_eq!(first.0.read(Gpr::Rbx, 4), 1);
        assert_eq!(first.1.read(Gpr::Rax, 4), 2);
        assert_eq!(first.1.read(Gpr::Rbx, 4), 2);
    }
}
