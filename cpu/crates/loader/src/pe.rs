//! PE32/PE32+ header parsing and RVA translation.
//!
//! Everything in this module works on a borrowed byte slice. All multi-byte
//! reads go through [`Reader`], which bounds-checks every access and reports a
//! `NexError::InvalidImage` instead of panicking. No raw pointer is ever
//! dereferenced.

use nexarch_common::{GuestArch, NexError, Result};

use crate::exports::{self, Export};
use crate::imports::{self, BoundImport, ImportDescriptor};
use crate::relocations::{self, RelocEntry};
use crate::tls::{self, TlsDirectory};

/// DOS `MZ` signature.
pub const DOS_MAGIC: u16 = 0x5A4D;
/// `PE\0\0` signature.
pub const PE_SIGNATURE: u32 = 0x0000_4550;
/// PE32 optional-header magic.
pub const PE32_MAGIC: u16 = 0x010B;
/// PE32+ optional-header magic.
pub const PE32PLUS_MAGIC: u16 = 0x020B;

/// Export data directory index.
pub const DIR_EXPORT: usize = 0;
/// Import data directory index.
pub const DIR_IMPORT: usize = 1;
/// Resource data directory index.
pub const DIR_RESOURCE: usize = 2;
/// Exception data directory index.
pub const DIR_EXCEPTION: usize = 3;
/// Base relocation data directory index.
pub const DIR_BASE_RELOC: usize = 5;
/// Debug data directory index.
pub const DIR_DEBUG: usize = 6;
/// TLS data directory index.
pub const DIR_TLS: usize = 9;
/// Load configuration data directory index.
pub const DIR_LOAD_CONFIG: usize = 10;
/// Bound import data directory index.
pub const DIR_BOUND_IMPORT: usize = 11;
/// Import address table data directory index.
pub const DIR_IAT: usize = 12;
/// Delay import data directory index.
pub const DIR_DELAY_IMPORT: usize = 13;

/// Minimum optional header size before the data-directory array, PE32.
const MIN_OPT32: usize = 96;
/// Minimum optional header size before the data-directory array, PE32+.
const MIN_OPT64: usize = 112;
/// Number of data directories defined by the PE spec.
const MAX_DIRECTORIES: usize = 16;
/// Guard against absurd section counts in hostile input.
const MAX_SECTIONS: usize = 96;
/// Guard against enormous images (we never allocate from `size_of_image`
/// during parsing, but mapping later would).
const MAX_IMAGE_SIZE: u32 = 512 * 1024 * 1024;
/// Cap on resource-directory entries walked from an untrusted image.
const MAX_RESOURCE_ENTRIES: usize = 262_144;
/// Resource trees are Type/Name/Language deep in practice; cap nesting.
const MAX_RESOURCE_DEPTH: u32 = 16;
/// Cap on `.pdata` entries accepted from an untrusted image.
const MAX_EXCEPTION_ENTRIES: usize = 1 << 20;
/// Cap on debug directory entries accepted from an untrusted image.
const MAX_DEBUG_ENTRIES: usize = 65_536;

/// PE `Machine` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Machine {
    /// `IMAGE_FILE_MACHINE_I386`.
    I386,
    /// `IMAGE_FILE_MACHINE_AMD64`.
    Amd64,
    /// Any other machine.
    Unknown(u16),
}

impl Machine {
    /// Decode a raw `Machine` field.
    #[must_use]
    pub const fn from_u16(raw: u16) -> Self {
        match raw {
            0x014C => Self::I386,
            0x8664 => Self::Amd64,
            other => Self::Unknown(other),
        }
    }

    /// Raw numeric value.
    #[must_use]
    pub const fn raw(self) -> u16 {
        match self {
            Self::I386 => 0x014C,
            Self::Amd64 => 0x8664,
            Self::Unknown(other) => other,
        }
    }

    /// Guest architecture, if this machine is supported.
    #[must_use]
    pub const fn arch(self) -> Option<GuestArch> {
        match self {
            Self::I386 => Some(GuestArch::X86),
            Self::Amd64 => Some(GuestArch::X64),
            Self::Unknown(_) => None,
        }
    }
}

/// One PE section header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// Eight-byte (NUL padded) section name.
    pub name: String,
    /// RVA of the first byte of the section.
    pub virtual_address: u32,
    /// Size of the section in memory. May exceed `raw_size` (zero fill).
    pub virtual_size: u32,
    /// File offset of the section's raw data.
    pub raw_offset: u32,
    /// Size of the section's raw data in the file.
    pub raw_size: u32,
    /// `IMAGE_SCN_*` flags.
    pub characteristics: u32,
}

