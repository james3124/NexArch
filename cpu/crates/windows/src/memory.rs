//! Guest virtual memory with Win32 reserve/commit/protect semantics.
//!
//! The address space is sparse: only committed pages own host bytes.  A
//! reservation is represented by one or more adjacent [`Region`]s; committing
//! a page splits the surrounding regions, so a reservation may end up as a
//! patchwork of committed and uncommitted pieces.  Every piece stays backed by
//! a real `Vec<u8>` of `size` bytes when committed, which is what the CPU
//! reads and writes through [`GuestMemory`].
//!
//! # Unified guest memory (Milestone 2 / WP2.1)
//!
//! `WindowsMemory` is the *authoritative* model of the guest address space.
//! It is a shared handle: the state lives in an `Rc<RefCell<…>>`, so
//! [`WindowsMemory::shared_view`] (also available through `Clone`) produces
//! another handle onto exactly the same regions.  The loader, the Win32 API
//! (`VirtualAlloc`/`VirtualFree`/`VirtualProtect`, heaps, …) and the CPU
//! (`CoreMemory` in `nexarch-core`) each hold their own handle/view, but
//! every write, protection change, commit/decommit and free performed
//! through any of them is immediately visible through all of them — there
//! is no snapshot/coalescing step anywhere.
//!
//! Because handles can be created freely, [`WindowsMemory::query`] and
//! [`WindowsMemory::regions`] return owned snapshots rather than references
//! into the shared state (a reference could not outlive the interior
//! borrow).  Use [`WindowsMemory::region_info`] when only the metadata of
//! a region is needed; it does not clone the backing bytes.  Callers that
//! need a genuinely independent address space can use
//! [`WindowsMemory::deep_clone`].
//!
//! The emulator is single-threaded (`Rc`, not `Arc`), matching the rest of
//! the session: handles must not be sent across threads.

use std::sync::{Arc, Mutex};

use nexarch_common::{GuestMemory, NexError, Protect, Result, align_up};

/// One page-aligned piece of the guest address space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    /// First guest address covered by the region.
    pub base: u64,
    /// Length in bytes (always a multiple of the page size).
    pub size: u64,
    /// Current protection.
    pub protect: Protect,
    /// `false` for reserved-but-uncommitted pages.
    pub committed: bool,
    /// `true` for a `PAGE_GUARD` page: the first access faults with a
    /// guard-page violation and clears the guard (one-shot semantics),
    /// unless this is also a stack guard page.
    pub guard: bool,
    /// `true` for a stack guard page (the uncommitted page below a stack):
    /// every access faults with a stack-overflow error instead of being
    /// one-shot, mirroring a fixed-size stack that cannot grow.
    pub stack_guard: bool,
    /// Backing bytes; empty unless `committed` is true.
    pub data: Vec<u8>,
}

impl Region {
    /// First guest address not covered by the region.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.base.saturating_add(self.size)
    }

    /// Metadata-only view of this region (no backing bytes are cloned).
    #[must_use]
    pub fn info(&self) -> MemoryMapEntry {
        MemoryMapEntry {
            base: self.base,
            size: self.size,
            protect: self.protect,
            committed: self.committed,
            guard: self.guard,
            stack_guard: self.stack_guard,
        }
    }
}

/// A contiguous `[base, base + size)` guest range, used in memory maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemoryRange {
    /// First guest address.
    pub base: u64,
    /// Length in bytes.
    pub size: u64,
}

impl MemoryRange {
    /// First guest address not covered by the range.
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.base.saturating_add(self.size)
    }

    /// Whether `addr` lies inside the range.
    #[must_use]
    pub const fn contains(&self, addr: u64) -> bool {
        addr >= self.base && addr < self.base.saturating_add(self.size)
    }
}

/// Metadata for one region piece: the diagnostics counterpart of [`Region`]
/// without its backing bytes.  This is also what `region_info` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryMapEntry {
    /// First guest address covered by the piece.
    pub base: u64,
    /// Length in bytes.
    pub size: u64,
    /// Current protection.
    pub protect: Protect,
    /// `false` for reserved-but-uncommitted pages.
    pub committed: bool,
    /// `PAGE_GUARD` marker.
    pub guard: bool,
    /// Stack-guard marker (implies `guard`).
    pub stack_guard: bool,
}

impl MemoryMapEntry {
    /// First guest address not covered by the piece.
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.base.saturating_add(self.size)
    }

    /// Whether `addr` lies inside the piece.
    #[must_use]
    pub const fn contains(&self, addr: u64) -> bool {
        addr >= self.base && addr < self.base.saturating_add(self.size)
    }
}

/// A snapshot of the guest memory map: every region piece plus coalesced
/// reserved / committed / uncommitted ranges and byte totals.
///
/// Obtain one from [`WindowsMemory::memory_map`] (or
/// [`WindowsMemory::memory_diagnostics`], which returns the same snapshot).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryMap {
    /// One entry per region piece, sorted by address.
    pub entries: Vec<MemoryMapEntry>,
    /// Whole reservations (a reservation is never coalesced with a
    /// neighbouring one, so `free` stays unambiguous).
    pub reserved_ranges: Vec<MemoryRange>,
    /// Committed pieces, coalesced across piece boundaries.
    pub committed_ranges: Vec<MemoryRange>,
    /// Reserved-but-uncommitted pieces, coalesced.
    pub uncommitted_ranges: Vec<MemoryRange>,
    /// Total bytes covered by reservations.
    pub reserved_bytes: u64,
    /// Total committed bytes.
    pub committed_bytes: u64,
    /// Total reserved-but-uncommitted bytes.
    pub uncommitted_bytes: u64,
    /// Total guard / stack-guard bytes.
    pub guard_bytes: u64,
    /// Guest page size the map was taken with.
    pub page_size: u64,
}

