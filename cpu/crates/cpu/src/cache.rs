//! Fixed-capacity, epoch-aware translation cache with LRU eviction.
//!
//! A [`BlockKey`] identifies one translated region by address, guest mode and
//! generation (`epoch`). Raising the epoch via [`TranslationCache::advance_epoch`]
//! makes all older entries unreachable; they are dropped so a self-modifying
//! guest cannot keep stale translations alive. [`TranslationCache::invalidate`]
//! and [`TranslationCache::invalidate_range`] remove every overlapping entry
//! regardless of mode or epoch.
//!
//! Both [`TranslationCache::get`] and [`TranslationCache::get_mut`] refresh
//! recency. Counters use `Cell` so the shared-reference `get` can record hits
//! without requiring interior mutability of the whole cache.

use core::cell::Cell;

use nexarch_common::GuestArch;

use crate::decoder::Instruction;

/// Identity of a cached translation.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlockKey {
    /// First guest address of the block.
    pub address: u64,
    /// Guest mode the block was decoded in.
    pub mode: GuestArch,
    /// Translation generation.
    pub epoch: u32,
}

/// A decoded linear region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BasicBlock {
    /// Identity of the block.
    pub key: BlockKey,
    /// Address just past the last instruction.
    pub end: u64,
    /// Instructions in guest order.
    pub instructions: Vec<Instruction>,
    /// FNV-1a checksum of the bytes the block was decoded from.
    pub checksum: u64,
}

impl BasicBlock {
    /// Number of guest bytes covered.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.end.wrapping_sub(self.key.address)
    }

    /// Whether the block is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether this block overlaps `address..address + len`.
    ///
    /// Guest addresses wrap, so the overlap check uses wrapping arithmetic. A
    /// zero-length write never overlaps a block.
    #[must_use]
    pub const fn overlaps_range(&self, address: u64, len: u64) -> bool {
        let write_starts_in_block = address.wrapping_sub(self.key.address) < self.len();
        let block_starts_in_write = self.key.address.wrapping_sub(address) < len;
        len != 0 && !self.is_empty() && (write_starts_in_block || block_starts_in_write)
    }
}

/// Cache counters.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Successful lookups.
    pub hits: u64,
    /// Failed lookups.
    pub misses: u64,
    /// Entries removed to make room for a new block.
    pub evictions: u64,
    /// Current number of entries.
    pub entries: usize,
}

struct Slot {
    block: BasicBlock,
    last_used: Cell<u64>,
}

/// Fixed-capacity LRU cache of decoded blocks.
pub struct TranslationCache {
    capacity: usize,
    slots: Vec<Slot>,
    clock: Cell<u64>,
    hits: Cell<u64>,
    misses: Cell<u64>,
    evictions: u64,
    epoch: u32,
}