impl Section {
    /// `IMAGE_SCN_MEM_EXECUTE`.
    pub const MEM_EXECUTE: u32 = 0x2000_0000;
    /// `IMAGE_SCN_MEM_READ`.
    pub const MEM_READ: u32 = 0x4000_0000;
    /// `IMAGE_SCN_MEM_WRITE`.
    pub const MEM_WRITE: u32 = 0x8000_0000;

    /// Size of the virtual span (the larger of virtual and raw size).
    #[must_use]
    pub const fn virtual_span(&self) -> u32 {
        if self.virtual_size >= self.raw_size {
            self.virtual_size
        } else {
            self.raw_size
        }
    }

    /// True when `rva` lies inside this section's virtual span.
    #[must_use]
    pub const fn contains_rva(&self, rva: u32) -> bool {
        let start = self.virtual_address as u64;
        let end = start + self.virtual_span() as u64;
        (rva as u64) >= start && (rva as u64) < end
    }
}

/// Summary of a validated resource directory tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceInfo {
    /// RVA of the root resource directory.
    pub root_rva: u32,
    /// Declared directory size in bytes.
    pub dir_size: u32,
    /// Entries in the root directory.
    pub root_entries: usize,
    /// Total directory entries across the whole tree.
    pub total_entries: usize,
    /// Leaf data entries (resources) found.
    pub leaf_count: usize,
    /// Deepest directory nesting reached (root is depth 1).
    pub max_depth: u32,
}

/// One `.pdata` `RUNTIME_FUNCTION` entry (RVAs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptionEntry {
    /// First RVA of the function.
    pub begin_rva: u32,
    /// One past the last RVA of the function.
    pub end_rva: u32,
    /// RVA of its `UNWIND_INFO`.
    pub unwind_rva: u32,
}

/// One `IMAGE_DEBUG_DIRECTORY` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugEntry {
    /// `IMAGE_DEBUG_TYPE_*`.
    pub entry_type: u32,
    /// `TimeDateStamp`.
    pub timestamp: u32,
    /// Major version.
    pub major_version: u16,
    /// Minor version.
    pub minor_version: u16,
    /// Size of the referenced debug data in the file.
    pub size_of_data: u32,
    /// RVA of the debug data in the image.
    pub address_of_raw_data: u32,
    /// File offset of the debug data.
    pub pointer_to_raw_data: u32,
}

/// A parsed PE image. The original file bytes are retained privately so that
/// [`Self::read_rva`] can borrow header and section data.
#[derive(Clone, Debug)]
pub struct PeImage {
    /// COFF machine field.
    pub machine: Machine,
    /// Guest architecture derived from `machine`.
    pub arch: GuestArch,
    /// Preferred load address.
    pub image_base: u64,
    /// Entry point RVA (zero when the image has no entry point).
    pub entry_rva: u32,
    /// Virtual size of the mapped image.
    pub size_of_image: u32,
    /// Size of headers, rounded up to `FileAlignment`.
    pub size_of_headers: u32,
    /// Section alignment (usually 0x1000).
    pub section_alignment: u32,
    /// File alignment (usually 0x200).
    pub file_alignment: u32,
    /// Section headers, in file order.
    pub sections: Vec<Section>,
    /// Standard (non-delay) import descriptors.
    pub imports: Vec<ImportDescriptor>,
    /// Named exports, sorted by name.
    pub exports: Vec<Export>,
    /// Base relocations, one entry per fixup.
    pub relocations: Vec<RelocEntry>,
    /// TLS directory, when present.
    pub tls: Option<TlsDirectory>,
    /// `IMAGE_SUBSYSTEM_*`.
    pub subsystem: u16,
    /// `IMAGE_DLLCHARACTERISTICS_*`.
    pub dll_characteristics: u16,

    /// Export ordinal base (`AddressOfFunctions` index zero).
    pub export_base: u32,
    /// Delay-load import descriptors.
    pub delay_imports: Vec<ImportDescriptor>,
    /// TLS callback addresses recorded while parsing.
    pub tls_callbacks: Vec<u64>,
    /// COFF `TimeDateStamp` (used to sanity-check bound imports).
    pub timestamp: u32,
    /// Bound-import descriptors, when a bound directory is present.
    pub bound_imports: Vec<BoundImport>,
    /// `.pdata` entries, when an exception directory is present.
    pub exceptions: Vec<ExceptionEntry>,
    /// RVA of the exception directory (`.pdata` array), zero when absent.
    /// `RtlLookupFunctionEntry` returns guest addresses inside this array.
    pub exception_rva: u32,
    /// Debug directory entries, when a debug directory is present.
    pub debug_entries: Vec<DebugEntry>,
    /// Validated resource tree summary, when a resource directory is present.
    pub resource_info: Option<ResourceInfo>,
    // Kept private: callers normally only need the parse and RVA helpers.
    raw: Vec<u8>,
}

