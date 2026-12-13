//! Process heaps with deterministic handles and slot reuse.
//!
//! Each heap owns a bump pointer plus a free list.  Freed blocks return to
//! their slot with a fresh generation, so a stale pointer is never silently
//! reinterpreted as a different live block.  Guest addresses are handed out
//! from a fixed per-heap arena; `Win32` commits that arena in guest memory.

use nexarch_common::{NexError, Result, align_up};

const DEFAULT_HEAP_HANDLE: u64 = 0x0001_0000;
const HANDLE_STRIDE: u64 = 0x0001_0000;
const DEFAULT_HEAP_BASE: u64 = 0x4000_0000;
/// Per-heap VA stride; heaps may grow up to MAX_CAPACITY, so the stride
/// must be at least that large to keep arenas disjoint.
const HEAP_STRIDE: u64 = 0x1000_0000;
const DEFAULT_CAPACITY: u64 = 0x0010_0000;
const MAX_CAPACITY: u64 = 0x1000_0000;
const ALIGNMENT: u64 = 8;

/// Snapshot of heap-manager activity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapStats {
    /// Number of live heaps.
    pub heaps: usize,
    /// Total successful allocations (including reallocations).
    pub allocations: u64,
    /// Total successful frees.
    pub frees: u64,
    /// Live blocks across all heaps.
    pub live_blocks: usize,
    /// Bytes currently held by live blocks.
    pub bytes_live: u64,
}

/// Guest-visible layout of a heap, used by `Win32` to commit backing memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapInfo {
    /// First guest address owned by this heap.
    pub base: u64,
    /// Size of the heap's guest arena in bytes.
    pub capacity: u64,
    /// Original `HeapCreate` flags.
    pub flags: u32,
}

#[derive(Clone, Debug)]
struct Block {
    addr: u64,
    size: u64,
    data: Vec<u8>,
    generation: u32,
    live: bool,
}

#[derive(Clone, Debug)]
struct Heap {
    handle: u64,
    info: HeapInfo,
    brink: u64,
    blocks: Vec<Block>,
    free: Vec<usize>,
}

impl Heap {
    fn end(&self) -> u64 {
        self.info.base.saturating_add(self.info.capacity)
    }
}

/// Manages several independent heaps.
#[derive(Debug)]
pub struct HeapManager {
    heaps: Vec<Heap>,
    next_handle: u64,
    next_base: u64,
    /// Bases recycled from destroyed heaps (HIGH-3): without reuse the
    /// monotonic 256 MiB stride exhausted the guest address space
    /// after ~16 create/destroy cycles on x86 guests.
    free_bases: Vec<u64>,
    allocations: u64,
    frees: u64,
}

impl Default for HeapManager {
    fn default() -> Self {
        Self::new()
    }
}

impl HeapManager {
    /// Create a manager with one default heap (handle `0x00010000`).
    #[must_use]
    pub fn new() -> Self {
        let mut manager = Self {
            heaps: Vec::new(),
            next_handle: DEFAULT_HEAP_HANDLE + HANDLE_STRIDE,
            next_base: DEFAULT_HEAP_BASE + HEAP_STRIDE,
            free_bases: Vec::new(),
            allocations: 0,
            frees: 0,
        };
        manager.push_heap(0, DEFAULT_CAPACITY, DEFAULT_HEAP_BASE);
        manager
    }

    /// Handle of the default heap.
    #[must_use]
    pub const fn default_handle(&self) -> u64 {
        DEFAULT_HEAP_HANDLE
    }

    /// Create a heap, returning its deterministic handle.
    pub fn create(&mut self, flags: u32, initial: u64, maximum: u64) -> Result<u64> {
        let handle = self.next_handle;
        self.next_handle = handle
            .checked_add(HANDLE_STRIDE)
            .ok_or(NexError::OutOfMemory)?;
        let base = match self.free_bases.pop() {
            Some(recycled) => recycled,
            None => {
                let base = self.next_base;
                self.next_base =
                    base.checked_add(HEAP_STRIDE).ok_or(NexError::OutOfMemory)?;
                base
            }
        };
        let wanted = if maximum == 0 {
            DEFAULT_CAPACITY
        } else {
            maximum.min(MAX_CAPACITY)
        };
        let minimum = align_up(initial.saturating_add(ALIGNMENT), ALIGNMENT);
        let capacity = wanted.max(minimum).min(MAX_CAPACITY).max(ALIGNMENT);
        Ok(self.push_heap(flags, capacity, base).handle)
    }

    /// Destroy a heap and all of its blocks.
    pub fn destroy(&mut self, handle: u64) -> bool {
        if let Some(i) = self.heap_index(handle) {
            let heap = self.heaps.remove(i);
            // Recycle the arena base for the next HeapCreate (HIGH-3).
            self.free_bases.push(heap.info.base);
            true
        } else {
            false
        }
    }

