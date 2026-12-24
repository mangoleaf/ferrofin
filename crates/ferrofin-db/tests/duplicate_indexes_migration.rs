//! Migration 0060 drops the five `FerrofinIX_` copies `0014` made of indexes
//! the Jellyfin 12 shape has under its own `IX_` names, so a write to
//! `UserData`, `BaseItemImageInfos` or `BaseItemProviders` maintains each
//! column list once. Adopted databases of every generation end on a fresh
//! database's index set (`schema_conformance`), so the twins are there on
//! every path too.

use std::borrow::Cow;

use sqlx::SqlitePool;
use sqlx::migrate::Migrator;

/// (the `0014` copy, its Jellyfin 12 twin)
const PAIRS: [(&str, &str); 5] = [
    (
        "FerrofinIX_UserData_UserId_Played_ItemId",
        "IX_UserData_UserId_Played_ItemId",
    ),
    (
        "FerrofinIX_UserData_UserId_IsFavorite_ItemId",
        "IX_UserData_UserId_IsFavorite_ItemId",
    ),
    (
        "FerrofinIX_UserData_UserId_ItemId_LastPlayedDate",
        "IX_UserData_UserId_ItemId_LastPlayedDate",
    ),
    (
        "FerrofinIX_BaseItemImageInfos_ItemId_ImageType",
        "IX_BaseItemImageInfos_ItemId_ImageType",
    ),
    (
        "FerrofinIX_BaseItemProviders_ProviderId_ItemId_ProviderValue",
        "IX_BaseItemProviders_ProviderId_ItemId_ProviderValue",
    ),
];

/// An index's table, uniqueness, partial flag and every `index_xinfo` row
/// (column, direction, collation, key flag); `None` when it does not exist.
type IndexShape = (String, i64, i64, Vec<(Option<String>, i64, String, i64)>);

async fn shape(pool: &SqlitePool, index: &str) -> Option<IndexShape> {
    let table: Option<String> =
        sqlx::query_scalar("SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name = ?")
            .bind(index)
            .fetch_optional(pool)
            .await
            .expect("sqlite_master");
    let table = table?;
    let (unique, partial): (i64, i64) =
        sqlx::query_as(r#"SELECT "unique", "partial" FROM pragma_index_list(?) WHERE "name" = ?"#)
            .bind(&table)
            .bind(index)
            .fetch_one(pool)
            .await
            .expect("index_list");
    let columns = sqlx::query_as(
        r#"SELECT "name", "desc", "coll", "key" FROM pragma_index_xinfo(?) ORDER BY "seqno""#,
    )
    .bind(index)
    .fetch_all(pool)
    .await
    .expect("index_xinfo");
    Some((table, unique, partial, columns))
}

#[tokio::test]
async fn the_copies_go_and_their_identical_twins_stay() {
    // `Database` registers the SQL functions earlier migrations call.
    let db = ferrofin_db::Database::connect_in_memory()
        .await
        .expect("database");
    let pool = db.sqlite_pool().expect("SQLite").clone();
    let full = sqlx::migrate!("./migrations");
    let before = Migrator {
        migrations: Cow::Owned(
            full.migrations
                .iter()
                .filter(|m| m.version < 60)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate!("./migrations")
    };
    before.run(&pool).await.expect("migrations before 0060");

    let mut twins = Vec::new();
    for (copy, twin) in PAIRS {
        let copy_shape = shape(&pool, copy).await;
        let twin_shape = shape(&pool, twin).await;
        assert!(copy_shape.is_some(), "{copy} exists before 0060");
        assert_eq!(
            copy_shape, twin_shape,
            "{copy} and {twin} index the same columns the same way"
        );
        twins.push(twin_shape);
    }

    full.run(&pool).await.expect("migration 0060");

    for ((copy, twin), twin_before) in PAIRS.into_iter().zip(twins) {
        assert_eq!(shape(&pool, copy).await, None, "{copy} is dropped");
        assert_eq!(
            shape(&pool, twin).await,
            twin_before,
            "{twin} is kept as it was"
        );
    }
}
