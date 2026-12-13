//! Win32-style SEH frames and C++ unwind tables stored in guest memory.
//!
//! x86 uses a linked list of `EXCEPTION_REGISTRATION_RECORD`s rooted at
//! `FS:[0]`. NexArch models that root as a guest virtual address. Handlers are
//! guest code addresses: the core invokes them with an exception record on the
//! guest stack, which makes SEH part of real guest control flow rather than a
//! host-only data structure.
//!
//! The C++ table format here is the small, explicit subset NexArch emits for
//! compiler-generated fixtures: a header with a magic value, a count, and a
//! list of `try` ranges with their catch targets and stack adjustments. It is
//! deliberately validated and bounded; malformed tables are rejected.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]

use nexarch_common::{GuestMemory, NexError, Result};

/// `EXCEPTION_REGISTRATION_RECORD` layout shared by 32- and 64-bit guests
/// (addresses are stored at the guest pointer width).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestSehFrame {
    /// Guest address of this registration record itself (the
    /// establisher-frame pointer passed to FS:[0]-chain handlers).
    pub address: u64,
    /// Pointer to the previous frame, or zero for the last frame.
    pub previous: u64,
    /// Guest address of the exception handler.
    pub handler: u64,
}

/// Sentinel terminating a guest SEH chain.
pub const SEH_CHAIN_END: u64 = 0xffff_ffff;

/// Write a registration record at `address` and return its address.
pub fn install_frame<M: GuestMemory>(
    memory: &mut M,
    address: u64,
    previous: u64,
    handler: u64,
    width: u8,
) -> Result<u64> {
    match width {
        4 => {
            memory.write_u32(address, previous as u32)?;
            memory.write_u32(address + 4, handler as u32)?;
        }
        8 => {
            memory.write_u64(address, previous)?;
            memory.write_u64(address + 8, handler)?;
        }
        _ => return Err(NexError::InvalidConfig("invalid SEH pointer width")),
    }
    Ok(address)
}

/// Walk a guest SEH chain from `head`, with a hard cap to defeat cycles.
pub fn walk_chain<M: GuestMemory>(
    memory: &M,
    head: u64,
    width: u8,
    limit: usize,
) -> Result<Vec<GuestSehFrame>> {
    let mut frames = Vec::new();
    let mut current = head;
    for _ in 0..limit.min(256) {
        if current == 0 || current == SEH_CHAIN_END {
            break;
        }
        let (previous, handler) = match width {
            4 => (
                u64::from(memory.read_u32(current)?),
                u64::from(
                    memory.read_u32(
                        current
                            .checked_add(4)
                            .ok_or(NexError::InvalidAddress(current))?,
                    )?,
                ),
            ),
            8 => (
                memory.read_u64(current)?,
                memory.read_u64(
                    current
                        .checked_add(8)
                        .ok_or(NexError::InvalidAddress(current))?,
                )?,
            ),
            _ => return Err(NexError::InvalidConfig("invalid SEH pointer width")),
        };
        frames.push(GuestSehFrame {
            address: current,
            previous,
            handler,
        });
        if previous == current {
            return Err(NexError::InvalidImage("cyclic SEH chain"));
        }
        current = previous;
    }
    Ok(frames)
}

/// Serialized exception record passed to a guest handler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestExceptionRecord {
    /// Win32 exception code.
    pub code: u32,
    /// Guest fault address.
    pub address: u64,
    /// Exception flags.
    pub flags: u32,
    /// First exception parameter.
    pub parameter: u64,
}

impl GuestExceptionRecord {
    /// Encode into guest memory at `address`.
    pub fn write<M: GuestMemory>(&self, memory: &mut M, address: u64, width: u8) -> Result<()> {
        match width {
            4 => {
                memory.write_u32(address, self.code)?;
                memory.write_u32(address + 4, self.address as u32)?;
                memory.write_u32(address + 8, self.flags)?;
                memory.write_u32(address + 12, self.parameter as u32)?;
            }
            8 => {
                memory.write_u32(address, self.code)?;
                memory.write_u32(address + 4, 0)?;
                memory.write_u64(address + 8, self.address)?;
                memory.write_u32(address + 16, self.flags)?;
                memory.write_u64(address + 24, self.parameter)?;
            }
            _ => return Err(NexError::InvalidConfig("invalid exception record width")),
        }
        Ok(())
    }
}