impl MemoryMap {
    /// Build a map from region pieces and whole reservations, coalescing
    /// adjacent committed (and adjacent uncommitted) pieces into ranges.
    #[must_use]
    pub fn from_entries(
        entries: Vec<MemoryMapEntry>,
        reserved_ranges: Vec<MemoryRange>,
        page_size: u64,
    ) -> Self {
        let coalesce = |want_committed: bool| {
            let mut ranges: Vec<MemoryRange> = Vec::new();
            for entry in &entries {
                if entry.committed != want_committed {
                    continue;
                }
                match ranges.last_mut() {
                    Some(last) if last.end() == entry.base => {
                        last.size = last.size.saturating_add(entry.size);
                    }
                    _ => ranges.push(MemoryRange {
                        base: entry.base,
                        size: entry.size,
                    }),
                }
            }
            ranges
        };
        let committed_ranges = coalesce(true);
        let uncommitted_ranges = coalesce(false);
        let reserved_bytes: u64 = if reserved_ranges.is_empty() {
            entries.iter().map(|e| e.size).sum()
        } else {
            reserved_ranges.iter().map(|r| r.size).sum()
        };
        let committed_bytes: u64 = committed_ranges.iter().map(|r| r.size).sum();
        let uncommitted_bytes: u64 = uncommitted_ranges.iter().map(|r| r.size).sum();
        let guard_bytes: u64 = entries.iter().filter(|e| e.guard).map(|e| e.size).sum();
        Self {
            entries,
            reserved_ranges,
            committed_ranges,
            uncommitted_ranges,
            reserved_bytes,
            committed_bytes,
            uncommitted_bytes,
            guard_bytes,
            page_size,
        }
    }

    /// Region pieces, sorted by address.
    #[must_use]
    pub fn entries(&self) -> &[MemoryMapEntry] {
        &self.entries
    }

    /// Whole reservations.
    #[must_use]
    pub fn reserved(&self) -> &[MemoryRange] {
        &self.reserved_ranges
    }

    /// Coalesced committed ranges.
    #[must_use]
    pub fn committed(&self) -> &[MemoryRange] {
        &self.committed_ranges
    }

    /// Coalesced reserved-but-uncommitted ranges.
    #[must_use]
    pub fn uncommitted(&self) -> &[MemoryRange] {
        &self.uncommitted_ranges
    }

    /// Ranges whose pieces carry exactly `protect` and are committed.
    #[must_use]
    pub fn ranges_with_protect(&self, protect: Protect) -> Vec<MemoryRange> {
        self.entries
            .iter()
            .filter(|e| e.committed && e.protect == protect)
            .map(|e| MemoryRange {
                base: e.base,
                size: e.size,
            })
            .collect()
    }

    /// The piece containing `addr`, if any.
    #[must_use]
    pub fn query(&self, addr: u64) -> Option<&MemoryMapEntry> {
        self.entries.iter().find(|e| e.contains(addr))
    }

    /// Human-readable diagnostics: totals plus the reserved, committed and
    /// uncommitted ranges with their protections and guard markers.
    #[must_use]
    pub fn format_diagnostics(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "guest memory map (page size {:#x}): reserved {:#x} bytes, committed {:#x}, \
             uncommitted {:#x}, guard {:#x}",
            self.page_size,
            self.reserved_bytes,
            self.committed_bytes,
            self.uncommitted_bytes,
            self.guard_bytes,
        );
        let _ = writeln!(out, "reserved ranges:");
        for range in &self.reserved_ranges {
            let _ = writeln!(
                out,
                "  {:#x}..{:#x} ({:#x} bytes)",
                range.base,
                range.end(),
                range.size
            );
        }
        let _ = writeln!(out, "committed ranges:");
        for range in &self.committed_ranges {
            let _ = writeln!(
                out,
                "  {:#x}..{:#x} ({:#x} bytes)",
                range.base,
                range.end(),
                range.size
            );
        }
        let _ = writeln!(out, "uncommitted ranges:");
        for range in &self.uncommitted_ranges {
            let _ = writeln!(
                out,
                "  {:#x}..{:#x} ({:#x} bytes)",
                range.base,
                range.end(),
                range.size
            );
        }
        let _ = writeln!(out, "region pieces:");
        for entry in &self.entries {
            let state = if entry.committed {
                "committed"
            } else {
                "reserved"
            };
            let guard = if entry.stack_guard {
                " stack-guard"
            } else if entry.guard {
                " guard"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  {:#x}..{:#x} ({:#x} bytes) {} {:?}{}",
                entry.base,
                entry.end(),
                entry.size,
                state,
                entry.protect,
                guard,
            );
        }
        out
    }
}

impl std::fmt::Display for MemoryMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.format_diagnostics())
    }
}

/// Error produced by an access to a stack guard page.  The message always
/// contains `stack overflow` so session exception dispatch can map it to
/// the Win32 `STATUS_STACK_OVERFLOW` code.
#[must_use]
pub fn stack_overflow_error(addr: u64) -> NexError {
    NexError::Other(format!("stack overflow: stack guard page at {addr:#x}"))
}

/// Error produced by the first access to a (non-stack) `PAGE_GUARD` page.
#[must_use]
pub fn guard_page_error(addr: u64) -> NexError {
    NexError::Other(format!("guard page violation at {addr:#x}"))
}

/// The actual address-space state behind every [`WindowsMemory`] handle.
#[derive(Debug)]
struct Inner {
    regions: Vec<Region>,
    next_base: u64,
    page_size: u64,
    /// Whole reservations, used to make `free` unambiguous even when two
    /// reservations happen to abut.
    reservations: Vec<(u64, u64)>,
}

