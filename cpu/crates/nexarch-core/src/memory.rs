//! Composite guest memory used by the CPU executor.
//!
//! # Unified guest memory (Milestone 2 / WP2.1)
//!
//! `WindowsMemory` (in `nexarch-windows`) is the authoritative model of
//! the guest address space.  `CoreMemory` is the executor-facing view over
//! it: it holds a [`WindowsMemoryView`] handle onto the *same* regions the
//! loader mapped and the Win32 API mutates, so
//!
//! * bytes written by the loader (image sections, relocations, IAT
//!   patches) are readable/writable by the CPU with no snapshot copy,
//! * `VirtualAlloc`/`VirtualFree`/`VirtualProtect`, heap activity and
//!   direct `win32.memory` writes are immediately visible to the CPU
//!   (and vice versa), and
//! * freeing or protecting a range through the API makes the CPU fault
//!   on it at once.
//!
//! The only exception is a small fallback of flat regions
//! ([`FlatMemory`]) for synthetic host-side buffers that have no
//! `WindowsMemory` reservation — chiefly unaligned addresses handed to
//! [`CoreMemory::add`].  Reads/writes coalesce across a fallback/shared
//! boundary, but a fallback region has no reservation or protection
//! semantics of its own: if the shared memory later reserves a range a
//! fallback region also covers, the shared (authoritative) mapping wins.
//! Everything the loader, the API and the session stack setup allocate
//! goes through the shared memory, not the fallback.

use nexarch_common::{FlatMemory, GuestMemory, NexError, Protect, Result, align_up};
use nexarch_windows::{MemoryMap, MemoryMapEntry, MemoryRange, WindowsMemory};

/// Guest memory for the CPU executor: a shared view over the authoritative
/// [`WindowsMemory`] plus a small flat fallback for synthetic buffers
/// (see the module docs).
#[derive(Debug)]
pub struct CoreMemory {
    /// Shared authoritative address space.
    view: WindowsMemory,
    /// Flat synthetic regions with no shared reservation behind them.
    fallback: Vec<(u64, FlatMemory)>,
    /// Exact `[base, base+len)` ranges handed to `add`/`replace`/
    /// `add_stack`.  Shared reservations are page-rounded, so without
    /// this list an `add` of one byte inside a previously added page
    /// would look indistinguishable from an overlapping `add`.
    added: Vec<(u64, u64)>,
}

impl Default for CoreMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreMemory {
    /// Create an address space whose shared memory is a fresh, private
    /// [`WindowsMemory`] (visible to nobody else until
    /// [`CoreMemory::shared_view`] is taken).
    #[must_use]
    pub fn new() -> Self {
        Self {
            view: WindowsMemory::new(),
            fallback: Vec::new(),
            added: Vec::new(),
        }
    }

    /// Create the executor view over an existing authoritative memory —
    /// the normal session wiring, where the view is
    /// `win32.memory.shared_view()`.
    #[must_use]
    pub fn with_shared_memory(view: WindowsMemory) -> Self {
        Self {
            view,
            fallback: Vec::new(),
            added: Vec::new(),
        }
    }

    /// Alias for [`CoreMemory::with_shared_memory`].
    #[must_use]
    pub fn from_shared_memory(view: WindowsMemory) -> Self {
        Self::with_shared_memory(view)
    }

    /// Alias for [`CoreMemory::with_shared_memory`].
    #[must_use]
    pub fn from_windows_memory(view: WindowsMemory) -> Self {
        Self::with_shared_memory(view)
    }

    /// The shared authoritative memory behind this view.
    #[must_use]
    pub fn windows_memory(&self) -> &WindowsMemory {
        &self.view
    }

    /// Mutably borrow the shared authoritative memory (reserve / commit /
    /// protect / free through the CPU-side handle; every other view sees
    /// the change immediately).
    pub fn windows_memory_mut(&mut self) -> &mut WindowsMemory {
        &mut self.view
    }

    /// Another shared handle onto the same address space (e.g. to hand to
    /// the loader or keep beside `Win32`).
    #[must_use]
    pub fn shared_view(&self) -> WindowsMemory {
        self.view.shared_view()
    }

    /// Whether this view and `other` share one address space.
    #[must_use]
    pub fn shares_memory_with(&self, other: &WindowsMemory) -> bool {
        self.view.shares_address_space_with(other)
    }

