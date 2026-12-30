//! SQL fragments for the differences between SQLite and PostgreSQL that the
//! statement renderer does not already write for both.

/// The database clock, in milliseconds since the Unix epoch, as an SQL
/// expression.
///
/// Every lease, heartbeat and expiry column is written and compared with this,
/// never with a process clock: a pod's wall clock may be skewed, the database's
/// is the one every pod shares. On SQLite it calls the registered
/// `ferrofin_now_ms()` function (the process clock, as SQLite's own `now` is);
/// the statement renderer rewrites it to
/// `(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint` on PostgreSQL, the
/// clock at statement execution rather than `now()`, which is fixed for the
/// transaction.
#[must_use]
pub fn now_ms() -> &'static str {
    "ferrofin_now_ms()"
}
