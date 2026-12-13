//! Windows-like kernel object handles.
//!
//! Handles are 8-byte aligned (and therefore 4-aligned as on Windows), never
//! zero, and carry a generation packed into bits 24..31 of the low word
//! (slot index in bits 3..24).  The generation must live in the low 32
//! bits: x86 guests only ever see the low dword of a handle register, so
//! a generation stored above bit 32 is silently truncated away and the
//! guest's truncated handle then fails every lookup.  Closing a handle
//! bumps the generation of its slot, so a stale handle cannot
//! accidentally address a later object that reuses the slot (within the
//! 8-bit generation window).

/// Kernel objects a guest handle may refer to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KernelObject {
    /// Event object; `manual` selects manual-reset semantics.
    Event {
        /// Current signaled state.
        signaled: bool,
        /// `true` for a manual-reset event, `false` for auto-reset.
        manual: bool,
    },
    /// Mutex object; `owner == 0` means unowned, `u32::MAX` means abandoned.
    Mutex {
        /// Owning thread id, or `0` / `u32::MAX`.
        owner: u32,
        /// Recursive acquisition depth.
        depth: u32,
    },
    /// Counting semaphore.
    Semaphore {
        /// Currently available counts.
        count: i32,
        /// Maximum count.
        limit: i32,
    },
    /// Thread object; a terminated thread stays signaled.
    Thread {
        /// Thread id.
        id: u32,
        /// Whether the thread has terminated; terminated threads stay signaled.
        terminated: bool,
        /// Thread exit code once terminated; `STILL_ACTIVE` while running.
        exit_code: u32,
    },
    /// File object (not waitable in this emulator).
    File {
        /// Guest-visible file name.
        name: String,
    },
    /// Process object; signaled once the process has exited.
    Process {
        /// Guest process id.
        id: u32,
        /// Exit code once exited; `None` while still running.
        exit_code: Option<u32>,
    },
    /// Open registry key (not waitable in this emulator).
    RegistryKey {
        /// Canonical registry path (`HKEY_LOCAL_MACHINE\...`).
        path: String,
    },
}

impl KernelObject {
    /// Whether this object can be passed to `WaitForSingleObject`.
    #[must_use]
    pub const fn waitable(&self) -> bool {
        matches!(
            self,
            Self::Event { .. }
                | Self::Mutex { .. }
                | Self::Semaphore { .. }
                | Self::Thread { .. }
                | Self::Process { .. }
        )
    }
}