    /// Add a region at `base` with `ReadWriteExecute` protection (the
    /// historical `CoreMemory::add` behaviour: flat regions could be read,
    /// written and executed).  Returns false if the range overlaps an
    /// existing region.  Page-aligned ranges are reserved/committed in
    /// the shared memory, so they are visible through Win32 as well;
    /// unaligned ranges fall back to a flat synthetic region.
    pub fn add(&mut self, base: u64, bytes: Vec<u8>) -> bool {
        self.add_with_protect(base, bytes, Protect::ReadWriteExecute)
    }

    /// Like [`CoreMemory::add`], with an explicit final protection.  The
    /// bytes are written while the pages are writable and the requested
    /// protection is applied afterwards; pages that already exist inside
    /// a reservation and are writable keep their current protection.
    pub fn add_with_protect(&mut self, base: u64, bytes: Vec<u8>, protect: Protect) -> bool {
        let len = bytes.len() as u64;
        if len == 0 {
            return true;
        }
        let Some(end) = base.checked_add(len) else {
            return false;
        };
        self.prune_added();
        if self.exact_overlap(base, len) {
            return false;
        }

        // Inside an existing reservation: write into it in place.
        if self.view.reservation_covers(base, len) {
            return self.write_into_existing(base, &bytes, protect) == Ok(()) && {
                self.added.push((base, len));
                true
            };
        }

        let page = self.view.page_size();
        if base % page == 0 {
            // Fresh page-aligned range: reserve + commit in the shared
            // memory so every interface sees it.
            if self.shared_overlaps(base, end) {
                return false;
            }
            if self.view.reserve(base, len).is_err() {
                return false;
            }
            let commit_protect = if protect.writable() {
                protect
            } else {
                Protect::ReadWrite
            };
            let written = self
                .view
                .commit(base, len, commit_protect)
                .and_then(|()| self.view.write(base, &bytes))
                .and_then(|()| {
                    if protect == commit_protect {
                        Ok(())
                    } else {
                        self.view.protect(base, len, protect)
                    }
                });
            if written.is_ok() {
                self.added.push((base, len));
                return true;
            }
            let _ = self.view.free(base);
            return false;
        }

        // Unaligned synthetic buffer: flat fallback, but never on top of
        // a shared reservation (the authoritative mapping would shadow
        // it unpredictably).
        if self.shared_overlaps(base, end) {
            return false;
        }
        self.fallback
            .push((base, FlatMemory::from_bytes(base, bytes)));
        self.added.push((base, len));
        true
    }

    /// Reserve a stack of `size` bytes at `base` in the shared memory,
    /// with `ReadWrite` protection and a stack guard page immediately
    /// below it.  Accessing the guard page fails with a stack-overflow
    /// error through every view.  Returns false on overlap/misalignment.
    pub fn add_stack(&mut self, base: u64, size: u64) -> bool {
        if size == 0 {
            return false;
        }
        let page = self.view.page_size();
        if base % page != 0 {
            return false;
        }
        let Some(guard_base) = base.checked_sub(page) else {
            return false;
        };
        self.prune_added();
        if self.exact_overlap(base, size) || self.exact_overlap(guard_base, page) {
            return false;
        }
        if self.view.reservation_covers(base, size) {
            // A reservation already covers the stack; it only counts as a
            // guarded stack if the guard page is in the same reservation.
            if !self
                .view
                .reservation_covers(guard_base, page.saturating_add(size))
                || self.view.commit(base, size, Protect::ReadWrite).is_err()
                || self.view.set_stack_guard(guard_base, page).is_err()
            {
                return false;
            }
        } else if self.shared_overlaps(guard_base, base.saturating_add(size))
            || self
                .view
                .reserve(guard_base, size.saturating_add(page))
                .is_err()
            || self.view.commit(base, size, Protect::ReadWrite).is_err()
            || self.view.set_stack_guard(guard_base, page).is_err()
        {
            return false;
        }
        self.added.push((guard_base, page));
        self.added.push((base, size));
        true
    }

