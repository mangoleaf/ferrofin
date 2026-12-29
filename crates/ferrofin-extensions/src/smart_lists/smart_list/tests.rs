// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The list pipeline's tests: the shared fixture, the construction from a
//! saved list, and one module per upstream test class
//! (`Jellyfin.Plugin.SmartLists.Tests/Core/*`).
//!
//! Upstream seeds `RefreshCache` dictionaries and stubs `ILibraryManager`;
//! here the items live in an in-memory database read through the real
//! catalog, the box sets and playlists in the factory tests' `TestCatalog`,
//! and visibility in its `FakeVisibility` (everything visible unless
//! hidden), so every list runs the real reads.

mod aggregate_user_scope;
mod album_only_genres;
mod alternate_version_matching;
mod container_matching;
mod group_into_collections;
mod parent_favorite_filter;
mod prefilter_exemption;
mod rule_group_tracking;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::smart_lists::CatalogContainer;
use uuid::Uuid;

use super::{EvaluationContext, SmartList, SmartListError};
use crate::smart_lists::factory::RefreshCache;
use crate::smart_lists::factory::tests::{Harness, container, row};
use crate::smart_lists::model::{
    Expression, ExpressionSet, OrderDto, SmartCollectionDto, SmartPlaylistDto, SortOption,
    SortOrder, UserPlaylistMapping,
};
use crate::smart_lists::orders::OrderKind;
use crate::smart_lists::prefilters::PrefilterContext;

/// A database, two users and the evaluation context over them.
pub(super) struct Fixture {
    pub(super) h: Harness,
    /// The list's user (`TestItems.User`).
    pub(super) user: Uuid,
    /// Another user (`TestItems.OtherUser`).
    pub(super) other: Uuid,
    pub(super) cx: EvaluationContext,
}

impl Fixture {
    pub(super) async fn new() -> Self {
        let h = Harness::new().await;
        let user = h.user("ana").await;
        let other = h.user("ben").await;
        let cx = EvaluationContext {
            services: h.services.clone(),
            prefilter: PrefilterContext::new(None),
            processing_batch_size: 0,
        };
        Self { h, user, other, cx }
    }

    /// Saves an item of `kind` named `name`, `edit` setting the rest.
    pub(super) async fn item(
        &self,
        kind: BaseItemKind,
        name: &str,
        edit: impl FnOnce(&mut BaseItemEntity),
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut entity = BaseItemEntity {
            sort_name: Some(name.to_owned()),
            ..row(id, kind, name)
        };
        edit(&mut entity);
        self.h.save(entity).await;
        id
    }

    /// A movie with `genres`.
    pub(super) async fn movie(&self, name: &str, genres: &[&str]) -> Uuid {
        self.item(BaseItemKind::Movie, name, |r| r.genres = genres_of(genres))
            .await
    }

    /// A box set with `genres` holding `members` (`AllCollections` plus
    /// `CollectionDirectChildren`).
    pub(super) async fn collection(&self, name: &str, genres: &[&str], members: &[Uuid]) -> Uuid {
        self.collection_tagged(name, genres, members, None).await
    }

    /// A box set a smart list generated, tagged with the list's key.
    pub(super) async fn collection_tagged(
        &self,
        name: &str,
        genres: &[&str],
        members: &[Uuid],
        smart_list_id: Option<&str>,
    ) -> Uuid {
        let id = self
            .item(BaseItemKind::BoxSet, name, |r| r.genres = genres_of(genres))
            .await;
        self.h
            .catalog
            .box_sets
            .lock()
            .expect("box sets")
            .push(CatalogContainer {
                id,
                smart_list_id: smart_list_id.map(str::to_owned),
                ..container(name, members)
            });
        id
    }

    /// A playlist holding `members` (`PlaylistChildItems`).
    pub(super) async fn playlist(&self, name: &str, members: &[Uuid]) -> Uuid {
        let id = self.item(BaseItemKind::Playlist, name, |_| {}).await;
        self.h
            .catalog
            .playlists
            .lock()
            .expect("playlists")
            .push(CatalogContainer {
                id,
                ..container(name, members)
            });
        id
    }

