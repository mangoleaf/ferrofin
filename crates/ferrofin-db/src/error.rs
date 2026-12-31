//! Error type for the `ferrofin-db` persistence layer.

use thiserror::Error;

/// Errors returned by the `ferrofin-db` layer.
///
/// Wraps the underlying [`sqlx::Error`] (connection, query, and pool
/// failures) and [`sqlx::migrate::MigrateError`] (schema-migration
/// failures), plus a variant for values read from the database that do not
/// map onto a known enum discriminant.
#[derive(Debug, Error)]
pub enum DbError {
    /// Two existing accounts would share the same invariant username key.
    #[error(
        "username normalization collision between accounts {first:?} and {second:?}; resolve their names in the original server and retry migration; accounts were not merged"
    )]
    UsernameCollision {
        /// First account ID and displayed name.
        first: (String, String),
        /// Second account ID and displayed name.
        second: (String, String),
    },

    /// A `sqlx` connection, pool, or query error.
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    /// A bus payload is over the cap the caller allows.
    #[error(
        "the bus payload is {bytes} bytes, over the {max}-byte cap: publish a change hint instead"
    )]
    BusPayloadTooLarge {
        /// The payload's size.
        bytes: usize,
        /// The cap the caller allowed.
        max: usize,
    },

    /// A bus operation was given a value outside its contract.
    #[error("invalid bus parameter: {0}")]
    InvalidBusParameter(String),

    /// A transcode ownership operation could not take or name its generation.
    #[error("transcode ownership: {0}")]
    TranscodeOwnership(String),

    /// A session row changed concurrently and the optimistic retries ran out.
    #[error("session row {id} changed concurrently; the update was not applied")]
    SessionConflict {
        /// The session row's id.
        id: String,
    },

    /// An item was not stored.
    #[error("save item {item}: {source}")]
    ItemNotSaved {
        /// Its id and what it is called: a new item has no row to look the id up in.
        item: String,
        /// What the database answered.
        source: sqlx::Error,
    },

    /// The PostgreSQL database cannot be used as the `[database]` settings
    /// describe it.
    #[error("cannot use the PostgreSQL database: {reason}")]
    Postgres {
        /// What is wrong and which setting to change, without any value.
        reason: String,
    },

    /// The call is for SQLite alone (a file snapshot, a `PRAGMA`), and the
    /// server runs on another database.
    #[error("not available on PostgreSQL: this works on the SQLite database file")]
    SqliteOnly,

    /// A migration failed to apply.
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    /// A stored integer did not correspond to any variant of the named enum.
    #[error("invalid discriminant {value} for enum `{enum_name}`")]
    InvalidEnumValue {
        /// The enum whose conversion failed.
        enum_name: &'static str,
        /// The out-of-range integer read from the database.
        value: i32,
    },

    /// An existing Jellyfin database could not be adopted (wrong schema
    /// generation). The database is left untouched.
    #[error("cannot adopt this Jellyfin database: {reason}")]
    UnsupportedJellyfinDatabase {
        /// Why adoption was refused, with the supported-version statement.
        reason: String,
    },

    /// The database holds dangling foreign-key references after the migration
    /// chain ran (`foreign_key_check` reported violations). They may pre-date
    /// this boot or come from a migration. The database is not opened. When
    /// the boot that applied the migrations snapshotted the file first
    /// (`<db>.pre-NNNN`, which a failed boot keeps), that copy is the one to
    /// restore; there is none when nothing was pending or the copy could not
    /// be written.
    #[error(
        "database has {violations} foreign-key violation(s) after migrating ({tables}); database not opened"
    )]
    MigrationIntegrity {
        /// The number of `foreign_key_check` rows reported.
        violations: usize,
        /// The violations per `child → parent` table pair, e.g. `UserData → Users: 3`.
        tables: String,
    },

    /// A database snapshot (the adoption copy, the one kept before a
    /// table-rebuilding migration, or a boot repair's) could not be written,
    /// flushed or renamed into place.
    #[error("failed to write database backup `{path}`: {source}")]
    Backup {
        /// The destination the snapshot was being copied to.
        path: String,
        /// The underlying filesystem failure.
        source: std::io::Error,
    },

    /// An export of a data directory (`ferrofin-server export-jellyfin`) could
    /// not read a source file or write its copy.
    #[error("export failed at `{path}`: {source}")]
    Export {
        /// The file or directory being read or written.
        path: String,
        /// The underlying filesystem failure.
        source: std::io::Error,
    },

    /// The source data directory was not the same after an export as before
    /// it, so the export cannot vouch for having left it untouched, nor for its
    /// output being a copy of one state of it.
    #[error(
        "the source data directory changed during the export, so its output cannot be trusted; changed: {}",
        .changed.join(", ")
    )]
    ExportSourceChanged {
        /// Each path that was added, removed or changed: relative to the
        /// source, or absolute for a file SQLite keeps beside a database
        /// that a link puts outside it.
        changed: Vec<String>,
    },

    /// A database copy (`ferrofin-server database copy`, or a backup or its
    /// restore on PostgreSQL) refused to run; the reason names why. The target is
    /// as it was.
    #[error("the copy is refused: {reason}")]
    CopyRefused {
        /// What would have made the copy unsafe, incomplete or wrong.
        reason: String,
    },

    /// A database copy could not write its target, which is as it was.
    #[error("the copy failed at {place}: {source}")]
    CopyFailed {
        /// The table, column and row being written, as far as they are known,
        /// or the step.
        place: String,
        /// What the database said.
        source: sqlx::Error,
    },

    /// The connection was lost while a database copy was being committed.
    #[error(
        "the connection was lost at the final commit, so the target holds everything or nothing of \
         the copy, and doing it again settles which: {source}"
    )]
    CopyUnconfirmed {
        /// How the connection was lost.
        source: sqlx::Error,
    },

    /// A database copy read back other rows than it had read from its source,
    /// so it kept nothing of the target.
    #[error("the copy does not equal its source and was not kept: {}", .tables.join("; "))]
    CopyDiffers {
        /// Each table that differs, with its row counts.
        tables: Vec<String>,
    },

    /// An export (`ferrofin-server export-jellyfin`) refused to run, because
    /// completing it would be unsafe or meaningless; the reason names why.
    #[error("the export is refused: {reason}")]
    ExportRefused {
        /// What made the export unsafe or meaningless.
        reason: String,
    },
}