/// Page-granular guest memory manager.
///
/// This is a shared handle onto one address space: cloning it (or calling
/// [`WindowsMemory::shared_view`]) creates another view of the *same*
/// regions, so writes/protection changes/free performed through any handle
/// are immediately visible through every other handle.
#[derive(Clone)]
pub struct WindowsMemory {
    inner: Arc<Mutex<Inner>>,
}

/// A shared [`GuestMemory`] view over a [`WindowsMemory`] address space.
///
/// This is simply another handle to the same authoritative regions; the
/// type alias exists so the CPU layer can name what it holds
/// (`Executor<WindowsMemoryView>`-style) without implying an owned copy.
pub type WindowsMemoryView = WindowsMemory;

impl Default for WindowsMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WindowsMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.inner.try_lock() {
            Ok(inner) => f
                .debug_struct("WindowsMemory")
                .field("page_size", &inner.page_size)
                .field("next_base", &inner.next_base)
                .field("regions", &inner.regions.len())
                .finish_non_exhaustive(),
            Err(_) => f
                .debug_struct("WindowsMemory")
                .field("page_size", &"<borrowed>")
                .finish_non_exhaustive(),
        }
    }
}

impl WindowsMemory {
    /// Lowest address handed out by the deterministic allocator.
    pub const DEFAULT_BASE: u64 = 0x1000_0000;

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_mut(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Create empty memory with 4 KiB pages and a deterministic allocator.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                regions: Vec::new(),
                next_base: Self::DEFAULT_BASE,
                page_size: 4096,
                reservations: Vec::new(),
            })),
        }
    }

    /// Another handle onto the *same* address space.  Writes, commits,
    /// frees and protection changes made through either handle are
    /// immediately visible through the other.
    #[must_use]
    pub fn shared_view(&self) -> WindowsMemoryView {
        self.clone()
    }

    /// Alias for [`WindowsMemory::shared_view`].
    #[must_use]
    pub fn view(&self) -> WindowsMemoryView {
        self.clone()
    }

    /// A genuinely independent copy of the current address space.  (Plain
    /// `Clone`/`shared_view` deliberately share state instead.)
    #[must_use]
    pub fn deep_clone(&self) -> Self {
        Self {
            inner: Arc::new(Mutex::new(self.lock().clone_inner())),
        }
    }

    /// Whether both handles refer to the same underlying address space.
    #[must_use]
    pub fn shares_address_space_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Guest page size (4096).
    #[must_use]
    pub fn page_size(&self) -> u64 {
        self.lock().page_size
    }

    /// Snapshot of all regions, sorted by address.  The regions are owned
    /// copies (backing bytes included); mutating them does not affect the
    /// address space.  Prefer [`WindowsMemory::region_infos`] /
    /// [`WindowsMemory::memory_map`] for metadata-only diagnostics.
    #[must_use]
    pub fn regions(&self) -> Vec<Region> {
        self.lock().regions.clone()
    }

    /// Metadata-only snapshot of all region pieces, sorted by address.
    #[must_use]
    pub fn region_infos(&self) -> Vec<MemoryMapEntry> {
        self.lock().regions.iter().map(Region::info).collect()
    }

    /// Whole reservations as ranges, sorted by address.
    #[must_use]
    pub fn reservations(&self) -> Vec<MemoryRange> {
        self.lock()
            .reservations
            .iter()
            .map(|&(base, size)| MemoryRange { base, size })
            .collect()
    }

    /// Alias for [`WindowsMemory::reservations`].
    #[must_use]
    pub fn reserved_ranges(&self) -> Vec<MemoryRange> {
        self.reservations()
    }

    /// Number of pieces in the sparse region list.
    #[must_use]
    pub fn region_count(&self) -> usize {
        self.lock().regions.len()
    }

    /// Number of committed pieces.
    #[must_use]
    pub fn committed_count(&self) -> usize {
        self.lock().regions.iter().filter(|r| r.committed).count()
    }

    /// Snapshot of the full memory map (reserved / committed / uncommitted
    /// ranges with protections and guard markers).
    #[must_use]
    pub fn memory_map(&self) -> MemoryMap {
        self.lock().memory_map()
    }

    /// Alias for [`WindowsMemory::memory_map`].
    #[must_use]
    pub fn memory_diagnostics(&self) -> MemoryMap {
        self.memory_map()
    }

    /// Human-readable memory-map diagnostics.
    #[must_use]
    pub fn format_memory_map(&self) -> String {
        self.memory_map().format_diagnostics()
    }

    /// Alias for [`WindowsMemory::format_memory_map`].
    #[must_use]
    pub fn format_memory_diagnostics(&self) -> String {
        self.format_memory_map()
    }

    /// Reserve a range.  A zero `base` asks the deterministic allocator for
    /// an address; otherwise `base` must be page aligned.  Overlapping
    /// reservations are rejected.  Returns the (aligned) base address.
    pub fn reserve(&mut self, base: u64, size: u64) -> Result<u64> {
        self.lock_mut().reserve(base, size)
    }

    /// Commit pages inside a reservation, zero-filling previously uncommitted
    /// pages and preserving bytes that were already committed.
    pub fn commit(&mut self, addr: u64, size: u64, protect: Protect) -> Result<()> {
        self.lock_mut().commit(addr, size, protect)
    }

    /// Decommit pages: backing bytes are released and protection resets to
    /// `PAGE_NOACCESS`, as on Windows.
    pub fn decommit(&mut self, addr: u64, size: u64) -> Result<()> {
        self.lock_mut().decommit(addr, size)
    }

    /// Change protection on already-committed pages.  Guard markers are
    /// preserved; use [`WindowsMemory::set_guard`] to change them.
    pub fn protect(&mut self, addr: u64, size: u64, protect: Protect) -> Result<()> {
        self.lock_mut().protect(addr, size, protect)
    }

    /// Change protection and set/clear the guard marker in one step (the
    /// `VirtualProtect` path for `PAGE_GUARD`).
    pub fn protect_with_guard(
        &mut self,
        addr: u64,
        size: u64,
        protect: Protect,
        guard: bool,
    ) -> Result<()> {
        self.lock_mut()
            .protect_with_guard(addr, size, protect, guard)
    }

    /// Mark (`guard == true`) or clear the `PAGE_GUARD` marker on a
    /// page-aligned range inside a reservation.  Clearing also clears any
    /// stack-guard marker.
    pub fn set_guard(&mut self, addr: u64, size: u64, guard: bool) -> Result<()> {
        self.lock_mut().set_guard(addr, size, guard, false)
    }

    /// Mark a page-aligned range (normally the single page below a stack)
    /// as a stack guard page: accesses fail with a stack-overflow error
    /// and the marker is *not* consumed.
    pub fn set_stack_guard(&mut self, addr: u64, size: u64) -> Result<()> {
        self.lock_mut().set_guard(addr, size, true, true)
    }

    /// Whether `addr` is on a guard page.
    #[must_use]
    pub fn is_guard_page(&self, addr: u64) -> bool {
        self.region_info(addr).is_some_and(|r| r.guard)
    }

    /// Whether `addr` is on a stack guard page.
    #[must_use]
    pub fn is_stack_guard_page(&self, addr: u64) -> bool {
        self.region_info(addr).is_some_and(|r| r.stack_guard)
    }

    /// Reserve and commit a range in one step (the `VirtualAlloc` fast path).
    pub fn allocate(&mut self, size: u64, protect: Protect) -> Result<u64> {
        self.lock_mut().allocate(size, protect)
    }

    /// Release the reservation containing `addr`.  `addr` may point anywhere
    /// inside it, mirroring the emulator-friendly `VirtualFree` wrapper.
    /// The release is immediately visible through every shared view.
    pub fn free(&mut self, addr: u64) -> Result<()> {
        self.lock_mut().free(addr)
    }

    /// Describe the region containing `addr`, committed or not.  Returns an
    /// owned snapshot because handles share one address space (see the
    /// module docs).
    #[must_use]
    pub fn query(&self, addr: u64) -> Option<Region> {
        self.lock().query(addr).cloned()
    }

    /// Metadata-only description of the region containing `addr`.
    #[must_use]
    pub fn region_info(&self, addr: u64) -> Option<MemoryMapEntry> {
        let inner = self.lock();
        inner.region_at(addr).map(|i| inner.regions[i].info())
    }

    /// Whether a single reservation covers the whole `[addr, addr+size)`
    /// range (with `size` rounded up to whole pages, as the mutating
    /// operations round it).
    #[must_use]
    pub fn reservation_covers(&self, addr: u64, size: u64) -> bool {
        let inner = self.lock();
        if size == 0 {
            return false;
        }
        let rounded = align_up(size, inner.page_size);
        let Some(end) = addr.checked_add(rounded) else {
            return false;
        };
        inner
            .reservations
            .iter()
            .any(|&(base, rsize)| addr >= base && end <= base.saturating_add(rsize))
    }

    /// Whether `addr` is committed and executable.
    #[must_use]
    pub fn is_executable(&self, addr: u64) -> bool {
        self.region_info(addr)
            .is_some_and(|r| r.committed && r.protect.executable())
    }

    /// Whether `addr` is committed.
    #[must_use]
    pub fn is_committed(&self, addr: u64) -> bool {
        self.region_info(addr).is_some_and(|r| r.committed)
    }

    /// Read up to `max` bytes as a NUL-terminated guest string.
    pub fn read_cstring(&self, addr: u64, max: usize) -> Result<String> {
        self.lock_mut().read_cstring(addr, max)
    }
}