impl PeImage {
    /// Parse a PE32 or PE32+ image from `bytes`.
    ///
    /// Every structure is bounds-checked; malformed input yields
    /// `NexError::InvalidImage` (or `Unsupported` for an unknown machine) and
    /// never panics.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let r = Reader::new(bytes);

        if r.u16(0)? != DOS_MAGIC {
            return Err(NexError::InvalidImage("dos signature"));
        }
        let pe_off = usize::try_from(r.u32(0x3C)?)
            .map_err(|_| NexError::InvalidImage("pe header offset"))?;
        if r.u32(pe_off)? != PE_SIGNATURE {
            return Err(NexError::InvalidImage("pe signature"));
        }

        let coff = pe_off
            .checked_add(4)
            .ok_or(NexError::InvalidImage("coff header"))?;
        let machine = Machine::from_u16(r.u16(coff)?);
        let arch = machine
            .arch()
            .ok_or(NexError::Unsupported("machine architecture"))?;
        let section_count = usize::from(r.u16(coff + 2)?);
        let timestamp = r.u32(coff + 4)?;
        let opt_size = usize::from(r.u16(coff + 16)?);
        let opt = coff
            .checked_add(20)
            .ok_or(NexError::InvalidImage("optional header"))?;
        let opt_end = opt
            .checked_add(opt_size)
            .ok_or(NexError::InvalidImage("optional header"))?;
        r.slice(opt, opt_size)?;

        let magic = r.u16(opt)?;
        let (dir_off, min_opt) = match magic {
            PE32_MAGIC => (96usize, MIN_OPT32),
            PE32PLUS_MAGIC => (112usize, MIN_OPT64),
            _ => return Err(NexError::InvalidImage("optional header magic")),
        };
        if opt_size < min_opt {
            return Err(NexError::InvalidImage("optional header too small"));
        }
        let is64 = magic == PE32PLUS_MAGIC;
        if is64 != (arch == GuestArch::X64) {
            return Err(NexError::InvalidImage(
                "optional header does not match machine",
            ));
        }

        let entry_rva = r.u32(opt + 16)?;
        let image_base = if is64 {
            r.u64(opt + 24)?
        } else {
            u64::from(r.u32(opt + 28)?)
        };
        let section_alignment = r.u32(opt + 32)?;
        let file_alignment = r.u32(opt + 36)?;
        let size_of_image = r.u32(opt + 56)?;
        let size_of_headers = r.u32(opt + 60)?;
        if size_of_image == 0 || size_of_image > MAX_IMAGE_SIZE {
            return Err(NexError::InvalidImage("size of image"));
        }
        // Both alignments are powers of two (FileAlignment never exceeds
        // SectionAlignment in a linked image; images built with a small
        // SectionAlignment equal to FileAlignment are fine and are mapped
        // page-aligned by the loader).
        if !section_alignment.is_power_of_two()
            || !file_alignment.is_power_of_two()
            || file_alignment > section_alignment
        {
            return Err(NexError::InvalidImage("alignment"));
        }
        if size_of_image % section_alignment != 0 {
            return Err(NexError::InvalidImage("size of image alignment"));
        }
        if size_of_headers % file_alignment != 0
            || size_of_headers > size_of_image
            || u64::from(size_of_headers) > bytes.len() as u64
        {
            return Err(NexError::InvalidImage("size of headers"));
        }
        let (subsystem, dll_characteristics) = if is64 {
            (r.u16(opt + 68)?, r.u16(opt + 70)?)
        } else {
            (r.u16(opt + 72)?, r.u16(opt + 74)?)
        };

        let num_dirs = r.u32(opt + dir_off - 4)? as usize;
        if num_dirs > MAX_DIRECTORIES {
            return Err(NexError::InvalidImage("data directory count"));
        }
        if num_dirs > opt_size.saturating_sub(dir_off) / 8 {
            return Err(NexError::InvalidImage("data directory truncated"));
        }
        let mut dirs = [(0u32, 0u32); MAX_DIRECTORIES];
        for (i, slot) in dirs.iter_mut().enumerate().take(num_dirs) {
            let base = opt + dir_off + i * 8;
            *slot = (r.u32(base)?, r.u32(base + 4)?);
        }
        let directory = |index: usize| -> (u32, u32) { dirs.get(index).copied().unwrap_or((0, 0)) };

