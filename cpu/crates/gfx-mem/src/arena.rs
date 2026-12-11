//! Bump-pointer arena over one aligned allocation.
//!
//! The arena allocates exactly once, in [`Arena::new`]. After construction no
//! further allocation happens: `alloc*` only advances a bump pointer and
//! [`Arena::reset`] rewinds it. This is the frame arena described in
//! `docs/ARCHITECTURE.md` §6.1.

use core::marker::PhantomData;
use core::mem::size_of;
use core::ptr;

use bytemuck::Pod;

/// Alignment of the backing region. One cache line, so the first element of a
/// frame's working set never shares a line with the allocator header.
const ARENA_ALIGN: usize = 64;

/// A typed bump-pointer arena.
///
/// All elements are [`Pod`], so a reset is just a pointer rewind and can never
/// leave a live `Drop` behind.
pub struct Arena<T: Pod> {
    /// Base of the backing allocation. Null only when `cap_bytes == 0`, in
    /// which case it is replaced by an aligned dangling pointer.
    ptr: *mut u8,
    cap_bytes: usize,
    used_bytes: usize,
    cap: usize,
    len: usize,
    align: usize,
    _marker: PhantomData<T>,
}

// SAFETY: `Arena<T>` owns its allocation exclusively. `&mut` is required to
// allocate, so `&Arena` only exposes read-only length queries; moving or
// sharing the arena cannot alias a `&mut T` it handed out.
unsafe impl<T: Pod> Send for Arena<T> {}
// SAFETY: see above; shared access cannot mutate the backing region.
unsafe impl<T: Pod> Sync for Arena<T> {}

impl<T: Pod> Arena<T> {
    /// Create an arena holding up to `capacity` elements of `T`.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let elem = size_of::<T>();
        let cap_bytes = capacity.checked_mul(elem).unwrap_or(0);
        let align = ARENA_ALIGN.max(core::mem::align_of::<T>());
        Self::from_raw(capacity, cap_bytes, align)
    }

    /// Create an arena sized in bytes, rounded down to whole elements.
    #[must_use]
    pub fn with_capacity_bytes(bytes: usize) -> Self {
        let elem = size_of::<T>();
        let capacity = if elem == 0 { 0 } else { bytes / elem };
        Self::new(capacity)
    }

    fn from_raw(cap: usize, cap_bytes: usize, align: usize) -> Self {
        let ptr = if cap_bytes == 0 {
            // Non-null, aligned dangling pointer so zero-sized `T` can still
            // produce a valid (never dereferenced) reference.
            align as *mut u8
        } else {
            let layout = core::alloc::Layout::from_size_align(cap_bytes, align)
                .expect("arena layout is valid");
            // SAFETY: `cap_bytes > 0`; a null return is handled by the caller
            // observing `cap_bytes == 0` only in the branch above. Allocation
            // failure aborts, matching `Vec`'s behaviour.
            let raw = unsafe { std::alloc::alloc(layout) };
            if raw.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            raw
        };
        Self {
            ptr,
            cap_bytes,
            used_bytes: 0,
            cap,
            len: 0,
            align,
            _marker: PhantomData,
        }
    }

    /// Allocate one element and return a mutable reference to it.
    #[must_use]
    pub fn alloc(&mut self, value: T) -> Option<&mut T> {
        let size = size_of::<T>();
        let end = self.used_bytes.checked_add(size)?;
        if end > self.cap_bytes {
            return None;
        }
        // SAFETY: the bump pointer is 64-byte aligned and `size` is a multiple
        // of `align_of::<T>()`, so `ptr + used_bytes` is correctly aligned for
        // `T`; the range `[used, end)` lies inside the allocation.
        unsafe {
            let slot = self.ptr.add(self.used_bytes).cast::<T>();
            slot.write(value);
            self.used_bytes = end;
            self.len += 1;
            Some(&mut *slot)
        }
    }

    /// Copy a slice of elements into the arena.
    #[must_use]
    pub fn alloc_slice(&mut self, values: &[T]) -> Option<&mut [T]> {
        let size = size_of::<T>();
        let count = values.len();
        let bytes = count.checked_mul(size)?;
        let end = self.used_bytes.checked_add(bytes)?;
        if end > self.cap_bytes {
            return None;
        }
        // SAFETY: same alignment argument as `alloc`; the destination range is
        // in-bounds and does not overlap `values` (which borrows elsewhere).
        unsafe {
            let slot = self.ptr.add(self.used_bytes).cast::<T>();
            ptr::copy_nonoverlapping(values.as_ptr(), slot, count);
            self.used_bytes = end;
            self.len += count;
            Some(core::slice::from_raw_parts_mut(slot, count))
        }
    }

    /// Allocate `count` zeroed elements.
    #[must_use]
    pub fn alloc_zeroed(&mut self, count: usize) -> Option<&mut [T]> {
        let size = size_of::<T>();
        let bytes = count.checked_mul(size)?;
        let end = self.used_bytes.checked_add(bytes)?;
        if end > self.cap_bytes {
            return None;
        }
        // SAFETY: range is in-bounds; `T: Pod` makes an all-zero bit pattern
        // valid for every element.
        unsafe {
            let slot = self.ptr.add(self.used_bytes).cast::<T>();
            ptr::write_bytes(slot, 0, count);
            self.used_bytes = end;
            self.len += count;
            Some(core::slice::from_raw_parts_mut(slot, count))
        }
    }

    /// Rewind the arena. All previously returned references become invalid;
    /// the borrow checker enforces that none are live.
    pub fn reset(&mut self) {
        self.used_bytes = 0;
        self.len = 0;
    }

    /// Number of elements handed out since the last reset.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Capacity in elements.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.cap
    }

    #[must_use]
    pub const fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    #[must_use]
    pub const fn remaining_bytes(&self) -> usize {
        self.cap_bytes - self.used_bytes
    }

    #[must_use]
    pub const fn alignment(&self) -> usize {
        self.align
    }

    /// Base pointer of the backing allocation, useful for diagnostics.
    #[must_use]
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.cast_const()
    }
}