impl Inner {
    fn clone_inner(&self) -> Inner {
        Inner {
            regions: self.regions.clone(),
            next_base: self.next_base,
            page_size: self.page_size,
            reservations: self.reservations.clone(),
        }
    }

    fn memory_map(&self) -> MemoryMap {
        let entries: Vec<MemoryMapEntry> = self.regions.iter().map(Region::info).collect();
        let reserved_ranges = self
            .reservations
            .iter()
            .map(|&(base, size)| MemoryRange { base, size })
            .collect();
        MemoryMap::from_entries(entries, reserved_ranges, self.page_size)
    }

    fn reserve(&mut self, base: u64, size: u64) -> Result<u64> {
        if size == 0 {
            return Err(NexError::InvalidConfig("zero-size reservation"));
        }
        let aligned_size = self.round_size(size)?;
        let base = if base == 0 {
            self.find_free_base(aligned_size)?
        } else {
            if base % self.page_size != 0 {
                return Err(NexError::InvalidAddress(base));
            }
            base
        };
        if self.overlaps(base, aligned_size) {
            return Err(NexError::InvalidConfig("overlapping reservation"));
        }
        let index = self.regions.partition_point(|r| r.base < base);
        self.regions.insert(
            index,
            Region {
                base,
                size: aligned_size,
                protect: Protect::None,
                committed: false,
                guard: false,
                stack_guard: false,
                data: Vec::new(),
            },
        );
        let r_index = self.reservations.partition_point(|&(b, _)| b < base);
        self.reservations.insert(r_index, (base, aligned_size));
        Ok(base)
    }

    fn commit(&mut self, addr: u64, size: u64, protect: Protect) -> Result<()> {
        self.set_committed(addr, size, protect, true)
    }

    fn decommit(&mut self, addr: u64, size: u64) -> Result<()> {
        self.set_committed(addr, size, Protect::None, false)
    }

    fn protect(&mut self, addr: u64, size: u64, protect: Protect) -> Result<()> {
        let (first, last) = self.split_range(addr, size)?;
        // Validate everything before mutating anything.
        if self.regions[first..last].iter().any(|r| !r.committed) {
            return Err(NexError::AccessDenied);
        }
        for region in &mut self.regions[first..last] {
            region.protect = protect;
        }
        Ok(())
    }

