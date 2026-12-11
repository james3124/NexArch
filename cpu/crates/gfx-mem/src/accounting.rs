//! Per-allocation-class byte accounting.
//!
//! Every engine allocation is tagged with an [`AllocClass`] so the governor can
//! attribute RSS and cross-check `/proc/self/statm` (`docs/ARCHITECTURE.md`
//! §6.1, §6.3).

/// The four allocation classes from the architecture document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AllocClass {
    /// Frame arena, reset every frame.
    Frame,
    /// App-lifetime pool slots.
    Persistent,
    /// Evictable `.pak` pages.
    Residency,
    /// Reused decode/mip scratch.
    Scratch,
}

impl AllocClass {
    pub const ALL: [Self; 4] = [
        Self::Frame,
        Self::Persistent,
        Self::Residency,
        Self::Scratch,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Frame => 0,
            Self::Persistent => 1,
            Self::Residency => 2,
            Self::Scratch => 3,
        }
    }
}

/// Byte counters per allocation class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ByteAccounting {
    bytes: [usize; 4],
}

impl ByteAccounting {
    #[must_use]
    pub const fn new() -> Self {
        Self { bytes: [0; 4] }
    }

    pub fn add(&mut self, class: AllocClass, bytes: usize) {
        let slot = &mut self.bytes[class.index()];
        *slot = slot.saturating_add(bytes);
    }

    pub fn remove(&mut self, class: AllocClass, bytes: usize) {
        let slot = &mut self.bytes[class.index()];
        *slot = slot.saturating_sub(bytes);
    }

    #[must_use]
    pub fn total(&self) -> usize {
        self.bytes
            .iter()
            .fold(0usize, |acc, &b| acc.saturating_add(b))
    }

    #[must_use]
    pub const fn by_class(&self, class: AllocClass) -> usize {
        self.bytes[class.index()]
    }

    pub fn reset(&mut self) {
        self.bytes = [0; 4];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_remove_and_total() {
        let mut acct = ByteAccounting::new();
        acct.add(AllocClass::Frame, 100);
        acct.add(AllocClass::Persistent, 200);
        acct.add(AllocClass::Residency, 300);
        acct.add(AllocClass::Scratch, 400);
        assert_eq!(acct.total(), 1000);
        assert_eq!(acct.by_class(AllocClass::Frame), 100);
        assert_eq!(acct.by_class(AllocClass::Scratch), 400);

        acct.remove(AllocClass::Residency, 50);
        assert_eq!(acct.by_class(AllocClass::Residency), 250);
        assert_eq!(acct.total(), 950);

        // Removal saturates rather than underflowing.
        acct.remove(AllocClass::Frame, 1000);
        assert_eq!(acct.by_class(AllocClass::Frame), 0);

        acct.reset();
        assert_eq!(acct.total(), 0);
    }

    #[test]
    fn classes_are_distinct() {
        let mut seen = [false; 4];
        for class in AllocClass::ALL {
            assert!(!seen[class.index()]);
            seen[class.index()] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }
}
