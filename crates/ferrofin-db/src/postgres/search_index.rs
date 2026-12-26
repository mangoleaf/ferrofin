//! The index that a search reads on PostgreSQL: the groups of three letters
//! (trigrams) in the titles of the items, from the extension `pg_trgm`.
//!
//! No migration makes it, because not every user may create an extension, and a
//! migration that fails stops the start. Each start looks for it instead and makes
//! it when it can, beside the running server. Without it a search reads every title,
//! and finds the same.

use std::time::Instant;

use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _};

use crate::copy::NO_LIMITS;
use crate::error::Result;

/// The index.
const NAME: &str = "FerrofinIX_BaseItems_Search_Trigram";

/// The answers of a server that does not let this user make the extension or the
/// index: no right to (`insufficient_privilege`), an extension that is not installed
/// (`undefined_file`), one it does not have or allow (`feature_not_supported`).
const NOT_ALLOWED: [&str; 3] = ["42501", "58P01", "0A000"];

/// Makes the index unless it is there and whole. Reads and writes go on meanwhile;
/// the build waits for the transactions that are older than it. Of several servers
/// one makes it, and the others look again until it is there.
///
/// A future that is dropped closes its connection, which ends the build. Whoever makes
/// the index next removes what it left.
///
/// # Errors
/// Returns [`DbError::Sqlx`](crate::DbError::Sqlx) when a statement fails for another
/// reason than [`NOT_ALLOWED`], and what [`super::open`] does.
pub(crate) async fn build(options: &PgConnectOptions) -> Result<()> {
    // sqlx would log a build that takes longer than a second, and PostgreSQL's notice that
    // the extension is there already.
    let mut conn = super::open(&options.clone().disable_statement_logging()).await?;
    sqlx::raw_sql(AssertSqlSafe(format!(
        "SET lock_timeout = 0; SET client_min_messages = warning; {NO_LIMITS}"
    )))
    .execute(&mut conn)
    .await?;
    // For this connection alone: PostgreSQL looks whether the client is still there while
    // a statement runs. It would otherwise go on with the build of a server that was
    // stopped or killed, for as long as an older transaction lasts, and hold the lock and
    // a session of the server's name: a copy that is started then would be refused. A
    // copy waits 5 seconds for such sessions, so a tenth of a second is soon enough.
    if let Err(error) = sqlx::query("SET client_connection_check_interval = '100ms'")
        .execute(&mut conn)
        .await
    {
        tracing::debug!(%error, "the database server cannot tell when a client is gone");
    }
    loop {
        // Not the lock of the migrations: a server that waits for that one does so in a
        // statement, whose end the build would wait for in turn. And before the look at
        // the index: whoever gets the lock then sees what its last holder left.
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtext('Ferrofin search index'))")
                .fetch_one(&mut conn)
                .await?;
        // A build that was cut off leaves an index that is not valid: every write
        // maintains it, and no query reads it.
        let whole: Option<bool> = sqlx::query_scalar(
            r#"SELECT i.indisvalid FROM pg_index AS i
               JOIN pg_class AS x ON x.oid = i.indexrelid
               WHERE i.indrelid = '"BaseItems"'::regclass AND x.relname = $1"#,
        )
        .bind(NAME)
        .fetch_optional(&mut conn)
        .await?;
        // A dump brings the index into a database of another locale.
        if whole == Some(true) && folds_as_like(&mut conn).await? {
            break;
        }
        if locked {
            make(&mut conn, whole.is_some()).await?;
            break;
        }
        // Another server makes it. This one is needed only if that one stops, and a search
        // works meanwhile, so nothing depends on how soon it looks again.
        tokio::time::sleep(super::schema::LOCK_PAUSE).await;
    }
    // This frees the lock.
    conn.close().await?;
    Ok(())
}

/// Makes the index, in the place of the one that is there (`replace`).
async fn make(conn: &mut PgConnection, replace: bool) -> Result<()> {
    let started = Instant::now();
    if !run(conn, "CREATE EXTENSION IF NOT EXISTS pg_trgm").await? {
        return Ok(());
    }
    if replace && !run(conn, &format!(r#"DROP INDEX CONCURRENTLY "{NAME}""#)).await? {
        return Ok(());
    }
    if !folds_as_like(conn).await? {
        tracing::info!(
            "search works without its index: the locale of the PostgreSQL database has other \
             small letters for A to Z than English, and the index would miss titles"
        );
        return Ok(());
    }
    // The three are what `translate_query::push_search_term` compares, as PostgreSQL's
    // text has them; of any other expression the planner does not take the index.
    //
    // A write adds its titles to a list, which every search reads whole, and the write that
    // makes the list longer than the limit moves them all into the index. With PostgreSQL's
    // limit of 4 MB a scan of a few thousand items leaves a list so long that PostgreSQL
    // reads every item instead of the index. Without a list the first scan writes three times
    // as much to PostgreSQL's log. With 256 kB a search takes a tenth of a millisecond longer,
    // and only a library of a few thousand items is at times still read whole, in 3 to 4 ms.
    let gin_trgm_ops = format!("{}.gin_trgm_ops", schema(conn).await?);
    let create = format!(
        "CREATE INDEX CONCURRENTLY \"{NAME}\" ON \"BaseItems\" USING gin \
         (\"CleanName\" {gin_trgm_ops}, \
         ferrofin_lower_invariant(\"OriginalTitle\") {gin_trgm_ops}, \
         \"SortName\" {gin_trgm_ops}) WITH (gin_pending_list_limit = 256)"
    );
    if run(conn, &create).await? {
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "made the index that search reads on PostgreSQL"
        );
    }
    Ok(())
}

/// The extension's schema, quoted: it need not be on the search path.
async fn schema(conn: &mut PgConnection) -> Result<String> {
    Ok(sqlx::query_scalar(
        "SELECT quote_ident(n.nspname) FROM pg_extension AS e
         JOIN pg_namespace AS n ON n.oid = e.extnamespace WHERE e.extname = 'pg_trgm'",
    )
    .fetch_one(conn)
    .await?)
}

/// Whether the extension takes a capital and a small letter for the same where `LIKE`
/// does. It asks a locale of the database, and in a Turkish one the small letter of
/// `I` is `ı`.
async fn folds_as_like(conn: &mut PgConnection) -> Result<bool> {
    let schema = schema(conn).await?;
    let same = format!(
        "SELECT {schema}.show_trgm(letters) = {schema}.show_trgm(lower(letters COLLATE \"C\"))
         FROM (VALUES ('ABCDEFGHIJKLMNOPQRSTUVWXYZ')) AS v (letters)"
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(same))
        .fetch_one(conn)
        .await?)
}

/// Runs `statement`. `false`, once the log says what to do, when this user may not.
async fn run(conn: &mut PgConnection, statement: &str) -> Result<bool> {
    let done = sqlx::query(AssertSqlSafe(statement)).execute(conn).await;
    match done {
        Ok(_) => Ok(true),
        Err(sqlx::Error::Database(error))
            if error
                .code()
                .is_some_and(|code| NOT_ALLOWED.contains(&&*code)) =>
        {
            tracing::info!(
                %error,
                statement,
                "search works without its index, which Ferrofin could not make; to have it, run \
                 the statement in Ferrofin's database as its administrator, then start Ferrofin \
                 again"
            );
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
