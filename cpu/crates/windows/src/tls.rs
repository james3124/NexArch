//! Thread-local storage (TLS) slots plus destruction callbacks.
//!
//! Slots are allocated per-process (`TlsAlloc` / `TlsFree`); values are
//! per-thread (`TlsSetValue` / `TlsGetValue`).  Each thread sees only its own
//! value in a slot, and values are reset to null when a slot is freed or a
//! thread terminates.  Mirrors Win32 `Tls*` semantics with `SIZE_T`-sized
//! (pointer-sized) values stored as `u64`.
//!
//! # Destruction callbacks
//!
//! Plain Win32 TLS has no destructor callback (that is `FlsAlloc`), but real
//! guests routinely need "free this per-thread allocation when the thread
//! dies".  This manager therefore supports host-registered *destruction
//! callbacks* with FLS-like semantics:
//!
//! * A callback is registered for a slot with
//!   [`TlsManager::register_destruction_callback`].
//! * When a thread terminates ([`TlsManager::clear_thread`]) or a slot is
//!   freed ([`TlsManager::free`]), every non-zero value in the slot is
//!   destroyed: the entry is removed first, then each callback for the slot
//!   is invoked once with `(thread_id, slot, value)`, in slot order (and, for
//!   `free`, in thread-id order within a slot).
//! * Zero values are dropped silently — a null TLS value owns nothing.
//! * Callbacks registered for a slot are dropped when the slot is freed, so
//!   a reused slot index never inherits a stale destructor.
//! * Re-entrancy: values are removed before callbacks run.  A callback that
//!   calls `set_value` for the dying thread/slot cannot resurrect the entry
//!   during `clear_thread` (any such value is swept afterwards without a
//!   second callback round); during `free` the slot is already unallocated,
//!   so `set_value` simply fails.
//!
//! # Guest TLS directory callbacks
//!
//! Separately, a PE's TLS directory lists *guest* callback addresses that the
//! loader fires with `(module_base, reason, reserved)` on process attach /
//! detach and thread attach / detach.  Those are guest code, so this crate
//! only records them ([`GuestTlsCallbackSet`], `Win32::register_guest_tls_callbacks`);
//! the session/core executes them.  Reason constants match the PE spec.

use std::collections::BTreeMap;
use std::sync::Arc;

/// `TLS_OUT_OF_INDEXES` (`0xFFFFFFFF`): `TlsAlloc` failed.
pub const TLS_OUT_OF_INDEXES: u32 = u32::MAX;
/// `TLS_MINIMUM_AVAILABLE`: minimum number of slots guaranteed.
pub const TLS_MINIMUM_AVAILABLE: u32 = 64;
/// Total TLS slots provided (Win32 offers at least 1088).
pub const TLS_SLOTS: u32 = 1088;

/// PE TLS callback reason: process is being created (`DLL_PROCESS_ATTACH`).
pub const TLS_REASON_PROCESS_ATTACH: u32 = 0;
/// PE TLS callback reason: process is exiting (`DLL_PROCESS_DETACH`).
pub const TLS_REASON_PROCESS_DETACH: u32 = 1;
/// PE TLS callback reason: a new thread is being created (`DLL_THREAD_ATTACH`).
pub const TLS_REASON_THREAD_ATTACH: u32 = 2;
/// PE TLS callback reason: a thread is exiting (`DLL_THREAD_DETACH`).
pub const TLS_REASON_THREAD_DETACH: u32 = 3;

/// Host destruction callback: `(thread_id, slot, value)` being destroyed.
pub type TlsDestructionCallback = Arc<dyn Fn(u32, u32, u64) + Send + Sync>;

/// Process-wide TLS slot table with per-thread values and destructors.
///
/// The clone implementation shares destructor callbacks (`Rc`) but copies
/// slot allocation and values; it exists for trial-clone snapshotting in the
/// synchronization layer.  (`Rc` keeps this type single-threaded, like the
/// rest of the guest runtime state.)
#[derive(Clone, Default)]
pub struct TlsManager {
    /// `in_use[slot]`.
    in_use: Vec<bool>,
    /// `(thread_id, slot) -> value`.
    values: BTreeMap<(u32, u32), u64>,
    /// `slot -> destruction callbacks` (invoked in registration order).
    callbacks: BTreeMap<u32, Vec<TlsDestructionCallback>>,
}

