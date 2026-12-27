//! The one shared error type returned by every service/manager trait.
//!
//! Port note: Jellyfin's C# service layer throws exceptions
//! (`ResourceNotFoundException`, `AuthenticationException`, `ArgumentException`,
//! …). Rust services instead return `Result<_, ServiceError>`. Trait methods
//! collapse the exception zoo into these variants; concrete impls (Wave 6,
//! `ferrofin-core`) map their internal failures onto them. Persistence failures
//! flow in from [`ferrofin_db::DbError`] via [`From`], so repository-backed
//! managers can use `?` directly.

use thiserror::Error;

/// The error returned by every `ferrofin-traits` service/manager method.
///
/// A deliberately small, transport-agnostic taxonomy: the HTTP layer maps each
/// variant to a status code (`NotFound` → 404, `Unauthorized` → 401, `Forbidden` → 403,
/// `InvalidInput` → 400, `Conflict` → 409, `Unavailable` → 503, `Busy` → 503 with
/// `Retry-After`, `Cancelled`/`Db`/`Backend` → 500). Keep it flat — richer,
/// domain-specific context belongs in the message strings, not new variants (a
/// variant is only added for a genuinely distinct HTTP semantic, or, as
/// `Cancelled`, when the caller must not take it for a failure).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ServiceError {
    /// The requested entity does not exist (C# `ResourceNotFoundException`).
    #[error("not found: {0}")]
    NotFound(String),

    /// The caller is not authenticated (C# `AuthenticationException`).
    #[error("unauthorized: {0}")]
    Unauthorized(String),

    /// Account policy forbids the operation (C# `SecurityException`).
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// A caller-supplied argument was missing, malformed, or contradictory
    /// (C# `ArgumentException` / `ArgumentNullException`).
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// The operation conflicts with existing state — e.g. renaming a library to
    /// a name that already exists (C# `ConflictResult`). Maps to HTTP `409`.
    #[error("conflict: {0}")]
    Conflict(String),

    /// The service cannot take the request right now but may later: it is
    /// shedding load because a bounded queue or a concurrency limit is full.
    /// Maps to HTTP `503`. Unlike [`Backend`](Self::Backend) it is not a
    /// failure, and the caller may retry. Its message reaches the client: keep
    /// it free of internals.
    #[error("unavailable: {0}")]
    Unavailable(String),

    /// The service refuses this now because a limit is full, and the client
    /// should try again after `retry_after_secs`. Maps to HTTP `503` with a
    /// `Retry-After` header, which is what sets it apart from
    /// [`Unavailable`](Self::Unavailable). Its message reaches the client too.
    #[error("busy: {message}")]
    Busy {
        /// What is full, in words a client may show.
        message: String,
        /// The `Retry-After` value, in seconds.
        retry_after_secs: u32,
    },

    /// Someone cancelled the operation while it ran (C#
    /// `OperationCanceledException`). Maps to HTTP `500`, as upstream's
    /// middleware answers it, but nothing failed: whoever stops the operation
    /// logs it, and the HTTP boundary does not.
    #[error("cancelled: {0}")]
    Cancelled(String),

    /// A persistence-layer failure surfaced from [`ferrofin_db`].
    #[error("database error: {0}")]
    Db(#[from] ferrofin_db::DbError),

    /// Any other backend/infrastructure failure (I/O, an external process, a
    /// transcode subprocess, …) that has no more specific variant.
    #[error("backend error: {0}")]
    Backend(String),

    /// A backend/infrastructure failure that preserves the underlying error's
    /// [`source`](std::error::Error::source) chain instead of flattening it to a
    /// message like [`Backend`](Self::Backend).
    ///
    /// Subsystem crates (`ferrofin-drawing`, `ferrofin-mediaencoding`, …) define
    /// their own typed `thiserror` error and convert it into this variant via
    /// [`From`], so the original cause — an `io::Error`, an ffprobe parse
    /// failure, an HTTP transport error — stays inspectable through
    /// `Error::source()`. Maps to the same HTTP `500` as [`Backend`](Self::Backend).
    #[error(transparent)]
    BackendSource(Box<dyn std::error::Error + Send + Sync>),
}

