//! Statement plans that never read a bound value.
//!
//! SQLite's planner looks at some bound values while it plans: the count of a
//! `LIMIT ?` (a known count makes a sort cheaper), the pattern of a `LIKE ?`
//! (a prefix can become an index range) and a parameter compared with the
//! constant of a partial index. It remembers which parameters it read, and
//! binding one of them again expires the statement: the next step parses and
//! plans it from the start, "as if there had been a schema change"
//! (`sqlite3_prepare_v2`). sqlx binds every parameter on every execution, so a
//! cached statement with a bound `LIMIT`, which was every paged list and
//! every search, was prepared again each time it ran.
//!
//! Measured on the benchmark corpus at 5 screens/s, three alternating pairs of
//! runs with the option off and on (client p50): the resume rows went from
//! 2.67 ms to 2.32 (video), 1.67 to 1.30 (audio) and 1.14 to 0.69 (books), the
//! artist and programme searches from 1.19 to 0.97 and 0.90 to 0.75, both
//! similar-items requests took 6 % less, and nothing was slower outside the
//! runs' spread.
//!
//! `SQLITE_DBCONFIG_ENABLE_QPSG`, the query planner stability guarantee, turns
//! the reading off: one statement has one plan, whatever is bound. A
//! statement whose plan needs a value therefore writes it as a literal:
//!
//! - `LIMIT`. With the count unknown the planner costs a sort of every row,
//!   and picks another index: of 150,080 shapes of the item query (8 sets of
//!   kinds, 5 scopes, 28 orders, 67 filters, grouped or not), 2,014 changed
//!   plan, some for the better and some for the worse. So every statement
//!   built from a caller's filter writes its count (the item query and its
//!   Latest forms, the by-name lists, the people page, the activity log, the
//!   Live TV guide), and plans as it did when SQLite read the bound count:
//!   the item query's 450,240 plans at 1, 20 and 1,000 rows are the ones it
//!   had. The price is one statement text per page size asked for. The
//!   statements of one shape that still bind a count (the keyset loops, Next
//!   Up's series list, the similar-items scores, the trickplay list) plan the
//!   same with a literal 1 to 1,000 in its place.
//! - Partial indexes. `FerrofinIX_BaseItems_IsLocked` is the only one whose
//!   `WHERE` names a constant, and the statements that use it write the
//!   constant.
//!
//! The planner gives up nothing else that it used:
//!
//! - `LIKE`: a bound pattern can become an index range only when it has a
//!   prefix. Every pattern here leads with `%`, except the people page's name
//!   prefix, which tests a function of the column
//!   (`ferrofin_upper_invariant("Name")`), so none ever did.
//! - Statistics: Ferrofin runs no `ANALYZE` and drops the statistics tables at
//!   every boot, so there is nothing to weigh a value against.
//!
//! A new statement whose plan needs a value writes it as a literal, or pins
//! the plan (`+column`, `CROSS JOIN`), and has an `EXPLAIN QUERY PLAN` test.
//! The `sql_boundary` test lists the statements that may bind a `LIMIT`.

use std::ffi::{c_char, c_int};

use libsqlite3_sys as ffi;

/// Turns the planner's reading of bound values off on `db`: the
/// `sqlite3_auto_extension` entry point, which SQLite calls for every
/// connection it opens.
unsafe extern "C" fn stable_plans(
    db: *mut ffi::sqlite3,
    _err_msg: *mut *mut c_char,
    _api: *const ffi::sqlite3_api_routines,
) -> c_int {
    let on: c_int = 1;
    // SAFETY: SQLite supplies a live connection. `ENABLE_QPSG` takes an `int`
    // (the state to set) and an `int*` for the resulting state, null to skip.
    unsafe {
        ffi::sqlite3_db_config(
            db,
            ffi::SQLITE_DBCONFIG_ENABLE_QPSG,
            on,
            std::ptr::null_mut::<c_int>(),
        )
    }
}

/// Registers [`stable_plans`] for every connection opened afterwards.
pub(crate) fn register() {
    // SAFETY: the entry point is static and sqlite3_auto_extension is thread safe.
    let rc = unsafe { ffi::sqlite3_auto_extension(Some(stable_plans)) };
    assert_eq!(rc, ffi::SQLITE_OK, "register SQLite planner stability");
}

#[cfg(test)]
mod tests {
    use std::ffi::c_int;

    use libsqlite3_sys as ffi;
    use sqlx::SqlitePool;

    /// On a connection of `pool`: the option's state, the rows a statement
    /// with a bound `LIMIT` returned over two runs with a new count each, and
    /// how often SQLite prepared it again for them.
    async fn option_rows_and_re_prepares(pool: &SqlitePool) -> (c_int, c_int, c_int) {
        let mut conn = pool.acquire().await.expect("acquire");
        let mut handle = conn.lock_handle().await.expect("lock");
        let raw = handle.as_raw_handle().as_ptr();
        let (mut on, mut rows): (c_int, c_int) = (0, 0);
        let read_only: c_int = -1;
        // SAFETY: `raw` is the open connection, locked to this task until
        // `handle` drops. A negative state reads the option and leaves it.
        // The statement is finalized here whatever its calls returned, and a
        // failed prepare shows as no rows.
        let prepared_again = unsafe {
            ffi::sqlite3_db_config(
                raw,
                ffi::SQLITE_DBCONFIG_ENABLE_QPSG,
                read_only,
                &raw mut on,
            );
            let mut stmt = std::ptr::null_mut();
            ffi::sqlite3_prepare_v2(
                raw,
                c"SELECT 1 LIMIT ?1".as_ptr(),
                -1,
                &raw mut stmt,
                std::ptr::null_mut(),
            );
            for limit in [1, 2] {
                ffi::sqlite3_bind_int(stmt, 1, limit);
                rows += c_int::from(ffi::sqlite3_step(stmt) == ffi::SQLITE_ROW);
                ffi::sqlite3_reset(stmt);
            }
            let count = ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_REPREPARE, 0);
            ffi::sqlite3_finalize(stmt);
            count
        };
        (on, rows, prepared_again)
    }

    /// A reader, the writer, the checkpoint connection and an in-memory
    /// database's connection all have the option on, and a statement whose
    /// `LIMIT` is bound again is not prepared again. Without the registration
    /// the option reads 0 and SQLite prepares the statement again for each
    /// run.
    #[tokio::test]
    async fn no_connection_prepares_a_statement_again_for_a_new_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("live.db").display());
        let file = crate::Database::connect_sized(&url, Some(1))
            .await
            .expect("file connect");
        let memory = crate::Database::connect_in_memory()
            .await
            .expect("memory connect");
        let crate::database::BackendParts::Sqlite(parts) = &file.backend;
        for pool in [
            file.sqlite_pool().expect("reader"),
            file.sqlite_writer().expect("writer"),
            &parts.checkpointer,
            memory.sqlite_pool().expect("memory"),
        ] {
            assert_eq!(option_rows_and_re_prepares(pool).await, (1, 2, 0));
        }
    }
}
