//! The index that a search reads on PostgreSQL: a start makes it once, and makes a
//! broken one again. Where it may not, see `postgres_boot.rs` of the server.

use std::time::Duration;

use ferrofin_db::Database;
use ferrofin_db::test_support::postgres::{TestDatabase, TestServer};
use sqlx::AssertSqlSafe;

const INDEX: &str = "FerrofinIX_BaseItems_Search_Trigram";

/// The index's id and whether it is whole, `None` when it is not there.
async fn index(database: &TestDatabase) -> Option<(i64, bool)> {
    sqlx::query_as(
        "SELECT indexrelid::bigint, indisvalid FROM pg_index
         WHERE indexrelid = to_regclass(quote_ident($1))",
    )
    .bind(INDEX)
    .fetch_optional(&database.connect().await.read)
    .await
    .expect("look for the index")
}

async fn build(db: &Database) {
    db.build_search_index().await.expect("the step");
}

/// Waits until `query` answers true.
async fn until(database: &TestDatabase, query: &str) {
    let pool = database.connect().await.read;
    let answered = tokio::time::timeout(Duration::from_secs(20), async {
        while !sqlx::query_scalar::<_, bool>(AssertSqlSafe(query))
            .fetch_one(&pool)
            .await
            .expect(query)
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    assert!(answered.await.is_ok(), "never true: {query}");
}

#[tokio::test]
async fn it_is_made_once_and_a_broken_one_again() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    // An administrator may have put the extension where Ferrofin does not look.
    database
        .execute("CREATE SCHEMA elsewhere; CREATE EXTENSION pg_trgm SCHEMA elsewhere")
        .await;
    let db = database.open().await;
    build(&db).await;
    let made = index(&database).await;
    assert!(matches!(made, Some((_, true))), "{made:?}");
    build(&db).await;
    assert_eq!(index(&database).await, made, "it is kept");

    let broken = format!(
        "UPDATE pg_index SET indisvalid = false WHERE indexrelid = '\"{INDEX}\"'::regclass"
    );
    database.execute(&broken).await;
    build(&db).await;
    let again = index(&database).await;
    assert!(matches!(again, Some((_, true))), "{again:?}");
    assert_ne!(again, made);
}

#[tokio::test]
async fn servers_that_start_at_once_make_one() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let servers = [
        database.open().await,
        database.open().await,
        database.open().await,
    ];
    tokio::join!(build(&servers[0]), build(&servers[1]), build(&servers[2]));
    let made = index(&database).await;
    assert!(matches!(made, Some((_, true))), "{made:?}");
}

/// The build waits for an older transaction, and a server that stops meanwhile takes
/// its build with it: a copy that is started then finds no server on the database. A
/// server that started beside it makes the index in its place.
#[tokio::test]
async fn a_server_that_stops_leaves_the_build_to_another() {
    const BUILDING: &str = "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
         WHERE datname = current_database() AND query LIKE 'CREATE INDEX%' AND state = 'active')";
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server.migrated().await;
    let writers = database.connect().await;
    let write = r#"UPDATE "BaseItems" SET "Tagline" = 'x'"#;
    let mut older = writers.write.begin().await.expect("begin");
    sqlx::query(write).execute(&mut *older).await.expect(write);

    let first = database.open().await;
    let step = tokio::spawn({
        let first = first.clone();
        async move { first.build_search_index().await }
    });
    until(&database, BUILDING).await;
    // Another server's write to the same table, which the build must not hold up.
    let insert = r#"INSERT INTO "BaseItems" ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
             "IsRepeat", "IsSeries", "IsVirtualItem") VALUES ('new', 't', false, false, false, false, false, false, false)"#;
    let other = database.open().await;
    let next = tokio::spawn({
        let other = other.clone();
        async move { other.build_search_index().await }
    });
    let other = database.connect().await;
    tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::query(insert).execute(&other.write),
    )
    .await
    .expect("the build holds the write up")
    .expect(insert);

    first.close().await;
    let ended = step.await.expect("the step");
    ended.expect("a server that stops is no failure");
    until(&database, &format!("SELECT NOT ({BUILDING})")).await;
    let left = index(&database).await;
    assert!(matches!(left, Some((_, false))), "{left:?}");

    older.rollback().await.expect("roll back");
    next.await.expect("the other's step").expect("the index");
    let made = index(&database).await;
    assert!(matches!(made, Some((_, true))), "{made:?}");
}

/// `LIKE` takes `I` and `i` for the same in every database; the extension does not in a
/// Turkish one, on a PostgreSQL that asks ICU. A dump can bring the index there.
#[tokio::test]
async fn a_turkish_database_misses_no_title() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let database = server
        .create(
            "TEMPLATE template0 ENCODING 'UTF8' LOCALE 'C' LOCALE_PROVIDER icu ICU_LOCALE 'tr-TR'",
        )
        .await;
    let db = database.open().await;
    db.run_migrations().await.expect("migrate");
    database
        .execute(&format!(
            r#"UPDATE "BaseItems" SET "SortName" = 'BAD ISTANBUL';
               CREATE EXTENSION pg_trgm;
               CREATE INDEX "{INDEX}" ON "BaseItems" USING gin ("SortName" gin_trgm_ops)"#
        ))
        .await;
    build(&db).await;
    let mut conn = database.connect().await.read.acquire().await.expect("one");
    sqlx::raw_sql(
        "SET enable_seqscan = off; SET enable_indexscan = off; SET enable_indexonlyscan = off",
    )
    .execute(&mut *conn)
    .await
    .expect("no other way to read the table");
    let found: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM "BaseItems" WHERE "SortName" COLLATE "C" ILIKE '%istan%'"#,
    )
    .fetch_one(&mut *conn)
    .await
    .expect("search");
    assert_eq!(found, 1);
}
