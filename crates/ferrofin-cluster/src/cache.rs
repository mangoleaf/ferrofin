//! Cache versions: a process-local cache entry is valid only while the
//! version it was read at is current.
//!
//! This generalises what `AuthCache` already does (`auth_cache.rs` in
//! `ferrofin-core`): an invalidation bumps a generation **before** it clears
//! anything, and a read-through caller captures the generation before its
//! database read and hands it back with the value it wants to cache. A write
//! whose generation is stale is dropped, so a revocation can never be undone by
//! a request that was already in flight when it landed. A lookup is a hit only
//! if the entry's version equals the cache's current one, which makes "no
//! process-local cache answers a request after its invalidation" a property of
//! the lookup, not of the timing of the clear (`HA-18`).

use std::sync::atomic::{AtomicU64, Ordering};

/// The version of one cache, shared through an `Arc` by every clone of the
/// cache that owns it.
#[derive(Debug, Default)]
pub struct Generation {
    current: AtomicU64,
}

impl Generation {
    /// A cache at version 0.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The version a read-through caller captures before its database read.
    #[must_use]
    pub fn current(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    /// Bumps the version, making every entry read at an older one a miss, and
    /// returns the new one.
    pub fn bump(&self) -> u64 {
        self.current.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Whether an entry read at `version` may still answer a lookup.
    #[must_use]
    pub fn is_current(&self, version: u64) -> bool {
        self.current() == version
    }
}

#[cfg(test)]
mod tests {
    use super::Generation;

    #[test]
    fn ha_18_a_cache_entry_is_a_miss_after_its_version_bumps() {
        let generation = Generation::new();
        let read_at = generation.current();
        assert!(generation.is_current(read_at), "a fresh entry is a hit");
        assert_eq!(generation.bump(), read_at + 1);
        assert!(
            !generation.is_current(read_at),
            "an entry cached across the bump must not answer"
        );
        assert!(generation.is_current(generation.current()));
    }
}
