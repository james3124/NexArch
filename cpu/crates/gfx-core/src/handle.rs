//! Generational handles. Handles are plain `u32` indices with a generation
//! counter; a stale handle fails lookup instead of aliasing a reused slot.

use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;

/// A typed, generational handle into a [`HandleArena`].
///
/// `PhantomData<fn() -> T>` keeps the handle `Send + Sync` and covariant in
/// `T` without requiring any trait on `T`.
pub struct Handle<T> {
    index: u32,
    generation: u32,
    _marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Handle<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Handle<T> {}
impl<T> PartialEq for Handle<T> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.generation == other.generation
    }
}
impl<T> Eq for Handle<T> {}
impl<T> Hash for Handle<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.generation.hash(state);
    }
}
impl<T> fmt::Debug for Handle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Handle({}v{})", self.index, self.generation)
    }
}

impl<T> Handle<T> {
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    #[must_use]
    pub const fn generation(self) -> u32 {
        self.generation
    }

    /// Pack into a `u64` for storage in compact records (index low, gen high).
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        (self.index as u64) | ((self.generation as u64) << 32)
    }

    /// Reconstruct from [`Handle::to_raw`].
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self {
            index: raw as u32,
            generation: (raw >> 32) as u32,
            _marker: PhantomData,
        }
    }
}

struct Slot<T> {
    generation: u32,
    value: Option<T>,
}

/// A dense-ish arena of generational slots with a free list.
pub struct HandleArena<T> {
    slots: Vec<Slot<T>>,
    free: Vec<u32>,
    occupied: usize,
}

impl<T> Default for HandleArena<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> HandleArena<T> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            occupied: 0,
        }
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            slots: Vec::with_capacity(capacity),
            free: Vec::new(),
            occupied: 0,
        }
    }

    pub fn insert(&mut self, value: T) -> Handle<T> {
        if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            debug_assert!(slot.value.is_none());
            slot.value = Some(value);
            self.occupied += 1;
            Handle {
                index,
                generation: slot.generation,
                _marker: PhantomData,
            }
        } else {
            let index = u32::try_from(self.slots.len()).expect("handle arena overflow");
            self.slots.push(Slot {
                generation: 0,
                value: Some(value),
            });
            self.occupied += 1;
            Handle {
                index,
                generation: 0,
                _marker: PhantomData,
            }
        }
    }

    pub fn remove(&mut self, handle: Handle<T>) -> Option<T> {
        let slot = self.slots.get_mut(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        let value = slot.value.take()?;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push(handle.index);
        self.occupied -= 1;
        Some(value)
    }

    #[must_use]
    pub fn get(&self, handle: Handle<T>) -> Option<&T> {
        let slot = self.slots.get(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        slot.value.as_ref()
    }

    pub fn get_mut(&mut self, handle: Handle<T>) -> Option<&mut T> {
        let slot = self.slots.get_mut(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        slot.value.as_mut()
    }

    #[must_use]
    pub fn contains(&self, handle: Handle<T>) -> bool {
        self.get(handle).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.occupied
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.occupied == 0
    }

    pub fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.occupied = 0;
    }

    /// Iterate over live values and their handles.
    pub fn iter(&self) -> impl Iterator<Item = (Handle<T>, &T)> + '_ {
        self.slots.iter().enumerate().filter_map(|(i, slot)| {
            slot.value.as_ref().map(|v| {
                (
                    Handle {
                        index: i as u32,
                        generation: slot.generation,
                        _marker: PhantomData,
                    },
                    v,
                )
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_handle_fails() {
        let mut arena: HandleArena<u32> = HandleArena::new();
        let h = arena.insert(7);
        assert_eq!(arena.get(h), Some(&7));
        assert_eq!(arena.remove(h), Some(7));
        assert_eq!(arena.get(h), None);

        let h2 = arena.insert(9);
        assert_eq!(h2.index(), h.index());
        assert_ne!(h2, h);
        assert_eq!(arena.get(h2), Some(&9));
        assert_eq!(arena.get(h), None);
    }

    #[test]
    fn raw_round_trip() {
        let mut arena: HandleArena<u8> = HandleArena::new();
        let h = arena.insert(1);
        let raw = h.to_raw();
        assert_eq!(Handle::<u8>::from_raw(raw), h);
    }
}
