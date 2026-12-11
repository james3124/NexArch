//! Small helpers for temporarily making a guest page writable.
//!
//! The `WindowsMemory` passed to the loader is the authoritative guest
//! address space (a shared handle): bytes written here — section contents,
//! relocations, TLS templates and patched IAT slots — are immediately
//! visible to the CPU executor and to Win32 API calls holding other views
//! of the same memory, and a temporary protection change made here is
//! restored before the helper returns.

use nexarch_common::{GuestMemory, NexError, Protect, Result};
use nexarch_windows::WindowsMemory;

/// Temporarily switches the region containing `addr` to `ReadWrite` and
/// restores its original protection (and guard marker, if any) on drop.
pub(crate) struct Guard<'a> {
    mem: &'a mut WindowsMemory,
    region_base: u64,
    region_size: u64,
    restore: Option<(Protect, bool, bool)>,
}

impl<'a> Guard<'a> {
    /// Create a guard for the region containing `addr`.
    pub(crate) fn new(mem: &'a mut WindowsMemory, addr: u64) -> Result<Self> {
        // `query` returns an owned snapshot: the shared address space
        // cannot lend out references into its regions.
        let region = mem.query(addr).ok_or(NexError::InvalidAddress(addr))?;
        let (region_base, region_size, protect, guard, stack_guard) = (
            region.base,
            region.size,
            region.protect,
            region.guard,
            region.stack_guard,
        );
        let restore = if protect.writable() && !guard {
            None
        } else {
            // Suspend any guard marker while patching so the loader's own
            // write does not consume it; Drop puts both back.
            mem.protect_with_guard(region_base, region_size, Protect::ReadWrite, false)?;
            Some((protect, guard, stack_guard))
        };
        Ok(Self {
            mem,
            region_base,
            region_size,
            restore,
        })
    }

    /// Borrow the underlying memory.
    pub(crate) fn mem(&mut self) -> &mut WindowsMemory {
        self.mem
    }

    /// Read a `u16` without changing protections.
    pub(crate) fn read_u16(mem: &WindowsMemory, addr: u64) -> Result<u16> {
        mem.read_u16(addr)
    }

    /// Read a `u32` without changing protections.
    pub(crate) fn read_u32(mem: &WindowsMemory, addr: u64) -> Result<u32> {
        mem.read_u32(addr)
    }

    /// Read a `u64` without changing protections.
    pub(crate) fn read_u64(mem: &WindowsMemory, addr: u64) -> Result<u64> {
        mem.read_u64(addr)
    }

    /// Write a `u16` through a temporary `ReadWrite` protection.
    pub(crate) fn write_u16(mem: &'a mut WindowsMemory, addr: u64, value: u16) -> Result<()> {
        let mut guard = Self::new(mem, addr)?;
        guard.mem().write_u16(addr, value)
    }

    /// Write a `u32` through a temporary `ReadWrite` protection.
    pub(crate) fn write_u32(mem: &'a mut WindowsMemory, addr: u64, value: u32) -> Result<()> {
        let mut guard = Self::new(mem, addr)?;
        guard.mem().write_u32(addr, value)
    }

    /// Write a `u64` through a temporary `ReadWrite` protection.
    pub(crate) fn write_u64(mem: &'a mut WindowsMemory, addr: u64, value: u64) -> Result<()> {
        let mut guard = Self::new(mem, addr)?;
        guard.mem().write_u64(addr, value)
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if let Some((protect, guard, stack_guard)) = self.restore {
            // Best effort: a failed restoration cannot be reported from Drop.
            let _ = self
                .mem
                .protect(self.region_base, self.region_size, protect);
            if guard {
                let _ = if stack_guard {
                    self.mem.set_stack_guard(self.region_base, self.region_size)
                } else {
                    self.mem.set_guard(self.region_base, self.region_size, true)
                };
            }
        }
    }
}