impl ServiceError {
    /// Constructs a [`ServiceError::NotFound`] from anything string-like.
    ///
    /// Convenience for the common `Err(ServiceError::not_found("item 42"))`
    /// shape so call sites need not name the variant or call `.to_string()`.
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound(what.into())
    }

    /// Constructs a [`ServiceError::Unauthorized`] from anything string-like.
    pub fn unauthorized(why: impl Into<String>) -> Self {
        Self::Unauthorized(why.into())
    }

    /// Constructs a [`ServiceError::InvalidInput`] from anything string-like.
    pub fn invalid_input(why: impl Into<String>) -> Self {
        Self::InvalidInput(why.into())
    }

    /// Constructs a [`ServiceError::Conflict`] from anything string-like.
    pub fn conflict(why: impl Into<String>) -> Self {
        Self::Conflict(why.into())
    }

    /// Constructs a [`ServiceError::Unavailable`] from anything string-like.
    pub fn unavailable(why: impl Into<String>) -> Self {
        Self::Unavailable(why.into())
    }

    /// Constructs a [`ServiceError::Busy`] from anything string-like.
    pub fn busy(why: impl Into<String>, retry_after_secs: u32) -> Self {
        Self::Busy {
            message: why.into(),
            retry_after_secs,
        }
    }

    /// Constructs a [`ServiceError::Backend`] from anything string-like.
    pub fn backend(why: impl Into<String>) -> Self {
        Self::Backend(why.into())
    }

    /// Constructs a [`ServiceError::BackendSource`] that preserves `source` as
    /// the error's [`source`](std::error::Error::source) chain.
    pub fn backend_source(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::BackendSource(Box::new(source))
    }

    /// The error's text without the kind prefix [`Display`](std::fmt::Display)
    /// adds (`"not found: "`, …): what C# shows as `Exception.Message`.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::NotFound(message)
            | Self::Unauthorized(message)
            | Self::Forbidden(message)
            | Self::InvalidInput(message)
            | Self::Conflict(message)
            | Self::Unavailable(message)
            | Self::Busy { message, .. }
            | Self::Cancelled(message)
            | Self::Backend(message) => message.clone(),
            Self::Db(error) => error.to_string(),
            Self::BackendSource(source) => source.to_string(),
        }
    }
}

/// A Jellyfin XML configuration that could not be imported is a
/// [`ServiceError::Backend`] with the importer's message.
impl From<ferrofin_common::config_import::ConfigImportError> for ServiceError {
    fn from(err: ferrofin_common::config_import::ConfigImportError) -> Self {
        Self::Backend(err.to_string())
    }
}

/// Wraps a `sqlx` error as a [`ServiceError::Db`], keeping it as the source.
///
/// The one `sqlx` → [`ServiceError`] conversion for every crate that runs
/// `ferrofin-db` queries (`ferrofin-core`, `ferrofin-livetv`, …), for
/// `.map_err(db_err)`. A [`ferrofin_db::Result`] needs no helper: `?`
/// converts it.
#[must_use]
pub fn db_err(err: sqlx::Error) -> ServiceError {
    ServiceError::Db(err.into())
}

#[cfg(test)]
mod tests {
    use super::ServiceError;

    #[test]
    fn constructors_build_the_matching_variant() {
        assert!(matches!(
            ServiceError::not_found("item"),
            ServiceError::NotFound(_)
        ));
        assert!(matches!(
            ServiceError::unauthorized("no token"),
            ServiceError::Unauthorized(_)
        ));
        assert!(matches!(
            ServiceError::invalid_input("bad arg"),
            ServiceError::InvalidInput(_)
        ));
        assert!(matches!(
            ServiceError::backend("ffmpeg exited 1"),
            ServiceError::Backend(_)
        ));
        assert!(matches!(
            ServiceError::conflict("name taken"),
            ServiceError::Conflict(_)
        ));
        assert!(matches!(
            ServiceError::unavailable("queue full"),
            ServiceError::Unavailable(_)
        ));
    }

    #[test]
    fn display_includes_the_message() {
        assert_eq!(
            ServiceError::not_found("item 42").to_string(),
            "not found: item 42"
        );
        assert_eq!(ServiceError::backend("io").to_string(), "backend error: io");
    }

    #[test]
    fn message_drops_the_kind_prefix() {
        assert_eq!(ServiceError::not_found("item 42").message(), "item 42");
        assert_eq!(ServiceError::busy("queue full", 5).message(), "queue full");
        assert_eq!(
            ServiceError::backend_source(std::io::Error::other("disk gone")).message(),
            "disk gone"
        );
    }

    #[test]
    fn backend_source_preserves_the_source_chain() {
        use std::error::Error as _;

        // Stands in for a subsystem crate's typed error that wraps a lower-level
        // cause via `#[source]` — the shape `From<XError> for ServiceError` feeds
        // into `BackendSource`.
        #[derive(Debug, thiserror::Error)]
        #[error("decode failed")]
        struct Subsystem(#[source] std::io::Error);

        let cause = std::io::Error::new(std::io::ErrorKind::NotFound, "missing file");
        let err = ServiceError::backend_source(Subsystem(cause));

        // `transparent` delegates Display to the wrapped subsystem error…
        assert_eq!(err.to_string(), "decode failed");
        // …and keeps its `#[source]` cause reachable through the chain.
        assert_eq!(err.source().unwrap().to_string(), "missing file");
        assert!(matches!(err, ServiceError::BackendSource(_)));
    }

    #[test]
    fn db_err_keeps_the_sqlx_error_as_the_source() {
        use std::error::Error as _;

        let err = super::db_err(sqlx::Error::PoolClosed);
        assert!(err.source().is_some());
        assert!(matches!(
            err,
            ServiceError::Db(ferrofin_db::DbError::Sqlx(sqlx::Error::PoolClosed))
        ));
    }
}
