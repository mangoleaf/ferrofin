//! How a by-name page's per-kind counts read the series carrying each name.
//!
//! `/Genres` and `/Studios` with `ItemCounts` (which `includeItemTypes`
//! implies, so jellyfin-web's TV Genres and Studios tabs ask for it) count,
//! per name on the page, the items carrying it and the episodes under each
//! series carrying it. Upstream's `BuildItemCountsByCleanName` reads the series
//! carrying each name in a statement of its own (`taggedSeries`). Here it reads
//! each series' own map rows rather than pairing every series with every name
//! on the page, and does not run when the raw counts found no series (gl-2157).
//!
//! This binary records the statements one call runs ([`sql_statements`]).

mod sql_statements;

use std::sync::Arc;

use ferrofin_core::{FerrofinItemPersistenceService, FerrofinItemRepository, ItemTypeLookup};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::enums::ItemValueType;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::querying::ItemFields;
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

/// Saves a row of `kind` named `name`, under `series` when given, with `genre`.
async fn seed_item(
    db: &Database,
    id: u128,
    kind: BaseItemKind,
    name: &str,
    series: Option<u128>,
    genre: Option<&str>,
) {
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    let row = BaseItemEntity {
        id: guid_to_db(Uuid::from_u128(id)),
        type_: kind.stored_type_name().expect("a stored type").to_owned(),
        name: Some(name.to_owned()),
        series_id: series.map(|s| guid_to_db(Uuid::from_u128(s))),
        ..BaseItemEntity::default()
    };
    persistence.save_items(&[row]).await.expect("save item");
    if let Some(genre) = genre {
        persistence
            .save_item_values(
                Uuid::from_u128(id),
                &[(i32::from(ItemValueType::Genre), genre.to_owned())],
            )
            .await
            .expect("save genre");
    }
}

/// The statements `get_genres` runs with `ItemCounts` over `db`, after
/// checking the one genre's counts.
async fn genre_count_statements(db: &Database, expected: (i32, i32, i32, i32)) -> Vec<String> {
    let repository = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));
    let query = InternalItemsQuery {
        dto_options: Arc::new(DtoOptions {
            fields: vec![ItemFields::ItemCounts],
            ..DtoOptions::default()
        }),
        ..InternalItemsQuery::default()
    };
    let (genres, statements) = statements_of(repository.get_genres(&query)).await;
    let genres = genres.expect("genres");
    assert_eq!(genres.items.len(), 1);
    let counts = genres.items[0].counts;
    assert_eq!(
        (
            counts.series_count,
            counts.episode_count,
            counts.movie_count,
            counts.item_count
        ),
        expected
    );
    statements
}

/// The recorded statements that read the series carrying the page's names.
fn tagged_series_statements(statements: &[String]) -> Vec<&str> {
    statements
        .iter()
        .filter(|s| {
            s.trim_start()
                .starts_with(r#"SELECT iv."CleanValue", ci."Id""#)
        })
        .map(|s| s.rsplit_once("\n\n").map_or(s.as_str(), |(_, sql)| sql))
        .collect()
}

#[tokio::test]
async fn tagged_series_are_read_from_their_own_map_rows() {
    record_statements();
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    // A series carrying the genre with two episodes, and a movie carrying it.
    seed_item(
        &db,
        0x2157_0010,
        BaseItemKind::Series,
        "Show",
        None,
        Some("Drama"),
    )
    .await;
    for n in 0..2 {
        seed_item(
            &db,
            0x2157_0020 + n,
            BaseItemKind::Episode,
            "Episode",
            Some(0x2157_0010),
            None,
        )
        .await;
    }
    seed_item(
        &db,
        0x2157_0030,
        BaseItemKind::Movie,
        "Film",
        None,
        Some("Drama"),
    )
    .await;

    let statements = genre_count_statements(&db, (1, 2, 1, 4)).await;

    let tagged = tagged_series_statements(&statements);
    assert_eq!(tagged.len(), 1, "{statements:#?}");
    // The statement's binds are left unset: the plan does not depend on them.
    let plan: Vec<String> = sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "EXPLAIN QUERY PLAN {}",
        tagged[0]
    )))
    .fetch_all(db.sqlite_pool().expect("SQLite"))
    .await
    .expect("plan")
    .iter()
    .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
    .collect();
    assert!(
        plan.iter()
            .any(|d| d == "SEARCH ivm USING INDEX IX_ItemValuesMap_ItemId (ItemId=?)"),
        "{plan:#?}"
    );
}

#[tokio::test]
async fn counts_without_a_series_read_no_tagged_series() {
    record_statements();
    // SQLite only: checks that no statement starts with SQLite's text, which any
    // other text would pass.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    seed_item(
        &db,
        0x2157_0030,
        BaseItemKind::Movie,
        "Film",
        None,
        Some("Drama"),
    )
    .await;

    let statements = genre_count_statements(&db, (0, 0, 1, 1)).await;

    assert_eq!(
        tagged_series_statements(&statements),
        Vec::<&str>::new(),
        "{statements:#?}"
    );
}
