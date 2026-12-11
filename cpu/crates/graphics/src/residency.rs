//! Texture residency accounting and pressure-driven release (WP3.5).
//!
//! [`TextureResidency`] is the D3D-layer ledger for textures created through
//! [`crate::GraphicsDevice`]: byte sizes, last-use frame, pin state and a
//! content fingerprint. It decides *which* textures to release under memory
//! pressure (least-recently-used first, pinned and in-flight entries
//! excluded); the device then performs the actual release by clearing the
//! engine texture's mip levels and recording a tombstone so the stale raw
//! handle can never bind again (handles are generational, so a recycled
//! arena slot would carry a different raw value anyway).
//!
//! The ledger deliberately does not own texel storage: the engine's texture
//! cache does. Release therefore frees the engine-side bytes immediately
//! (levels are dropped) while the ledger drops its accounting entry.

use gfx_tex::Texture;

/// Memory-pressure level accepted by
/// [`crate::GraphicsDevice::apply_memory_pressure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryPressure {
    /// Evict down to the full budget (no-op when already within it).
    Normal,
    /// Evict down to 75% of the budget.
    Soft,
    /// Evict down to 50% of the budget.
    Hard,
    /// Evict down to 25% of the budget.
    Critical,
}

impl MemoryPressure {
    /// Fraction of the budget to retain at this pressure level.
    #[must_use]
    pub const fn retained_fraction(self) -> f32 {
        match self {
            Self::Normal => 1.0,
            Self::Soft => 0.75,
            Self::Hard => 0.5,
            Self::Critical => 0.25,
        }
    }
}

#[derive(Debug)]
struct Entry {
    raw: u64,
    bytes: usize,
    width: u32,
    height: u32,
    last_frame: u64,
    seq: u64,
    pinned: bool,
    fingerprint: u64,
}

/// Residency statistics snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResidencyStats {
    /// Resident textures.
    pub textures: usize,
    /// Resident bytes (sum of all mip levels).
    pub used_bytes: usize,
    /// Budget in bytes.
    pub budget_bytes: usize,
    /// Pinned (never evicted) textures.
    pub pinned: usize,
    /// Textures released by pressure / explicit release so far.
    pub evictions: u64,
    /// Bytes freed by evictions so far.
    pub evicted_bytes: usize,
    /// Texture updates skipped because the payload was unchanged.
    pub uploads_avoided: u64,
    /// Released raw handles kept as tombstones (stale-handle guard).
    pub tombstones: usize,
}

/// FNV-1a (64-bit) fingerprint of a texture's dimensions, format and texel
/// bytes. Used only as a cheap change detector in tests/diagnostics; the
/// device's unchanged-upload shortcut compares texel data exactly.
#[must_use]
pub fn texture_fingerprint(texture: &Texture) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    mix(&texture.width.to_le_bytes());
    mix(&texture.height.to_le_bytes());
    mix(&[texture.format as u8]);
    for level in &texture.levels {
        mix(&level.width.to_le_bytes());
        mix(&level.height.to_le_bytes());
        mix(&level.data);
    }
    hash
}

/// D3D-layer texture residency ledger (see module docs).
#[derive(Debug)]
pub struct TextureResidency {
    budget_bytes: usize,
    entries: Vec<Entry>,
    released: Vec<u64>,
    next_seq: u64,
    evictions: u64,
    evicted_bytes: usize,
    uploads_avoided: u64,
}

impl Default for TextureResidency {
    fn default() -> Self {
        Self::new(usize::MAX)
    }
}