impl TranslationCache {
    /// Create a cache holding at most `capacity` blocks.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            slots: Vec::new(),
            clock: Cell::new(0),
            hits: Cell::new(0),
            misses: Cell::new(0),
            evictions: 0,
            epoch: 1,
        }
    }

    /// Current translation generation.
    #[must_use]
    pub const fn current_epoch(&self) -> u32 {
        self.epoch
    }

    /// Move to a new generation, dropping every older entry.
    pub fn advance_epoch(&mut self) -> u32 {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
        self.slots.retain(|s| s.block.key.epoch == self.epoch);
        self.epoch
    }

    /// Maximum number of entries.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    fn tick(&self) -> u64 {
        let t = self.clock.get().wrapping_add(1);
        self.clock.set(t);
        t
    }

    fn position(&self, key: BlockKey) -> Option<usize> {
        self.slots.iter().position(|s| s.block.key == key)
    }

    /// Look up a block and refresh its recency.
    #[must_use]
    pub fn get(&self, key: BlockKey) -> Option<&BasicBlock> {
        match self.position(key) {
            Some(i) => {
                self.slots[i].last_used.set(self.tick());
                self.hits.set(self.hits.get() + 1);
                Some(&self.slots[i].block)
            }
            None => {
                self.misses.set(self.misses.get() + 1);
                None
            }
        }
    }

    /// Look up a block mutably and refresh its recency.
    #[must_use]
    pub fn get_mut(&mut self, key: BlockKey) -> Option<&mut BasicBlock> {
        match self.position(key) {
            Some(i) => {
                let t = self.tick();
                self.slots[i].last_used.set(t);
                self.hits.set(self.hits.get() + 1);
                Some(&mut self.slots[i].block)
            }
            None => {
                self.misses.set(self.misses.get() + 1);
                None
            }
        }
    }

    /// Insert or replace a block. Returns `false` only when capacity is zero.
    pub fn insert(&mut self, block: BasicBlock) -> bool {
        if self.capacity == 0 {
            return false;
        }
        // Generational replacement: an older translation of the same address
        // is always superseded by the newer one.
        self.slots.retain(|s| {
            !(s.block.key.address == block.key.address
                && s.block.key.mode == block.key.mode
                && s.block.key.epoch < block.key.epoch)
        });
        if let Some(i) = self.position(block.key) {
            let t = self.tick();
            self.slots[i] = Slot {
                block,
                last_used: Cell::new(t),
            };
            return true;
        }
        if self.slots.len() >= self.capacity {
            let victim = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used.get())
                .map_or(0, |(i, _)| i);
            self.slots.remove(victim);
            self.evictions += 1;
        }
        let t = self.tick();
        self.slots.push(Slot {
            block,
            last_used: Cell::new(t),
        });
        true
    }

    /// Remove every entry overlapping one guest address. Returns the count.
    pub fn invalidate(&mut self, address: u64) -> usize {
        self.invalidate_range(address, 1)
    }

    /// Remove every entry overlapping `address..address + len`. Returns the
    /// count. A zero-length range removes nothing.
    pub fn invalidate_range(&mut self, address: u64, len: u64) -> usize {
        let before = self.slots.len();
        self.slots.retain(|s| !s.block.overlaps_range(address, len));
        before - self.slots.len()
    }

    /// Remove all entries. Counters are preserved.
    pub fn invalidate_all(&mut self) {
        self.slots.clear();
    }

    /// Reset the hit/miss/eviction counters.
    pub fn reset_stats(&mut self) {
        self.hits.set(0);
        self.misses.set(0);
        self.evictions = 0;
    }

    /// Snapshot the counters.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            hits: self.hits.get(),
            misses: self.misses.get(),
            evictions: self.evictions,
            entries: self.slots.len(),
        }
    }

    /// Keys currently resident, in arbitrary order.
    #[must_use]
    pub fn keys(&self) -> Vec<BlockKey> {
        self.slots.iter().map(|s| s.block.key).collect()
    }
}

impl core::fmt::Debug for TranslationCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TranslationCache")
            .field("capacity", &self.capacity)
            .field("entries", &self.slots.len())
            .field("epoch", &self.epoch)
            .field("stats", &self.stats())
            .finish()
    }
}

/// FNV-1a checksum used for decoded regions.
#[must_use]
pub(crate) fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn block(address: u64, epoch: u32) -> BasicBlock {
    block_range(address, 1, epoch)
}

