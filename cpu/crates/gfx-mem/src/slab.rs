//! Fixed-capacity slab pool with an explicit free list.

/// A pool of `capacity` slots, each either occupied or on the free list.
///
/// The backing storage is allocated once in [`SlabPool::new`]; `alloc`/`free`
/// only move an index between the free list and an occupied slot, so they do
/// not allocate.
pub struct SlabPool<T> {
    slots: Vec<Option<T>>,
    free: Vec<usize>,
    len: usize,
    capacity: usize,
}

impl<T> SlabPool<T> {
    /// Create a pool with `capacity` slots.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let slots = (0..capacity).map(|_| None).collect();
        // LIFO free list, seeded so the first allocation returns slot 0.
        let free = (0..capacity).rev().collect();
        Self {
            slots,
            free,
            len: 0,
            capacity,
        }
    }

    /// Allocate a slot, returning its index, or `None` when the pool is full.
    pub fn alloc(&mut self, value: T) -> Option<usize> {
        let idx = self.free.pop()?;
        self.slots[idx] = Some(value);
        self.len += 1;
        Some(idx)
    }

    /// Release a slot, returning the value it held. Returns `None` for an
    /// out-of-range or already-free index.
    pub fn free(&mut self, idx: usize) -> Option<T> {
        let slot = self.slots.get_mut(idx)?;
        let value = slot.take()?;
        self.free.push(idx);
        self.len -= 1;
        Some(value)
    }

    #[must_use]
    pub fn get(&self, idx: usize) -> Option<&T> {
        self.slots.get(idx)?.as_ref()
    }

    #[must_use]
    pub fn get_mut(&mut self, idx: usize) -> Option<&mut T> {
        self.slots.get_mut(idx)?.as_mut()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Whether `idx` currently holds a value.
    #[must_use]
    pub fn contains(&self, idx: usize) -> bool {
        self.get(idx).is_some()
    }

    /// Indices currently on the free list (diagnostics).
    #[must_use]
    pub fn free_count(&self) -> usize {
        self.free.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_free_reuse() {
        let mut pool = SlabPool::<u32>::new(3);
        assert_eq!(pool.capacity(), 3);
        let a = pool.alloc(10).unwrap();
        let b = pool.alloc(20).unwrap();
        let c = pool.alloc(30).unwrap();
        assert_eq!((a, b, c), (0, 1, 2));
        assert_eq!(pool.len(), 3);
        assert!(pool.alloc(40).is_none());

        assert_eq!(pool.free(b), Some(20));
        assert_eq!(pool.len(), 2);
        assert!(!pool.contains(b));
        assert_eq!(pool.get(b), None);

        // The freed slot is reused before a fresh one is touched.
        let d = pool.alloc(99).unwrap();
        assert_eq!(d, b);
        assert_eq!(pool.get(d), Some(&99));
        assert_eq!(pool.len(), 3);
    }

    #[test]
    fn double_free_is_none() {
        let mut pool = SlabPool::<u32>::new(2);
        let i = pool.alloc(7).unwrap();
        assert_eq!(pool.free(i), Some(7));
        assert_eq!(pool.free(i), None);
        assert_eq!(pool.free(99), None);
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn get_mut_updates() {
        let mut pool = SlabPool::<u32>::new(1);
        let i = pool.alloc(1).unwrap();
        *pool.get_mut(i).unwrap() = 5;
        assert_eq!(pool.get(i), Some(&5));
    }

    #[test]
    fn zero_capacity() {
        let mut pool = SlabPool::<u8>::new(0);
        assert_eq!(pool.capacity(), 0);
        assert!(pool.alloc(1).is_none());
        assert_eq!(pool.free(0), None);
    }

    #[test]
    fn drop_runs_for_live_slots() {
        use std::rc::Rc;
        let flag = Rc::new(core::cell::Cell::new(false));
        {
            let mut pool = SlabPool::new(2);
            let f = flag.clone();
            pool.alloc(DropFlag(f)).unwrap();
        }
        assert!(flag.get());
    }

    struct DropFlag(std::rc::Rc<core::cell::Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
}