        let sec_table = opt_end;
        if section_count > MAX_SECTIONS {
            return Err(NexError::InvalidImage("too many sections"));
        }
        r.slice(sec_table, section_count * 40)?;
        if u64::from(size_of_headers) < sec_table as u64 {
            return Err(NexError::InvalidImage("size of headers"));
        }
        let mut sections = Vec::with_capacity(section_count);
        for i in 0..section_count {
            let s = sec_table + i * 40;
            let name = Reader::fixed_string(bytes, s, 8);
            let virtual_size = r.u32(s + 8)?;
            let virtual_address = r.u32(s + 12)?;
            let raw_size = r.u32(s + 16)?;
            let raw_offset = r.u32(s + 20)?;
            let characteristics = r.u32(s + 36)?;
            if raw_size != 0 {
                if raw_offset % file_alignment != 0 {
                    return Err(NexError::InvalidImage("section raw offset alignment"));
                }
                let raw_off = usize::try_from(raw_offset)
                    .map_err(|_| NexError::InvalidImage("section raw offset"))?;
                let raw_len = usize::try_from(raw_size)
                    .map_err(|_| NexError::InvalidImage("section raw size"))?;
                r.slice(raw_off, raw_len)?;
            }
            // `VirtualSize == 0` and `VirtualSize < SizeOfRawData` both
            // occur in real toolchains: the mapped span is the larger of
            // the two, and the section must start on a SectionAlignment
            // boundary past the headers.
            let span = u64::from(virtual_size.max(raw_size));
            if virtual_address % section_alignment != 0 {
                return Err(NexError::InvalidImage("section address alignment"));
            }
            if span > 0 && u64::from(virtual_address) < u64::from(size_of_headers) {
                return Err(NexError::InvalidImage("section overlaps headers"));
            }
            let end = u64::from(virtual_address) + span;
            let aligned_end = end
                .checked_add(u64::from(section_alignment - 1))
                .map(|v| v & !(u64::from(section_alignment) - 1))
                .ok_or(NexError::InvalidImage("section outside image"))?;
            if end > u64::from(size_of_image) || aligned_end > u64::from(size_of_image) {
                return Err(NexError::InvalidImage("section outside image"));
            }
            sections.push(Section {
                name,
                virtual_address,
                virtual_size,
                raw_offset,
                raw_size,
                characteristics,
            });
        }
        // Mapped sections may not overlap each other.
        {
            let mut spans: Vec<(u64, u64)> = sections
                .iter()
                .filter(|s| s.virtual_span() > 0)
                .map(|s| {
                    (
                        u64::from(s.virtual_address),
                        u64::from(s.virtual_address) + u64::from(s.virtual_span()),
                    )
                })
                .collect();
            spans.sort_unstable();
            for pair in spans.windows(2) {
                if pair[1].0 < pair[0].1 {
                    return Err(NexError::InvalidImage("overlapping sections"));
                }
            }
        }
        // Every RVA-based directory that declares a size must declare a
        // range actually covered by the headers or a section. (The
        // security directory is a file offset, not an RVA, and is skipped.)
        for index in [
            DIR_EXPORT,
            DIR_IMPORT,
            DIR_RESOURCE,
            DIR_EXCEPTION,
            DIR_BASE_RELOC,
            DIR_DEBUG,
            DIR_TLS,
            DIR_LOAD_CONFIG,
            DIR_BOUND_IMPORT,
            DIR_IAT,
            DIR_DELAY_IMPORT,
        ] {
            let (rva, size) = directory(index);
            if rva == 0 {
                if size != 0 {
                    return Err(NexError::InvalidImage("data directory size without RVA"));
                }
            } else if size != 0
                && !range_covered(
                    rva,
                    u64::from(size),
                    size_of_image,
                    size_of_headers,
                    &sections,
                )
            {
                return Err(NexError::InvalidImage("data directory outside image"));
            }
        }

        let mut image = Self {
            machine,
            arch,
            image_base,
            entry_rva,
            size_of_image,
            size_of_headers,
            section_alignment,
            file_alignment,
            sections,
            imports: Vec::new(),
            exports: Vec::new(),
            relocations: Vec::new(),
            tls: None,
            subsystem,
            dll_characteristics,
            raw: bytes.to_vec(),
            export_base: 0,
            delay_imports: Vec::new(),
            tls_callbacks: Vec::new(),
            timestamp,
            bound_imports: Vec::new(),
            exceptions: Vec::new(),
            exception_rva: 0,
            debug_entries: Vec::new(),
            resource_info: None,
        };

        let (export_rva, export_size) = directory(DIR_EXPORT);
        let (exports, export_base) = exports::parse(&image, export_rva, export_size)?;
        image.exports = exports;
        image.export_base = export_base;

        let (import_rva, import_size) = directory(DIR_IMPORT);
        image.imports = imports::parse(&image, import_rva, import_size)?;
        // Validate every thunk table eagerly: a guest count must never be
        // able to send the loader walking outside the image later.
        for desc in &image.imports {
            imports::parse_thunks(&image, desc)?;
        }

