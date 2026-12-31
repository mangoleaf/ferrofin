//! The seam a committed write uses to tell every pod's caches that a row
//! changed.
//!
//! The local caches ([`crate::row_cache`], and in `ferrofin-core` the auth,
//! directory and configuration caches) are invalidated in-process by their own
//! methods. In a cluster the same event must also reach the other pods, and the
//! bus (`ferrofin-cluster`) is the only cross-pod truth: a sink publishes an
//! invalidation message, a consumer on every pod applies it to that pod's
//! caches. With no sink installed - the single-process default, and every SQLite
//! deployment - the methods only clear locally, exactly as before.

use std::fmt;

/// What a cache invalidation says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalidation<'a> {
    /// The cache family: `auth`, `rows`, `directory` or `config`.
    pub cache: &'a str,
    /// The address inside the family: `user:<id>`, `token:<hash>`, `all`,
    /// `libraries`, `tuners`, a path, a configuration key.
    pub key: &'a str,
}

/// Receives the invalidations of committed writes, to carry them to the other
/// pods.
///
/// Implementations must be cheap and must not block: the invalidating write
/// calls them on its own path. An implementation that publishes to the bus
/// queues the message; it never waits for another pod.
pub trait InvalidationSink: Send + Sync + fmt::Debug {
    /// A cached value changed. `all` in `key` means every entry of the family.
    fn invalidated(&self, invalidation: Invalidation<'_>);
}