/// A table of live kernel objects.
///
/// Duplicated handles ([`HandleTable::duplicate`], Win32 `DuplicateHandle`)
/// are *aliases*: they occupy their own slot but resolve to the canonical
/// slot's object, so a signal via one handle is visible via the other —
/// like real kernel-object handles.  Closing the canonical handle promotes
/// the lowest alias to canonical (the object lives until its last handle
/// closes); closing an alias frees only that slot.  `iter()` yields raw
/// storage slots — an alias slot's stored object is a placeholder snapshot,
/// so alias-aware callers must go through `get`/`get_mut` (all sync paths
/// do).
#[derive(Clone, Debug)]
pub struct HandleTable {
    slots: Vec<(u64, KernelObject)>,
    generations: Vec<u32>,
    free: Vec<u32>,
    /// Alias handle → canonical handle.
    aliases: std::collections::BTreeMap<u64, u64>,
}

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HandleTable {
    /// Create an empty table.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            generations: Vec::new(),
            free: Vec::new(),
            aliases: std::collections::BTreeMap::new(),
        }
    }

    /// Resolve an alias handle to its canonical handle (identity for
    /// direct handles; chains always terminate at a direct slot).
    fn resolve_alias(&self, handle: u64) -> u64 {
        let mut current = handle;
        while let Some(&next) = self.aliases.get(&current) {
            current = next;
        }
        current
    }

    /// Canonical (direct) handle behind `handle`, resolving
    /// duplication aliases. Identity for direct/unknown handles.
    #[must_use]
    pub fn canonical(&self, handle: u64) -> u64 {
        self.resolve_alias(handle)
    }

    /// Whether `handle` is a duplicated (alias) handle.
    #[must_use]
    pub fn is_alias(&self, handle: u64) -> bool {
        self.aliases.contains_key(&handle)
    }

    /// Duplicate a handle (`DuplicateHandle`): returns a new handle that
    /// shares the same underlying object.  Returns `None` for an unknown
    /// or stale source handle.
    pub fn duplicate(&mut self, source: u64) -> Option<u64> {
        let canonical = self.resolve_alias(source);
        let object = self.get(canonical)?.clone();
        let handle = self.insert(object);
        self.aliases.insert(handle, canonical);
        Some(handle)
    }

    /// Insert an object and return a fresh handle.
    pub fn insert(&mut self, object: KernelObject) -> u64 {
        let (index, generation) = if let Some(index) = self.free.pop() {
            let i = index as usize;
            (i, self.generations.get(i).copied().unwrap_or(0))
        } else {
            let i = self.slots.len();
            self.generations.push(0);
            (i, 0)
        };
        let handle = encode(index, generation);
        if let Some(slot) = self.slots.get_mut(index) {
            *slot = (handle, object);
        } else {
            self.slots.push((handle, object));
        }
        handle
    }

    /// Look up an object by handle (duplicated handles resolve to the
    /// shared canonical object).
    #[must_use]
    pub fn get(&self, handle: u64) -> Option<&KernelObject> {
        let resolved = self.resolve_alias(handle);
        let index = self.slot_of(resolved)?;
        self.slots
            .get(index)
            .and_then(|(h, obj)| (*h == resolved).then_some(obj))
    }

    /// Mutably look up an object by handle (alias-aware, see [`Self::get`]).
    pub fn get_mut(&mut self, handle: u64) -> Option<&mut KernelObject> {
        let resolved = self.resolve_alias(handle);
        let index = self.slot_of(resolved)?;
        self.slots
            .get_mut(index)
            .and_then(|(h, obj)| (*h == resolved).then_some(obj))
    }

    /// Close a handle.  Closing an alias frees only that handle; closing
    /// the canonical handle promotes the lowest remaining alias so the
    /// object survives until its last handle closes.  Returns `false`
    /// for an unknown or stale handle.
    pub fn close(&mut self, handle: u64) -> bool {
        if self.aliases.contains_key(&handle) {
            self.aliases.remove(&handle);
            return self.close_slot(handle);
        }
        if self.get(handle).is_none() {
            return false;
        }
        // Promote an alias (if any) to canonical storage.
        let promoted = self
            .aliases
            .iter()
            .filter(|(_, canon)| **canon == handle)
            .map(|(alias, _)| *alias)
            .min();
        if let Some(promo) = promoted {
            let object = self.get(handle).expect("checked above").clone();
            if let Some(index) = self.slot_of(promo) {
                if let Some(slot) = self.slots.get_mut(index) {
                    slot.1 = object;
                }
            }
            let others: Vec<u64> = self
                .aliases
                .iter()
                .filter(|(_, canon)| **canon == handle && **canon != promo)
                .filter(|(alias, _)| **alias != promo)
                .map(|(alias, _)| *alias)
                .collect();
            self.aliases
                .retain(|alias, canon| *canon != handle && *alias != promo);
            for other in others {
                self.aliases.insert(other, promo);
            }
        }
        self.close_slot(handle)
    }

    /// Free one storage slot (generation bump + free-list), without alias
    /// bookkeeping.  Returns `false` for unknown/stale handles.
    fn close_slot(&mut self, handle: u64) -> bool {
        let Some(index) = self.slot_of(handle) else {
            return false;
        };
        if !self.slots.get(index).is_some_and(|(h, _)| *h == handle) {
            return false;
        }
        let Some(generation) = self.generations.get_mut(index) else {
            return false;
        };
        *generation = generation.wrapping_add(1);
        self.free.push(index as u32);
        true
    }

    /// Number of live handles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len().saturating_sub(self.free.len())
    }

    /// Whether the table has no live handles.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// All live handles in slot order.
    #[must_use]
    pub fn handles(&self) -> Vec<u64> {
        self.slots.iter().map(|&(h, _)| h).collect()
    }

    /// Iterate over live handles and their objects.
    pub fn iter(&self) -> impl Iterator<Item = (u64, &KernelObject)> + '_ {
        self.slots.iter().map(|(h, obj)| (*h, obj))
    }

    fn slot_of(&self, handle: u64) -> Option<usize> {
        if handle == 0 || handle & 0x7 != 0 || handle >> 32 != 0 {
            return None;
        }
        let generation = ((handle >> 24) & 0xff) as u32;
        let raw = (handle & 0x00ff_ffff) >> 3;
        if raw == 0 {
            return None;
        }
        let index = usize::try_from(raw - 1).ok()?;
        self.generations
            .get(index)
            .is_some_and(|g| (g & 0xff) == generation)
            .then_some(index)
    }
}