/// Magic identifying a NexArch C++ unwind table.
pub const CXX_TABLE_MAGIC: [u8; 4] = *b"NEXC";

/// One try/catch action from a C++ unwind table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CxxAction {
    /// First guest address covered by the `try` block.
    pub try_start: u32,
    /// First guest address after the `try` block.
    pub try_end: u32,
    /// Guest address of the catch handler.
    pub catch_target: u32,
    /// Bytes to release from the guest stack before entering the handler.
    pub stack_adjust: u32,
}

/// A validated C++ unwind table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CxxUnwindTable {
    /// Actions sorted by `try_start`.
    pub actions: Vec<CxxAction>,
}

impl CxxUnwindTable {
    /// Parse a bounded table from bytes. Each action is 16 bytes after a
    /// 8-byte header: magic, version and a 16-bit action count.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 8 || bytes[..4] != CXX_TABLE_MAGIC {
            return Err(NexError::InvalidImage("c++ unwind table magic"));
        }
        let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
        let version = u16::from_le_bytes([bytes[6], bytes[7]]);
        if version != 1 {
            return Err(NexError::Unsupported("c++ unwind table version"));
        }
        if count > 256 || bytes.len() < 8 + count * 16 {
            return Err(NexError::InvalidImage("c++ unwind table length"));
        }
        let mut actions = Vec::with_capacity(count);
        for i in 0..count {
            let at = 8 + i * 16;
            let word = |offset: usize| -> u32 {
                u32::from_le_bytes(bytes[at + offset..at + offset + 4].try_into().unwrap())
            };
            let action = CxxAction {
                try_start: word(0),
                try_end: word(4),
                catch_target: word(8),
                stack_adjust: word(12),
            };
            if action.try_end < action.try_start || action.stack_adjust > 0x10_0000 {
                return Err(NexError::InvalidImage("c++ unwind action"));
            }
            actions.push(action);
        }
        actions.sort_by_key(|a| a.try_start);
        Ok(Self { actions })
    }

    /// Find the catch action covering `guest_rva`.
    #[must_use]
    pub fn find_catch(&self, guest_rva: u32) -> Option<CxxAction> {
        self.actions
            .iter()
            .find(|a| guest_rva >= a.try_start && guest_rva < a.try_end)
            .copied()
    }

    /// Serialize the table back to bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.actions.len() * 16);
        out.extend_from_slice(&CXX_TABLE_MAGIC);
        let count = self.actions.len().min(u16::MAX as usize) as u16;
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        for action in self.actions.iter().take(count as usize) {
            for value in [
                action.try_start,
                action.try_end,
                action.catch_target,
                action.stack_adjust,
            ] {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    #[test]
    fn guest_chain_installs_and_walks() {
        let mut memory = FlatMemory::new(0, 0x1000);
        install_frame(&mut memory, 0x100, 0, 0x300, 4).unwrap();
        install_frame(&mut memory, 0x200, 0x100, 0x400, 4).unwrap();
        let frames = walk_chain(&memory, 0x200, 4, 8).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].handler, 0x400);
        assert_eq!(frames[1].handler, 0x300);
        assert!(walk_chain(&memory, 0, 4, 8).unwrap().is_empty());
    }

    #[test]
    fn cxx_table_selects_catch_and_roundtrips() {
        let table = CxxUnwindTable {
            actions: vec![
                CxxAction {
                    try_start: 0x100,
                    try_end: 0x200,
                    catch_target: 0x500,
                    stack_adjust: 8,
                },
                CxxAction {
                    try_start: 0x200,
                    try_end: 0x300,
                    catch_target: 0x600,
                    stack_adjust: 16,
                },
            ],
        };
        let bytes = table.to_bytes();
        let parsed = CxxUnwindTable::parse(&bytes).unwrap();
        assert_eq!(parsed, table);
        assert_eq!(parsed.find_catch(0x180).unwrap().catch_target, 0x500);
        assert_eq!(parsed.find_catch(0x250).unwrap().catch_target, 0x600);
        assert!(parsed.find_catch(0x400).is_none());
    }

    #[test]
    fn malformed_tables_are_rejected() {
        assert!(CxxUnwindTable::parse(b"NOPE\0\0\0\0").is_err());
        let mut bad = CxxUnwindTable {
            actions: Vec::new(),
        }
        .to_bytes();
        bad[4] = 4;
        assert!(CxxUnwindTable::parse(&bad).is_err());
    }
}
