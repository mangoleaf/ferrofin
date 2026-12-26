// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/AlbumOnlyGenresTests.cs`: "only check parent genres" on music also
//! matches the album artist's genres, because the artist folder is an
//! ancestor like any other; `OnlyAlbumGenres` narrows a `Genres` rule to the
//! album alone. Every case is transliterated; upstream reads the
//! ancestor walk through `AncestorValueResolver.Resolve`, here through the
//! operand the factory builds with the walk's group.

use std::sync::Arc;

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use rstest::rstest;
use uuid::Uuid;

use super::{Fixture, block, genres_of, playlist_dto};
use crate::smart_lists::engine;
use crate::smart_lists::factory::{ExtractionGroup, ExtractionOptions};
use crate::smart_lists::fields::FieldRequirements;
use crate::smart_lists::model::Expression;
use crate::smart_lists::name_formatter::NameAffixes;
use crate::smart_lists::operand::Operand;
use crate::smart_lists::prefilters::is_parent_aware_list_expression;
use crate::smart_lists::smart_list::SmartList;

/// One artist tagged Electronic with an Electronic album, a Pop album and a
/// loose track directly in the artist folder. The Pop album's track and the
/// loose track carry Electronic as their own genre too, so only the album
/// level tells the three apart.
struct Library {
    on_electronic_album: Uuid,
    on_pop_album: Uuid,
    loose: Uuid,
}

impl Library {
    async fn build(fx: &Fixture) -> Self {
        let item = |kind: BaseItemKind,
                    name: &'static str,
                    parent: Option<Uuid>,
                    genres: &'static [&'static str]| {
            fx.item(kind, name, move |r| {
                r.parent_id = parent.map(guid_to_db);
                r.genres = genres_of(genres);
                r.is_folder = kind != BaseItemKind::Audio;
            })
        };
        let top = item(BaseItemKind::Folder, "music", None, &[]).await;
        let artist = item(
            BaseItemKind::MusicArtist,
            "Artist",
            Some(top),
            &["Electronic"],
        )
        .await;
        let electronic_album = item(
            BaseItemKind::MusicAlbum,
            "Electronic Album",
            Some(artist),
            &["Electronic"],
        )
        .await;
        let pop_album = item(
            BaseItemKind::MusicAlbum,
            "Pop Album",
            Some(artist),
            &["Pop"],
        )
        .await;
        let on_electronic_album =
            item(BaseItemKind::Audio, "E1", Some(electronic_album), &[]).await;
        let on_pop_album = item(BaseItemKind::Audio, "P1", Some(pop_album), &["Electronic"]).await;
        let loose = item(BaseItemKind::Audio, "L1", Some(artist), &["Electronic"]).await;
        Self {
            on_electronic_album,
            on_pop_album,
            loose,
        }
    }

    fn name(&self, id: Uuid) -> &'static str {
        match id {
            id if id == self.on_electronic_album => "E1",
            id if id == self.on_pop_album => "P1",
            id if id == self.loose => "L1",
            _ => "?",
        }
    }
}

async fn filter_names(rule: Expression) -> Vec<&'static str> {
    let fx = Fixture::new().await;
    let library = Library::build(&fx).await;
    let mut list =
        SmartList::from_playlist(&playlist_dto(&["Audio"], vec![block(vec![rule])])).expect("list");
    let pool = [
        library.on_electronic_album,
        library.on_pop_album,
        library.loose,
    ];
    let mut names: Vec<&str> = fx
        .filter(&mut list, &pool)
        .await
        .into_iter()
        .map(|id| library.name(id))
        .collect();
    names.sort_unstable();
    names
}

fn genres(value: &str, operator: &str) -> Expression {
    Expression::new("Genres", operator, value)
}