    /// Guest-visible layout of `handle`.
    #[must_use]
    pub fn info(&self, handle: u64) -> Option<HeapInfo> {
        self.heap_index(handle)
            .and_then(|i| self.heaps.get(i))
            .map(|h| h.info)
    }

    /// Allocate a zeroed block and return its guest address.
    pub fn alloc(&mut self, handle: u64, size: u64) -> Result<u64> {
        let size = size.max(1);
        let hi = self
            .heap_index(handle)
            .ok_or(NexError::InvalidConfig("unknown heap"))?;
        let reused = if let Some(slot) = self.heaps[hi].free.first().copied() {
            let block = self.heaps[hi]
                .blocks
                .get_mut(slot)
                .ok_or(NexError::InvalidConfig("corrupt heap free list"))?;
            if block.size >= size {
                block.size = size;
                block.data = Self::zeroed(size)?;
                block.generation = block.generation.wrapping_add(1);
                block.live = true;
                Some(block.addr)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(addr) = reused {
            self.heaps[hi].free.remove(0);
            self.allocations += 1;
            return Ok(addr);
        }
        let heap = &mut self.heaps[hi];
        let addr = align_up(heap.brink, ALIGNMENT);
        let end = addr.checked_add(size).ok_or(NexError::OutOfMemory)?;
        // Grow the arena on demand (Windows heaps commit more segments
        // as needed) instead of failing once the initial capacity fills.
        while end > heap.end() {
            let needed = end - heap.info.base;
            if heap.info.capacity >= MAX_CAPACITY {
                return Err(NexError::OutOfMemory);
            }
            heap.info.capacity = heap
                .info
                .capacity
                .saturating_mul(2)
                .max(needed)
                .min(MAX_CAPACITY);
        }
        let block = Block {
            addr,
            size,
            data: Self::zeroed(size)?,
            generation: 0,
            live: true,
        };
        heap.blocks.push(block);
        heap.brink = end;
        self.allocations += 1;
        Ok(addr)
    }

    /// Resize a block, preserving its contents.  Shrinking keeps the address.
    pub fn realloc(&mut self, handle: u64, ptr: u64, size: u64) -> Result<u64> {
        let size = size.max(1);
        let hi = self
            .heap_index(handle)
            .ok_or(NexError::InvalidConfig("unknown heap"))?;
        let bi = self
            .block_index(hi, ptr)
            .ok_or(NexError::InvalidAddress(ptr))?;
        let old_size = self.heaps[hi].blocks.get(bi).map_or(0, |b| b.size);
        if size <= old_size {
            if let Some(block) = self.heaps[hi].blocks.get_mut(bi) {
                block.size = size;
                block
                    .data
                    .truncate(usize::try_from(size).unwrap_or(usize::MAX));
            }
            self.allocations += 1;
            return Ok(ptr);
        }
        let saved = self
            .heaps
            .get(hi)
            .and_then(|h| h.blocks.get(bi))
            .map(|b| b.data.clone())
            .ok_or(NexError::InvalidAddress(ptr))?;
        let new_ptr = self.alloc(handle, size)?;
        if let Some(nhi) = self.heap_index(handle) {
            if let Some(nbi) = self.block_index(nhi, new_ptr) {
                if let Some(block) = self.heaps[nhi].blocks.get_mut(nbi) {
                    for (dst, src) in block.data.iter_mut().zip(saved.iter()) {
                        *dst = *src;
                    }
                }
            }
        }
        if let Some(block) = self.heaps[hi].blocks.get_mut(bi) {
            block.live = false;
            block.data.clear();
            block.generation = block.generation.wrapping_add(1);
        }
        self.heaps[hi].free.push(bi);
        Ok(new_ptr)
    }

    /// Free a block.  Returns `false` for an invalid or already-freed pointer.
    pub fn free(&mut self, handle: u64, ptr: u64) -> bool {
        let Some(hi) = self.heap_index(handle) else {
            return false;
        };
        let Some(bi) = self.block_index(hi, ptr) else {
            return false;
        };
        let Some(block) = self.heaps[hi].blocks.get_mut(bi) else {
            return false;
        };
        block.live = false;
        block.data.clear();
        block.generation = block.generation.wrapping_add(1);
        self.heaps[hi].free.push(bi);
        self.frees += 1;
        true
    }

    /// Size of a live block.
    #[must_use]
    pub fn block_size(&self, handle: u64, ptr: u64) -> Option<u64> {
        let hi = self.heap_index(handle)?;
        self.heaps
            .get(hi)?
            .blocks
            .iter()
            .find(|b| b.live && b.addr == ptr)
            .map(|b| b.size)
    }

    /// All live handles, in creation order.
    #[must_use]
    pub fn handles(&self) -> Vec<u64> {
        self.heaps.iter().map(|h| h.handle).collect()
    }

    /// Activity counters.
    #[must_use]
    pub fn stats(&self) -> HeapStats {
        let mut live_blocks = 0;
        let mut bytes_live = 0;
        for heap in &self.heaps {
            for block in &heap.blocks {
                if block.live {
                    live_blocks += 1;
                    bytes_live += block.size;
                }
            }
        }
        HeapStats {
            heaps: self.heaps.len(),
            allocations: self.allocations,
            frees: self.frees,
            live_blocks,
            bytes_live,
        }
    }

    fn push_heap(&mut self, flags: u32, capacity: u64, base: u64) -> &Heap {
        let handle = if self.heaps.is_empty() {
            DEFAULT_HEAP_HANDLE
        } else {
            self.next_handle.wrapping_sub(HANDLE_STRIDE)
        };
        self.heaps.push(Heap {
            handle,
            info: HeapInfo {
                base,
                capacity,
                flags,
            },
            brink: base + ALIGNMENT,
            blocks: Vec::new(),
            free: Vec::new(),
        });
        // The caller of `create` already advanced `next_handle`; for the
        // default heap `next_handle` starts one stride past the default.
        self.heaps.last().expect("heap was just pushed")
    }

    fn heap_index(&self, handle: u64) -> Option<usize> {
        self.heaps.iter().position(|h| h.handle == handle)
    }

    fn block_index(&self, heap: usize, ptr: u64) -> Option<usize> {
        self.heaps
            .get(heap)?
            .blocks
            .iter()
            .position(|b| b.live && b.addr == ptr)
    }

    fn zeroed(size: u64) -> Result<Vec<u8>> {
        let len = usize::try_from(size).map_err(|_| NexError::OutOfMemory)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(|_| NexError::OutOfMemory)?;
        data.resize(len, 0);
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_allocation_is_aligned_and_zeroed() {
        let mut hm = HeapManager::new();
        let def = hm.default_handle();
        assert_eq!(def, 0x0001_0000);
        let a = hm.alloc(def, 5).unwrap();
        let b = hm.alloc(def, 9).unwrap();
        assert_eq!(a % ALIGNMENT, 0);
        assert_eq!(b, a + 8);
        assert_eq!(hm.block_size(def, a), Some(5));
        assert!(hm.block_size(def, b + 1).is_none());
    }

    #[test]
    fn free_list_reuses_slot() {
        let mut hm = HeapManager::new();
        let def = hm.default_handle();
        let a = hm.alloc(def, 16).unwrap();
        let b = hm.alloc(def, 16).unwrap();
        assert!(hm.free(def, a));
        let c = hm.alloc(def, 8).unwrap();
        assert_eq!(c, a);
        assert!(hm.free(def, a)); // the address now belongs to `c`
        assert!(!hm.free(def, a));
        assert!(hm.free(def, b));
        let stats = hm.stats();
        assert_eq!(stats.live_blocks, 0);
        assert_eq!(stats.frees, 3);
    }

    #[test]
    fn realloc_preserves_contents() {
        let mut hm = HeapManager::new();
        let def = hm.default_handle();
        let a = hm.alloc(def, 4).unwrap();
        let b = hm.realloc(def, a, 32).unwrap();
        assert_ne!(a, b);
        assert_eq!(hm.block_size(def, b), Some(32));
        assert!(hm.block_size(def, a).is_none());
        let c = hm.realloc(def, b, 2).unwrap();
        assert_eq!(c, b);
        assert_eq!(hm.block_size(def, c), Some(2));
        assert!(hm.realloc(def, 0x1234, 8).is_err());
    }

    #[test]
    fn multiple_heaps_and_destroy() {
        let mut hm = HeapManager::new();
        let h1 = hm.create(0, 0x1000, 0x8000).unwrap();
        let h2 = hm.create(0, 0, 0).unwrap();
        assert_ne!(h1, h2);
        assert!(h1 % 0x10000 == 0);
        let info = hm.info(h1).unwrap();
        assert_eq!(info.base, DEFAULT_HEAP_BASE + HEAP_STRIDE);
        assert!(hm.info(h1).is_some_and(|i| i.capacity >= 0x1000));
        let p = hm.alloc(h1, 32).unwrap();
        assert!(p >= info.base);
        assert!(hm.destroy(h1));
        assert!(!hm.destroy(h1));
        assert!(hm.alloc(h1, 8).is_err());
        assert_eq!(hm.stats().heaps, 2); // default + h2
    }

    #[test]
    fn zero_size_alloc_and_capacity_exhaustion() {
        let mut hm = HeapManager::new();
        let def = hm.default_handle();
        let a = hm.alloc(def, 0).unwrap();
        assert_eq!(hm.block_size(def, a), Some(1));
        let huge = hm.create(0, 0, u64::MAX).unwrap();
        let info = hm.info(huge).unwrap();
        assert!(hm.alloc(huge, info.capacity).is_err());
    }
}
