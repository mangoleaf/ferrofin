//! The legacy filter facets read the matching items' years and ratings in one
//! statement.
//!
//! `/Items/Filters` answers the distinct years, official ratings, genres and
//! tags of the items a query matches. The years and the ratings come from the
//! same `BaseItems` rows under the same scope, and used to be two statements,
//! so every filter dialog walked those rows twice (gl-1284). They are now one
//! statement whose `(ProductionYear, OfficialRating)` pairs are split in the
//! app, with upstream's values and order: distinct positive years ascending,
//! distinct non-empty ratings in SQLite's BINARY order.
//!
//! The genres and the tags were two statements as well, each walking every
//! map row of its value type on the server and probing its item for the
//! scope, whatever the scope (gl-2167). They are now one statement driven from
//! the matching items, split by value type in the app, with upstream's values
//! and order: one `MIN("Value")` per clean value, ordered by it.
//!
//! This binary records the statements one call runs ([`sql_statements`]).

mod sql_statements;

use std::sync::Arc;

use ferrofin_core::{FerrofinItemRepository, ItemTypeLookup};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::{is_sqlite, test_db};
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::ItemRepository;
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

/// Maps `item` to a new `ItemValues` row of `value_type` holding `value`,
/// cleaned as a scan cleans it.
async fn seed_value(db: &Database, item: Uuid, value_type: i64, value: &str) {
    let value_id = Uuid::new_v4();
    sql::query(
        r#"INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue")
           VALUES (?, ?, ?, ?)"#,
    )
    .bind(guid_to_db(value_id))
    .bind(value_type)
    .bind(value)
    .bind(ferrofin_util::string_extensions::get_clean_value(value))
    .execute(db.writer())
    .await
    .expect("insert value");
    sql::query(r#"INSERT INTO "ItemValuesMap" ("ItemId", "ItemValueId") VALUES (?, ?)"#)
        .bind(guid_to_db(item))
        .bind(guid_to_db(value_id))
        .execute(db.writer())
        .await
        .expect("insert map row");
}

/// Inserts a movie with `year` and `rating`.
async fn seed_movie(db: &Database, n: u128, year: Option<i32>, rating: Option<&str>) {
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem", "Name", "ProductionYear", "OfficialRating")
           VALUES (?1, ?2, 0, 0, 0, 1, 0, 0, 0, ?1, ?3, ?4)"#,
    )
    .bind(guid_to_db(Uuid::from_u128(0xF1_0000 + n)))
    .bind(BaseItemKind::Movie.stored_type_name())
    .bind(year)
    .bind(rating)
    .execute(db.writer())
    .await
    .expect("insert movie");
}