        let (delay_rva, delay_size) = directory(DIR_DELAY_IMPORT);
        image.delay_imports = imports::parse_delay(&image, delay_rva, delay_size)?;
        for desc in &image.delay_imports {
            imports::parse_thunks(&image, desc)?;
        }

        let (bound_rva, bound_size) = directory(DIR_BOUND_IMPORT);
        image.bound_imports = imports::parse_bound(&image, bound_rva, bound_size)?;

        let (resource_rva, resource_size) = directory(DIR_RESOURCE);
        image.resource_info = parse_resources(&image, resource_rva, resource_size)?;

        let (exception_rva, exception_size) = directory(DIR_EXCEPTION);
        image.exception_rva = exception_rva;
        image.exceptions = parse_exceptions(&image, exception_rva, exception_size)?;

        let (debug_rva, debug_size) = directory(DIR_DEBUG);
        image.debug_entries = parse_debug(&image, debug_rva, debug_size)?;

        let (reloc_rva, reloc_size) = directory(DIR_BASE_RELOC);
        image.relocations = relocations::parse(&image, reloc_rva, reloc_size)?;

        let (tls_rva, tls_size) = directory(DIR_TLS);
        if tls_rva != 0 {
            let (dir, callbacks) = tls::parse(&image, tls_rva, tls_size)?;
            image.tls = Some(dir);
            image.tls_callbacks = callbacks;
        }

        if entry_rva != 0 && !image.contains_range(entry_rva, 1) {
            return Err(NexError::InvalidImage("entry point outside image"));
        }

        Ok(image)
    }

    /// Original file bytes.
    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw
    }

    /// Export ordinal base (`AddressOfFunctions` index zero).
    #[must_use]
    pub const fn export_base(&self) -> u32 {
        self.export_base
    }

    /// Delay-load import descriptors (parsed separately from [`Self::imports`]).
    #[must_use]
    pub fn delay_imports(&self) -> &[ImportDescriptor] {
        &self.delay_imports
    }

    /// TLS callback addresses (guest VAs) recorded while parsing.
    #[must_use]
    pub fn tls_callbacks(&self) -> &[u64] {
        &self.tls_callbacks
    }

    /// Section containing `rva`, including its virtual (zero-fill) tail.
    #[must_use]
    pub fn section_for_rva(&self, rva: u32) -> Option<&Section> {
        self.sections.iter().find(|s| s.contains_rva(rva))
    }

    /// True when `[rva, rva+len)` is fully covered by the headers or by
    /// section virtual spans (zero-filled tails included) inside the image.
    ///
    /// This is the check every directory/table parser runs before it
    /// trusts a guest-supplied pointer or count.
    #[must_use]
    pub(crate) fn contains_range(&self, rva: u32, len: u64) -> bool {
        range_covered(
            rva,
            len,
            self.size_of_image,
            self.size_of_headers,
            &self.sections,
        )
    }

    /// File offset for `rva`, when that RVA is backed by raw bytes.
    ///
    /// Returns `None` for RVAs in the zero-filled tail of a section and for
    /// RVAs that fall outside the file.
    #[must_use]
    pub fn offset_for_rva(&self, rva: u32) -> Option<usize> {
        let addr = u64::from(rva);
        if addr < u64::from(self.size_of_headers) {
            return usize::try_from(addr)
                .ok()
                .filter(|&off| off < self.raw.len());
        }
        let sec = self.section_for_rva(rva)?;
        let delta = usize::try_from(rva - sec.virtual_address).ok()?;
        if delta >= sec.raw_size as usize {
            return None; // virtual tail
        }
        let off = (sec.raw_offset as usize).checked_add(delta)?;
        (off < self.raw.len()).then_some(off)
    }

    /// Borrow `len` bytes at `rva`, if they are all backed by raw file data.
    ///
    /// Use [`Self::read_rva_owned`] when the range may include a zero-filled
    /// virtual tail.
    #[must_use]
    pub fn read_rva(&self, rva: u32, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let end = u64::from(rva).checked_add(len as u64)?;
        if u64::from(rva) < u64::from(self.size_of_headers) {
            let off = rva as usize;
            if end <= u64::from(self.size_of_headers) {
                return self.raw.get(off..off.checked_add(len)?);
            }
            return None;
        }
        let sec = self.section_for_rva(rva)?;
        let delta = (rva - sec.virtual_address) as usize;
        if delta.checked_add(len)? > sec.raw_size as usize {
            return None;
        }
        let off = (sec.raw_offset as usize).checked_add(delta)?;
        self.raw.get(off..off.checked_add(len)?)
    }

    /// Copy `len` bytes at `rva`, zero-filling any virtual tail.
    #[must_use]
    pub fn read_rva_owned(&self, rva: u32, len: usize) -> Option<Vec<u8>> {
        if len == 0 {
            return Some(Vec::new());
        }
        // Bounds-check before allocating: `len` is frequently derived
        // from an untrusted guest count.
        if !self.contains_range(rva, len as u64) {
            return None;
        }
        let mut out = vec![0u8; len];
        let addr = u64::from(rva);
        let end = addr.checked_add(len as u64)?;
        if addr < u64::from(self.size_of_headers) {
            let off = rva as usize;
            let n = len.min(self.raw.len().saturating_sub(off));
            out[..n].copy_from_slice(self.raw.get(off..off + n)?);
            return (end <= u64::from(self.size_of_headers)).then_some(out);
        }
        let sec = self.section_for_rva(rva)?;
        let delta = (rva - sec.virtual_address) as usize;
        if delta.checked_add(len)? > sec.virtual_span() as usize {
            return None;
        }
        let raw_len = sec.raw_size as usize;
        if delta < raw_len {
            let off = (sec.raw_offset as usize).checked_add(delta)?;
            let n = len
                .min(raw_len - delta)
                .min(self.raw.len().saturating_sub(off));
            out[..n].copy_from_slice(self.raw.get(off..off + n)?);
        }
        Some(out)
    }

    /// Resolve a forwarder string such as `DLL.Function` or `DLL.#12` against
    /// this image's own exports.
    ///
    /// This is useful for self-forwarders; cross-module forwarders are followed
    /// by [`crate::Loader`], which can load additional modules.
    #[must_use]
    pub fn resolve_forwarder(&self, name: &str) -> Option<&Export> {
        let target = name.rsplit('.').next()?;
        if let Some(ordinal) = target.strip_prefix('#') {
            let ordinal = ordinal.parse::<u32>().ok()?;
            exports::find_by_ordinal(&self.exports, u16::try_from(ordinal).ok()?)
        } else {
            exports::find_by_name(&self.exports, target)
        }
    }
}

