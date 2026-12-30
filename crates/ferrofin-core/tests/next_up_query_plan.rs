//! `/Shows/NextUp` — the series-keys aggregate's plan, pinned.
//!
//! This lives in `tests/` rather than beside the code because the SQL-boundary
//! ratchet (`crates/ferrofin-db/tests/sql_boundary.rs`) counts `sqlx::query`
//! calls per file under `src/`, and `next_up_service.rs` is already at its
//! ceiling. Ceilings only ratchet down, so a plan test that issues its own
//! `EXPLAIN` belongs outside `src/`.
//!
//! These are SQLite's plans. PostgreSQL's plan of the series-keys statement
//! is pinned in `next_up_service`'s own `tests::postgres`, which builds the
//! statement with a user's binds.

use ferrofin_core::next_up_service::{
    next_up_episodes_by_id_sql, next_up_last_watched_sql, next_up_projection_sql,
    next_up_series_keys_sql, next_up_specials_sql, next_up_versions_of_sql,
    next_up_whole_series_sql,
};
use ferrofin_db::Database;

/// Runs `EXPLAIN QUERY PLAN` over `sql`, binding `binds` dummy parameters.
async fn plan(db: &Database, sql: &str, binds: usize) -> Vec<String> {
    let explain = format!("EXPLAIN QUERY PLAN {sql}");
    let mut q = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(explain));
    for _ in 0..binds {
        q = q.bind("x");
    }
    q.fetch_all(db.sqlite_pool().expect("SQLite"))
        .await
        .expect("explain query plan")
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect()
}

/// The aggregate is driven from the user's `UserData` rows and reads each
/// row's item by its primary key, at every length of the library list.
///
/// Both halves are pinned in the statement (`CROSS JOIN`,
/// `+bi."TopParentId"`). Unpinned, the planner walks every episode of the
/// libraries through a `Type`-led index and seeks `UserData` for each: 3.1 ms
/// for 7,490 episodes against 1.3 for a 4,886-row history, the statement alone
/// on a copy of the bench corpus database. And with only the join order
/// pinned it seeks an index once per library per `UserData` row, which is
/// fine for one row against three parents and was 5,044 × 1,975 ≈ 10 M probes
/// and 1.4 s once the scope was every folder in the library.
#[tokio::test]
async fn series_keys_are_driven_from_the_users_rows_by_primary_key() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");

    // user/type/placeholder + `n` `TopParentId` placeholders + cutoff, at
    // every length a padded list takes (gl-1243).
    for n in (0..=ferrofin_db::PADDED_LIST_MAX.ilog2()).map(|k| 1_usize << k) {
        let sql = next_up_series_keys_sql(n, false, false);
        let steps = plan(&db, &sql, n + 4).await;

        let ud = steps
            .iter()
            .position(|d| d.starts_with("SEARCH ud USING") && d.contains("(UserId=?"));
        let bi = steps
            .iter()
            .position(|d| d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)");
        assert!(
            matches!((ud, bi), (Some(ud), Some(bi)) if ud < bi),
            "{n} parents: the user's UserData rows, then each item by primary key, \
             got: {steps:?}"
        );
        assert!(
            !steps.iter().any(|d| d.contains("SCAN")),
            "{n} parents: no full scan of either table: {steps:?}"
        );
    }

    // With a limit the statement carries one more bind and a LIMIT.
    let limited = next_up_series_keys_sql(3, false, true);
    assert!(limited.ends_with("LIMIT ?"), "bound LIMIT: {limited}");
    plan(&db, &limited, 8).await;
}

/// gl-36: a linked box set or playlist adds its descendant set
/// (`DescendantQueryHelper`'s sub-select) to the same aggregate, and the set
/// drives it: the user's `UserData` row of each descendant by
/// `(UserId, ItemId)`, its item by primary key, `AncestorIds` and
/// `LinkedChildren` sought by parent, and no table scanned (only the
/// `json_each` root lists and the materialized set).
#[tokio::test]
async fn series_keys_under_a_box_set_stay_index_driven() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");

    for n in [1, 8] {
        let sql = next_up_series_keys_sql(n, true, false);
        // user/type/placeholder + `n` parents + the descendant set's three + cutoff.
        assert_eq!(sql.matches('?').count(), n + 7, "{sql}");
        let steps = plan(&db, &sql, n + 7).await;

        assert!(
            steps
                .iter()
                .any(|d| d == "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
            "{n} parents: BaseItems must be read by primary key, got: {steps:#?}"
        );
        assert!(
            steps
                .iter()
                .any(|d| d.starts_with("SEARCH ud USING") && d.contains("(UserId=? AND ItemId=?")),
            "{n} parents: UserData must be sought by user and item, got: {steps:#?}"
        );
        // The only scans are of the root lists (`json_each`) and the
        // materialized descendant set; every table is reached by an index.
        assert!(
            steps
                .iter()
                .filter(|d| d.starts_with("SCAN"))
                .all(|d| d.starts_with("SCAN json_each") || d == "SCAN all_descendants"),
            "{n} parents: no full scan of a table: {steps:#?}"
        );
        for seek in [
            "SEARCH a USING INDEX IX_AncestorIds_ParentItemId (ParentItemId=?)",
            "SEARCH link USING INDEX IX_LinkedChildren_ParentId_ChildType (ParentId=?)",
        ] {
            assert!(
                steps.iter().any(|d| d == seek),
                "{n} parents: expected `{seek}`: {steps:#?}"
            );
        }
    }
}

