//! SQLite's database clock, in epoch milliseconds.
//!
//! `ferrofin_now_ms()` is the SQLite side of [`crate::dialect::now_ms`]. It is
//! registered on every connection this crate opens, so the cluster queries read
//! one clock on both backends: the PostgreSQL renderer rewrites the call to
//! `clock_timestamp()` (`sql/render/rules.rs`). It is deliberately not
//! deterministic, so SQLite re-evaluates it for every statement (and row) rather
//! than folding it to one value.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::time::{SystemTime, UNIX_EPOCH};

use libsqlite3_sys as ffi;

/// The registered SQL function name.
const NOW_FN_NAME: &CStr = c"ferrofin_now_ms";

/// The current Unix time in milliseconds, clamped into an `i64`.
fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

/// SQLite scalar-function body for `ferrofin_now_ms()`.
unsafe extern "C" fn now_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut ffi::sqlite3_value,
) {
    // SAFETY: SQLite passes a live context for the duration of the call, and
    // `sqlite3_result_int64` is the documented way to return an integer.
    unsafe { ffi::sqlite3_result_int64(ctx, now_ms()) }
}

/// Auto-extension entry point: registers `ferrofin_now_ms()` on a connection as
/// it opens.
unsafe extern "C" fn register_on_connection(
    db: *mut ffi::sqlite3,
    _err_msg: *mut *mut c_char,
    _api: *const ffi::sqlite3_api_routines,
) -> c_int {
    // SAFETY: called by SQLite with a freshly opened connection; the name
    // pointer is a `'static` C string and the callback is a plain `extern "C"`
    // fn with the signature SQLite expects.
    unsafe {
        ffi::sqlite3_create_function_v2(
            db,
            NOW_FN_NAME.as_ptr(),
            0,
            ffi::SQLITE_UTF8,
            std::ptr::null_mut::<c_void>(),
            Some(now_fn),
            None,
            None,
            None,
        )
    }
}

/// Registers [`crate::dialect::now_ms`]'s SQL function for every SQLite
/// connection opened from here on, once per process.
pub(crate) fn register() {
    // SAFETY: `sqlite3_auto_extension` is thread-safe and only requires that
    // the entry point outlive every connection — it is a `fn` item, so it does.
    let rc = unsafe { ffi::sqlite3_auto_extension(Some(register_on_connection)) };
    if rc != ffi::SQLITE_OK {
        tracing::warn!(
            rc,
            "sqlite3_auto_extension(ferrofin_now_ms) failed — cluster deadlines will not run"
        );
    }
}
