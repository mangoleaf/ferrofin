// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/Orders/ResolutionOrderTests.cs`, transliterated. Left out, having
//! no Rust form: `CacheMiss_WritesTheStreamsBackIntoTheRefreshCache` (the
//! order reads the streams the refresh loaded and never fetches or writes
//! back). `SeededCacheEntry_IsUsedInsteadOfRereadingTheItem` keeps its
//! assertions: no data reads the sentinel, a seeded entry reads its height.

use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::MediaStream;
use rstest::rstest;

use super::*;

/// `MediaStreamHelper.UnknownVideoHeight`.
const UNKNOWN_HEIGHT: i32 = 0;

fn video_stream(height: Option<i32>) -> MediaStream {
    MediaStream {
        stream_type: MediaStreamType::Video,
        height,
        ..MediaStream::default()
    }
}

fn audio_stream() -> MediaStream {
    MediaStream {
        stream_type: MediaStreamType::Audio,
        ..MediaStream::default()
    }
}

/// A movie whose streams the cache holds.
fn movie_with_streams(
    cache: &mut SortCache,
    name: &str,
    streams: Vec<MediaStream>,
) -> BaseItemEntity {
    let row = movie(name);
    cache.media_streams.insert(id_of(&row), streams);
    row
}

fn sort_by_order_by(order: &Order, rows: &[BaseItemEntity], cache: &SortCache) -> Vec<String> {
    names(&order.order_by(&refs(rows), &context(Uuid::new_v4(), cache)))
}

fn sort_by_sort_key(
    order: &Order,
    rows: &[BaseItemEntity],
    cache: &SortCache,
    descending: bool,
) -> Vec<String> {
    names(&sort_by_key(
        order,
        &refs(rows),
        &context(Uuid::new_v4(), cache),
        descending,
    ))
}

/// The order's key, which must be a plain integer height.
fn height(order: &Order, row: &BaseItemEntity, cache: Option<&SortCache>) -> i64 {
    let context = SortContext {
        user: Some(Uuid::new_v4()),
        data: cache.map(|c| c as &dyn SortData),
    };
    match order.sort_key(row, &context, None) {
        SortKey::Int(height) => height,
        other => panic!("expected an integer key, got {other:?}"),
    }
}

fn mixed_resolution_library() -> (SortCache, Vec<BaseItemEntity>) {
    let mut cache = SortCache::default();
    let items = vec![
        movie_with_streams(&mut cache, "FullHD", vec![video_stream(Some(1080))]),
        movie_with_streams(&mut cache, "UltraHD", vec![video_stream(Some(2160))]),
        movie_with_streams(&mut cache, "SD", vec![video_stream(Some(480))]),
        movie_with_streams(&mut cache, "QuadHD", vec![video_stream(Some(1440))]),
        movie_with_streams(&mut cache, "HD", vec![video_stream(Some(720))]),
    ];
    (cache, items)
}

// ---- Ordering ----

#[test]
fn ascending_sorts_by_pixel_height_not_by_the_label_string() {
    let (cache, items) = mixed_resolution_library();
    let sorted = sort_by_order_by(&order("Resolution Ascending"), &items, &cache);
    assert_eq!(sorted, ["SD", "HD", "FullHD", "QuadHD", "UltraHD"]);
    assert_ne!(sorted, ["FullHD", "QuadHD", "SD", "UltraHD", "HD"]);
}

#[test]
fn descending_puts_the_highest_resolution_first() {
    let (cache, items) = mixed_resolution_library();
    let sorted = sort_by_order_by(&order("Resolution Descending"), &items, &cache);
    assert_eq!(sorted, ["UltraHD", "QuadHD", "FullHD", "HD", "SD"]);
}

#[test]
fn multiple_video_streams_use_the_highest_height() {
    let mut cache = SortCache::default();
    let multi_track = movie_with_streams(
        &mut cache,
        "MultiTrack",
        vec![
            video_stream(Some(720)),
            video_stream(Some(2160)),
            video_stream(Some(1080)),
        ],
    );
    let single = movie_with_streams(&mut cache, "Single", vec![video_stream(Some(1440))]);
    let order = order("Resolution Ascending");
    assert_eq!(height(&order, &multi_track, Some(&cache)), 2160);
    assert_eq!(
        sort_by_order_by(&order, &[single, multi_track], &cache),
        ["Single", "MultiTrack"]
    );
}