#[tokio::test]
async fn resolve_album_genres_hold_only_the_albums_share_of_the_walk() {
    let fx = Fixture::new().await;
    let library = Library::build(&fx).await;
    let options = ExtractionOptions {
        required_groups: ExtractionGroup::PARENT_GENRES,
        ..ExtractionOptions::default()
    };
    let values = fx.h.operand(library.on_pop_album, fx.user, &options).await;
    assert_eq!(&*values.parent_album_genres, ["Pop"]);
    assert!(values.parent_genres.contains(&"Pop".to_owned()));
    assert!(values.parent_genres.contains(&"Electronic".to_owned()));
    let loose = fx.h.operand(library.loose, fx.user, &options).await;
    assert!(loose.parent_album_genres.is_empty());
    assert_eq!(&*loose.parent_genres, ["Electronic"]);
}

#[tokio::test]
async fn filter_playlist_items_only_album_genres_ignores_track_and_artist_genres() {
    let rule = Expression {
        only_album_genres: Some(true),
        ..genres("Electronic", "Equal")
    };
    assert_eq!(filter_names(rule).await, ["E1"]);
}

/// The contrast #580 reported: the artist folder is a parent.
#[tokio::test]
async fn filter_playlist_items_only_parent_genres_still_matches_through_the_artist_folder() {
    let rule = Expression {
        only_parent_genres: Some(true),
        include_parent_genres: Some(true),
        ..genres("Electronic", "Equal")
    };
    assert_eq!(filter_names(rule).await, ["E1", "L1", "P1"]);
}

/// A track outside any album has no album genres, so a negative rule has
/// nothing to reject it on.
#[tokio::test]
async fn filter_playlist_items_only_album_genres_negative_operator_keeps_tracks_without_an_album() {
    let rule = Expression {
        only_album_genres: Some(true),
        ..genres("Pop", "NotEqual")
    };
    assert_eq!(filter_names(rule).await, ["E1", "L1"]);
}

/// The flag stands alone and wins over the other `Genres` flags.
#[rstest]
#[case(false, false)]
#[case(true, false)]
#[case(true, true)]
fn compile_rule_only_album_genres_reads_only_the_album_genres(
    #[case] include_parent: bool,
    #[case] only_parent: bool,
) {
    let expression = Expression {
        only_album_genres: Some(true),
        include_parent_genres: include_parent.then_some(true),
        only_parent_genres: only_parent.then_some(true),
        ..genres("Electronic", "Equal")
    };
    let rule =
        engine::compile_rule(&expression, "", &Arc::new(NameAffixes::default())).expect("compiles");
    let mut album_only = Operand::new("item");
    album_only.parent_album_genres = vec!["Electronic".to_owned()].into();
    assert!(rule.matches(&album_only).expect("evaluates"));
    let mut elsewhere = Operand::new("item");
    elsewhere.genres = vec!["Electronic".to_owned()];
    elsewhere.parent_genres = vec!["Electronic".to_owned(), "Pop".to_owned()].into();
    elsewhere.parent_album_genres = vec!["Pop".to_owned()].into();
    assert!(!rule.matches(&elsewhere).expect("evaluates"));
}

/// The two gates a parent-aware rule passes, or phase 1 evaluates it
/// against an operand without album genres: the expensive classification
/// and the walk's extraction group.
#[test]
fn only_album_genres_promotes_the_rule_and_requests_the_walk() {
    let plain = genres("Jazz", "Equal");
    let album_only = Expression {
        only_album_genres: Some(true),
        ..genres("Jazz", "Equal")
    };
    assert!(!is_parent_aware_list_expression(&plain));
    assert!(is_parent_aware_list_expression(&album_only));
    let wants_walk = |expression: &Expression| {
        FieldRequirements::analyze(&[block(vec![expression.clone()])], None, None)
            .required_groups
            .contains(ExtractionGroup::PARENT_GENRES)
    };
    assert!(!wants_walk(&plain));
    assert!(wants_walk(&album_only));
    let tags = Expression {
        only_album_genres: Some(true),
        ..Expression::new("Tags", "Equal", "Jazz")
    };
    assert!(!wants_walk(&tags));
    assert!(!is_parent_aware_list_expression(&tags));
}