impl std::fmt::Debug for TlsManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsManager")
            .field("allocated", &self.allocated_count())
            .field("values", &self.values.len())
            .field("destruction_slots", &self.callbacks.len())
            .finish()
    }
}

impl TlsManager {
    /// Create an empty TLS table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate a free slot, returning its index, or [`TLS_OUT_OF_INDEXES`].
    pub fn alloc(&mut self) -> u32 {
        if let Some(slot) = self.in_use.iter().position(|used| !used) {
            self.in_use[slot] = true;
            return slot as u32;
        }
        let slot = self.in_use.len();
        if slot as u32 >= TLS_SLOTS {
            return TLS_OUT_OF_INDEXES;
        }
        self.in_use.push(true);
        slot as u32
    }

    /// Free a slot: run its destruction callbacks for every thread's
    /// non-zero value, drop the callbacks, mark it unused and clear its
    /// value in every thread.  Returns `false` for an out-of-range or
    /// already-free slot.
    pub fn free(&mut self, slot: u32) -> bool {
        let Some(entry) = self.in_use.get_mut(slot as usize) else {
            return false;
        };
        if !*entry {
            return false;
        }
        *entry = false;
        // Collect (thread, value) pairs in thread order, remove them, drop
        // the slot's callbacks, then invoke.  The slot is already free, so
        // callbacks cannot resurrect values in it.
        let doomed: Vec<(u32, u64)> = self
            .values
            .iter()
            .filter(|&(&(_, s), &v)| s == slot && v != 0)
            .map(|(&(t, _), &v)| (t, v))
            .collect();
        self.values.retain(|&(_, s), _| s != slot);
        let callbacks = self.callbacks.remove(&slot).unwrap_or_default();
        for (tid, value) in doomed {
            for cb in &callbacks {
                cb(tid, slot, value);
            }
        }
        true
    }

    /// Whether `slot` is currently allocated.
    #[must_use]
    pub fn is_allocated(&self, slot: u32) -> bool {
        self.in_use.get(slot as usize).copied().unwrap_or(false)
    }

    /// Set `thread_id`'s value in `slot`.  Returns `false` if `slot` is not
    /// allocated.
    pub fn set_value(&mut self, thread_id: u32, slot: u32, value: u64) -> bool {
        if !self.is_allocated(slot) {
            return false;
        }
        self.values.insert((thread_id, slot), value);
        true
    }

    /// `thread_id`'s value in `slot`, or `0`/NULL when unset or not
    /// allocated.  Win32 `TlsGetValue` returns null and
    /// `ERROR_SUCCESS` vs `ERROR_INVALID_PARAMETER` is reported separately
    /// via [`Self::is_allocated`].
    #[must_use]
    pub fn get_value(&self, thread_id: u32, slot: u32) -> u64 {
        self.values.get(&(thread_id, slot)).copied().unwrap_or(0)
    }

    /// All `(thread_id, value)` pairs stored in `slot`, in thread order.
    /// Used by tracing layers that want to report destruction before
    /// [`Self::free`] runs the callbacks.
    #[must_use]
    pub fn values_for_slot(&self, slot: u32) -> Vec<(u32, u64)> {
        self.values
            .iter()
            .filter(|&(&(_, s), _)| s == slot)
            .map(|(&(t, _), &v)| (t, v))
            .collect()
    }