    fn protect_with_guard(
        &mut self,
        addr: u64,
        size: u64,
        protect: Protect,
        guard: bool,
    ) -> Result<()> {
        self.protect(addr, size, protect)?;
        self.set_guard(addr, size, guard, false)
    }

    fn set_guard(&mut self, addr: u64, size: u64, guard: bool, stack: bool) -> Result<()> {
        let (first, last) = self.split_range(addr, size)?;
        for region in &mut self.regions[first..last] {
            region.guard = guard;
            region.stack_guard = guard && stack;
        }
        Ok(())
    }

    fn allocate(&mut self, size: u64, protect: Protect) -> Result<u64> {
        let base = self.reserve(0, size)?;
        let aligned = self.round_size(size)?;
        self.commit(base, aligned, protect)?;
        Ok(base)
    }

    fn free(&mut self, addr: u64) -> Result<()> {
        let res = self
            .reservations
            .iter()
            .find(|&&(base, size)| addr >= base && addr < base.saturating_add(size))
            .copied()
            .ok_or(NexError::InvalidAddress(addr))?;
        let end = res.0.saturating_add(res.1);
        self.regions.retain(|r| r.base < res.0 || r.base >= end);
        self.reservations.retain(|&(b, _)| b != res.0);
        Ok(())
    }

    fn query(&self, addr: u64) -> Option<&Region> {
        self.region_at(addr).map(|i| &self.regions[i])
    }

    fn read_cstring(&mut self, addr: u64, max: usize) -> Result<String> {
        let mut bytes = Vec::with_capacity(max.min(4096));
        for i in 0..max {
            let mut b = [0u8; 1];
            self.read_bytes(addr.saturating_add(i as u64), &mut b)?;
            if b[0] == 0 {
                return Ok(String::from_utf8_lossy(&bytes).into_owned());
            }
            bytes.push(b[0]);
        }
        Err(NexError::InvalidConfig("unterminated guest string"))
    }

