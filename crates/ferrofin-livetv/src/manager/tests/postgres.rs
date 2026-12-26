//! The guide refresh on PostgreSQL beside SQLite: the same lineup and listings
//! leave the same rows, which the same filters find, but for a text that is too long
//! for a PostgreSQL index. Timers are listed in the same order.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ferrofin_db::live_tv_clean::{COLUMNS, clean_program};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_db::{Database, DbError, sql};
use ferrofin_model::live_tv::{
    BaseTimerInfoDto, SeriesTimerInfoDto, SeriesTimerQuery, TimerInfoDto,
};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::stubs::LiveTvManager as _;

use super::super::{internal_channel_id, save_in_chunks};
use super::{
    CapturedLogs, ChannelItemLab, FakeFetcher, airings_of, defaults_for, guide_of, item_lab_on,
    manager_on, titles,
};
use crate::guide_repository::test_support::{
    clean_columns, item_names, program_genre_links, spoil_clean_columns, stored_rows,
};
use crate::projection::{CHANNEL_TYPE_NAME, PROGRAM_TYPE_NAME};

const PLAYLIST: &str = "http://tuner/playlist.m3u";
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

/// 4,000 characters that do not compress: no index of PostgreSQL takes them.
fn noise() -> String {
    (0..125)
        .map(|n| internal_channel_id(&n.to_string()).simple().to_string())
        .collect()
}

/// Refreshes the guide once per count of what is left out, and compares the logged lines
/// and the names of the channel and the programme items that are stored then.
async fn refresh_leaving_out(
    lab: &ChannelItemLab,
    left_out: [usize; 2],
    mut stored: [Vec<&str>; 2],
) {
    for names in &mut stored {
        names.sort_unstable();
    }
    for left_out in left_out {
        let logs = CapturedLogs::default();
        let guard = logs.install();
        lab.mgr.refresh_guide().await.expect("refresh");
        drop(guard);
        let warned = logs.lines_at("WARN", "left out");
        assert_eq!(warned.len(), usize::from(left_out > 0), "{warned:?}");
        for line in warned {
            let first = if left_out == 3 { "Four" } else { "Three" };
            let first = format!(" count={left_out} first=\"Channel {first}\"");
            assert!(line.contains(&first), "{line}");
            let genre = format!(" genre=\"{}\" genre_of=\"Recorded\"", &noise()[..80]);
            assert_eq!(line.contains(&genre), left_out == 7, "{line}");
        }
        let noted = logs.lines_at("DEBUG", "left out, a text");
        assert_eq!(noted.len(), left_out, "{noted:?}");
        for (kind, stored) in [CHANNEL_TYPE_NAME, PROGRAM_TYPE_NAME].iter().zip(&stored) {
            let names = item_names(&lab.mgr.db, kind).await.expect("item names");
            assert_eq!(names, *stored);
        }
        // The guide lists an airing that has no item too.
        let listed = titles(&lab.mgr, &InternalItemsQuery::default()).await;
        assert_eq!(listed.len(), 5);
    }
}

/// A text PostgreSQL has no index entry for costs the row it is in, with one warning
/// for all at each refresh; the rest of the guide is stored. What was stored of that
/// row earlier stays, as does a timer on it. SQLite stores them all.
#[tokio::test]
async fn a_text_too_long_for_an_index_costs_only_its_own_row() {
    let Some(databases) = databases().await else {
        return;
    };
    let noise = noise();
    // Channel One's long stream URL is in no index. The second and the fifth channel
    // share a guide channel.
    let lineup = |second: &str, third: &str| {
        format!(
            "#EXTM3U\n\
             #EXTINF:-1 tvg-id=\"one.tv\",Channel One\nhttp://tuner/{noise}\n\
             #EXTINF:-1 tvg-id=\"two.tv\",{second}\nhttp://tuner/two\n\
             #EXTINF:-1 tvg-id=\"{third}\",Channel Three\nhttp://tuner/three\n\
             #EXTINF:-1 tvg-id=\"{noise}\",Channel Four\nhttp://tuner/four\n\
             #EXTINF:-1 tvg-id=\"two.tv\",{noise}\nhttp://tuner/five\n"
        )
    };
    let guide = guide_of(&[
        ("one.tv", 60, 120, "First", "News"),
        ("one.tv", 120, 180, &noise, "News"),
        ("one.tv", 180, 240, "Third", "News"),
        (
            "two.tv",
            60,
            120,
            "Recorded",
            "Drama</category><category>Crime",
        ),
    ]);
    for db in databases {
        let on_postgres = db.backend() == sql::Backend::Postgres;
        let first = lineup("Channel Two", "three.tv");
        let lab = item_lab_on(db, &first, Some(guide.clone()), |items| items).await;
        // Not stored: the fourth and the fifth channel, and the airing with the title.
        let all = [
            vec![
                "Channel One",
                "Channel Two",
                "Channel Three",
                "Channel Four",
                &noise,
            ],
            vec!["First", &noise, "Third", "Recorded", "Recorded"],
        ];
        let without = [
            vec!["Channel One", "Channel Two", "Channel Three"],
            vec!["First", "Third", "Recorded"],
        ];
        if on_postgres {
            refresh_leaving_out(&lab, [3, 3], without.clone()).await;
        } else {
            refresh_leaving_out(&lab, [0, 0], all.clone()).await;
        }

        let airings = airings_of(&lab.mgr, "Recorded").await;
        let airing = airings
            .iter()
            .find(|airing| airing.channel_name == "Channel Two")
            .expect("the airing on Channel Two");
        let timer = TimerInfoDto {
            base: defaults_for(&lab.mgr, airing).await.base,
            ..TimerInfoDto::default()
        };
        let timer = lab.mgr.create_timer(timer).await.expect("timer");

        // Now also the name of the second channel, the guide id of the third, the title of
        // the third airing and one genre of the recorded one.
        let changed = lineup(&noise, &noise);
        let sources = &lab.sources.0;
        sources.lock().unwrap().insert(PLAYLIST.to_owned(), changed);
        let changed = guide.replace("Drama", &noise).replace("Third", &noise);
        replace_guide(&lab, changed).await;
        if on_postgres {
            // The genre is refused once: the next refresh finds the airing unchanged.
            refresh_leaving_out(&lab, [7, 6], without).await;
            let links = program_genre_links(&lab.mgr.db).await.expect("links");
            let mut genres: Vec<String> = links.into_iter().map(|(_, genre)| genre).collect();
            genres.sort_unstable();
            assert_eq!(genres, ["Crime", "News", "News"]);
        } else {
            let [mut channels, mut airings] = all;
            channels[1] = &noise;
            airings[2] = &noise;
            refresh_leaving_out(&lab, [0, 0], [channels, airings]).await;
        }
        let timers = lab.mgr.all_timers().await.expect("timers");
        let timers: Vec<_> = timers
            .into_iter()
            .filter_map(|timer| timer.base.id)
            .collect();
        assert_eq!(timers, [timer]);
    }
}

/// Only a text too long for an index costs a row: another error ends the refresh, and
/// what it refused is not tried again in parts.
#[tokio::test]
async fn another_error_is_no_refused_row() {
    let saves = std::cell::Cell::new(0);
    let save = |_: &[i32]| {
        saves.set(saves.get() + 1);
        async { Err(ServiceError::Db(DbError::Sqlx(sqlx::Error::RowNotFound))) }
    };
    let result = save_in_chunks(&[1, 2, 3], 2, save).await;
    assert!(matches!(result, Err(ServiceError::Db(_))), "{result:?}");
    assert_eq!(saves.get(), 1);
}