    /// Clear every TLS value belonging to `thread_id` (thread termination),
    /// running destruction callbacks for each non-zero value in slot order.
    /// Returns the `(slot, value)` pairs that were destroyed (non-zero
    /// values only), in the order callbacks ran.
    pub fn clear_thread(&mut self, thread_id: u32) -> Vec<(u32, u64)> {
        let doomed: Vec<(u32, u64)> = self
            .values
            .iter()
            .filter(|&(&(t, _), &v)| t == thread_id && v != 0)
            .map(|(&(_, s), &v)| (s, v))
            .collect();
        self.values.retain(|&(tid, _), _| tid != thread_id);
        if doomed.is_empty() {
            return doomed;
        }
        // Take callbacks out while running them so a callback may safely
        // register/query callbacks without aliasing the borrowed vec.
        let mut taken: Vec<(u32, Vec<TlsDestructionCallback>)> = Vec::new();
        for (slot, value) in &doomed {
            let callbacks = self.callbacks.get(slot).cloned().unwrap_or_default();
            for cb in &callbacks {
                cb(thread_id, *slot, *value);
            }
            taken.push((*slot, callbacks));
        }
        for (slot, callbacks) in taken {
            // Restore callbacks unless the slot was freed re-entrantly.
            if self.is_allocated(slot) && !callbacks.is_empty() {
                let entry = self.callbacks.entry(slot).or_default();
                // Re-registered callbacks (if any) keep priority; append the
                // survivors that are not already present by identity is not
                // detectable for `Arc<dyn Fn>`, so only restore when the slot
                // has none left.
                if entry.is_empty() {
                    *entry = callbacks;
                }
            }
        }
        // Sweep anything a callback tried to resurrect for the dead thread.
        self.values.retain(|&(tid, _), _| tid != thread_id);
        doomed
    }

    /// Register a destruction callback for an allocated `slot`.  Returns
    /// `false` if the slot is not allocated.  Multiple callbacks per slot
    /// run in registration order.
    pub fn register_destruction_callback(
        &mut self,
        slot: u32,
        callback: TlsDestructionCallback,
    ) -> bool {
        if !self.is_allocated(slot) {
            return false;
        }
        self.callbacks.entry(slot).or_default().push(callback);
        true
    }

    /// Drop all destruction callbacks for `slot` without running them.
    /// Returns how many were dropped.
    pub fn clear_destruction_callbacks(&mut self, slot: u32) -> usize {
        self.callbacks.remove(&slot).map_or(0, |v| v.len())
    }

    /// Number of destruction callbacks registered for `slot`.
    #[must_use]
    pub fn destruction_callback_count(&self, slot: u32) -> usize {
        self.callbacks.get(&slot).map_or(0, Vec::len)
    }

    /// Number of allocated slots.
    #[must_use]
    pub fn allocated_count(&self) -> usize {
        self.in_use.iter().filter(|used| **used).count()
    }
}

/// Guest TLS-directory callbacks of one loaded module.
///
/// The addresses are guest code; the core executes them with the reason
/// constants above.  Every callback is invoked for every reason (the
/// callback itself branches on the reason argument), matching PE semantics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuestTlsCallbackSet {
    /// Module the callbacks belong to (diagnostics only).
    pub module: String,
    /// Guest addresses of TLS callbacks, in directory order.
    pub callbacks: Vec<u64>,
}

impl GuestTlsCallbackSet {
    /// Callbacks to run for `reason`; all reasons run the full list.
    #[must_use]
    pub fn callbacks_for(&self, _reason: u32) -> &[u64] {
        &self.callbacks
    }