/// Bounds-checked little-endian reader over a byte slice.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Wrap `bytes`.
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// Read one byte.
    pub(crate) fn u8(&self, off: usize) -> Result<u8> {
        self.slice(off, 1).map(|s| s[0])
    }

    /// Read a little-endian `u16`.
    pub(crate) fn u16(&self, off: usize) -> Result<u16> {
        let s = self.slice(off, 2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    /// Read a little-endian `u32`.
    pub(crate) fn u32(&self, off: usize) -> Result<u32> {
        let s = self.slice(off, 4)?;
        Ok(u16::from_le_bytes([s[0], s[1]]) as u32
            | (u16::from_le_bytes([s[2], s[3]]) as u32) << 16)
    }

    /// Read a little-endian `u64`.
    pub(crate) fn u64(&self, off: usize) -> Result<u64> {
        let s = self.slice(off, 8)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as u64
            | (u32::from_le_bytes([s[4], s[5], s[6], s[7]]) as u64) << 32)
    }

    /// Borrow a slice, with an explicit bounds check.
    pub(crate) fn slice(&self, off: usize, len: usize) -> Result<&'a [u8]> {
        let end = off
            .checked_add(len)
            .ok_or(NexError::InvalidImage("offset overflow"))?;
        self.bytes
            .get(off..end)
            .ok_or(NexError::InvalidImage("truncated image"))
    }

    /// Decode a fixed-size, NUL-padded ASCII field.
    pub(crate) fn fixed_string(bytes: &'a [u8], off: usize, len: usize) -> String {
        let field = bytes.get(off..off.saturating_add(len)).unwrap_or(&[]);
        let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).into_owned()
    }
}

/// True when `[rva, rva+len)` stays inside `size_of_image` and is covered
/// contiguously by the header area `[0, size_of_headers)` and/or section
/// virtual spans. A zero-length range is valid at any RVA in the image.
fn range_covered(
    rva: u32,
    len: u64,
    size_of_image: u32,
    size_of_headers: u32,
    sections: &[Section],
) -> bool {
    let start = u64::from(rva);
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    if end > u64::from(size_of_image) {
        return false;
    }
    if len == 0 {
        return true;
    }
    let mut cursor = start;
    while cursor < end {
        if cursor < u64::from(size_of_headers) {
            cursor = cursor.min(u64::from(size_of_headers)).min(end);
            continue;
        }
        let Some(sec) = sections.iter().find(|s| {
            let sec_start = u64::from(s.virtual_address);
            let sec_end = sec_start + u64::from(s.virtual_span());
            cursor >= sec_start && cursor < sec_end
        }) else {
            return false;
        };
        let sec_end = u64::from(sec.virtual_address) + u64::from(sec.virtual_span());
        cursor = sec_end.min(end);
    }
    true
}

