//! The decision half of `GetLatestTvShowItems` (steps 3 and 5), on in-memory
//! episodes: which card each series gets.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use ferrofin_db::entities::date_time_text::DateTimeText;
use ferrofin_db::sql;
use uuid::Uuid;

use super::{LatestCard, LatestEpisode, analyse_series, choose_cards};

fn at(hours: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2024-02-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + Duration::hours(hours)
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// An episode of series `series` (named after it), in season `season`.
fn episode(n: u128, series: u128, season: u128, hours: i64) -> LatestEpisode {
    LatestEpisode {
        id: id(n),
        series_name: format!("series {series}"),
        date_created: Some(at(hours)),
        season_id: Some(id(season)),
        series_id: Some(id(series)),
    }
}

/// `episodes` newest first, as step 2 reads them.
fn cards(
    mut episodes: Vec<LatestEpisode>,
    season_episodes: &[(u128, i64)],
    series_seasons: &[(u128, i64)],
) -> Vec<LatestCard> {
    episodes.sort_by(|a, b| b.date_created.cmp(&a.date_created).then(b.id.cmp(&a.id)));
    let seasons: HashMap<Uuid, i64> = season_episodes.iter().map(|(s, c)| (id(*s), *c)).collect();
    let series: HashMap<Uuid, i64> = series_seasons.iter().map(|(s, c)| (id(*s), *c)).collect();
    choose_cards(&analyse_series(&episodes), &seasons, &series)
}

fn card(season: Option<u128>, series: Option<u128>, hours: i64, episode: u128) -> LatestCard {
    LatestCard {
        season_id: season.map(id),
        series_id: series.map(id),
        max_date: at(hours),
        most_recent_episode_id: id(episode),
    }
}

/// One recent episode of a multi-season series is the Episode; an older one
/// outside the 24-hour window does not count.
#[test]
fn one_recent_episode_is_the_episode() {
    assert_eq!(
        cards(
            vec![episode(11, 1, 100, 100), episode(10, 1, 101, 0)],
            &[(100, 10), (101, 10)],
            &[(1, 2)],
        ),
        [card(None, None, 100, 11)]
    );
}

/// Several recent episodes in one season of a multi-season series are the
/// Season; in the only season, the Series.
#[test]
fn several_in_one_season_are_the_season_or_the_series() {
    let recent = vec![episode(11, 1, 100, 10), episode(12, 1, 100, 12)];
    assert_eq!(
        cards(recent.clone(), &[(100, 10)], &[(1, 3)]),
        [card(Some(100), None, 12, 12)]
    );
    assert_eq!(
        cards(recent, &[(100, 10)], &[(1, 1)]),
        [card(None, Some(1), 12, 12)]
    );
}

/// A lone recent episode that is the whole season counts as all of it: the
/// Season of a multi-season series.
#[test]
fn a_whole_one_episode_season_is_the_season() {
    assert_eq!(
        cards(vec![episode(11, 1, 100, 5)], &[(100, 1)], &[(1, 2)]),
        [card(Some(100), None, 5, 11)]
    );
}

/// Recent episodes across seasons are the Series; with no season at all,
/// the Episode.
#[test]
fn several_seasons_are_the_series_and_none_is_the_episode() {
    assert_eq!(
        cards(
            vec![episode(11, 1, 100, 1), episode(12, 1, 101, 2)],
            &[],
            &[(1, 2)],
        ),
        [card(None, Some(1), 2, 12)]
    );
    let mut loose = episode(11, 1, 100, 1);
    loose.season_id = None;
    let mut looser = episode(12, 1, 100, 2);
    looser.season_id = None;
    assert_eq!(
        cards(vec![loose, looser], &[], &[(1, 2)]),
        [card(None, None, 2, 12)]
    );
}

/// Each series is analysed apart, in the order its newest episode comes.
#[test]
fn series_are_analysed_apart_newest_first() {
    assert_eq!(
        cards(
            vec![
                episode(11, 1, 100, 1),
                episode(21, 2, 200, 30),
                episode(22, 2, 200, 31),
            ],
            &[(100, 5), (200, 5)],
            &[(1, 2), (2, 1)],
        ),
        [card(None, Some(2), 31, 22), card(None, None, 1, 11)]
    );
}

/// Step 4's counts seek the `SeasonId` / `SeriesId` index for each id rather
/// than walking every row of a type: the `+"Type"` term keeps a
/// `Type`-leading index out of the plan.
#[tokio::test]
async fn child_counts_seek_the_parent_id_index() {
    let db = crate::test_support::test_db().await;
    for (column, kind) in [
        ("SeasonId", ferrofin_model::data::BaseItemKind::Episode),
        ("SeriesId", ferrofin_model::data::BaseItemKind::Season),
    ] {
        let plan = super::explain(
            &db,
            super::count_children_query(column, kind, &[id(1), id(2)]),
        )
        .await;
        assert!(plan.contains(&format!("({column}=?)")), "{plan}");
        assert!(!plan.contains("SCAN b"), "{plan}");
    }
}

/// Steps 1 and 2 read a library's rows through an index on the library, as
/// the filter jellyfin-web's "Latest in TV" row builds scopes them, never by
/// walking every row of the database.
#[tokio::test]
async fn latest_tv_statements_seek_the_library() {
    let db = crate::test_support::test_db().await;
    let filter = ferrofin_traits::options::InternalItemsQuery {
        is_folder: Some(false),
        is_virtual_item: Some(false),
        media_types: vec![ferrofin_model::data::MediaType::Video],
        top_parent_ids: vec![id(0x900)],
        limit: Some(16),
        ..Default::default()
    };
    let series = super::explain(
        &db,
        crate::translate_query::build_latest_tv_series_query(&filter),
    )
    .await;
    assert!(series.contains("SEARCH bi USING"), "{series}");
    assert!(!series.contains("SCAN bi"), "{series}");
    let episodes = super::explain(
        &db,
        crate::translate_query::build_latest_tv_episodes_query(
            &filter,
            &["A".to_owned(), "B".to_owned()],
            Some(at(0)),
        ),
    )
    .await;
    assert!(episodes.contains("SEARCH bi USING"), "{episodes}");
    assert!(!episodes.contains("SCAN bi"), "{episodes}");
}

/// The filter jellyfin-web's "Latest in TV" row builds for `user`, with
/// `IsPlayed` = `played` (`false` hides played episodes, as
/// `HidePlayedInLatest` does).
fn latest_filter(
    user: ferrofin_db::entities::users::UserEntity,
    top: Uuid,
    played: bool,
) -> ferrofin_traits::options::InternalItemsQuery {
    ferrofin_traits::options::InternalItemsQuery {
        user: Some(Arc::new(user)),
        is_played: Some(played),
        is_folder: Some(false),
        is_virtual_item: Some(false),
        media_types: vec![ferrofin_model::data::MediaType::Video],
        top_parent_ids: vec![top],
        limit: Some(16),
        ..Default::default()
    }
}

/// gl-978: step 2 tests its rows' played state one row at a time. Its rows
/// are the newest series' episodes since the cutoff, usually a handful, and
/// the list form rebuilt the user's whole watch history to test them. Pinned:
/// the own-row seek, a version-group seek and no scan; the folder arm, which
/// no leaf reaches, keeps its lists.
#[tokio::test]
async fn step_two_tests_played_per_row() {
    let db = crate::test_support::test_db().await;
    let user = crate::test_support::seed_user(&db, id(0x500)).await;
    let filter = latest_filter(user, id(0x900), false);
    let build = || {
        crate::translate_query::build_latest_tv_episodes_query(
            &filter,
            &["A".to_owned()],
            Some(at(0)),
        )
    };
    let sql = build().sql().to_owned();
    assert!(
        !sql.contains(r#"bi."Id" IN (SELECT ud."ItemId""#),
        "no played list built for the rows themselves: {sql}"
    );
    let plan = super::explain(&db, build()).await;
    assert!(
        plan.contains(
            "SEARCH ud USING COVERING INDEX IX_UserData_UserId_Played_ItemId (UserId=? AND Played=? AND ItemId=?)"
        ),
        "{plan}"
    );
    assert!(
        plan.contains("SEARCH v USING INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId=?)"),
        "{plan}"
    );
    assert!(!plan.contains("SCAN "), "{plan}");
}

/// gl-978: testing played per row selects exactly the episodes the list form
/// selects, hiding the played ones (`IsPlayed=false`) or keeping only them
/// (`IsPlayed=true`), under each arm of the rule: an episode played itself,
/// the primary of a group whose version was played, and a version (in
/// another library than its primary, so it is listed) of a group whose
/// primary was played. Another user's plays count for nothing.
#[tokio::test]
async fn step_two_selects_what_the_played_lists_select() {
    use crate::test_support::{
        fetch_item, link_alternate_version, save_item, seed_episode, seed_named_user, seed_user,
        seed_user_data,
    };
    let db = crate::test_support::test_db().await;
    // Off the low ids: `id(1)` is the placeholder row's.
    let ep = |n: u128| id(0x100 + n);
    let (me, them) = (id(0x500), id(0x501));
    let user = seed_user(&db, me).await;
    seed_named_user(&db, them, "other").await;
    let (top, elsewhere) = (id(0x900), id(0x901));
    let seed = |n: u128, library: Uuid| {
        let db = db.clone();
        async move {
            seed_episode(
                &db,
                ep(n),
                "key-a",
                1,
                i64::try_from(n).unwrap(),
                false,
                Some(library),
            )
            .await;
            let mut row = fetch_item(&db, ep(n)).await;
            row.series_name = Some("A".to_owned());
            row.date_created = Some(at(1));
            row.media_type = Some("Video".to_owned());
            save_item(&db, &row).await;
        }
    };
    for n in 1..=8 {
        seed(n, top).await;
    }
    for n in [50, 60] {
        seed(n, elsewhere).await;
    }
    seed_user_data(&db, me, ep(1), true, None).await; // 1: played itself
    link_alternate_version(&db, ep(3), ep(2)).await; // 2: its version 3 played
    seed_user_data(&db, me, ep(3), true, None).await;
    link_alternate_version(&db, ep(5), ep(4)).await; // 4: its version 5 played by another
    seed_user_data(&db, them, ep(5), true, None).await;
    link_alternate_version(&db, ep(6), ep(50)).await; // 6: version of played 50
    seed_user_data(&db, me, ep(50), true, None).await;
    link_alternate_version(&db, ep(7), ep(60)).await; // 7: version of unplayed 60
    seed_user_data(&db, them, ep(8), true, None).await; // 8: played by another

    // 3 and 5 are alternates hidden behind a primary in their library; 6 and
    // 7 are listed, their primaries being in another; 50 and 60 are outside
    // the filter's library.
    let names = ["A".to_owned()];
    for (played, expected) in [(false, [4, 7, 8]), (true, [1, 2, 6])] {
        let filter = latest_filter(user.clone(), top, played);
        let mut per_row: Vec<String> =
            crate::translate_query::build_latest_tv_episodes_query(&filter, &names, Some(at(0)))
                .build_query_as::<(
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                )>()
                .fetch_all(db.pool())
                .await
                .expect("step 2")
                .into_iter()
                .map(|row| row.0)
                .collect();
        let mut oracle =
            sql::QueryBuilder::new(r#"SELECT bi."Id" FROM "BaseItems" AS bi WHERE 1 = 1"#);
        crate::translate_query::append_predicates(&mut oracle, &filter);
        oracle
            .push(r#" AND bi."SeriesName" IN ("#)
            .push_bind("A")
            .push(r#") AND bi."DateCreated" >= "#)
            .push_bind(ferrofin_db::store::datetime_to_db(at(0)));
        let mut lists: Vec<String> = oracle
            .build_query_scalar()
            .fetch_all(db.pool())
            .await
            .expect("list form");
        per_row.sort();
        lists.sort();
        assert_eq!(per_row, lists, "IsPlayed={played}");
        let expected: Vec<String> = expected
            .into_iter()
            .map(|n| ferrofin_db::store::guid_to_db(ep(n)))
            .collect();
        assert_eq!(per_row, expected, "IsPlayed={played}");
    }
}

/// The window is inclusive: an episode exactly 24 hours older than the
/// series' newest still counts as added with it.
#[test]
fn the_window_includes_its_boundary() {
    let analysis = analyse_series(&[episode(12, 1, 100, 24), episode(11, 1, 100, 0)]);
    assert_eq!(analysis[0].recent_episode_count, 2);
}

/// A series whose newest episode has no `DateCreated` (so none has one) is
/// dated the minimum and shows its newest episode; nothing panics on the
/// window below it.
#[test]
fn an_undated_series_shows_its_episode() {
    let mut undated = episode(11, 1, 100, 0);
    undated.date_created = None;
    let analysis = analyse_series(&[undated]);
    assert_eq!(analysis[0].max_date, DateTime::<Utc>::MIN_UTC);
    assert_eq!(analysis[0].recent_episode_count, 0);
    assert_eq!(
        choose_cards(&analysis, &HashMap::new(), &HashMap::new())[0],
        LatestCard {
            season_id: None,
            series_id: None,
            max_date: DateTime::<Utc>::MIN_UTC,
            most_recent_episode_id: id(11),
        }
    );
}

/// Step 1 as a stream names the series the grouped statement names, in its
/// order and with each one's newest date: over two libraries (one of them
/// listed twice), at limits below, at and above the number of series, with
/// played episodes kept and hidden, and with two series whose newest episodes
/// tie. An episode in a third library counts for nothing.
#[tokio::test]
async fn the_newest_series_stream_reads_what_the_grouped_statement_reads() {
    use crate::test_support::{fetch_item, save_item, seed_episode, seed_user, seed_user_data};
    let db = crate::test_support::test_db().await;
    let user = seed_user(&db, id(0x500)).await;
    let (top_a, top_b) = (id(0x900), id(0x901));
    // (episode, series, library, hours). F and B tie on their newest episode,
    // F's seeded first and in the library listed first.
    let episodes: [(u128, &str, Uuid, i64); 10] = [
        (10, "F", top_a, 40),
        (1, "A", top_a, 1),
        (2, "A", top_a, 30),
        (3, "B", top_a, 20),
        (4, "B", top_b, 40),
        (5, "C", top_b, 10),
        (6, "C", top_b, 11),
        (7, "D", top_a, 50),
        (8, "E", top_b, 5),
        (9, "E", id(0x9FF), 99),
    ];
    for (n, series, library, hours) in episodes {
        let episode = id(0x100 + n);
        seed_episode(&db, episode, series, 1, 1, false, Some(library)).await;
        let mut row = fetch_item(&db, episode).await;
        row.series_name = Some(series.to_owned());
        row.date_created = Some(at(hours));
        row.media_type = Some("Video".to_owned());
        save_item(&db, &row).await;
    }
    // D's only episode and A's newest are played.
    seed_user_data(&db, id(0x500), id(0x107), true, None).await;
    seed_user_data(&db, id(0x500), id(0x102), true, None).await;

    let top = |is_played: Option<bool>, limit: i32| {
        let (db, user) = (db.clone(), user.clone());
        async move {
            let filter = ferrofin_traits::options::InternalItemsQuery {
                is_played,
                limit: Some(limit),
                top_parent_ids: vec![top_a, top_b, top_a],
                ..latest_filter(user, top_a, false)
            };
            assert!(
                crate::translate_query::build_newest_series_rows_query(&filter).is_some(),
                "a capped request over two libraries streams"
            );
            let grouped: Vec<(String, DateTimeText)> =
                crate::translate_query::build_latest_tv_series_query(&filter)
                    .build_query_as()
                    .fetch_all(db.pool())
                    .await
                    .expect("grouped step 1");
            let streamed = super::newest_series(&db, &filter)
                .await
                .expect("streamed step 1");
            let grouped: Vec<_> = grouped.into_iter().map(|(n, d)| (n, d.into())).collect();
            assert_eq!(streamed, grouped, "is_played {is_played:?}, limit {limit}");
            streamed
        }
    };
    for is_played in [None, Some(false)] {
        for limit in [-1, 0, 1, 2, 3, 5, 6, 16] {
            top(is_played, limit).await;
        }
    }
    let named = |rows: &[(&str, i64)]| -> Vec<(String, Option<DateTime<Utc>>)> {
        rows.iter()
            .map(|(name, hours)| ((*name).to_owned(), Some(at(*hours))))
            .collect()
    };
    assert_eq!(
        top(None, 2).await,
        named(&[("D", 50), ("F", 40)]),
        "of two series that tie, the last by name"
    );
    assert_eq!(
        top(Some(false), 16).await,
        named(&[("F", 40), ("B", 40), ("C", 11), ("E", 5), ("A", 1)]),
        "a played episode is no series' newest"
    );
}

/// The stream reads each library's rows newest first off an index led by the
/// library and ending in `DateCreated`, and merges the libraries: nothing is
/// sorted as a whole and nothing scanned, whether the request names one library or as
/// many as are read this way. Each walk tests played one row at a time: a
/// played list would be built once per library.
#[tokio::test]
async fn the_newest_series_stream_walks_each_library_by_date() {
    let db = crate::test_support::test_db().await;
    let user = crate::test_support::seed_user(&db, id(0x500)).await;
    for libraries in [
        1,
        2,
        crate::translate_query::NEWEST_FIRST_MAX_TOP_PARENTS as u128,
    ] {
        let filter = ferrofin_traits::options::InternalItemsQuery {
            top_parent_ids: (0..libraries).map(|n| id(0x900 + n)).collect(),
            ..latest_filter(user.clone(), id(0x900), false)
        };
        let statement = crate::translate_query::build_newest_series_rows_query(&filter)
            .expect("a capped request over a few libraries");
        let plan = super::explain(&db, statement).await;
        let walks = plan
            .split(" | ")
            .filter(|step| {
                step.starts_with("SEARCH bi USING INDEX IX_BaseItems_TopParentId_")
                    && step.contains("_DateCreated (TopParentId=?")
            })
            .count();
        assert_eq!(
            walks,
            usize::try_from(libraries).unwrap(),
            "one walk a library: {plan}"
        );
        assert_eq!(
            plan.contains("MERGE (UNION ALL)"),
            libraries > 1,
            "the libraries are merged: {plan}"
        );
        assert!(!plan.contains("USE TEMP B-TREE FOR ORDER BY"), "{plan}");
        assert!(!plan.contains("SCAN "), "{plan}");
        assert_eq!(
            plan.matches(
                "SEARCH ud USING COVERING INDEX IX_UserData_UserId_Played_ItemId (UserId=? AND Played=? AND ItemId=?)"
            )
            .count(),
            walks,
            "played is tested per row in each walk: {plan}"
        );
    }
}

/// Step 1 streams only a capped request over a few libraries: uncapped,
/// unscoped, widened by the by-name kinds or over more libraries than are
/// read one at a time, it is the grouped statement.
#[test]
fn step_one_streams_only_a_capped_request_over_a_few_libraries() {
    use ferrofin_traits::options::InternalItemsQuery;
    const MAX: u128 = crate::translate_query::NEWEST_FIRST_MAX_TOP_PARENTS as u128;
    let streams = |filter: &InternalItemsQuery| {
        crate::translate_query::build_newest_series_rows_query(filter).is_some()
    };
    let scoped = InternalItemsQuery {
        top_parent_ids: vec![id(0x900)],
        limit: Some(16),
        ..Default::default()
    };
    assert!(streams(&scoped));
    assert!(streams(&InternalItemsQuery {
        top_parent_ids: (0..MAX).map(|n| id(0x900 + n)).collect(),
        ..scoped.clone()
    }));
    assert!(
        streams(&InternalItemsQuery {
            top_parent_ids: (0..=MAX).map(|n| id(0x900 + n % MAX)).collect(),
            ..scoped.clone()
        }),
        "a library listed twice counts once"
    );
    for (other, why) in [
        (
            InternalItemsQuery {
                limit: None,
                ..scoped.clone()
            },
            "uncapped",
        ),
        (
            InternalItemsQuery {
                top_parent_ids: Vec::new(),
                ..scoped.clone()
            },
            "unscoped",
        ),
        (
            InternalItemsQuery {
                top_parent_ids: (0..=MAX).map(|n| id(0x900 + n)).collect(),
                ..scoped.clone()
            },
            "one library too many",
        ),
        (
            InternalItemsQuery {
                include_items_by_name: Some(true),
                ..scoped
            },
            "by-name kinds beside the libraries' rows",
        ),
    ] {
        assert!(!streams(&other), "{why}");
    }
}
