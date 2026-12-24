//! The guide refresh on PostgreSQL beside SQLite: the same lineup and listings
//! leave the same rows, which the same filters find. Timers are listed in the same
//! order.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ferrofin_db::live_tv_clean::{COLUMNS, clean_program};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_db::{Database, sql};
use ferrofin_model::live_tv::{
    BaseTimerInfoDto, SeriesTimerInfoDto, SeriesTimerQuery, TimerInfoDto,
};
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::stubs::LiveTvManager as _;

use super::{ChannelItemLab, FakeFetcher, guide_of, item_lab_on, manager_on, titles};
use crate::guide_repository::test_support::{clean_columns, spoil_clean_columns, stored_rows};

const GUIDE: &str = "http://guide/xmltv.xml";

/// Channel One is listed twice.
const LINEUP: &str = "#EXTM3U\n\
    #EXTINF:-1 tvg-id=\"one.tv\" tvg-chno=\"1\",Channel One\nhttp://tuner/one\n\
    #EXTINF:-1 tvg-id=\"two.tv\" tvg-chno=\"2\",Channel Two\nhttp://tuner/two\n\
    #EXTINF:-1 tvg-id=\"one.tv\" tvg-chno=\"3\",Channel One HD\nhttp://tuner/one\n";

/// SQLite and PostgreSQL, both new; `None` when no server is named.
async fn databases() -> Option<[Database; 2]> {
    let server = TestServer::from_env()?;
    Some([sqlite_test_db().await, server.migrated().await.open().await])
}

/// The lineup and the airings as they are stored, without what differs from one
/// manager to the next, and without the columns only PostgreSQL has.
async fn stored(db: &Database) -> [Vec<BTreeMap<String, String>>; 2] {
    let mut tables = stored_rows(db).await;
    for rows in &mut tables {
        for row in &mut *rows {
            row.retain(|name, _| {
                !["DateCreated", "TunerHostId"].contains(&name.as_str())
                    && !COLUMNS.contains(&name.as_str())
            });
        }
        rows.sort_unstable();
    }
    tables
}

/// Puts `xml` in place of the guide, for the next refresh to download.
async fn replace_guide(lab: &ChannelItemLab, xml: String) {
    let sources = &lab.sources.0;
    sources.lock().unwrap().insert(GUIDE.to_owned(), xml);
    let providers = lab.mgr.get_listing_providers().await.expect("providers");
    let provider = providers[0].id.as_deref().expect("provider id");
    tokio::fs::remove_file(lab.mgr.xmltv.cache_file_for_test(provider))
        .await
        .expect("drop the cached guide");
}

/// Every airing's two clean columns are what its title and genres make.
async fn assert_clean(db: &Database) {
    let rows = clean_columns(db).await.expect("airings");
    assert_ne!(rows.len(), 0);
    for (title, genres, clean_title, clean_genres) in rows {
        assert_eq!(
            (clean_title, clean_genres),
            clean_program(&title, genres.as_deref()),
            "{title}"
        );
    }
}

/// The airings each filter finds: accents, case and punctuation do not count.
/// `searched` finds the airing `title`, and `genre` one airing.
async fn assert_filters(lab: &ChannelItemLab, (searched, title): (&str, &str), genre: &str) {
    for (name, expected) in [
        ("НОВОСТИ", "Новости"),
        (searched, title),
        ("bobs burgers", ""),
        ("Bob\u{2019}s Burgers", "Bob s  BURGERS!"),
        ("!", "???"),
    ] {
        let named = InternalItemsQuery {
            name: Some(name.to_owned()),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&lab.mgr, &named).await.concat(), expected, "{name}");
    }
    for (genres, expected) in [
        (&["новости"][..], 1),
        (&[genre], 1),
        (&["sci-fi", genre, "nothing"], 2),
        (&["nothing"], 0),
    ] {
        let query = InternalItemsQuery {
            genres: genres.iter().map(|&genre| genre.to_owned()).collect(),
            ..InternalItemsQuery::default()
        };
        let found = titles(&lab.mgr, &query).await;
        assert_eq!(found.len(), expected, "{genres:?}: {found:?}");
    }
}