/// gl-979: without rewatching the projection sends no `PrimaryVersionId`
/// probe. Those two columns feed only rewatching's "last watched by date"
/// (`NextUpService.cs` builds `playedByGroupPrimary` inside
/// `if (includeWatchedForRewatching)`), so probing them on every request cost
/// each episode two index seeks for nothing.
#[tokio::test]
async fn the_projection_skips_the_primary_version_probes_without_rewatching() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    let filter = ferrofin_traits::options::InternalItemsQuery::default();
    let sql = next_up_projection_sql(&filter, &[uuid::Uuid::nil()], 3, false);
    let steps = plan(&db, &sql, sql.matches('?').count()).await;
    let count = |detail: &str| steps.iter().filter(|d| d.contains(detail)).count();

    assert_eq!(
        count("(Type=? AND SeriesPresentationUniqueKey=?)"),
        1,
        "{steps:#?}"
    );
    assert_eq!(count("(UserId=? AND ItemId=?) LEFT-JOIN"), 1, "{steps:#?}");
    assert_eq!(
        count("IX_BaseItems_PrimaryVersionId"),
        0,
        "no PrimaryVersionId probe: {steps:#?}"
    );
    assert!(!steps.iter().any(|d| d.contains("SCAN")), "{steps:#?}");
}

/// How a statement of a batch that reads its series in part asks whether an
/// episode has a version: of the index alone, reading no row.
const HAS_A_VERSION: &str =
    "SEARCH v USING COVERING INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId=?)";

/// The index that lists the episodes of a series by season and episode number.
const BY_NUMBER: &str =
    "IX_BaseItems_Type_SeriesPresentationUniqueKey_ParentIndexNumber_IndexNumber";

/// gl-2360: a batch without rewatching reads each series from its last
/// watched episode to the next one. For each key the statement walks the
/// series' index to its first played episode, with no sort (the walk is
/// backwards, in the order asked for, so it stops there), and reads that row
/// by primary key. It walks on from that row's season to the first later
/// episode that is not played, and reads that one by primary key too. The
/// rows from the one to the other are then one range of the same index. With
/// the access predicates and a parental limit in place, for no library and
/// two.
#[tokio::test]
async fn each_series_is_read_from_its_last_watched_episode_to_the_next() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    let filter = ferrofin_traits::options::InternalItemsQuery {
        max_parental_rating: Some(ferrofin_model::entities_media::ParentalRatingScore {
            score: 10,
            sub_score: None,
        }),
        ..Default::default()
    };
    let by_key =
        |table: &str| format!("SEARCH {table} USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)");
    let through = |range: &str| {
        format!(
            "SEARCH bi USING INDEX {BY_NUMBER} (Type=? AND SeriesPresentationUniqueKey=?{range})"
        )
    };
    for top_parents in [&[][..], &[uuid::Uuid::nil(), uuid::Uuid::max()][..]] {
        let sql = next_up_last_watched_sql(&filter, top_parents);
        let steps = plan(&db, &sql, sql.matches('?').count()).await;
        let expected = [
            by_key("lw"),
            through(""),
            by_key("nx"),
            through(" AND ParentIndexNumber>?"),
            through(" AND ParentIndexNumber>? AND ParentIndexNumber<?"),
        ];
        let found: Vec<&String> = steps
            .iter()
            .filter(|step| expected.contains(step))
            .collect();
        assert_eq!(found, expected.iter().collect::<Vec<_>>(), "{steps:#?}");
        assert!(steps.iter().any(|d| d == HAS_A_VERSION), "{steps:#?}");
        assert!(
            !steps.iter().any(|d| d.contains("TEMP B-TREE")),
            "{steps:#?}"
        );
        let scans: Vec<_> = steps.iter().filter(|d| d.contains("SCAN")).collect();
        assert_eq!(scans, ["SCAN k VIRTUAL TABLE INDEX 1:"], "{steps:#?}");
    }
}

