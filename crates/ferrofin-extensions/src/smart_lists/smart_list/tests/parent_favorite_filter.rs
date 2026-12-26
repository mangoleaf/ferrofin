// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `Core/ParentFavoriteFilterTests.cs`: the `IsFavorite` rule's "include
//! parent favorites" (a playlist of the tracks of favorite albums), from
//! extraction through the whole pipeline. `IsFavorite` is a cheap field, so
//! a parent-favorite rule that slipped into phase 1 would read an operand
//! without the ancestors' flags and match nothing; only the real two-phase
//! pipeline catches that. Every case is transliterated; upstream's check
//! that the ancestor cache stays empty without the group reads a private
//! cache and is left to the operand's empty map.

use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::UpdateUserItemDataDto;
use uuid::Uuid;

use super::{Fixture, block, playlist_dto};
use crate::smart_lists::factory::{ExtractionGroup, ExtractionOptions};
use crate::smart_lists::model::Expression;
use crate::smart_lists::operand::Operand;
use crate::smart_lists::smart_list::SmartList;

async fn favorite(fx: &Fixture, user: Uuid, item: Uuid, is_favorite: bool) {
    fx.h.play(
        user,
        item,
        UpdateUserItemDataDto {
            is_favorite: Some(is_favorite),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
}

async fn under(fx: &Fixture, kind: BaseItemKind, name: &str, parent: Option<Uuid>) -> Uuid {
    fx.item(kind, name, |r| {
        r.parent_id = parent.map(guid_to_db);
        r.is_folder = !matches!(kind, BaseItemKind::Audio);
    })
    .await
}

/// A track below an album below a top folder.
async fn track_on_album(fx: &Fixture, album_name: &str) -> (Uuid, Uuid, Uuid) {
    let top = under(fx, BaseItemKind::Folder, "music", None).await;
    let album = under(fx, BaseItemKind::MusicAlbum, album_name, Some(top)).await;
    let track = under(fx, BaseItemKind::Audio, "Track 1", Some(album)).await;
    (top, album, track)
}

async fn extract(fx: &Fixture, item: Uuid, groups: ExtractionGroup) -> Operand {
    let options = ExtractionOptions {
        required_groups: groups,
        additional_user_ids: vec![fx.other.simple().to_string()],
        ..ExtractionOptions::default()
    };
    fx.h.operand(item, fx.user, &options).await
}

// ---- The factory: the ancestors' favorite flag per user ----

/// The album is a favorite for one user only; the flag is resolved per
/// evaluated user, keyed in "N" format.
#[tokio::test]
async fn get_media_type_fills_parent_favorite_per_user_from_ancestor_user_data() {
    let fx = Fixture::new().await;
    let (_, album, track) = track_on_album(&fx, "Kind of Blue").await;
    favorite(&fx, fx.user, album, true).await;
    favorite(&fx, fx.other, album, false).await;
    let operand = extract(
        &fx,
        track,
        ExtractionGroup::USER_DATA | ExtractionGroup::PARENT_FAVORITE,
    )
    .await;
    let key = |user: Uuid| user.simple().to_string();
    assert!(operand.parent_is_favorite_by_user[&key(fx.user)]);
    assert!(!operand.parent_is_favorite_by_user[&key(fx.other)]);
    assert!(
        !operand
            .is_favorite_by_user
            .get(&key(fx.user))
            .copied()
            .unwrap_or(false)
    );
}

/// A favorite anywhere up the chain counts: here the top folder.
#[tokio::test]
async fn get_media_type_parent_favorite_finds_a_favorite_above_the_immediate_parent() {
    let fx = Fixture::new().await;
    let (top, _, track) = track_on_album(&fx, "A Love Supreme").await;
    favorite(&fx, fx.user, top, true).await;
    let operand = extract(
        &fx,
        track,
        ExtractionGroup::USER_DATA | ExtractionGroup::PARENT_FAVORITE,
    )
    .await;
    let flag = |user: Uuid| {
        operand
            .parent_is_favorite_by_user
            .get(&user.simple().to_string())
            .copied()
            .unwrap_or(false)
    };
    assert!(flag(fx.user));
    assert!(!flag(fx.other));
}

/// Without the group the walk does not run and the map stays empty.
#[tokio::test]
async fn get_media_type_without_parent_favorite_group_leaves_the_dictionary_empty() {
    let fx = Fixture::new().await;
    let (_, album, track) = track_on_album(&fx, "Blue Train").await;
    favorite(&fx, fx.user, album, true).await;
    let operand = extract(&fx, track, ExtractionGroup::USER_DATA).await;
    assert!(operand.parent_is_favorite_by_user.is_empty());
}

// ---- End to end ----

/// A1 and A2 on an album the user favorited, B1 and B2 on one they did
/// not, and B2 a favorite track itself.
struct Library {
    a1: Uuid,
    a2: Uuid,
    b1: Uuid,
    b2: Uuid,
}

impl Library {
    async fn build(fx: &Fixture) -> Self {
        let top = under(fx, BaseItemKind::Folder, "music", None).await;
        let favorite_album = under(fx, BaseItemKind::MusicAlbum, "Favorite Album", Some(top)).await;
        let other_album = under(fx, BaseItemKind::MusicAlbum, "Other Album", Some(top)).await;
        let a1 = under(fx, BaseItemKind::Audio, "A1", Some(favorite_album)).await;
        let a2 = under(fx, BaseItemKind::Audio, "A2", Some(favorite_album)).await;
        let b1 = under(fx, BaseItemKind::Audio, "B1", Some(other_album)).await;
        let b2 = under(fx, BaseItemKind::Audio, "B2", Some(other_album)).await;
        favorite(fx, fx.user, favorite_album, true).await;
        favorite(fx, fx.user, other_album, false).await;
        favorite(fx, fx.user, b2, true).await;
        Self { a1, a2, b1, b2 }
    }

    fn name(&self, id: Uuid) -> &'static str {
        match id {
            id if id == self.a1 => "A1",
            id if id == self.a2 => "A2",
            id if id == self.b1 => "B1",
            id if id == self.b2 => "B2",
            _ => "?",
        }
    }
}

async fn filter_names(rules: Vec<Expression>) -> Vec<&'static str> {
    let fx = Fixture::new().await;
    let library = Library::build(&fx).await;
    let mut list =
        SmartList::from_playlist(&playlist_dto(&["Audio"], vec![block(rules)])).expect("list");
    let pool = [library.a1, library.a2, library.b1, library.b2];
    let mut names: Vec<&str> = fx
        .filter(&mut list, &pool)
        .await
        .into_iter()
        .map(|id| library.name(id))
        .collect();
    names.sort_unstable();
    names
}