impl TextureResidency {
    /// Create a ledger with a byte budget. New textures that would exceed
    /// the budget trigger LRU eviction of unpinned older entries by the
    /// device (the just-inserted texture itself is always retained).
    #[must_use]
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            entries: Vec::new(),
            released: Vec::new(),
            next_seq: 1,
            evictions: 0,
            evicted_bytes: 0,
            uploads_avoided: 0,
        }
    }

    /// Byte budget.
    #[must_use]
    pub const fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Register (or re-register after an update) a texture.
    pub fn register_texture(&mut self, raw: u64, texture: &Texture, frame: u64) {
        let fingerprint = texture_fingerprint(texture);
        self.register(
            raw,
            texture.bytes(),
            texture.width,
            texture.height,
            fingerprint,
            frame,
        );
    }

    /// Register a texture by primitive accounting fields.
    pub fn register(
        &mut self,
        raw: u64,
        bytes: usize,
        width: u32,
        height: u32,
        fingerprint: u64,
        frame: u64,
    ) {
        self.released.retain(|&dead| dead != raw);
        if let Some(entry) = self.entries.iter_mut().find(|e| e.raw == raw) {
            entry.bytes = bytes;
            entry.width = width;
            entry.height = height;
            entry.fingerprint = fingerprint;
            entry.last_frame = frame;
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.entries.push(Entry {
            raw,
            bytes,
            width,
            height,
            last_frame: frame,
            seq,
            pinned: false,
            fingerprint,
        });
    }

    /// Mark a texture used on `frame` (draws touch their textures).
    pub fn touch(&mut self, raw: u64, frame: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.raw == raw) {
            entry.last_frame = frame;
        }
    }

    /// True when `raw` is currently resident in the ledger.
    #[must_use]
    pub fn is_resident(&self, raw: u64) -> bool {
        self.entries.iter().any(|e| e.raw == raw)
    }

    /// True when `raw` was explicitly released (tombstoned).
    #[must_use]
    pub fn is_released(&self, raw: u64) -> bool {
        self.released.contains(&raw)
    }

    /// Resident bytes of one texture.
    #[must_use]
    pub fn bytes_of(&self, raw: u64) -> usize {
        self.entries
            .iter()
            .find(|e| e.raw == raw)
            .map(|e| e.bytes)
            .unwrap_or(0)
    }

    /// Content fingerprint recorded at registration.
    #[must_use]
    pub fn fingerprint_of(&self, raw: u64) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.raw == raw)
            .map(|e| e.fingerprint)
    }

    /// Pin/unpin a texture against eviction. Returns whether it is resident.
    pub fn set_pinned(&mut self, raw: u64, pinned: bool) -> bool {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.raw == raw) {
            entry.pinned = pinned;
            true
        } else {
            false
        }
    }

    /// Note that a texture upload was skipped because data was unchanged.
    pub fn note_upload_avoided(&mut self) {
        self.uploads_avoided = self.uploads_avoided.wrapping_add(1);
    }

    /// Remove a texture from the ledger (explicit release). Returns its
    /// accounted bytes. The raw handle becomes a tombstone.
    pub fn release(&mut self, raw: u64) -> usize {
        let bytes = if let Some(pos) = self.entries.iter().position(|e| e.raw == raw) {
            let entry = self.entries.remove(pos);
            self.evictions = self.evictions.wrapping_add(1);
            self.evicted_bytes = self.evicted_bytes.saturating_add(entry.bytes);
            entry.bytes
        } else {
            0
        };
        if !self.released.contains(&raw) {
            self.released.push(raw);
        }
        bytes
    }

    /// Eviction candidates (LRU, unpinned, not in `exclude`) whose release
    /// brings residency down to `target_bytes`. Pure planning: the ledger
    /// is not mutated.
    #[must_use]
    pub fn plan_eviction(&self, target_bytes: usize, exclude: &[u64]) -> Vec<u64> {
        let mut used = self.used_bytes();
        if used <= target_bytes {
            return Vec::new();
        }
        let mut candidates: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| !e.pinned && !exclude.contains(&e.raw))
            .collect();
        candidates.sort_by_key(|e| (e.last_frame, e.seq));
        let mut plan = Vec::new();
        for entry in candidates {
            if used <= target_bytes {
                break;
            }
            used = used.saturating_sub(entry.bytes);
            plan.push(entry.raw);
        }
        plan
    }

    /// Apply a pressure level: evict (and tombstone) LRU entries down to
    /// the level's retained fraction, skipping pinned and `exclude`d
    /// (in-flight) textures. Returns the evicted raw handles in eviction
    /// order; the caller frees the corresponding engine texels.
    pub fn evict_for_pressure(&mut self, level: MemoryPressure, exclude: &[u64]) -> Vec<u64> {
        #[allow(clippy::cast_precision_loss)]
        #[allow(clippy::cast_possible_truncation)]
        let target = (self.budget_bytes as f32 * level.retained_fraction()) as usize;
        let plan = self.plan_eviction(target, exclude);
        for raw in &plan {
            self.release(*raw);
        }
        plan
    }

    /// Evict LRU entries (excluding `keep_raw`) until within budget.
    /// Returns evicted handles; used after registering over-budget data.
    pub fn evict_to_budget(&mut self, keep_raw: u64) -> Vec<u64> {
        let plan = self.plan_eviction(self.budget_bytes, &[keep_raw]);
        for raw in &plan {
            self.release(*raw);
        }
        plan
    }

    /// Total resident bytes.
    #[must_use]
    pub fn used_bytes(&self) -> usize {
        self.entries.iter().map(|e| e.bytes).sum()
    }

    /// Statistics snapshot.
    #[must_use]
    pub fn stats(&self) -> ResidencyStats {
        ResidencyStats {
            textures: self.entries.len(),
            used_bytes: self.used_bytes(),
            budget_bytes: self.budget_bytes,
            pinned: self.entries.iter().filter(|e| e.pinned).count(),
            evictions: self.evictions,
            evicted_bytes: self.evicted_bytes,
            uploads_avoided: self.uploads_avoided,
            tombstones: self.released.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Rgba8;

    fn ledger() -> TextureResidency {
        // solid 4x4 RGBA with mips: 64 + 16 + 4 = 84 bytes.
        let mut r = TextureResidency::new(usize::MAX);
        for raw in 1..=3u64 {
            r.register_texture(raw, &Texture::solid(4, 4, Rgba8::WHITE), 0);
        }
        r
    }

    #[test]
    fn register_touch_and_stats() {
        let mut r = ledger();
        assert_eq!(r.stats().textures, 3);
        assert_eq!(r.used_bytes(), 3 * 84);
        assert!(r.is_resident(2));
        assert!(!r.is_released(2));
        r.touch(1, 9);
        assert_eq!(r.plan_eviction(168, &[3]), vec![2]);
    }

    #[test]
    fn pressure_evicts_lru_first_and_skips_pinned() {
        let mut r = TextureResidency::new(84 * 4);
        for raw in 1..=4u64 {
            r.register_texture(raw, &Texture::solid(4, 4, Rgba8::WHITE), raw);
        }
        // Touch order: 1 oldest, then 2 pinned, 3, 4 newest.
        assert!(r.set_pinned(2, true));
        let evicted = r.evict_for_pressure(MemoryPressure::Hard, &[4]);
        // Hard target = 168 bytes (2 textures). Exclude 4, pin 2 -> evict 1, 3.
        assert_eq!(evicted, vec![1, 3]);
        assert!(r.is_released(1));
        assert!(r.is_resident(2));
        assert!(r.is_resident(4));
        assert_eq!(r.stats().evictions, 2);
        assert_eq!(r.stats().tombstones, 2);
    }

    #[test]
    fn explicit_release_and_reregister_clears_tombstone() {
        let mut r = ledger();
        assert_eq!(r.release(2), 84);
        assert!(r.is_released(2));
        assert!(!r.is_resident(2));
        assert_eq!(r.release(2), 0, "second release frees nothing new");
        r.register_texture(2, &Texture::solid(2, 2, Rgba8::RED), 5);
        assert!(r.is_resident(2));
        assert!(!r.is_released(2));
    }

    #[test]
    fn fingerprints_distinguish_content() {
        let a = Texture::solid(2, 2, Rgba8::RED);
        let b = Texture::solid(2, 2, Rgba8::BLUE);
        assert_ne!(texture_fingerprint(&a), texture_fingerprint(&b));
        assert_eq!(
            texture_fingerprint(&a),
            texture_fingerprint(&Texture::solid(2, 2, Rgba8::RED))
        );
    }

    #[test]
    fn over_budget_registration_evicts_others_not_new() {
        let mut r = TextureResidency::new(84 * 2);
        r.register_texture(1, &Texture::solid(4, 4, Rgba8::WHITE), 0);
        r.register_texture(2, &Texture::solid(4, 4, Rgba8::WHITE), 1);
        r.register_texture(3, &Texture::solid(4, 4, Rgba8::WHITE), 2);
        let evicted = r.evict_to_budget(3);
        assert_eq!(evicted, vec![1]);
        assert!(r.is_resident(3));
        assert_eq!(r.used_bytes(), 84 * 2);
    }
}