fn le_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([bytes[off], bytes[off + 1]])
}

fn le_u32_pe(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

/// Validate a resource directory tree without trusting its entry counts.
///
/// The walk is iterative, bounded by the declared directory size, a total
/// entry cap and a depth cap, and any directory offset that repeats (a
/// cycle) is rejected. Leaf data ranges must lie inside the image.
fn parse_resources(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Option<ResourceInfo>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(None)
        } else {
            Err(NexError::InvalidImage(
                "resource directory size without RVA",
            ))
        };
    }
    if dir_size < 16 {
        return Err(NexError::InvalidImage("resource directory too small"));
    }
    let size = u64::from(dir_size);
    let mut info = ResourceInfo {
        root_rva: dir_rva,
        dir_size,
        root_entries: 0,
        total_entries: 0,
        leaf_count: 0,
        max_depth: 0,
    };
    let mut visited: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let mut stack: Vec<(u64, u32)> = vec![(0, 1)];
    while let Some((offset, depth)) = stack.pop() {
        if offset >= size || depth > MAX_RESOURCE_DEPTH {
            return Err(NexError::InvalidImage("resource directory depth or offset"));
        }
        if !visited.insert(offset) {
            return Err(NexError::InvalidImage("resource directory cycle"));
        }
        let abs = u64::from(dir_rva) + offset;
        let abs32 = u32::try_from(abs).map_err(|_| NexError::InvalidImage("resource RVA"))?;
        if offset + 16 > size {
            return Err(NexError::InvalidImage("resource directory truncated"));
        }
        let header = image
            .read_rva(abs32, 16)
            .ok_or(NexError::InvalidImage("resource directory truncated"))?;
        let count = usize::from(le_u16(header, 12)) + usize::from(le_u16(header, 14));
        info.total_entries = info.total_entries.saturating_add(count);
        if info.total_entries > MAX_RESOURCE_ENTRIES {
            return Err(NexError::InvalidImage("too many resource entries"));
        }
        if depth == 1 {
            info.root_entries = count;
        }
        info.max_depth = info.max_depth.max(depth);
        let entries_bytes = count as u64 * 8;
        if offset + 16 + entries_bytes > size {
            return Err(NexError::InvalidImage("resource entries outside directory"));
        }
        let entries_rva =
            u32::try_from(abs + 16).map_err(|_| NexError::InvalidImage("resource RVA"))?;
        let entries = image
            .read_rva_owned(entries_rva, entries_bytes as usize)
            .ok_or(NexError::InvalidImage("resource entries outside image"))?;
        let mut subdirs: Vec<(u64, u32)> = Vec::new();
        for i in 0..count {
            let name_field = le_u32_pe(&entries, i * 8);
            let data_field = le_u32_pe(&entries, i * 8 + 4);
            if name_field & 0x8000_0000 != 0 {
                let name_off = u64::from(name_field & 0x7FFF_FFFF);
                if name_off + 2 > size {
                    return Err(NexError::InvalidImage("resource name outside directory"));
                }
                let name_rva = u32::try_from(u64::from(dir_rva) + name_off)
                    .map_err(|_| NexError::InvalidImage("resource name RVA"))?;
                let len_bytes = image
                    .read_rva_owned(name_rva, 2)
                    .ok_or(NexError::InvalidImage("resource name outside image"))?;
                let chars = u64::from(le_u16(&len_bytes, 0));
                if name_off + 2 + chars * 2 > size {
                    return Err(NexError::InvalidImage("resource name outside directory"));
                }
            }
            if data_field & 0x8000_0000 != 0 {
                subdirs.push((u64::from(data_field & 0x7FFF_FFFF), depth + 1));
            } else {
                info.leaf_count += 1;
                let data_off = u64::from(data_field & 0x7FFF_FFFF);
                if data_off + 16 > size {
                    return Err(NexError::InvalidImage(
                        "resource data entry outside directory",
                    ));
                }
                let entry_rva = u32::try_from(u64::from(dir_rva) + data_off)
                    .map_err(|_| NexError::InvalidImage("resource data RVA"))?;
                let entry = image
                    .read_rva_owned(entry_rva, 16)
                    .ok_or(NexError::InvalidImage("resource data entry outside image"))?;
                let data_rva = le_u32_pe(&entry, 0);
                let data_len = le_u32_pe(&entry, 4);
                if data_len == 0 {
                    if data_rva > image.size_of_image {
                        return Err(NexError::InvalidImage("resource data outside image"));
                    }
                } else if !image.contains_range(data_rva, u64::from(data_len)) {
                    return Err(NexError::InvalidImage("resource data outside image"));
                }
            }
        }
        // Push reversed so processing order follows entry order.
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }
    Ok(Some(info))
}