impl DbError {
    /// Whether PostgreSQL refused a row because a text of it is too long for one of
    /// its indexes (over about 2,700 bytes after compression). SQLite takes any.
    #[must_use]
    pub fn is_too_long_for_an_index(&self) -> bool {
        // `program_limit_exceeded`
        self.answered()
            .is_some_and(|cause| cause.code().as_deref() == Some("54000"))
    }

    /// The database's own answer, if the error is one.
    fn answered(&self) -> Option<&dyn sqlx::error::DatabaseError> {
        let (Self::Sqlx(cause) | Self::ItemNotSaved { source: cause, .. }) = self else {
            return None;
        };
        cause.as_database_error()
    }
}

/// Convenient result alias for fallible `ferrofin-db` operations.
pub type Result<T> = std::result::Result<T, DbError>;

#[cfg(test)]
mod tests {
    use super::DbError;

    /// An error the server answered with this SQLSTATE.
    #[derive(Debug, thiserror::Error)]
    #[error("SQLSTATE {0}")]
    struct Answered(&'static str);

    impl sqlx::error::DatabaseError for Answered {
        fn message(&self) -> &str {
            self.0
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[test]
    fn only_one_code_says_that_a_text_is_too_long_for_an_index() {
        let answered = |code| sqlx::Error::Database(Box::new(Answered(code)));
        let refused = |code| DbError::from(answered(code)).is_too_long_for_an_index();
        assert!(refused("54000"));
        let of_an_item = DbError::ItemNotSaved {
            item: "1".to_owned(),
            source: answered("54000"),
        };
        assert!(of_an_item.is_too_long_for_an_index());
        // The rest of its class, and a key that is stored already.
        assert!(
            !["54001", "54011", "54023", "23505"]
                .into_iter()
                .any(refused)
        );
    }
}