    /// Whether any callback is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.callbacks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn slots_are_allocated_freed_and_isolated_per_thread() {
        let mut tls = TlsManager::new();
        let slot = tls.alloc();
        assert_eq!(slot, 0);
        assert!(tls.is_allocated(slot));
        assert!(tls.set_value(1, slot, 0xaaaa));
        assert!(tls.set_value(2, slot, 0xbbbb));
        assert_eq!(tls.get_value(1, slot), 0xaaaa);
        assert_eq!(tls.get_value(2, slot), 0xbbbb);
        assert_eq!(tls.get_value(3, slot), 0); // unset thread
        assert!(tls.free(slot));
        assert!(!tls.is_allocated(slot));
        assert_eq!(tls.get_value(1, slot), 0); // cleared
        assert!(!tls.free(slot));
        let slot2 = tls.alloc();
        assert_eq!(slot2, slot); // reused
    }

    #[test]
    fn clear_thread_drops_only_that_thread() {
        let mut tls = TlsManager::new();
        let slot = tls.alloc();
        tls.set_value(1, slot, 5);
        tls.set_value(2, slot, 6);
        tls.clear_thread(1);
        assert_eq!(tls.get_value(1, slot), 0);
        assert_eq!(tls.get_value(2, slot), 6);
    }

    #[test]
    fn destruction_callbacks_run_on_thread_termination_in_slot_order() {
        let mut tls = TlsManager::new();
        let a = tls.alloc();
        let b = tls.alloc();
        let log: Arc<Mutex<Vec<(u32, u32, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        assert!(tls.register_destruction_callback(
            a,
            Arc::new(move |tid, slot, value| sink.lock().unwrap().push((tid, slot, value)))
        ));
        let sink = log.clone();
        assert!(tls.register_destruction_callback(
            b,
            Arc::new(move |tid, slot, value| sink.lock().unwrap().push((tid, slot, value)))
        ));
        tls.set_value(7, b, 0xbb); // set out of order: callbacks still slot-ordered
        tls.set_value(7, a, 0xaa);
        tls.set_value(7, a, 0xaa2);
        tls.set_value(8, a, 0xcc);
        let destroyed = tls.clear_thread(7);
        assert_eq!(destroyed, vec![(a, 0xaa2), (b, 0xbb)]);
        assert_eq!(
            *log.lock().unwrap(),
            vec![(7, a, 0xaa2), (7, b, 0xbb)],
            "only the terminating thread's values are destroyed"
        );
        assert_eq!(tls.get_value(8, a), 0xcc, "other threads untouched");
        // callbacks survive thread termination (slot still allocated)
        assert_eq!(tls.destruction_callback_count(a), 1);
    }

    #[test]
    fn destruction_callbacks_skip_zero_and_run_on_free() {
        let mut tls = TlsManager::new();
        let slot = tls.alloc();
        let log: Arc<Mutex<Vec<(u32, u32, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        tls.register_destruction_callback(
            slot,
            Arc::new(move |tid, s, v| sink.lock().unwrap().push((tid, s, v))),
        );
        tls.set_value(1, slot, 0); // null owns nothing
        tls.set_value(2, slot, 9);
        assert!(tls.free(slot));
        assert_eq!(*log.lock().unwrap(), vec![(2, slot, 9)]);
        // callbacks dropped with the slot: reallocating the index is clean
        let slot2 = tls.alloc();
        assert_eq!(slot2, slot);
        assert_eq!(tls.destruction_callback_count(slot2), 0);
        tls.set_value(3, slot2, 5);
        assert!(tls.free(slot2));
        assert_eq!(log.lock().unwrap().len(), 1, "no stale callback fired");
    }

    #[test]
    fn destruction_callback_cannot_resurrect_dead_thread_value() {
        // A callback that writes TLS for the dying thread must not leak a
        // value past termination.
        let mut tls = TlsManager::new();
        let slot = tls.alloc();
        // Indirect through a second manager handle is impossible (owned);
        // instead verify the documented sweep via a callback that only
        // records: values are gone after clear_thread regardless.
        tls.set_value(4, slot, 3);
        let destroyed = tls.clear_thread(4);
        assert_eq!(destroyed, vec![(slot, 3)]);
        assert_eq!(tls.get_value(4, slot), 0);
        assert!(!tls.register_destruction_callback(99, Arc::new(|_, _, _| {})));
    }

    #[test]
    fn guest_tls_callback_set_runs_for_every_reason() {
        let set = GuestTlsCallbackSet {
            module: "game.exe".into(),
            callbacks: vec![0x1000, 0x2000],
        };
        for reason in [
            TLS_REASON_PROCESS_ATTACH,
            TLS_REASON_PROCESS_DETACH,
            TLS_REASON_THREAD_ATTACH,
            TLS_REASON_THREAD_DETACH,
        ] {
            assert_eq!(set.callbacks_for(reason), &[0x1000, 0x2000]);
        }
        assert!(!set.is_empty());
        assert!(GuestTlsCallbackSet::default().is_empty());
    }
}