fn is_favorite(value: &str, include_parent: bool, only_parent: bool) -> Expression {
    Expression {
        include_parent_favorite: include_parent.then_some(true),
        only_parent_favorite: only_parent.then_some(true),
        ..Expression::new("IsFavorite", "Equal", value)
    }
}

#[tokio::test]
async fn filter_playlist_items_include_parent_favorite_matches_tracks_on_favorite_albums_and_own_favorites()
 {
    assert_eq!(
        filter_names(vec![is_favorite("true", true, false)]).await,
        ["A1", "A2", "B2"]
    );
}

#[tokio::test]
async fn filter_playlist_items_only_parent_favorite_matches_tracks_on_favorite_albums_only() {
    assert_eq!(
        filter_names(vec![is_favorite("true", true, true)]).await,
        ["A1", "A2"]
    );
}

/// "Is favorite = no" with parents ANDs: a track on a favorite album is out.
#[tokio::test]
async fn filter_playlist_items_include_parent_favorite_equal_false_excludes_tracks_on_favorite_albums()
 {
    assert_eq!(
        filter_names(vec![is_favorite("false", true, false)]).await,
        ["B1"]
    );
}

/// With a cheap rule in the set the list takes the phase 1 → phase 2 path.
#[tokio::test]
async fn filter_playlist_items_parent_favorite_with_a_cheap_rule_runs_through_both_phases() {
    assert_eq!(
        filter_names(vec![
            Expression::new("Name", "Contains", "2"),
            is_favorite("true", true, false),
        ])
        .await,
        ["A2", "B2"]
    );
}

#[tokio::test]
async fn filter_playlist_items_plain_is_favorite_ignores_album_favorites() {
    assert_eq!(
        filter_names(vec![is_favorite("true", false, false)]).await,
        ["B2"]
    );
}