#[tokio::test]
async fn years_and_ratings_come_from_one_statement() {
    record_statements();
    let db = test_db().await;
    // A year without a rating, a rating without a year, repeats, values that
    // are no facet (a zero or negative year, an empty rating), and ratings
    // whose BINARY order puts the capitals first.
    for (n, year, rating) in [
        (1, Some(1999), Some("R")),
        (2, Some(1977), Some("PG-13")),
        (3, Some(1999), Some("pg")),
        (4, Some(2010), None),
        (5, None, Some("G")),
        (6, Some(0), Some("")),
        (7, Some(-5), Some("R")),
        (8, None, None),
    ] {
        seed_movie(&db, n, year, rating).await;
    }
    let repository = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));

    let (filters, statements) =
        statements_of(repository.get_query_filters_legacy(&InternalItemsQuery::default())).await;
    let filters = filters.expect("filters");

    assert_eq!(filters.years, vec![1977, 1999, 2010]);
    assert_eq!(filters.official_ratings, ["G", "PG-13", "R", "pg"]);
    if is_sqlite(&db) {
        let reads = statements
            .iter()
            .filter(|s| s.contains(r#""ProductionYear""#) || s.contains(r#""OfficialRating""#))
            .count();
        assert_eq!(reads, 1, "{statements:#?}");
    }
}

#[tokio::test]
async fn genres_and_tags_come_from_one_statement_driven_by_the_items() {
    const GENRE: i64 = 2;
    const TAGS: i64 = 4;
    record_statements();
    let db = test_db().await;
    for n in 1..=3 {
        seed_movie(&db, n, Some(2000), None).await;
    }
    let movie = |n: u128| Uuid::from_u128(0xF1_0000 + n);
    // Two spellings of one clean value on different movies (the smaller one
    // names it), a genre and a tag of the same text, and a song's values,
    // which the movie kind leaves out.
    for (item, value_type, value) in [
        (movie(1), GENRE, "Drama"),
        (movie(2), GENRE, "DRAMA"),
        (movie(3), GENRE, "Western"),
        (movie(1), TAGS, "alpha"),
        (movie(2), TAGS, "Alpha"),
        (movie(3), TAGS, "Western"),
    ] {
        seed_value(&db, item, value_type, value).await;
    }
    let song = Uuid::from_u128(0xF2_0001);
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem", "Name")
           VALUES (?1, ?2, 0, 0, 0, 0, 0, 0, 0, ?1)"#,
    )
    .bind(guid_to_db(song))
    .bind(BaseItemKind::Audio.stored_type_name())
    .execute(db.writer())
    .await
    .expect("insert song");
    seed_value(&db, song, GENRE, "Jazz").await;
    seed_value(&db, song, TAGS, "Excluded").await;
    let repository = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));

    let (filters, statements) =
        statements_of(repository.get_query_filters_legacy(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            ..InternalItemsQuery::default()
        }))
        .await;
    let filters = filters.expect("filters");

    assert_eq!(filters.genres, ["DRAMA", "Western"]);
    assert_eq!(filters.tags, ["Alpha", "Western"]);
    if is_sqlite(&db) {
        let reads: Vec<_> = statements
            .iter()
            .filter(|s| s.contains(r#""ItemValues""#))
            .collect();
        assert_eq!(reads.len(), 1, "{statements:#?}");
        // Driven from the items: `BaseItems` is the first table the statement
        // names, the value map and the values come after it.
        let at = |table: &str| reads[0].find(table).unwrap_or(usize::MAX);
        assert!(
            at(r#""BaseItems""#) < at(r#""ItemValuesMap""#)
                && at(r#""ItemValuesMap""#) < at(r#""ItemValues" "#),
            "{}",
            reads[0]
        );
    }

    // Under a folder (an ancestor scope, which no item index serves) the
    // per-type statements stay, each driven from its values; the folder's one
    // movie names the clean values with its own spellings.
    let folder = Uuid::from_u128(0xF3_0001);
    sql::query(
        r#"INSERT INTO "BaseItems"
           ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem", "Name")
           VALUES (?1, ?2, 1, 0, 0, 0, 0, 0, 0, ?1)"#,
    )
    .bind(guid_to_db(folder))
    .bind(BaseItemKind::Folder.stored_type_name())
    .execute(db.writer())
    .await
    .expect("insert folder");
    sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?, ?)"#)
        .bind(guid_to_db(movie(1)))
        .bind(guid_to_db(folder))
        .execute(db.writer())
        .await
        .expect("insert ancestor row");
    let (filters, statements) =
        statements_of(repository.get_query_filters_legacy(&InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Movie],
            ancestor_ids: vec![folder],
            ..InternalItemsQuery::default()
        }))
        .await;
    let filters = filters.expect("filters");
    assert_eq!(filters.genres, ["Drama"]);
    assert_eq!(filters.tags, ["alpha"]);
    if is_sqlite(&db) {
        let reads: Vec<_> = statements
            .iter()
            .filter(|s| s.contains(r#""ItemValues""#))
            .collect();
        assert_eq!(reads.len(), 2, "{statements:#?}");
        assert!(
            reads.iter().all(|s| s
                .trim_start()
                .starts_with(r#"SELECT MIN(iv."Value") FROM "ItemValues""#)),
            "{reads:#?}"
        );
    }
}
