//! `nexarch-common` — vocabulary shared by every NexArch module.
//!
//! This crate is deliberately dependency-free. It defines the guest
//! architecture, the error type, the guest-memory contract, the
//! per-session compatibility-event aggregation ([`compat`]) and a few
//! numeric helpers. Higher layers (CPU translation, Windows compatibility,
//! PE loading, graphics translation) agree on these types and nothing else.

#![forbid(unsafe_op_in_unsafe_fn)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]

pub mod compat;

pub use compat::{CompatEvent, CompatEventKind, CompatEventLog};

use core::fmt;

/// Guest instruction set architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GuestArch {
    /// 32-bit x86 (IA-32).
    X86,
    /// 64-bit x86-64 (AMD64).
    X64,
}

impl GuestArch {
    /// Pointer width in bits.
    #[must_use]
    pub const fn bits(self) -> u8 {
        match self {
            Self::X86 => 32,
            Self::X64 => 64,
        }
    }

    /// Pointer width in bytes.
    #[must_use]
    pub const fn bytes(self) -> u8 {
        (self.bits() / 8) as u8
    }

    /// Short name used in logs and compatibility profiles.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::X64 => "x86-64",
        }
    }

    /// Map a PE `Machine` field to a guest architecture.
    #[must_use]
    pub const fn from_machine(machine: u16) -> Option<Self> {
        match machine {
            0x014c => Some(Self::X86), // IMAGE_FILE_MACHINE_I386
            0x8664 => Some(Self::X64), // IMAGE_FILE_MACHINE_AMD64
            _ => None,
        }
    }
}

impl fmt::Display for GuestArch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Page protection requested by guest code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protect {
    /// No access (`PAGE_NOACCESS`).
    None,
    /// Read only.
    Read,
    /// Read and write.
    ReadWrite,
    /// Read and execute.
    ReadExecute,
    /// Read, write and execute.
    ReadWriteExecute,
}

impl Protect {
    /// Whether execution is permitted.
    #[must_use]
    pub const fn executable(self) -> bool {
        matches!(self, Self::ReadExecute | Self::ReadWriteExecute)
    }

    /// Whether writing is permitted.
    #[must_use]
    pub const fn writable(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadWriteExecute)
    }

    /// Whether reading is permitted.
    #[must_use]
    pub const fn readable(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Decode Win32 `PAGE_*` constants.
    #[must_use]
    pub const fn from_win32(value: u32) -> Option<Self> {
        match value {
            0x01 => Some(Self::None),
            0x02 => Some(Self::Read),
            0x04 => Some(Self::ReadWrite),
            0x08 => Some(Self::ReadWrite), // PAGE_WRITECOPY
            0x10 => Some(Self::ReadExecute),
            0x20 => Some(Self::ReadExecute), // PAGE_EXECUTE_READCOPY
            0x40 => Some(Self::ReadWriteExecute),
            0x80 => Some(Self::ReadWriteExecute), // PAGE_EXECUTE_READWRITE
            _ => None,
        }
    }

    /// Win32 `PAGE_*` constant.
    #[must_use]
    pub const fn as_win32(self) -> u32 {
        match self {
            Self::None => 0x01,
            Self::Read => 0x02,
            Self::ReadWrite => 0x04,
            Self::ReadExecute => 0x10,
            Self::ReadWriteExecute => 0x40,
        }
    }
}

