//! Lock-free single-producer / single-consumer ring buffer.
//!
//! One thread may call [`RingBuffer::push`], one (different) thread may call
//! [`RingBuffer::pop`]; both take `&self`. Capacity is rounded up to a power of
//! two so the index wrap is a mask instead of a modulo.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

/// A bounded SPSC queue of `T`.
pub struct RingBuffer<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
}

// SAFETY: ownership of each slot moves from the producer to the consumer via
// the release/acquire pair on `head`/`tail`; `T: Send` is exactly the bound
// needed for that hand-off.
unsafe impl<T: Send> Send for RingBuffer<T> {}
// SAFETY: `push`/`pop` only touch slots the calling side exclusively owns, so a
// shared `&RingBuffer` is safe when `T` can move between threads.
unsafe impl<T: Send> Sync for RingBuffer<T> {}

impl<T> RingBuffer<T> {
    /// Create a ring with at least `capacity` slots (rounded up to a power of
    /// two, minimum 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1).next_power_of_two();
        let slots = (0..cap)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            slots,
            mask: cap - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// Push a value. Returns `false` when the ring is full (the value is
    /// dropped and not enqueued).
    pub fn push(&self, value: T) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) > self.mask {
            return false;
        }
        let idx = head & self.mask;
        // SAFETY: while `head - tail <= mask` the producer exclusively owns
        // slot `idx`; the consumer only advances `tail` past slots it has
        // already read.
        unsafe { (*self.slots[idx].get()).write(value) };
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pop the oldest value, or `None` when empty.
    pub fn pop(&self) -> Option<T> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let idx = tail & self.mask;
        // SAFETY: `tail != head` means the producer published this slot with a
        // release store, and the consumer is the only reader of `tail`.
        let value = unsafe { (*self.slots[idx].get()).assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Approximate number of queued elements.
    #[must_use]
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Rounded-up capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }
}

impl<T> Drop for RingBuffer<T> {
    fn drop(&mut self) {
        // `&mut self` guarantees no producer/consumer is active; drain any
        // remaining values so their destructors run.
        let mut tail = *self.tail.get_mut();
        let head = *self.head.get_mut();
        while tail != head {
            let idx = tail & self.mask;
            // SAFETY: every slot between `tail` and `head` is initialised.
            unsafe { (*self.slots[idx].get()).assume_init_drop() };
            tail = tail.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_power_of_two() {
        assert_eq!(RingBuffer::<u8>::new(5).capacity(), 8);
        assert_eq!(RingBuffer::<u8>::new(1).capacity(), 1);
        assert_eq!(RingBuffer::<u8>::new(0).capacity(), 1);
        assert_eq!(RingBuffer::<u8>::new(8).capacity(), 8);
    }

    #[test]
    fn fifo_single_thread() {
        let ring = RingBuffer::new(4);
        assert!(ring.is_empty());
        for i in 0..4 {
            assert!(ring.push(i));
        }
        assert!(!ring.push(99));
        assert_eq!(ring.len(), 4);
        for i in 0..4 {
            assert_eq!(ring.pop(), Some(i));
        }
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn fifo_across_two_threads() {
        const TOTAL: usize = 100_000;
        let ring = RingBuffer::new(64);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for i in 0..TOTAL {
                    while !ring.push(i) {
                        std::hint::spin_loop();
                    }
                }
            });
            let mut expected = 0;
            while expected < TOTAL {
                if let Some(v) = ring.pop() {
                    assert_eq!(v, expected);
                    expected += 1;
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        assert!(ring.is_empty());
    }

    #[test]
    fn drop_drains_remaining() {
        use std::rc::Rc;
        let count = Rc::new(core::cell::Cell::new(0u32));
        {
            let ring = RingBuffer::new(8);
            for _ in 0..3 {
                ring.push(DropFlag(count.clone()));
            }
        }
        assert_eq!(count.get(), 3);
    }

    struct DropFlag(std::rc::Rc<core::cell::Cell<u32>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
}