/// Validate the exception (`.pdata`) directory: an array of 12-byte
/// `RUNTIME_FUNCTION` entries sorted by address, each naming a function
/// span inside a section and a plausible `UNWIND_INFO` (version 1).
fn parse_exceptions(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<ExceptionEntry>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(Vec::new())
        } else {
            Err(NexError::InvalidImage(
                "exception directory size without RVA",
            ))
        };
    }
    if dir_size == 0 || dir_size % 12 != 0 {
        return Err(NexError::InvalidImage("exception directory size"));
    }
    let count = (dir_size / 12) as usize;
    if count > MAX_EXCEPTION_ENTRIES {
        return Err(NexError::InvalidImage("too many exception entries"));
    }
    let bytes = image
        .read_rva_owned(dir_rva, count * 12)
        .ok_or(NexError::InvalidImage("exception directory outside image"))?;
    let mut out = Vec::with_capacity(count);
    let mut prev_end = 0u32;
    for i in 0..count {
        let begin = le_u32_pe(&bytes, i * 12);
        let end = le_u32_pe(&bytes, i * 12 + 4);
        let unwind = le_u32_pe(&bytes, i * 12 + 8);
        if begin == 0 || end <= begin || end > image.size_of_image || unwind == 0 {
            return Err(NexError::InvalidImage("exception entry range"));
        }
        if begin < prev_end {
            return Err(NexError::InvalidImage(
                "exception entries unsorted or overlapping",
            ));
        }
        let begin_sec = image.section_for_rva(begin).ok_or(NexError::InvalidImage(
            "exception function outside sections",
        ))?;
        let end_sec = image
            .section_for_rva(end - 1)
            .ok_or(NexError::InvalidImage(
                "exception function outside sections",
            ))?;
        if begin_sec.virtual_address != end_sec.virtual_address {
            return Err(NexError::InvalidImage(
                "exception function crosses sections",
            ));
        }
        let unwind_info = image
            .read_rva_owned(unwind, 4)
            .ok_or(NexError::InvalidImage("unwind info outside image"))?;
        if !(1..=2).contains(&(unwind_info[0] & 0b111)) {
            return Err(NexError::InvalidImage("unsupported unwind info version"));
        }
        out.push(ExceptionEntry {
            begin_rva: begin,
            end_rva: end,
            unwind_rva: unwind,
        });
        prev_end = end;
    }
    Ok(out)
}

/// Validate the debug directory: an array of 28-byte entries whose data
/// ranges (when present) must fit both the host file and the image.
fn parse_debug(image: &PeImage, dir_rva: u32, dir_size: u32) -> Result<Vec<DebugEntry>> {
    if dir_rva == 0 {
        return if dir_size == 0 {
            Ok(Vec::new())
        } else {
            Err(NexError::InvalidImage("debug directory size without RVA"))
        };
    }
    if dir_size == 0 || dir_size % 28 != 0 {
        return Err(NexError::InvalidImage("debug directory size"));
    }
    let count = (dir_size / 28) as usize;
    if count > MAX_DEBUG_ENTRIES {
        return Err(NexError::InvalidImage("too many debug entries"));
    }
    let bytes = image
        .read_rva_owned(dir_rva, count * 28)
        .ok_or(NexError::InvalidImage("debug directory outside image"))?;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let entry_type = le_u32_pe(&bytes, i * 28 + 12);
        let timestamp = le_u32_pe(&bytes, i * 28 + 4);
        let major_version = le_u16(&bytes, i * 28 + 8);
        let minor_version = le_u16(&bytes, i * 28 + 10);
        let size_of_data = le_u32_pe(&bytes, i * 28 + 16);
        let address_of_raw_data = le_u32_pe(&bytes, i * 28 + 20);
        let pointer_to_raw_data = le_u32_pe(&bytes, i * 28 + 24);
        if size_of_data > 0 {
            let file_end = u64::from(pointer_to_raw_data) + u64::from(size_of_data);
            if pointer_to_raw_data == 0
                || file_end > image.raw_bytes().len() as u64
                || (address_of_raw_data != 0
                    && !image.contains_range(address_of_raw_data, u64::from(size_of_data)))
            {
                return Err(NexError::InvalidImage("debug data outside image or file"));
            }
        }
        out.push(DebugEntry {
            entry_type,
            timestamp,
            major_version,
            minor_version,
            size_of_data,
            address_of_raw_data,
            pointer_to_raw_data,
        });
    }
    Ok(out)
}