/// Errors shared by all NexArch modules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NexError {
    /// A PE/COFF image or other binary structure is malformed.
    InvalidImage(&'static str),
    /// Requested functionality is not implemented by this build.
    Unsupported(&'static str),
    /// Configuration is self-inconsistent.
    InvalidConfig(&'static str),
    /// An address is not mapped or misaligned.
    InvalidAddress(u64),
    /// A fixed budget would be exceeded.
    OutOfMemory,
    /// Protection or handle rights disallow the operation.
    AccessDenied,
    /// A named module, file or symbol was not found.
    NotFound(String),
    /// Host I/O failure.
    Io(String),
    /// Instruction decode failed at this address.
    Decode { address: u64 },
    /// An import could not be resolved by any native or compatibility DLL.
    UnresolvedImport(String),
    /// The CPU-based graphics layer rejected an operation.
    Graphics(String),
    /// Anything else.
    Other(String),
}

impl fmt::Display for NexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidImage(s) => write!(f, "invalid image: {s}"),
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::InvalidConfig(s) => write!(f, "invalid config: {s}"),
            Self::InvalidAddress(a) => write!(f, "invalid guest address {a:#x}"),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::AccessDenied => f.write_str("access denied"),
            Self::NotFound(s) => write!(f, "not found: {s}"),
            Self::Io(s) => write!(f, "io error: {s}"),
            Self::Decode { address } => write!(f, "decode failed at {address:#x}"),
            Self::UnresolvedImport(s) => write!(f, "unresolved import: {s}"),
            Self::Graphics(s) => write!(f, "graphics error: {s}"),
            Self::Other(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for NexError {}

impl From<std::io::Error> for NexError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// Result alias shared by every NexArch crate.
pub type Result<T> = core::result::Result<T, NexError>;

/// Round `value` up to a multiple of `alignment`, which must be nonzero.
#[must_use]
pub const fn align_up(value: u64, alignment: u64) -> u64 {
    debug_assert!(alignment != 0);
    let rem = value % alignment;
    if rem == 0 {
        value
    } else {
        // Saturating (windows-review HIGH-2): guest-controlled sizes near
        // u64::MAX otherwise panic in debug / wrap in release. Callers
        // validate ranges with checked arithmetic afterwards.
        value.saturating_add(alignment - rem)
    }
}

/// True when `addr..addr + len` does not overflow the 64-bit address space.
#[must_use]
pub const fn range_valid(addr: u64, len: u64) -> bool {
    addr.checked_add(len).is_some()
}

/// A byte-addressed guest memory view.
///
/// The CPU translator reads instruction bytes and operands through this
/// trait; the Windows virtual-memory manager implements it over committed
/// regions. Reads use `&self` and writes use `&mut self`, so an executor can
/// own its memory without interior mutability.
pub trait GuestMemory {
    /// Copy `out.len()` bytes starting at `addr`.
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()>;

    /// Write all of `bytes` starting at `addr`.
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()>;

    /// Read one little-endian byte.
    fn read_u8(&self, addr: u64) -> Result<u8> {
        let mut b = [0u8; 1];
        self.read(addr, &mut b)?;
        Ok(b[0])
    }

    /// Read one little-endian 16-bit word.
    fn read_u16(&self, addr: u64) -> Result<u16> {
        let mut b = [0u8; 2];
        self.read(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    /// Read one little-endian 32-bit word.
    fn read_u32(&self, addr: u64) -> Result<u32> {
        let mut b = [0u8; 4];
        self.read(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    /// Read one little-endian 64-bit word.
    fn read_u64(&self, addr: u64) -> Result<u64> {
        let mut b = [0u8; 8];
        self.read(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Write one little-endian byte.
    fn write_u8(&mut self, addr: u64, value: u8) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Write one little-endian 16-bit word.
    fn write_u16(&mut self, addr: u64, value: u16) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Write one little-endian 32-bit word.
    fn write_u32(&mut self, addr: u64, value: u32) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Write one little-endian 64-bit word.
    fn write_u64(&mut self, addr: u64, value: u64) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }
}

/// A mutable borrow of a memory view is itself a memory view. This lets an
/// executor borrow a caller's memory without taking ownership of it.
impl<M: GuestMemory + ?Sized> GuestMemory for &mut M {
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        (**self).read(addr, out)
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        (**self).write(addr, bytes)
    }
}

/// A flat owned memory implementation used by unit tests and the CPU harness.
#[derive(Debug, Clone)]
pub struct FlatMemory {
    bytes: Vec<u8>,
    base: u64,
}

impl FlatMemory {
    /// Allocate `size` zeroed bytes at guest address `base`.
    #[must_use]
    pub fn new(base: u64, size: usize) -> Self {
        Self {
            bytes: vec![0; size],
            base,
        }
    }

    /// Build memory from existing bytes.
    #[must_use]
    pub fn from_bytes(base: u64, bytes: Vec<u8>) -> Self {
        Self { bytes, base }
    }

    /// Guest address of the first byte.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Length in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Whether the memory is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Borrow the backing bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes
    }

    /// Mutably borrow the backing bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes
    }
}

impl GuestMemory for FlatMemory {
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        let start = addr
            .checked_sub(self.base)
            .ok_or(NexError::InvalidAddress(addr))?;
        let end = start
            .checked_add(out.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let slice = self
            .bytes
            .get(
                usize::try_from(start).map_err(|_| NexError::InvalidAddress(addr))?
                    ..usize::try_from(end).map_err(|_| NexError::InvalidAddress(addr))?,
            )
            .ok_or(NexError::InvalidAddress(addr))?;
        out.copy_from_slice(slice);
        Ok(())
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let start = addr
            .checked_sub(self.base)
            .ok_or(NexError::InvalidAddress(addr))?;
        let end = start
            .checked_add(bytes.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let start = usize::try_from(start).map_err(|_| NexError::InvalidAddress(addr))?;
        let end = usize::try_from(end).map_err(|_| NexError::InvalidAddress(addr))?;
        let dst = self
            .bytes
            .get_mut(start..end)
            .ok_or(NexError::InvalidAddress(addr))?;
        dst.copy_from_slice(bytes);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arch_properties() {
        assert_eq!(GuestArch::X86.bits(), 32);
        assert_eq!(GuestArch::X64.bytes(), 8);
        assert_eq!(GuestArch::from_machine(0x14c), Some(GuestArch::X86));
        assert_eq!(GuestArch::from_machine(0x8664), Some(GuestArch::X64));
        assert_eq!(GuestArch::from_machine(0), None);
        assert_eq!(GuestArch::X64.to_string(), "x86-64");
    }

    #[test]
    fn protect_roundtrip() {
        for p in [
            Protect::None,
            Protect::Read,
            Protect::ReadWrite,
            Protect::ReadExecute,
            Protect::ReadWriteExecute,
        ] {
            assert_eq!(Protect::from_win32(p.as_win32()), Some(p));
        }
        assert!(Protect::ReadExecute.executable());
        assert!(!Protect::ReadExecute.writable());
        assert!(Protect::ReadWriteExecute.writable());
        assert!(!Protect::None.readable());
    }

    #[test]
    fn flat_memory_little_endian() {
        let mut m = FlatMemory::new(0x1000, 16);
        m.write_u32(0x1004, 0x1234_5678).unwrap();
        assert_eq!(m.read_u8(0x1004).unwrap(), 0x78);
        assert_eq!(m.read_u16(0x1006).unwrap(), 0x1234);
        assert_eq!(m.read_u64(0x1004).unwrap(), 0x1234_5678);
        assert!(m.read_u8(0x1000 + 16).is_err());
        assert!(m.write_u32(0x0fff, 1).is_err());
    }

    #[test]
    fn alignment_and_ranges() {
        assert_eq!(align_up(0x1003, 8), 0x1008);
        assert_eq!(align_up(0x1000, 8), 0x1000);
        assert!(range_valid(u64::MAX - 1, 1));
        assert!(!range_valid(u64::MAX, 2));
    }
}