#[test]
fn non_video_streams_are_ignored() {
    let mut cache = SortCache::default();
    let mixed = movie_with_streams(
        &mut cache,
        "Mixed",
        vec![audio_stream(), video_stream(Some(720)), audio_stream()],
    );
    let audio_only = movie_with_streams(
        &mut cache,
        "AudioOnly",
        vec![audio_stream(), audio_stream()],
    );
    let order = order("Resolution Ascending");
    assert_eq!(height(&order, &mixed, Some(&cache)), 720);
    assert_eq!(
        height(&order, &audio_only, Some(&cache)),
        i64::from(UNKNOWN_HEIGHT)
    );
}

// ---- The unknown-height sentinel ----

#[test]
fn every_flavour_of_unknown_height_collapses_to_the_same_sentinel() {
    let mut cache = SortCache::default();
    let no_streams = movie_with_streams(&mut cache, "NoStreams", Vec::new());
    let audio_only = movie_with_streams(&mut cache, "AudioOnly", vec![audio_stream()]);
    let null_height = movie_with_streams(&mut cache, "NullHeight", vec![video_stream(None)]);
    let order = order("Resolution Ascending");
    for row in [&no_streams, &audio_only, &null_height] {
        assert_eq!(height(&order, row, Some(&cache)), i64::from(UNKNOWN_HEIGHT));
    }
}

#[rstest]
#[case(false, &["Unknown", "HD", "UltraHD"])]
#[case(true, &["UltraHD", "HD", "Unknown"])]
fn unknown_height_sorts_first_ascending_and_last_descending(
    #[case] descending: bool,
    #[case] expected: &[&str],
) {
    let mut cache = SortCache::default();
    let items = vec![
        movie_with_streams(&mut cache, "UltraHD", vec![video_stream(Some(2160))]),
        movie_with_streams(&mut cache, "Unknown", vec![audio_stream()]),
        movie_with_streams(&mut cache, "HD", vec![video_stream(Some(720))]),
    ];
    let order = order(if descending {
        "Resolution Descending"
    } else {
        "Resolution Ascending"
    });
    assert_eq!(sort_by_order_by(&order, &items, &cache), expected);
}

// ---- OrderBy and the key ----

#[rstest]
#[case(false)]
#[case(true)]
fn order_by_and_the_key_produce_the_same_ordering(#[case] descending: bool) {
    let (mut cache, mut items) = mixed_resolution_library();
    items.push(movie_with_streams(
        &mut cache,
        "Unknown",
        vec![audio_stream()],
    ));
    items.push(movie_with_streams(
        &mut cache,
        "AlsoFullHD",
        vec![video_stream(Some(1080))],
    ));
    let order = order(if descending {
        "Resolution Descending"
    } else {
        "Resolution Ascending"
    });
    assert_eq!(
        sort_by_order_by(&order, &items, &cache),
        sort_by_sort_key(&order, &items, &cache, descending)
    );
}

#[test]
fn the_descending_key_is_the_ascending_key() {
    let mut cache = SortCache::default();
    let full_hd = movie_with_streams(&mut cache, "FullHD", vec![video_stream(Some(1080))]);
    assert_eq!(
        height(&order("Resolution Ascending"), &full_hd, Some(&cache)),
        1080
    );
    assert_eq!(
        height(&order("Resolution Descending"), &full_hd, Some(&cache)),
        1080
    );
}

#[test]
fn the_key_is_a_plain_integer_so_a_non_final_position_leaves_it_alone() {
    let mut cache = SortCache::default();
    let ultra_hd = movie_with_streams(&mut cache, "UltraHD", vec![video_stream(Some(2160))]);
    let key =
        order("Resolution Ascending").sort_key(&ultra_hd, &context(Uuid::new_v4(), &cache), None);
    assert_eq!(key, SortKey::Int(2160));
    assert_eq!(key.clone().simplified(), key);
}

// ---- Without sort data ----

#[test]
fn no_sort_data_degrades_to_the_sentinel() {
    let no_cache = movie("NoCache");
    let order = order("Resolution Ascending");
    assert_eq!(height(&order, &no_cache, None), i64::from(UNKNOWN_HEIGHT));
    let items = [no_cache];
    assert_eq!(
        names(&order.order_by(&refs(&items), &no_context())),
        ["NoCache"]
    );
}

#[test]
fn a_seeded_cache_entry_is_what_the_key_reads() {
    let seeded = movie("Seeded");
    let order = order("Resolution Ascending");
    assert_eq!(height(&order, &seeded, None), i64::from(UNKNOWN_HEIGHT));
    let mut cache = SortCache::default();
    cache
        .media_streams
        .insert(id_of(&seeded), vec![video_stream(Some(2160))]);
    assert_eq!(height(&order, &seeded, Some(&cache)), 2160);
}