fn encode(index: usize, generation: u32) -> u64 {
    let low = ((index as u64 + 1) << 3) & 0x00ff_ffff;
    (u64::from(generation & 0xff) << 24) | low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_aligned_and_nonzero() {
        let mut t = HandleTable::new();
        let h1 = t.insert(KernelObject::Event {
            signaled: false,
            manual: true,
        });
        let h2 = t.insert(KernelObject::Mutex { owner: 0, depth: 0 });
        assert_ne!(h1, 0);
        assert_eq!(h1 % 4, 0);
        assert_ne!(h1, h2);
        assert_eq!(t.len(), 2);
        assert_eq!(t.handles(), vec![h1, h2]);
    }

    #[test]
    fn stale_handle_never_aliases_reused_slot() {
        let mut t = HandleTable::new();
        let h1 = t.insert(KernelObject::File { name: "a".into() });
        assert!(t.close(h1));
        assert!(!t.close(h1));
        assert!(t.get(h1).is_none());
        let h2 = t.insert(KernelObject::File { name: "b".into() });
        assert_ne!(h1, h2);
        assert!(t.get(h1).is_none());
        assert_eq!(t.get(h2), Some(&KernelObject::File { name: "b".into() }));
        assert_eq!(t.len(), 1);
    }

    #[test]
    fn mutation_and_invalid_handles() {
        let mut t = HandleTable::new();
        let h = t.insert(KernelObject::Semaphore { count: 1, limit: 2 });
        if let Some(KernelObject::Semaphore { count, .. }) = t.get_mut(h) {
            *count = 2;
        }
        assert_eq!(
            t.get(h),
            Some(&KernelObject::Semaphore { count: 2, limit: 2 })
        );
        for bad in [0, 1, 3, 4, 12, 0xdead_beef] {
            assert!(t.get(bad).is_none());
            assert!(!t.close(bad));
        }
        assert!(t.get_mut(h).is_some());
    }

    #[test]
    fn duplicate_handles_share_one_object() {
        let mut t = HandleTable::new();
        let h1 = t.insert(KernelObject::Event {
            signaled: false,
            manual: false,
        });
        let h2 = t.duplicate(h1).expect("duplicate");
        assert_ne!(h1, h2);
        assert!(t.is_alias(h2));
        assert!(!t.is_alias(h1));
        assert_eq!(t.len(), 2);
        // Mutation via either handle is visible via the other.
        if let Some(KernelObject::Event { signaled, .. }) = t.get_mut(h2) {
            *signaled = true;
        }
        assert_eq!(
            t.get(h1),
            Some(&KernelObject::Event {
                signaled: true,
                manual: false
            })
        );
        // Duplicate of a duplicate resolves to the same canonical object.
        let h3 = t.duplicate(h2).expect("duplicate of duplicate");
        assert!(t.is_alias(h3));
        // Closing the duplicate leaves the original fully usable.
        assert!(t.close(h2));
        assert!(!t.is_alias(h2));
        assert!(t.get(h1).is_some());
        // Closing the canonical promotes the remaining alias; state survives.
        assert!(t.close(h1));
        assert!(t.get(h1).is_none(), "closed canonical is stale");
        assert!(!t.is_alias(h3), "promoted to canonical");
        assert_eq!(
            t.get(h3),
            Some(&KernelObject::Event {
                signaled: true,
                manual: false
            })
        );
        // Last close ends the object; stale handles never alias new slots.
        assert!(t.close(h3));
        assert!(!t.close(h3));
        assert!(t.get(h3).is_none());
        assert_eq!(t.duplicate(h3), None);
        assert_eq!(t.duplicate(999), None);
    }

    #[test]
    fn waitable_classification() {
        assert!(
            KernelObject::Event {
                signaled: false,
                manual: false
            }
            .waitable()
        );
        assert!(
            KernelObject::Thread {
                id: 1,
                terminated: false,
                exit_code: 259
            }
            .waitable()
        );
        assert!(!KernelObject::File { name: "x".into() }.waitable());
    }
}