    fn read_bytes(&mut self, addr: u64, out: &mut [u8]) -> Result<()> {
        let end = addr
            .checked_add(out.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let mut cursor = addr;
        let mut offset = 0usize;
        while cursor < end {
            let index = self
                .region_at(cursor)
                .ok_or(NexError::InvalidAddress(cursor))?;
            // Guard pages fault on access.  A stack guard is persistent
            // (fixed-size stacks cannot grow into it); an ordinary guard
            // is one-shot and is consumed by the faulting access.
            if self.regions[index].stack_guard {
                return Err(stack_overflow_error(cursor));
            }
            if self.regions[index].guard {
                self.regions[index].guard = false;
                self.regions[index].stack_guard = false;
                return Err(guard_page_error(cursor));
            }
            let region = &self.regions[index];
            if !region.committed || !region.protect.readable() {
                return Err(NexError::AccessDenied);
            }
            let stop = region.end().min(end);
            let count =
                usize::try_from(stop - cursor).map_err(|_| NexError::InvalidAddress(cursor))?;
            let start = usize::try_from(cursor - region.base)
                .map_err(|_| NexError::InvalidAddress(cursor))?;
            let src = region
                .data
                .get(start..start.saturating_add(count))
                .ok_or(NexError::InvalidAddress(cursor))?;
            let dst = out
                .get_mut(offset..offset.saturating_add(count))
                .ok_or(NexError::InvalidAddress(cursor))?;
            dst.copy_from_slice(src);
            cursor = stop;
            offset += count;
        }
        Ok(())
    }

    fn write_bytes(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let end = addr
            .checked_add(bytes.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let mut cursor = addr;
        let mut offset = 0usize;
        while cursor < end {
            let index = self
                .region_at(cursor)
                .ok_or(NexError::InvalidAddress(cursor))?;
            if self.regions[index].stack_guard {
                return Err(stack_overflow_error(cursor));
            }
            if self.regions[index].guard {
                self.regions[index].guard = false;
                self.regions[index].stack_guard = false;
                return Err(guard_page_error(cursor));
            }
            let region = &mut self.regions[index];
            if !region.committed || !region.protect.writable() {
                return Err(NexError::AccessDenied);
            }
            let stop = region.end().min(end);
            let count =
                usize::try_from(stop - cursor).map_err(|_| NexError::InvalidAddress(cursor))?;
            let start = usize::try_from(cursor - region.base)
                .map_err(|_| NexError::InvalidAddress(cursor))?;
            let src = bytes
                .get(offset..offset.saturating_add(count))
                .ok_or(NexError::InvalidAddress(cursor))?;
            let dst = region
                .data
                .get_mut(start..start.saturating_add(count))
                .ok_or(NexError::InvalidAddress(cursor))?;
            dst.copy_from_slice(src);
            cursor = stop;
            offset += count;
        }
        Ok(())
    }

    // ----- internals -----------------------------------------------------

    fn round_size(&self, size: u64) -> Result<u64> {
        align_up(size, self.page_size)
            .checked_add(0)
            .ok_or(NexError::OutOfMemory)
    }

    fn overlaps(&self, base: u64, size: u64) -> bool {
        let end = base.saturating_add(size);
        self.regions.iter().any(|r| base < r.end() && r.base < end)
    }

    fn region_at(&self, addr: u64) -> Option<usize> {
        self.regions
            .iter()
            .position(|r| addr >= r.base && addr < r.end())
    }

    fn reservation_at(&self, addr: u64) -> Option<(u64, u64)> {
        self.reservations
            .iter()
            .copied()
            .find(|&(base, size)| addr >= base && addr < base.saturating_add(size))
    }

    fn find_free_base(&self, size: u64) -> Result<u64> {
        let mut candidate = self.next_base.max(WindowsMemory::DEFAULT_BASE);
        // Each step skips at least one region, so this cannot loop forever.
        for _ in 0..=self.regions.len() {
            let end = candidate.checked_add(size).ok_or(NexError::OutOfMemory)?;
            if !self.overlaps(candidate, size) {
                return Ok(candidate);
            }
            let blocker = self
                .regions
                .iter()
                .filter(|r| candidate < r.end() && r.base < end)
                .map(|r| r.end())
                .max()
                .ok_or(NexError::OutOfMemory)?;
            candidate = align_up(blocker, self.page_size);
        }
        Err(NexError::OutOfMemory)
    }

    /// Split the region containing `addr` so that a piece starts exactly at
    /// `addr`.  Returns the index of the piece beginning at `addr`.
    fn split_at(&mut self, addr: u64) -> Option<usize> {
        let i = self
            .regions
            .iter()
            .position(|r| addr >= r.base && addr < r.end());
        let i = match i {
            Some(i) => i,
            None => {
                return self
                    .regions
                    .iter()
                    .position(|r| addr == r.end())
                    .map(|i| i + 1);
            }
        };
        if self.regions[i].base == addr {
            return Some(i);
        }
        let offset = usize::try_from(addr - self.regions[i].base).ok()?;
        let mut right = self.regions[i].clone();
        right.base = addr;
        right.size = right.size.checked_sub(addr - self.regions[i].base)?;
        if right.committed {
            right.data = right.data.split_off(offset);
        }
        self.regions[i].size = addr - self.regions[i].base;
        self.regions[i].data.truncate(offset);
        self.regions.insert(i + 1, right);
        Some(i + 1)
    }

    /// Split at both ends of `addr..addr+size` and return the half-open index
    /// range of pieces fully inside it.
    fn split_range(&mut self, addr: u64, size: u64) -> Result<(usize, usize)> {
        if size == 0 {
            return Err(NexError::InvalidConfig("zero-size memory operation"));
        }
        if addr % self.page_size != 0 {
            return Err(NexError::InvalidAddress(addr));
        }
        let end = addr
            .checked_add(self.round_size(size)?)
            .ok_or(NexError::InvalidAddress(addr))?;
        if self.reservation_at(addr).is_none()
            || self.reservation_at(addr) != self.reservation_at(end.saturating_sub(1))
        {
            return Err(NexError::InvalidAddress(addr));
        }
        let first = self.split_at(addr).ok_or(NexError::InvalidAddress(addr))?;
        let last = self.split_at(end).ok_or(NexError::InvalidAddress(end))?;
        debug_assert!(first <= last);
        Ok((first, last))
    }

    fn zeroed(len: u64) -> Result<Vec<u8>> {
        let usize_len = usize::try_from(len).map_err(|_| NexError::OutOfMemory)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(usize_len)
            .map_err(|_| NexError::OutOfMemory)?;
        bytes.resize(usize_len, 0);
        Ok(bytes)
    }

    fn set_committed(
        &mut self,
        addr: u64,
        size: u64,
        protect: Protect,
        commit: bool,
    ) -> Result<()> {
        let (first, last) = self.split_range(addr, size)?;
        // Allocate before taking the mutable slice: a failed allocation must
        // not leave half-updated regions behind.
        let mut fresh = Vec::new();
        if commit {
            for region in &self.regions[first..last] {
                if !region.committed {
                    fresh.push(Self::zeroed(region.size)?);
                }
            }
        }
        let mut next = fresh.into_iter();
        for region in &mut self.regions[first..last] {
            if commit {
                if !region.committed {
                    region.data = next.next().unwrap_or_default();
                }
                region.committed = true;
                region.protect = protect;
                // Explicitly committing a page makes it ordinarily
                // accessible; a guard page below a stack is never part of
                // a commit range for the stack itself.
                region.guard = false;
                region.stack_guard = false;
            } else {
                region.committed = false;
                region.protect = Protect::None;
                region.guard = false;
                region.stack_guard = false;
                region.data.clear();
            }
        }
        Ok(())
    }
}

impl GuestMemory for WindowsMemory {
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        // `read` takes `&self` by trait design, but guard-page consumption
        // mutates metadata, so the shared state is borrowed mutably here.
        // The borrow is dropped when this call returns; no guest callback
        // runs while it is held.
        self.lock_mut().read_bytes(addr, out)
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        self.lock_mut().write_bytes(addr, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_is_deterministic_and_page_aligned() {
        let mut m = WindowsMemory::new();
        assert_eq!(m.page_size(), 4096);
        let a = m.reserve(0, 5000).unwrap();
        assert_eq!(a, WindowsMemory::DEFAULT_BASE);
        assert_eq!(m.query(a).map(|r| r.size), Some(8192));
        assert!(m.query(a).is_some_and(|r| !r.committed));
        let b = m.allocate(4096, Protect::ReadWrite).unwrap();
        assert_eq!(b, a + 8192); // the next page after the first reservation
        assert!(m.query(b).is_some_and(|r| r.committed));
    }

    #[test]
    fn commit_read_write_and_protection_faults() {
        let mut m = WindowsMemory::new();
        let base = m.allocate(8192, Protect::ReadWrite).unwrap();
        // Uncommitted / unmapped reads never panic.
        assert_eq!(m.read_u8(base - 1), Err(NexError::InvalidAddress(base - 1)));
        assert_eq!(
            m.read_u8(base + 8192),
            Err(NexError::InvalidAddress(base + 8192))
        );
        m.write_u32(base + 10, 0xdead_beef).unwrap();
        assert_eq!(m.read_u32(base + 10).unwrap(), 0xdead_beef);

        m.protect(base, 4096, Protect::Read).unwrap();
        assert_eq!(m.write_u8(base, 1), Err(NexError::AccessDenied));
        assert!(m.read_u8(base).is_ok());
        m.protect(base, 4096, Protect::None).unwrap();
        assert_eq!(m.read_u8(base), Err(NexError::AccessDenied));
        assert_eq!(m.write_u8(base, 1), Err(NexError::AccessDenied));
        m.protect(base, 4096, Protect::ReadExecute).unwrap();
        assert!(m.is_executable(base));
        assert!(!m.is_executable(base + 4096));
    }

    #[test]
    fn partial_commit_splits_and_preserves_bytes() {
        let mut m = WindowsMemory::new();
        let base = m.reserve(0, 0x8000).unwrap();
        m.commit(base + 0x1000, 0x2000, Protect::ReadWrite).unwrap();
        m.write_u64(base + 0x1800, 0x0123_4567_89ab_cdef).unwrap();
        assert_eq!(m.read_u64(base + 0x1800).unwrap(), 0x0123_4567_89ab_cdef);
        assert_eq!(m.query(base).map(|r| r.committed), Some(false));
        assert_eq!(m.query(base + 0x3000).map(|r| r.committed), Some(false));
        assert!(m.read_u8(base).is_err());
        m.commit(base + 0x1000, 0x2000, Protect::ReadWrite).unwrap();
        assert_eq!(m.read_u64(base + 0x1800).unwrap(), 0x0123_4567_89ab_cdef);
        m.decommit(base + 0x1000, 0x1000).unwrap();
        assert!(m.read_u8(base + 0x1800).is_err());
        assert!(m.query(base + 0x1000).is_some_and(|r| !r.committed));
    }

    #[test]
    fn page_ranges_include_their_last_page() {
        let mut m = WindowsMemory::new();
        let base = m.reserve(0, 0x4000).unwrap();
        m.commit(base, 0x1000, Protect::ReadWrite).unwrap();
        m.write_u32(base + 0xffc, 0x1234_5678).unwrap();
        m.protect(base, 0x1000, Protect::Read).unwrap();
        assert_eq!(m.read_u32(base + 0xffc).unwrap(), 0x1234_5678);
        assert_eq!(m.write_u32(base + 0xffc, 0), Err(NexError::AccessDenied));
        m.commit(base + 0x1000, 0x1000, Protect::ReadWrite).unwrap();
        m.write_u32(base + 0x1ffc, 0x8765_4321).unwrap();
        assert_eq!(m.read_u32(base + 0x1ffc).unwrap(), 0x8765_4321);
        assert!(m.query(base + 0x2000).is_some_and(|r| !r.committed));
    }

    #[test]
    fn reads_span_adjacent_regions() {
        let mut m = WindowsMemory::new();
        let base = m.reserve(0, 0x4000).unwrap();
        m.commit(base, 0x2000, Protect::ReadWrite).unwrap();
        m.commit(base + 0x2000, 0x2000, Protect::ReadWrite).unwrap();
        m.write(base + 0x1ffe, &[0xaa, 0xbb, 0xcc, 0xdd]).unwrap();
        let mut out = [0u8; 4];
        m.read(base + 0x1ffe, &mut out).unwrap();
        assert_eq!(out, [0xaa, 0xbb, 0xcc, 0xdd]);
        m.protect(base + 0x2000, 0x1000, Protect::None).unwrap();
        assert_eq!(m.read(base + 0x1ffe, &mut out), Err(NexError::AccessDenied));
    }

    #[test]
    fn overlap_and_alignment_are_rejected() {
        let mut m = WindowsMemory::new();
        let base = m.reserve(0, 0x2000).unwrap();
        assert!(m.reserve(base, 0x1000).is_err());
        assert!(m.reserve(base + 0x1000, 0x1000).is_err());
        assert!(m.reserve(base + 0x2000, 0x1000).is_ok());
        assert!(m.reserve(0x2001, 0x1000).is_err());
        assert!(m.commit(base + 1, 0x1000, Protect::ReadWrite).is_err());
        assert!(m.commit(base + 0x4000, 0x1000, Protect::ReadWrite).is_err());
        assert!(m.reserve(0, 0).is_err());
        assert!(m.read_u8(u64::MAX).is_err());
    }

    #[test]
    fn free_allows_reuse() {
        let mut m = WindowsMemory::new();
        let base = m.allocate(0x1000, Protect::ReadWrite).unwrap();
        m.free(base + 0x800).unwrap();
        assert!(m.query(base).is_none());
        let again = m.allocate(0x1000, Protect::ReadWrite).unwrap();
        assert_eq!(again, base);
        assert!(m.free(base + 0x1000).is_err());
    }

    #[test]
    fn cstring_helper() {
        let mut m = WindowsMemory::new();
        let base = m.allocate(0x1000, Protect::ReadWrite).unwrap();
        m.write(base, b"hello\0x").unwrap();
        assert_eq!(m.read_cstring(base, 32).unwrap(), "hello");
        assert!(m.read_cstring(base, 3).is_err());
    }

    #[test]
    fn shared_views_observe_writes_protection_and_free() {
        let mut api = WindowsMemory::new();
        let mut cpu_view = api.shared_view();
        assert!(api.shares_address_space_with(&cpu_view));

        let base = api.allocate(0x2000, Protect::ReadWrite).unwrap();
        // API -> CPU visibility.
        api.write_u32(base, 0x1111_2222).unwrap();
        assert_eq!(cpu_view.read_u32(base).unwrap(), 0x1111_2222);
        // CPU -> API visibility.
        cpu_view.write_u32(base + 4, 0x3333_4444).unwrap();
        assert_eq!(api.read_u32(base + 4).unwrap(), 0x3333_4444);

        // Protection changes are visible through every view, immediately.
        api.protect(base, 0x1000, Protect::Read).unwrap();
        assert_eq!(cpu_view.write_u8(base, 1), Err(NexError::AccessDenied));
        assert!(cpu_view.read_u8(base).is_ok());
        cpu_view.protect(base, 0x1000, Protect::ReadWrite).unwrap();
        api.write_u8(base, 7).unwrap();
        assert_eq!(cpu_view.read_u8(base).unwrap(), 7);

        // Commit/decommit via one view is visible via the other.
        api.decommit(base, 0x1000).unwrap();
        assert_eq!(
            cpu_view.read_u8(base),
            Err(NexError::AccessDenied),
            "decommitted page must fault in the CPU view too"
        );
        cpu_view.commit(base, 0x1000, Protect::ReadWrite).unwrap();
        assert_eq!(api.read_u8(base).unwrap(), 0);

        // Free via one view makes the other view fault.
        api.free(base).unwrap();
        assert!(cpu_view.query(base).is_none());
        assert!(cpu_view.read_u8(base).is_err());
        assert!(cpu_view.write_u8(base, 1).is_err());

        // A deep clone is independent (unlike a shared view).
        let mut independent = api.deep_clone();
        let other = independent.allocate(0x1000, Protect::ReadWrite).unwrap();
        assert!(api.query(other).is_none());
    }

    #[test]
    fn memory_map_diagnostics_report_reserved_committed_and_protected() {
        let mut m = WindowsMemory::new();
        let base = m.reserve(0x20_0000, 0x4000).unwrap();
        m.commit(base, 0x2000, Protect::ReadWrite).unwrap();
        m.protect(base + 0x1000, 0x1000, Protect::ReadExecute)
            .unwrap();
        m.set_guard(base + 0x1000, 0x1000, true).unwrap();

        let map = m.memory_map();
        assert_eq!(
            map.reserved_ranges,
            vec![MemoryRange { base, size: 0x4000 }]
        );
        assert_eq!(map.committed_bytes, 0x2000);
        assert_eq!(map.uncommitted_bytes, 0x2000);
        assert_eq!(map.guard_bytes, 0x1000);
        assert_eq!(
            map.committed_ranges,
            vec![MemoryRange { base, size: 0x2000 }]
        );
        assert_eq!(
            map.uncommitted_ranges,
            vec![MemoryRange {
                base: base + 0x2000,
                size: 0x2000
            }]
        );
        assert_eq!(
            map.ranges_with_protect(Protect::ReadExecute),
            vec![MemoryRange {
                base: base + 0x1000,
                size: 0x1000
            }]
        );
        assert!(map.query(base + 0x800).is_some_and(|e| e.committed));
        assert!(
            map.query(base + 0x1800)
                .is_some_and(|e| e.guard && e.protect == Protect::ReadExecute)
        );
        assert!(map.query(base + 0x3000).is_some_and(|e| !e.committed));

        let text = map.format_diagnostics();
        for needle in [
            "reserved ranges:",
            "committed ranges:",
            "uncommitted ranges:",
            "guard",
            "ReadExecute",
        ] {
            assert!(
                text.contains(needle),
                "diagnostics missing {needle:?}:\n{text}"
            );
        }
        assert!(text.contains(&format!("{base:#x}")));
        // The string form and the alias agree.
        assert_eq!(m.format_memory_map(), text);
        assert_eq!(m.memory_diagnostics(), map);
    }

    #[test]
    fn guard_page_is_one_shot() {
        let mut m = WindowsMemory::new();
        let base = m.allocate(0x2000, Protect::ReadWrite).unwrap();
        m.write_u32(base, 0xabcd).unwrap();
        m.set_guard(base, 0x1000, true).unwrap();
        assert!(m.is_guard_page(base));

        let err = m.read_u32(base).unwrap_err();
        assert!(
            err.to_string().contains("guard page"),
            "unexpected guard error: {err:?}"
        );
        // The faulting access consumed the guard.
        assert!(!m.is_guard_page(base));
        assert_eq!(m.read_u32(base).unwrap(), 0xabcd);

        // Same one-shot behaviour on the write path.
        m.set_guard(base + 0x1000, 0x1000, true).unwrap();
        assert!(m.write_u8(base + 0x1000, 1).is_err());
        m.write_u8(base + 0x1000, 2).unwrap();
        assert_eq!(m.read_u8(base + 0x1000).unwrap(), 2);
    }

    #[test]
    fn stack_guard_page_reports_stack_overflow() {
        let mut m = WindowsMemory::new();
        let stack_base = 0x7000_0000u64;
        let guard_base = stack_base - 0x1000;
        m.reserve(guard_base, 0x2000).unwrap();
        m.commit(stack_base, 0x1000, Protect::ReadWrite).unwrap();
        m.set_stack_guard(guard_base, 0x1000).unwrap();
        assert!(m.is_stack_guard_page(guard_base));
        assert!(m.is_guard_page(guard_base));

        let read_err = m.read_u8(guard_base).unwrap_err();
        assert!(
            read_err.to_string().contains("stack overflow"),
            "expected a stack-overflow error, got {read_err:?}"
        );
        let write_err = m.write_u8(guard_base, 1).unwrap_err();
        assert!(
            write_err.to_string().contains("stack overflow"),
            "expected a stack-overflow error, got {write_err:?}"
        );
        // The stack guard is not consumed by faulting accesses …
        assert!(m.is_stack_guard_page(guard_base));
        // … and the stack itself above it works normally.
        m.write_u32(stack_base, 42).unwrap();
        assert_eq!(m.read_u32(stack_base).unwrap(), 42);
        // Diagnostics flag the guard page.
        let map = m.memory_map();
        assert!(map.query(guard_base).is_some_and(|e| e.stack_guard));
        assert_eq!(map.guard_bytes, 0x1000);
    }
}