fn block_range(address: u64, len: u64, epoch: u32) -> BasicBlock {
    BasicBlock {
        key: BlockKey {
            address,
            mode: GuestArch::X64,
            epoch,
        },
        end: address.wrapping_add(len),
        instructions: Vec::new(),
        checksum: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_and_miss() {
        let mut c = TranslationCache::new(4);
        assert!(
            c.get(BlockKey {
                address: 0x1000,
                mode: GuestArch::X64,
                epoch: 1
            })
            .is_none()
        );
        assert!(c.insert(block(0x1000, 1)));
        assert!(
            c.get(BlockKey {
                address: 0x1000,
                mode: GuestArch::X64,
                epoch: 1
            })
            .is_some()
        );
        let s = c.stats();
        assert_eq!((s.hits, s.misses, s.evictions, s.entries), (1, 1, 0, 1));
        assert!(
            c.get_mut(BlockKey {
                address: 0x1000,
                mode: GuestArch::X64,
                epoch: 1
            })
            .is_some()
        );
        assert_eq!(c.stats().hits, 2);
    }

    #[test]
    fn lru_eviction() {
        let mut c = TranslationCache::new(2);
        let k0 = BlockKey {
            address: 0x1000,
            mode: GuestArch::X64,
            epoch: 1,
        };
        let k1 = BlockKey {
            address: 0x1004,
            mode: GuestArch::X64,
            epoch: 1,
        };
        let k2 = BlockKey {
            address: 0x1008,
            mode: GuestArch::X64,
            epoch: 1,
        };
        assert!(c.insert(block(0x1000, 1)));
        assert!(c.insert(block(0x1004, 1)));
        assert!(c.get(k0).is_some()); // k0 becomes most recent
        assert!(c.insert(block(0x1008, 1)));
        assert!(c.get(k0).is_some());
        assert!(c.get(k1).is_none());
        assert!(c.get(k2).is_some());
        assert_eq!(c.stats().evictions, 1);
    }

    #[test]
    fn invalidate_and_epochs() {
        let mut c = TranslationCache::new(4);
        assert!(c.insert(block(0x1000, 1)));
        c.advance_epoch();
        assert!(c.insert(block(0x1000, 2)));
        let s = c.stats();
        assert_eq!(s.entries, 1); // older generation superseded
        assert!(
            c.get(BlockKey {
                address: 0x1000,
                mode: GuestArch::X64,
                epoch: 2
            })
            .is_some()
        );
        assert!(
            c.get(BlockKey {
                address: 0x1000,
                mode: GuestArch::X64,
                epoch: 1
            })
            .is_none()
        );
        c.advance_epoch();
        assert_eq!(c.stats().entries, 0);
        assert!(c.insert(block(0x2000, c.current_epoch())));
        assert_eq!(c.invalidate(0x2000), 1);
        assert_eq!(c.stats().entries, 0);
        assert_eq!(checksum(b"abc"), 0xe71fa2190541574bu64);
    }

    #[test]
    fn invalidation_covers_overlapping_ranges() {
        let mut c = TranslationCache::new(8);
        assert!(c.insert(block_range(0x1000, 0x10, 1)));
        assert!(c.insert(block_range(0x1010, 0x10, 1)));
        assert!(c.insert(block_range(0x1020, 0x10, 1)));
        assert!(c.insert(block_range(0x1030, 0x10, 1)));

        assert_eq!(c.invalidate(0x1008), 1);
        assert_eq!(c.stats().entries, 3);
        assert_eq!(c.invalidate(0x1010), 1);
        assert_eq!(c.invalidate_range(0x1028, 0x10), 2);
        assert_eq!(c.invalidate(0x1020), 0);
        assert_eq!(c.stats().entries, 0);
    }

    #[test]
    fn invalidation_handles_wrapped_guest_addresses() {
        let mut c = TranslationCache::new(4);
        assert!(c.insert(block_range(u64::MAX - 7, 0x10, 1)));
        assert!(c.insert(block_range(0, 0x10, 1)));

        assert_eq!(c.invalidate_range(u64::MAX - 3, 8), 2);
        assert_eq!(c.stats().entries, 0);
        assert_eq!(c.invalidate_range(0x1000, 0), 0);
    }

    #[test]
    fn empty_blocks_do_not_overlap_writes() {
        let mut c = TranslationCache::new(1);
        assert!(c.insert(block_range(0x1000, 0, 1)));
        assert_eq!(c.invalidate_range(0xfff, 3), 0);
        assert_eq!(c.stats().entries, 1);
    }

    #[test]
    fn zero_capacity() {
        let mut c = TranslationCache::new(0);
        assert!(!c.insert(block(0, 1)));
        assert_eq!(c.stats().entries, 0);
    }
}