    /// A series with `count` episodes named `"{name} S01E0n"`, each below
    /// the series.
    pub(super) async fn series(&self, name: &str, count: i64) -> (Uuid, Vec<Uuid>) {
        let series = self.item(BaseItemKind::Series, name, |_| {}).await;
        let mut episodes = Vec::new();
        for n in 1..=count {
            let episode = self
                .episode_of(series, &format!("{name} S01E{n:02}"), &[])
                .await;
            episodes.push(episode);
        }
        (series, episodes)
    }

    /// An episode of `series` with `genres`.
    pub(super) async fn episode_of(&self, series: Uuid, name: &str, genres: &[&str]) -> Uuid {
        let episode = self
            .item(BaseItemKind::Episode, name, |r| {
                r.series_id = Some(guid_to_db(series));
                r.parent_id = Some(guid_to_db(series));
                r.parent_index_number = Some(1);
                r.genres = genres_of(genres);
            })
            .await;
        self.h.ancestors(episode, &[series]).await;
        episode
    }

    /// Evaluates `list` over `pool` for the list's user with a new cache.
    pub(super) async fn filter(&self, list: &mut SmartList, pool: &[Uuid]) -> Vec<Uuid> {
        let mut cache = RefreshCache::new();
        list.filter_playlist_items(pool, self.user, &mut cache, &self.cx, None)
            .await
            .expect("filter")
    }
}

pub(super) fn genres_of(genres: &[&str]) -> Option<String> {
    (!genres.is_empty()).then(|| genres.join("|"))
}

/// A rule group.
pub(super) fn block(rules: Vec<Expression>) -> ExpressionSet {
    ExpressionSet::of(rules)
}

/// `Genres Contains genre`, with the group's `MaxItems`.
pub(super) fn genre_block(genre: &str, max_items: Option<i32>) -> ExpressionSet {
    ExpressionSet {
        max_items,
        ..block(vec![Expression::new("Genres", "Contains", genre)])
    }
}

/// A smart playlist over `media_types` with `sets`.
pub(super) fn playlist_dto(media_types: &[&str], sets: Vec<ExpressionSet>) -> SmartPlaylistDto {
    let mut dto = SmartPlaylistDto::new("Test List");
    dto.common.id = Some(Uuid::new_v4().to_string());
    dto.common.media_types = media_types.iter().map(|t| (*t).to_owned()).collect();
    dto.common.expression_sets = Some(sets);
    dto
}

/// A smart collection over `media_types` with `sets`.
pub(super) fn collection_dto(media_types: &[&str], sets: Vec<ExpressionSet>) -> SmartCollectionDto {
    let mut dto = SmartCollectionDto::new("Test List");
    dto.common.id = Some(Uuid::new_v4().to_string());
    dto.common.media_types = media_types.iter().map(|t| (*t).to_owned()).collect();
    dto.common.expression_sets = Some(sets);
    dto
}

/// `Order = new OrderDto { Name = name }`.
pub(super) fn legacy_order(name: &str) -> OrderDto {
    OrderDto {
        name: Some(name.to_owned()),
        sort_options: None,
    }
}

pub(super) fn sorted(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort_unstable();
    ids
}

// ---- Construction (`InitializeFromDto`, `ResolveDefaultOrder`) ----

#[test]
fn a_list_without_an_id_is_refused() {
    let mut dto = SmartPlaylistDto::new("No id");
    dto.common.id = None;
    assert!(matches!(
        SmartList::from_playlist(&dto),
        Err(SmartListError::MissingId)
    ));
}

#[test]
fn the_default_order_resolves_to_name_ascending() {
    let list = SmartList::from_playlist(&playlist_dto(&["Movie"], vec![])).expect("list");
    assert_eq!(list.orders.len(), 1);
    assert_eq!(list.orders[0].kind, OrderKind::Name);
    assert!(!list.orders[0].descending);
    let options = list.sort_options.expect("sort options");
    assert_eq!(options[0].sort_by, "Name");
    assert_eq!(options[0].sort_order, SortOrder::Ascending);
}

