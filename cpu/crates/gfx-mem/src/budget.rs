//! Byte budget with soft/hard/cap pressure levels.

use gfx_core::{GfxError, Result};

/// RSS pressure level, matching the governor's degradation ladder
/// (`docs/ARCHITECTURE.md` §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Pressure {
    /// Below the soft ceiling.
    Normal,
    /// At/above soft: evict LRU residency pages.
    Soft,
    /// At/above hard: drop quality and free optional buffers.
    Hard,
    /// At/above cap: refuse allocations.
    Cap,
}

/// Tracks bytes reserved against a soft/hard/cap budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetTracker {
    soft: usize,
    hard: usize,
    cap: usize,
    used: usize,
}

impl BudgetTracker {
    #[must_use]
    pub const fn new(soft: usize, hard: usize, cap: usize) -> Self {
        Self {
            soft,
            hard,
            cap,
            used: 0,
        }
    }

    /// Reserve `bytes`, or fail if that would breach the cap.
    pub fn try_reserve(&mut self, bytes: usize) -> Result<()> {
        let Some(total) = self.used.checked_add(bytes) else {
            return Err(GfxError::BudgetExceeded {
                requested: bytes,
                cap: self.cap,
            });
        };
        if total > self.cap {
            return Err(GfxError::BudgetExceeded {
                requested: bytes,
                cap: self.cap,
            });
        }
        self.used = total;
        Ok(())
    }

    /// Release previously reserved bytes (saturating at zero).
    pub fn release(&mut self, bytes: usize) {
        self.used = self.used.saturating_sub(bytes);
    }

    #[must_use]
    pub const fn used(&self) -> usize {
        self.used
    }

    #[must_use]
    pub const fn soft(&self) -> usize {
        self.soft
    }

    #[must_use]
    pub const fn hard(&self) -> usize {
        self.hard
    }

    #[must_use]
    pub const fn cap(&self) -> usize {
        self.cap
    }

    #[must_use]
    pub const fn pressure(&self) -> Pressure {
        if self.used >= self.cap {
            Pressure::Cap
        } else if self.used >= self.hard {
            Pressure::Hard
        } else if self.used >= self.soft {
            Pressure::Soft
        } else {
            Pressure::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_transitions() {
        let mut budget = BudgetTracker::new(100, 200, 300);
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.pressure(), Pressure::Normal);

        budget.try_reserve(99).unwrap();
        assert_eq!(budget.pressure(), Pressure::Normal);

        budget.try_reserve(1).unwrap();
        assert_eq!(budget.used(), 100);
        assert_eq!(budget.pressure(), Pressure::Soft);

        budget.try_reserve(100).unwrap();
        assert_eq!(budget.pressure(), Pressure::Hard);

        budget.try_reserve(100).unwrap();
        assert_eq!(budget.used(), 300);
        assert_eq!(budget.pressure(), Pressure::Cap);

        let err = budget.try_reserve(1).unwrap_err();
        assert_eq!(
            err,
            GfxError::BudgetExceeded {
                requested: 1,
                cap: 300
            }
        );
        assert_eq!(budget.used(), 300);

        budget.release(100);
        assert_eq!(budget.pressure(), Pressure::Hard);
        budget.release(200);
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.pressure(), Pressure::Normal);
    }

    #[test]
    fn failed_reserve_does_not_mutate() {
        let mut budget = BudgetTracker::new(10, 20, 30);
        budget.try_reserve(25).unwrap();
        assert!(budget.try_reserve(6).is_err());
        assert_eq!(budget.used(), 25);
    }

    #[test]
    fn release_saturates() {
        let mut budget = BudgetTracker::new(1, 2, 3);
        budget.try_reserve(2).unwrap();
        budget.release(100);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn overflow_is_budget_error() {
        let mut budget = BudgetTracker::new(usize::MAX, usize::MAX, usize::MAX);
        budget.try_reserve(usize::MAX).unwrap();
        assert!(budget.try_reserve(1).is_err());
    }
}