    /// Replace the bytes of the region starting at `base`, preserving its
    /// address. Used when a PE image is reloaded. Returns false if the
    /// new range cannot be placed (it overlaps another region, or it
    /// outgrows the reservation that covers `base`).
    pub fn replace(&mut self, base: u64, bytes: Vec<u8>) -> bool {
        if let Some((_, region)) = self.fallback.iter_mut().find(|(b, _)| *b == base) {
            *region = FlatMemory::from_bytes(base, bytes.clone());
            let len = bytes.len() as u64;
            self.added.retain(|&(b, _)| b != base);
            self.added.push((base, len));
            return true;
        }
        self.prune_added();
        self.added.retain(|&(b, _)| b != base);
        self.add_with_protect(base, bytes, Protect::ReadWriteExecute)
    }

    /// Number of backing pieces: shared-memory regions plus fallback
    /// regions.
    #[must_use]
    pub fn region_count(&self) -> usize {
        self.view.region_count() + self.fallback.len()
    }

    /// Number of flat fallback regions (synthetic buffers with no shared
    /// reservation behind them).
    #[must_use]
    pub fn fallback_region_count(&self) -> usize {
        self.fallback.len()
    }

    /// Unified memory-map diagnostics: the shared memory map plus any
    /// fallback regions presented as committed `ReadWriteExecute` pieces.
    #[must_use]
    pub fn memory_map(&self) -> MemoryMap {
        let mut entries = self.view.region_infos();
        let mut reserved = self.view.reservations();
        for (base, region) in &self.fallback {
            let size = region.len() as u64;
            entries.push(MemoryMapEntry {
                base: *base,
                size,
                protect: Protect::ReadWriteExecute,
                committed: true,
                guard: false,
                stack_guard: false,
            });
            reserved.push(MemoryRange { base: *base, size });
        }
        entries.sort_by_key(|e| e.base);
        reserved.sort_by_key(|r| r.base);
        MemoryMap::from_entries(entries, reserved, self.view.page_size())
    }

    /// Alias for [`CoreMemory::memory_map`].
    #[must_use]
    pub fn memory_diagnostics(&self) -> MemoryMap {
        self.memory_map()
    }

    /// Human-readable unified memory-map diagnostics.
    #[must_use]
    pub fn format_memory_map(&self) -> String {
        self.memory_map().format_diagnostics()
    }

    // ----- internals -----------------------------------------------------

    fn prune_added(&mut self) {
        let fallback = &self.fallback;
        // A range added through the shared memory stays "occupied" only
        // while its reservation still exists (an API `free` may have
        // released it); a fallback range is its own backing.
        self.added.retain(|&(base, len)| {
            fallback
                .iter()
                .any(|&(b, ref r)| b == base && r.len() as u64 == len)
                || self.view.reservation_covers(base, len)
        });
    }

    fn exact_overlap(&self, base: u64, len: u64) -> bool {
        fn overlaps(a_base: u64, a_len: u64, b_base: u64, b_len: u64) -> bool {
            a_len > 0
                && b_len > 0
                && a_base < b_base.saturating_add(b_len)
                && b_base < a_base.saturating_add(a_len)
        }
        self.added.iter().any(|&(b, l)| overlaps(base, len, b, l))
            || self
                .fallback
                .iter()
                .any(|&(b, ref r)| overlaps(base, len, b, r.len() as u64))
    }

    fn shared_overlaps(&self, base: u64, end: u64) -> bool {
        self.view
            .reservations()
            .iter()
            .any(|r| base < r.end() && r.base < end)
    }

    fn fallback_containing(&self, addr: u64) -> Option<usize> {
        self.fallback.iter().position(|(base, region)| {
            addr >= *base && addr < base.saturating_add(region.len() as u64)
        })
    }

    /// Write `bytes` into an existing reservation covering the range,
    /// committing uncommitted pieces and leaving `protect` in force.
    fn write_into_existing(&mut self, base: u64, bytes: &[u8], protect: Protect) -> Result<()> {
        let page = self.view.page_size();
        let len = bytes.len() as u64;
        let end = base
            .checked_add(len)
            .ok_or(NexError::InvalidAddress(base))?;
        let infos: Vec<MemoryMapEntry> = self
            .view
            .region_infos()
            .into_iter()
            .filter(|e| base < e.end() && e.base < end)
            .collect();
        let floor = align_down(base, page);
        let span = align_up(end.saturating_sub(floor), page);

        if infos.iter().all(|e| e.committed && e.protect.writable()) {
            return self.view.write(base, bytes);
        }
        if infos.iter().all(|e| e.committed) {
            // Committed but not writable: make the page range writable,
            // write, then apply the requested protection.
            let writable = if protect.writable() {
                protect
            } else {
                Protect::ReadWrite
            };
            self.view.protect(floor, span, writable)?;
            let written = self.view.write(base, bytes);
            if protect != writable {
                self.view.protect(floor, span, protect)?;
            }
            return written;
        }
        // Some pieces are uncommitted: commit the page range (preserving
        // bytes that are already committed), then write.
        let writable = if protect.writable() {
            protect
        } else {
            Protect::ReadWrite
        };
        self.view.commit(floor, span, writable)?;
        let written = self.view.write(base, bytes);
        if protect != writable {
            self.view.protect(floor, span, protect)?;
        }
        written
    }
}

