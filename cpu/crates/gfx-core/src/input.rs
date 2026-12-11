//! A lock-free single-producer/single-consumer input ring.
//!
//! The Android UI thread pushes events from JNI; the render thread drains the
//! ring once per frame. There is no JNI call in the frame loop.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, Ordering};

/// An input event delivered to the engine.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InputEvent {
    PointerDown { pointer: u32, x: f32, y: f32 },
    PointerMove { pointer: u32, x: f32, y: f32 },
    PointerUp { pointer: u32 },
    Key { code: u32, pressed: bool },
    Scroll { dy: f32 },
    Resize { width: u32, height: u32 },
    Pause,
    Resume,
}

const CAP: usize = 256;
const MASK: u32 = (CAP as u32) - 1;

/// Fixed-capacity SPSC ring. Push returns `false` when full; the UI thread
/// must not block on it.
pub struct InputRing {
    head: AtomicU32,
    tail: AtomicU32,
    buf: UnsafeCell<[MaybeUninit<InputEvent>; CAP]>,
}

// SAFETY: the ring is SPSC. `head` is only written by the producer and `tail`
// only by the consumer; slot ownership is transferred with release/acquire.
unsafe impl Send for InputRing {}
unsafe impl Sync for InputRing {}

impl Default for InputRing {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRing {
    #[must_use]
    pub fn new() -> Self {
        Self {
            head: AtomicU32::new(0),
            tail: AtomicU32::new(0),
            buf: UnsafeCell::new(core::array::from_fn(|_| MaybeUninit::uninit())),
        }
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        CAP
    }

    /// Producer side: enqueue one event. Returns `false` if the ring is full.
    pub fn push(&self, event: InputEvent) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= CAP as u32 {
            return false;
        }
        let index = (head & MASK) as usize;
        // SAFETY: this slot is not visible to the consumer until the release
        // store of `head` below, and the producer is the only writer.
        unsafe {
            (*self.buf.get())[index].write(event);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Consumer side: dequeue one event.
    pub fn pop(&self) -> Option<InputEvent> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let index = (tail & MASK) as usize;
        // SAFETY: the producer published this slot before the acquire load of
        // `head`, and the consumer is the only reader.
        let event = unsafe { (*self.buf.get())[index].assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(event)
    }

    /// Drain all currently queued events into `out`, returning the count.
    pub fn drain(&self, out: &mut Vec<InputEvent>) -> usize {
        let mut n = 0;
        while let Some(event) = self.pop() {
            out.push(event);
            n += 1;
        }
        n
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::Acquire) == self.tail.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        (head.wrapping_sub(tail) as usize).min(CAP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_order() {
        let ring = InputRing::new();
        for i in 0..10 {
            assert!(ring.push(InputEvent::Key {
                code: i,
                pressed: true
            }));
        }
        for i in 0..10 {
            assert_eq!(
                ring.pop(),
                Some(InputEvent::Key {
                    code: i,
                    pressed: true
                })
            );
        }
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn full_ring_rejects() {
        let ring = InputRing::new();
        for i in 0..CAP {
            assert!(ring.push(InputEvent::Key {
                code: i as u32,
                pressed: true
            }));
        }
        assert!(!ring.push(InputEvent::Key {
            code: 999,
            pressed: true
        }));
        assert_eq!(ring.len(), CAP);
    }
}