#[tokio::test]
async fn a_guide_is_stored_and_filtered_as_on_sqlite() {
    let Some(databases) = databases().await else {
        return;
    };
    // Channel Two has two airings at one time, which is one airing listed twice.
    let guide = guide_of(&[
        ("one.tv", -10, 50, "Новости", "Новости"),
        ("one.tv", 60, 120, "Élan vital", "Émission"),
        ("two.tv", -10, 50, "Bobs Burgers", "Animation"),
        ("two.tv", -10, 50, "Bob s  BURGERS!", "SCI FI"),
        ("two.tv", 60, 120, "???", ""),
    ]);
    let mut stored_on = Vec::new();
    for db in databases {
        let lab = item_lab_on(db, LINEUP, Some(guide.clone()), |items| items).await;
        let refresh = async || lab.mgr.refresh_guide().await.expect("refresh");
        refresh().await;
        assert_filters(&lab, ("elan-vital", "Élan vital"), "emission").await;
        let first = stored(&lab.mgr.db).await;

        let renamed = guide
            .replace("Élan vital", "Elan: Final")
            .replace("Émission", "Reportage!");
        replace_guide(&lab, renamed).await;
        refresh().await;
        assert_filters(&lab, ("élan final", "Elan: Final"), "REPORTAGE").await;
        stored_on.push([first, stored(&lab.mgr.db).await]);

        if lab.mgr.db.backend() == sql::Backend::Postgres {
            assert_clean(&lab.mgr.db).await;
            // As if another build had stored them, which cleans in another way.
            spoil_clean_columns(&lab.mgr.db).await.expect("spoil");
            refresh().await;
            assert_clean(&lab.mgr.db).await;
        }
    }
    let [on_sqlite, on_postgres] = &stored_on[..] else {
        panic!("two databases");
    };
    assert_eq!(on_sqlite[1][0].len(), 2, "channels");
    assert_eq!(on_sqlite[1][1].len(), 4, "airings");
    assert_eq!(on_postgres, on_sqlite);
}

/// Timers that tie are listed in the order they were added, also after one of
/// them was written again, which moves its row in PostgreSQL's table.
#[tokio::test]
async fn timers_that_tie_keep_the_order_they_were_added_in() {
    let Some(databases) = databases().await else {
        return;
    };
    for db in databases {
        let mgr = manager_on(db, Arc::new(FakeFetcher(HashMap::new())));
        let base = |id: &str| BaseTimerInfoDto {
            id: Some(id.to_owned()),
            name: Some("Same".to_owned()),
            start_date: "2030-01-01T00:00:00Z".parse().expect("a date"),
            ..BaseTimerInfoDto::default()
        };
        for id in ["c", "a", "b", "c"] {
            let timer = TimerInfoDto {
                base: base(id),
                ..TimerInfoDto::default()
            };
            crate::dvr_repository::upsert_timer(&mgr.db, &timer, false)
                .await
                .expect("timer");
            let series = SeriesTimerInfoDto {
                base: base(id),
                ..SeriesTimerInfoDto::default()
            };
            crate::dvr_repository::upsert_series_timer(&mgr.db, &series, id, None)
                .await
                .expect("series timer");
        }
        let query = SeriesTimerQuery::default();
        let series_ids = |timers: Vec<SeriesTimerInfoDto>| -> Vec<String> {
            let ids = timers.into_iter().filter_map(|timer| timer.base.id);
            ids.collect()
        };
        let timer_ids = |timers: Vec<TimerInfoDto>| -> Vec<String> {
            let ids = timers.into_iter().filter_map(|timer| timer.base.id);
            ids.collect()
        };
        let published = mgr.get_series_timers(&query).await.expect("rows");
        let stored = mgr.stored_series_timers(&query).await.expect("rows");
        for (read, listed) in [
            ("get_series_timers", series_ids(published)),
            ("stored_series_timers", series_ids(stored)),
            (
                "get_timers",
                timer_ids(mgr.get_timers().await.expect("rows")),
            ),
            (
                "all_timers",
                timer_ids(mgr.all_timers().await.expect("rows")),
            ),
        ] {
            assert_eq!(listed, ["c", "a", "b"], "{read}");
        }
    }
}