const fn align_down(value: u64, alignment: u64) -> u64 {
    value - value % alignment
}

impl GuestMemory for CoreMemory {
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()> {
        let end = addr
            .checked_add(out.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let mut cursor = addr;
        let mut offset = 0usize;
        while cursor < end {
            // The shared memory is authoritative: a region there (even an
            // uncommitted or guard one) decides the outcome, including
            // its fault.  The fallback only serves addresses the shared
            // memory does not cover at all, which is what lets a read
            // coalesce across a fallback/shared boundary.
            if let Some(info) = self.view.region_info(cursor) {
                let chunk = usize::try_from(info.end().min(end) - cursor)
                    .map_err(|_| NexError::InvalidAddress(cursor))?;
                let dst = out
                    .get_mut(offset..offset.saturating_add(chunk))
                    .ok_or(NexError::InvalidAddress(cursor))?;
                self.view.read(cursor, dst)?;
                cursor += chunk as u64;
                offset += chunk;
            } else if let Some(index) = self.fallback_containing(cursor) {
                let (base, region) = &self.fallback[index];
                let chunk_end = base.saturating_add(region.len() as u64).min(end);
                let chunk = usize::try_from(chunk_end - cursor)
                    .map_err(|_| NexError::InvalidAddress(cursor))?;
                let dst = out
                    .get_mut(offset..offset.saturating_add(chunk))
                    .ok_or(NexError::InvalidAddress(cursor))?;
                region.read(cursor, dst)?;
                cursor = chunk_end;
                offset += chunk;
            } else {
                return Err(NexError::InvalidAddress(cursor));
            }
        }
        Ok(())
    }

    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()> {
        let end = addr
            .checked_add(bytes.len() as u64)
            .ok_or(NexError::InvalidAddress(addr))?;
        let mut cursor = addr;
        let mut offset = 0usize;
        while cursor < end {
            if let Some(info) = self.view.region_info(cursor) {
                let chunk_end = info.end().min(end);
                let chunk = usize::try_from(chunk_end - cursor)
                    .map_err(|_| NexError::InvalidAddress(cursor))?;
                let src = bytes
                    .get(offset..offset.saturating_add(chunk))
                    .ok_or(NexError::InvalidAddress(cursor))?;
                self.view.write(cursor, src)?;
                cursor = chunk_end;
                offset += chunk;
            } else if let Some(index) = self.fallback_containing(cursor) {
                let chunk_end = {
                    let (base, region) = &self.fallback[index];
                    base.saturating_add(region.len() as u64).min(end)
                };
                let chunk = usize::try_from(chunk_end - cursor)
                    .map_err(|_| NexError::InvalidAddress(cursor))?;
                let src = bytes
                    .get(offset..offset.saturating_add(chunk))
                    .ok_or(NexError::InvalidAddress(cursor))?;
                let (_, region) = &mut self.fallback[index];
                region.write(cursor, src)?;
                cursor = chunk_end;
                offset += chunk;
            } else {
                return Err(NexError::InvalidAddress(cursor));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_regions_and_rejects_gaps() {
        let mut m = CoreMemory::new();
        assert!(m.add(0x1000, vec![1, 2, 3, 4]));
        assert!(m.add(0x7000_0000, vec![0; 16]));
        assert!(!m.add(0x1002, vec![9]));
        assert_eq!(m.read_u32(0x1000).unwrap(), 0x0403_0201);
        m.write_u16(0x7000_0004, 0xabcd).unwrap();
        assert_eq!(m.read_u16(0x7000_0004).unwrap(), 0xabcd);
        assert!(m.read_u8(0x2000).is_err());
        assert!(m.replace(0x1000, vec![9, 9, 9, 9]));
        assert_eq!(m.read_u32(0x1000).unwrap(), 0x0909_0909);
        assert_eq!(m.region_count(), 2);
    }

    #[test]
    fn shared_view_cross_interface_visibility() {
        // The API side owns the authoritative memory; the CPU view is a
        // shared handle onto it.
        let mut api = WindowsMemory::new();
        let base = api.allocate(0x2000, Protect::ReadWrite).unwrap();
        let mut cpu = CoreMemory::with_shared_memory(api.shared_view());
        assert!(cpu.shares_memory_with(&api));

        // API write, CPU read — and the reverse.
        api.write_u32(base + 0x10, 0xcafe_babe).unwrap();
        assert_eq!(cpu.read_u32(base + 0x10).unwrap(), 0xcafe_babe);
        cpu.write_u32(base + 0x20, 0x1234_5678).unwrap();
        assert_eq!(api.read_u32(base + 0x20).unwrap(), 0x1234_5678);

        // An allocation made after the view was created is visible too.
        let extra = api.allocate(0x1000, Protect::ReadWrite).unwrap();
        cpu.write_u16(extra, 0xbeef).unwrap();
        assert_eq!(api.read_u16(extra).unwrap(), 0xbeef);

        // Protection through the API constrains the CPU immediately.
        api.protect(base, 0x1000, Protect::Read).unwrap();
        assert_eq!(cpu.write_u8(base, 1), Err(NexError::AccessDenied));
        assert!(cpu.read_u8(base).is_ok());
        // … and protection through the CPU view constrains the API.
        cpu.windows_memory_mut()
            .protect(base, 0x1000, Protect::ReadWrite)
            .unwrap();
        api.write_u8(base, 3).unwrap();
        assert_eq!(cpu.read_u8(base).unwrap(), 3);

        // Freeing through the API makes the CPU fault.
        api.free(base).unwrap();
        assert!(cpu.read_u8(base).is_err());
        assert!(cpu.write_u8(base, 1).is_err());
        assert!(cpu.windows_memory().query(base).is_none());
    }

    #[test]
    fn fallback_unaligned_regions_coalesce_with_shared() {
        let mut m = CoreMemory::new();
        // Unaligned: no reservation can start here, so this is a
        // documented fallback region ending exactly at the next page.
        assert!(m.add(0x1ff0, vec![0xAA; 16]));
        assert_eq!(m.fallback_region_count(), 1);
        assert!(m.windows_memory().query(0x1ff0).is_none());
        // Page-aligned neighbour goes into the shared memory.
        assert!(m.add(0x2000, vec![0xBB; 16]));
        assert!(m.windows_memory().query(0x2000).is_some());

        // A read spanning the fallback/shared boundary coalesces.
        let mut out = [0u8; 16];
        m.read(0x1ff8, &mut out).unwrap();
        assert_eq!(&out[..8], &[0xAA; 8]);
        assert_eq!(&out[8..], &[0xBB; 8]);

        // Writes coalesce the same way, in the same order of providers.
        m.write(0x1ffc, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(m.read_u8(0x1ffc).unwrap(), 1);
        assert_eq!(m.read_u8(0x2003).unwrap(), 8);
        assert_eq!(m.windows_memory().read_u8(0x2003).unwrap(), 8);

        // The unified map reports both kinds of region.
        let map = m.memory_map();
        assert!(map.query(0x1ff0).is_some_and(|e| e.committed));
        assert!(map.query(0x2000).is_some_and(|e| e.committed));
    }

    #[test]
    fn stack_guard_page_faults_through_cpu_view() {
        let mut m = CoreMemory::new();
        assert!(m.add_stack(0x7000_0000, 0x4000));
        m.write_u32(0x7000_0000, 0xfeed_face).unwrap();
        assert_eq!(m.read_u32(0x7000_0000).unwrap(), 0xfeed_face);

        let guard = 0x7000_0000 - 0x1000;
        let err = m.read_u8(guard).unwrap_err();
        assert!(
            err.to_string().contains("stack overflow"),
            "expected stack-overflow guard error, got {err:?}"
        );
        assert!(m.write_u8(guard, 1).is_err());
        assert!(m.windows_memory().is_stack_guard_page(guard));
        let text = m.format_memory_map();
        assert!(text.contains("stack-guard"), "{text}");
    }
}