impl<T: Pod> Drop for Arena<T> {
    fn drop(&mut self) {
        if self.cap_bytes != 0 {
            let layout = core::alloc::Layout::from_size_align(self.cap_bytes, self.align)
                .expect("arena layout is valid");
            // SAFETY: `ptr` came from `std::alloc::alloc` with this exact
            // layout and has not been freed.
            unsafe { std::alloc::dealloc(self.ptr, layout) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_and_reset() {
        let mut arena = Arena::<u32>::new(8);
        assert_eq!(arena.capacity(), 8);
        assert_eq!(arena.remaining_bytes(), 32);
        assert!(arena.is_empty());

        *arena.alloc(1).unwrap() = 11;
        assert_eq!(arena.len(), 1);
        assert_eq!(arena.used_bytes(), 4);

        let s = arena.alloc_slice(&[2, 3, 4]).unwrap();
        assert_eq!(s, &[2, 3, 4]);
        assert_eq!(arena.len(), 4);
        assert_eq!(arena.used_bytes(), 16);
        assert_eq!(arena.remaining_bytes(), 16);

        arena.reset();
        assert_eq!(arena.len(), 0);
        assert_eq!(arena.used_bytes(), 0);
        assert_eq!(arena.remaining_bytes(), 32);
    }

    #[test]
    fn alloc_zeroed_is_zero() {
        let mut arena = Arena::<u64>::new(4);
        let s = arena.alloc_zeroed(4).unwrap();
        assert_eq!(s, &[0u64; 4]);
    }

    #[test]
    fn overflow_returns_none_without_bumping() {
        let mut arena = Arena::<u32>::new(2);
        assert!(arena.alloc_slice(&[1, 2, 3]).is_none());
        assert_eq!(arena.len(), 0);
        assert_eq!(arena.used_bytes(), 0);
        assert!(arena.alloc_slice(&[1, 2]).is_some());
        assert!(arena.alloc(3).is_none());
        assert_eq!(arena.len(), 2);
    }

    #[test]
    fn alignment_is_64() {
        let arena = Arena::<u32>::new(4);
        assert_eq!(arena.alignment(), 64);
        assert_eq!(arena.as_ptr() as usize % 64, 0);
    }

    #[test]
    fn typed_reset_reuses_memory() {
        let mut arena = Arena::<u32>::new(4);
        for round in 0..3 {
            for i in 0..4 {
                *arena.alloc(round * 10 + i).unwrap() = 0;
            }
            assert_eq!(arena.len(), 4);
            assert!(arena.alloc(99).is_none());
            arena.reset();
        }
        assert_eq!(arena.used_bytes(), 0);
    }

    #[test]
    fn with_capacity_bytes_rounds_down() {
        let arena = Arena::<u32>::with_capacity_bytes(10);
        assert_eq!(arena.capacity(), 2);
        let arena = Arena::<u32>::with_capacity_bytes(0);
        assert_eq!(arena.capacity(), 0);
        assert_eq!(arena.remaining_bytes(), 0);
    }

    #[test]
    fn zero_sized_capacity_does_not_allocate() {
        let arena = Arena::<u32>::new(0);
        assert_eq!(arena.capacity(), 0);
        assert_eq!(arena.as_ptr() as usize % 64, 0);
    }
}