#[test]
fn sort_options_become_orders_and_directionless_ones_keep_their_bare_name() {
    let mut dto = playlist_dto(&["Movie"], vec![]);
    let option = |sort_by: &str, sort_order| SortOption {
        sort_by: sort_by.to_owned(),
        sort_order,
        group_by_field: None,
        within_group_order: None,
        air_block_window_days: None,
    };
    dto.common.order = Some(OrderDto {
        name: None,
        sort_options: Some(vec![
            option("ProductionYear", SortOrder::Descending),
            option("Random", SortOrder::Ascending),
        ]),
    });
    let list = SmartList::from_playlist(&dto).expect("list");
    assert_eq!(list.orders[0].kind, OrderKind::ProductionYear);
    assert!(list.orders[0].descending);
    assert_eq!(list.orders[1].kind, OrderKind::Random);
    assert_eq!(list.sort_options.expect("kept").len(), 2);
}

#[test]
fn a_legacy_order_name_has_no_sort_options() {
    let mut dto = playlist_dto(&["Movie"], vec![]);
    dto.common.order = Some(legacy_order("ReleaseDate Descending"));
    let list = SmartList::from_playlist(&dto).expect("list");
    assert_eq!(list.orders[0].kind, OrderKind::ReleaseDate);
    assert!(list.sort_options.is_none());
}

#[test]
fn an_unported_order_stands_as_no_order_and_is_not_resolved_away() {
    let mut dto = playlist_dto(&["Movie"], vec![]);
    dto.common.order = Some(legacy_order("Rule Block Order Ascending"));
    let list = SmartList::from_playlist(&dto).expect("list");
    assert_eq!(list.orders[0].kind, OrderKind::NoOrder);
    assert_eq!(list.unported_orders(), ["Rule Block Order Ascending"]);
    assert!(
        list.needs_group_tracking(),
        "rule-block ordering tracks groups"
    );
}

#[test]
fn a_similar_to_list_resolves_its_default_order_to_similarity() {
    let dto = playlist_dto(
        &["Movie"],
        vec![block(vec![Expression::new("SimilarTo", "Equal", "Alien")])],
    );
    let list = SmartList::from_playlist(&dto).expect("list");
    assert_eq!(list.orders[0].kind, OrderKind::NoOrder);
    assert_eq!(list.unported_orders(), ["Similarity Descending"]);
    assert_eq!(list.sort_options.expect("options")[0].sort_by, "Similarity");
}

#[test]
fn the_collection_search_depth_is_the_first_collections_or_name_rules_clamped() {
    let deep = |member: &str, depth| Expression {
        collection_search_depth: Some(depth),
        ..Expression::new(member, "Equal", "x")
    };
    let list = |rules| {
        SmartList::from_playlist(&playlist_dto(&["Movie"], vec![block(rules)]))
            .expect("list")
            .collection_search_depth
    };
    assert_eq!(list(vec![deep("Tags", 3), deep("Collections", 12)]), 10);
    assert_eq!(list(vec![deep("Name", 2)]), 2);
    assert_eq!(list(vec![deep("Collections", -1)]), 0);
    assert_eq!(list(vec![]), 0);
}

#[test]
fn the_origin_holds_every_jellyfin_playlist_of_the_list() {
    let legacy = Uuid::new_v4();
    let per_user = Uuid::new_v4();
    let mut dto = playlist_dto(&["Movie"], vec![]);
    dto.jellyfin_playlist_id = Some(legacy.to_string());
    dto.user_playlists = Some(vec![
        UserPlaylistMapping {
            user_id: Uuid::new_v4().simple().to_string(),
            jellyfin_playlist_id: Some(per_user.simple().to_string()),
        },
        UserPlaylistMapping {
            user_id: Uuid::new_v4().simple().to_string(),
            jellyfin_playlist_id: Some(Uuid::nil().to_string()),
        },
    ]);
    let list = SmartList::from_playlist(&dto).expect("list");
    let holds = |id| {
        list.origin.matches(&CatalogContainer {
            id,
            ..container("x", &[])
        })
    };
    assert!(holds(legacy) && holds(per_user));
    assert!(!holds(Uuid::nil()));
    assert_eq!(list.file_name, format!("{}.json", list.id));
}