/// gl-2360: the other reads of a batch without rewatching. Episodes asked
/// for by id (the specials, and the primaries the rows read name) are each
/// read by primary key, and the versions of an episode through the index of
/// versions, neither through their series; every episode of a series with no
/// last watched one is read through the series key. None scans a table, and
/// of an episode's versions each asks only whether it has one (gl-979: their
/// played rows are rewatching's).
#[tokio::test]
async fn episodes_by_id_and_the_versions_of_an_episode_are_index_driven() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    let filter = ferrofin_traits::options::InternalItemsQuery::default();
    let library = [uuid::Uuid::nil()];
    let by_id = "INDEX sqlite_autoindex_BaseItems_1 (Id=?)";
    let by_primary = "INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId=?)";
    let through_the_series = "(Type=? AND SeriesPresentationUniqueKey=?)";
    let list: &[&str] = &["SCAN k VIRTUAL TABLE INDEX 1:"];
    let statements = [
        (
            next_up_episodes_by_id_sql(&filter, &library, 3, 5),
            by_id,
            list,
        ),
        (
            next_up_versions_of_sql(&filter, &library, 3, 5),
            by_primary,
            list,
        ),
        (
            next_up_whole_series_sql(&filter, &library, 3),
            through_the_series,
            &[],
        ),
    ];
    for (sql, read, scans) in statements {
        let steps = plan(&db, &sql, sql.matches('?').count()).await;
        let count = |detail: &str| steps.iter().filter(|d| d.contains(detail)).count();

        let episodes: Vec<_> = steps.iter().filter(|d| d.contains(" bi ")).collect();
        assert_eq!(episodes.len(), 1, "{steps:#?}");
        assert!(episodes[0].ends_with(read), "{steps:#?}");
        assert_eq!(count("(UserId=? AND ItemId=?) LEFT-JOIN"), 1, "{steps:#?}");
        assert_eq!(count(HAS_A_VERSION), 1, "{steps:#?}");
        assert_eq!(count(" v "), 1, "{steps:#?}");
        let found: Vec<_> = steps.iter().filter(|d| d.contains("SCAN")).collect();
        assert_eq!(found, scans, "{steps:#?}");
    }
}

/// The batch's episode projection with rewatching: driven from `BaseItems`
/// through the series key, every per-row probe an index seek — the user's
/// rows by `(UserId, ItemId)`, the linked versions by their parent, the
/// versions by the `PrimaryVersionId` index, the version's primary for the
/// same-library rule by primary key — and no table scan, with the access
/// predicates and a parental limit in place.
#[tokio::test]
async fn the_projection_is_index_driven() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    let filter = ferrofin_traits::options::InternalItemsQuery {
        max_parental_rating: Some(ferrofin_model::entities_media::ParentalRatingScore {
            score: 10,
            sub_score: None,
        }),
        ..Default::default()
    };
    let sql = next_up_projection_sql(&filter, &[uuid::Uuid::nil(), uuid::Uuid::max()], 3, true);
    let binds = sql.matches('?').count();
    let steps = plan(&db, &sql, binds).await;
    let count = |detail: &str| steps.iter().filter(|d| d.contains(detail)).count();

    assert_eq!(
        count("(Type=? AND SeriesPresentationUniqueKey=?)"),
        1,
        "{steps:#?}"
    );
    assert_eq!(count("(UserId=? AND ItemId=?) LEFT-JOIN"), 1, "{steps:#?}");
    assert_eq!(
        count("SEARCH v USING INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId=?)"),
        2,
        "the version probes start from the episode's versions: {steps:#?}"
    );
    assert_eq!(
        count("(UserId=? AND Played=? AND ItemId=?)"),
        3,
        "each version's played row is a point seek: {steps:#?}"
    );
    assert!(!steps.iter().any(|d| d.contains("SCAN")), "{steps:#?}");
}

/// gl-1065: the specials statement selects only what the specials merge reads,
/// and keeps the plan of the full-row `SELECT bi.*` it replaced. It is
/// index-driven with no table scan, with the access predicates and a parental
/// limit in place, both with no library scope (what the manager's batch sends)
/// and with two libraries. Their order does not come from this plan:
/// `fetch_specials` sorts them.
#[tokio::test]
async fn the_specials_statement_keeps_the_full_row_plan() {
    // SQLite only: reads `EXPLAIN QUERY PLAN`.
    let db = Database::connect_in_memory().await.expect("connect");
    db.run_migrations().await.expect("migrations");
    let filter = ferrofin_traits::options::InternalItemsQuery {
        max_parental_rating: Some(ferrofin_model::entities_media::ParentalRatingScore {
            score: 10,
            sub_score: None,
        }),
        ..Default::default()
    };
    for top_parents in [&[][..], &[uuid::Uuid::nil(), uuid::Uuid::max()][..]] {
        let sql = next_up_specials_sql(&filter, top_parents, 3);
        let (columns, rest) = sql.split_once("FROM").expect("one SELECT … FROM");
        assert!(
            !columns.contains('*'),
            "only the merge's columns: {columns}"
        );
        let binds = sql.matches('?').count();
        let steps = plan(&db, &sql, binds).await;

        let full_row = format!("SELECT bi.* FROM{rest}");
        assert_eq!(steps, plan(&db, &full_row, binds).await, "{sql}");
        assert!(
            steps
                .first()
                .is_some_and(|d| d.starts_with("SEARCH bi USING INDEX") && d.contains("(Type=?")),
            "{steps:#?}"
        );
        assert!(!steps.iter().any(|d| d.contains("SCAN")), "{steps:#?}");
    }
}
