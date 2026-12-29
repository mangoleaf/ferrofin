//! `test_support::writes`: what the tests that make a write fail, or watch
//! what is written, rely on. Runs on SQLite, or on the PostgreSQL server that
//! `FERROFIN_TEST_DATABASE_URL` names.

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::test_support::test_db;
use ferrofin_db::test_support::writes::{
    allow_writes, assert_foreign_keys, check_foreign_keys, columns, copy_item, record_table_writes,
    record_writes, refuse_writes, row_text, run_ddl, tables, take_writes,
};
use ferrofin_db::{Database, sql};

async fn run(db: &Database, statement: &'static str) -> Result<u64, sqlx::Error> {
    let done = sql::query(statement).execute(db.writer()).await?;
    Ok(done.rows_affected())
}

/// A database with a table of this file's own, `Probe`, and two rows in it.
async fn probe() -> Database {
    let db = test_db().await;
    run_ddl(
        &db,
        r#"CREATE TABLE "Probe" ("Id" TEXT PRIMARY KEY, "Name" TEXT, "Other" TEXT);
           INSERT INTO "Probe" ("Id", "Name") VALUES ('a', 'A'), ('b', 'B')"#,
    )
    .await;
    db
}

async fn names(db: &Database) -> Vec<Option<String>> {
    sql::query_scalar(r#"SELECT "Name" FROM "Probe" ORDER BY "Id""#)
        .fetch_all(db.pool())
        .await
        .expect("names")
}

/// Each event is refused for the rows the condition names and for no others,
/// the refused statement changes nothing, and the lift takes every refusal away
/// and leaves what is recorded.
#[tokio::test]
async fn a_refused_write_fails_until_it_is_allowed() {
    let db = probe().await;
    refuse_writes(&db, r#"INSERT ON "Probe""#, r#"NEW."Id" = 'c'"#).await;
    refuse_writes(&db, r#"UPDATE OF "Name" ON "Probe""#, r#"OLD."Id" = 'b'"#).await;
    refuse_writes(&db, r#"DELETE ON "Probe""#, r#"OLD."Id" = 'a'"#).await;
    record_writes(&db, r#"INSERT ON "Probe""#, "TRUE", r#"NEW."Id""#).await;

    let insert = r#"INSERT INTO "Probe" ("Id", "Name") VALUES ('c', 'C')"#;
    // Both rows: the one that is not refused is rolled back with the other.
    let update = r#"UPDATE "Probe" SET "Name" = 'new'"#;
    let delete = r#"DELETE FROM "Probe" WHERE "Id" = 'a'"#;
    for statement in [insert, update, delete] {
        let refused = run(&db, statement).await.expect_err(statement);
        assert!(
            refused.to_string().contains("refused by the test"),
            "{refused}"
        );
    }
    assert_eq!(names(&db).await, [Some("A".into()), Some("B".into())]);
    for allowed in [
        r#"INSERT INTO "Probe" ("Id", "Name") VALUES ('d', 'D')"#,
        r#"UPDATE "Probe" SET "Name" = 'A2' WHERE "Id" = 'a'"#,
        r#"UPDATE "Probe" SET "Other" = 'o' WHERE "Id" = 'b'"#,
        r#"DELETE FROM "Probe" WHERE "Id" = 'd'"#,
    ] {
        assert_eq!(run(&db, allowed).await.expect(allowed), 1, "{allowed}");
    }

    allow_writes(&db).await;
    for statement in [insert, update, delete] {
        run(&db, statement).await.expect(statement);
    }
    let inserted = take_writes(&db).await;
    let inserted: Vec<_> = inserted.iter().map(|(_, id)| id.as_deref()).collect();
    assert_eq!(inserted, [Some("d"), Some("c")]);
}

/// A condition may look the row up in another table.
#[tokio::test]
async fn a_condition_may_hold_a_subquery() {
    let db = probe().await;
    refuse_writes(
        &db,
        r#"UPDATE ON "Probe""#,
        r#"NEW."Id" = (SELECT "Id" FROM "Probe" WHERE "Name" = 'B')"#,
    )
    .await;
    run(&db, r#"UPDATE "Probe" SET "Other" = 'o' WHERE "Id" = 'a'"#)
        .await
        .expect("the other row");
    run(&db, r#"UPDATE "Probe" SET "Other" = 'o' WHERE "Id" = 'b'"#)
        .await
        .expect_err("the row it names");
}

#[tokio::test]
#[should_panic(expected = "no write is refused")]
async fn allowing_what_is_not_refused_is_a_mistake() {
    allow_writes(&test_db().await).await;
}

/// One entry per row written, in order, a rewrite of the same value included;
/// a write that is rolled back or matches no row leaves none.
#[tokio::test]
async fn recorded_writes_come_back_once_and_in_order() {
    let db = probe().await;
    record_writes(&db, r#"INSERT ON "Probe""#, "TRUE", r#"NEW."Id""#).await;
    record_writes(
        &db,
        r#"UPDATE OF "Name" ON "Probe""#,
        r#"NEW."Id" <> 'b'"#,
        r#"(SELECT "Other" FROM "Probe" WHERE "Id" = NEW."Id")"#,
    )
    .await;
    record_writes(&db, r#"DELETE ON "Probe""#, "TRUE", r#"OLD."Name""#).await;
    assert_eq!(take_writes(&db).await, []);

    for statement in [
        r#"INSERT INTO "Probe" ("Id", "Name") VALUES ('c', 'C')"#,
        r#"UPDATE "Probe" SET "Other" = 'o' WHERE "Id" = 'a'"#,
        r#"UPDATE "Probe" SET "Name" = "Name" WHERE "Id" IN ('a', 'b')"#,
        r#"UPDATE "Probe" SET "Name" = 'none' WHERE "Id" = 'z'"#,
        r#"DELETE FROM "Probe" WHERE "Id" = 'c'"#,
    ] {
        run(&db, statement).await.expect(statement);
    }
    let mut undone = db.writer().begin_write().await.expect("begin");
    sql::query(r#"DELETE FROM "Probe""#)
        .execute(&mut *undone)
        .await
        .expect("delete");
    undone.rollback().await.expect("rollback");

    let write = |event: &str, value: &str| (event.to_owned(), Some(value.to_owned()));
    assert_eq!(
        take_writes(&db).await,
        [
            write(r#"INSERT ON "Probe""#, "c"),
            write(r#"UPDATE OF "Name" ON "Probe""#, "o"),
            write(r#"DELETE ON "Probe""#, "C"),
        ]
    );
    assert_eq!(take_writes(&db).await, []);
}

/// `ROW` is the row a write leaves, and the one a delete takes away.
#[tokio::test]
async fn every_write_of_a_table_is_recorded() {
    let db = probe().await;
    record_table_writes(&db, "Probe", r#"ROW."Name""#).await;
    for statement in [
        r#"INSERT INTO "Probe" ("Id", "Name") VALUES ('c', 'C')"#,
        r#"UPDATE "Probe" SET "Name" = 'C2' WHERE "Id" = 'c'"#,
        r#"DELETE FROM "Probe" WHERE "Id" = 'c'"#,
    ] {
        run(&db, statement).await.expect(statement);
    }
    let write = |event: &str, value: &str| (event.to_owned(), Some(value.to_owned()));
    assert_eq!(
        take_writes(&db).await,
        [
            write(r#"INSERT ON "Probe""#, "C"),
            write(r#"UPDATE ON "Probe""#, "C2"),
            write(r#"DELETE ON "Probe""#, "C2"),
        ]
    );
}

#[tokio::test]
async fn the_tables_and_columns_are_the_schemas() {
    let db = probe().await;
    record_writes(&db, r#"DELETE ON "Probe""#, "TRUE", "NULL").await;
    let all = tables(&db).await;
    for table in ["Probe", "BaseItems", "FerrofinPlaylists"] {
        assert!(all.iter().any(|name| name == table), "{table}: {all:?}");
    }
    assert!(!all.iter().any(|name| name == "TestWrites"), "{all:?}");
    assert_eq!(columns(&db, "Probe").await, ["Id", "Name", "Other"]);
    let row = row_text(&db, "Probe", r#""Id" = 'a'"#).await;
    let text = |column: &str, text: &str| (column.to_owned(), text.to_owned());
    assert_eq!(
        row.into_iter().collect::<Vec<_>>(),
        [text("Id", "a"), text("Name", "A"), text("Other", "NULL")]
    );
}

/// With the checks off a key may lead nowhere, and `assert_foreign_keys` finds
/// it where the database does not check its keys itself. The table has no rowid,
/// and the message says `None`, not row 0.
#[tokio::test]
async fn foreign_keys_are_checked_unless_turned_off() {
    let db = test_db().await;
    let orphan = r#"INSERT INTO "FerrofinPendingChildMetadata" ("ItemId") VALUES ('x')"#;
    run(&db, orphan).await.expect_err("no such items");
    assert_foreign_keys(&db).await;

    check_foreign_keys(&db, false).await;
    run(&db, orphan).await.expect("not checked");
    check_foreign_keys(&db, true).await;
    run(
        &db,
        r#"INSERT INTO "FerrofinPendingChildMetadata" ("ItemId") VALUES ('y')"#,
    )
    .await
    .expect_err("checked again");

    let on_sqlite = db.sqlite_pool().is_ok();
    let found = tokio::spawn(async move { assert_foreign_keys(&db).await }).await;
    assert_eq!(found.is_err(), on_sqlite);
    if let Err(error) = found {
        let said = error.into_panic();
        let said = said.downcast_ref::<String>().expect("a message");
        assert!(
            said.contains(r#"("FerrofinPendingChildMetadata", None, "BaseItems""#),
            "{said}"
        );
    }
}

/// The copy differs from its row in the id alone.
#[tokio::test]
async fn an_item_is_copied_under_another_id() {
    let db = test_db().await;
    sql::query(
        r#"INSERT INTO "BaseItems" ("Id", "Type", "Name", "IsFolder", "IsInMixedFolder",
               "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
           VALUES ('a', 'Movie', 'One', FALSE, FALSE, TRUE, TRUE, FALSE, FALSE, FALSE)"#,
    )
    .execute(db.writer())
    .await
    .expect("item");
    copy_item(&db, "a", "b").await;
    let rows: Vec<BaseItemEntity> =
        sql::query_as(r#"SELECT * FROM "BaseItems" WHERE "Id" IN ('a', 'b') ORDER BY "Id""#)
            .fetch_all(db.pool())
            .await
            .expect("items");
    let [row, copy] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    assert_eq!((row.id.as_str(), copy.id.as_str()), ("a", "b"));
    let same = BaseItemEntity {
        id: row.id.clone(),
        ..copy.clone()
    };
    assert_eq!(same, *row);
}
