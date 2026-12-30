//! [`FerrofinTvSeriesManager`] — the concrete [`TvSeriesManager`] (Next Up queue).
//!
//! Port of `Emby.Server.Implementations.TV.TVSeriesManager` (v12). It computes a
//! user's "Next Up" episode list by delegating the per-series next-up algorithm
//! to the [`NextUpService`], deciding
//! each series' pick with `DetermineNextEpisode` (the specials merge and the
//! resumable rule), ordering the picks by the last watched episode's play date,
//! paginating with the same `start_index`/`limit`/`enable_total_record_count`
//! semantics as C# `GetResult`, and only then reading the page's episode rows
//! and projecting them to [`BaseItemDto`]
//! through the injected [`DtoService`]. C#
//! materialises every pick before it pages; here a pick outside the page, an
//! episode or a special, is decided, ordered and counted from the batch's facts
//! and never loaded.
//!
//! Port rules applied:
//! - The two C# `GetNextUp` overloads collapse to the single trait method
//!   [`TvSeriesManager::get_next_up`]; the explicit `BaseItem[] parentsFolders`
//!   overload is folded into the query's [`NextUpQuery::parent_id`].
//! - The C# `query.User` domain object is the row the caller passes
//!   ([`NextUpQuery::known_user`]), or else resolved from
//!   [`NextUpQuery::user_id`] through the injected
//!   [`UserManager`]; the
//!   [`UserEntity`] then rides the
//!   [`InternalItemsQuery`] the way C# builds `new InternalItemsQuery(user)`.
//! - The un-ported `Series`/`Episode` domain tree is not reconstructed: the
//!   presentation key for a `series_id` is read straight off the persisted row
//!   (`PresentationUniqueKey ?? Id`, matching
//!   `Series.GetPresentationUniqueKey()`), and the `IUserDataManager` reads
//!   `DetermineNextEpisode` / `GetMostRecentlyPlayedVersion` make per episode
//!   are answered from the batch result's
//!   [`user_data`](ferrofin_traits::persistence::NextUpEpisodeBatchResult::user_data),
//!   which the service fills from the same projection that picked the episodes.
//! - `DisplaySpecialsWithinSeasons` is read from the injected
//!   [`ServerConfigurationManager`],
//!   as in C#.
//! - Synchronous C# methods become `async fn -> Result<_, ServiceError>` (the
//!   impl paginates the database via its injected repositories).
//! - `GetPreferredVersion` — continuing in the alternate version the user has
//!   been watching, matched by media-source name — never moves a pick (the
//!   order comes from the last watched episode), so it runs on the page's
//!   picks only, in `page_rows`, and only for those whose last watched episode
//!   was played as an alternate version
//!   ([`NextUpEpisodeUserData::played_versions`]).
//!
//! [`NextUpEpisodeUserData::played_versions`]: ferrofin_traits::persistence::NextUpEpisodeUserData::played_versions

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::{BaseItemEntity, presentation_key};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::BaseItemDto;
use ferrofin_model::entities_media::{AiredEpisodeOrder as AiredOrder, airs_numbers};
use ferrofin_model::querying::QueryResult;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, UserManager};
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::persistence::{NextUpEpisode, NextUpEpisodeBatchResult, NextUpService};
use ferrofin_traits::tv::{NextUpQuery, TvSeriesManager};
use ferrofin_util::stable_sort::stable_sort_by;

use crate::item_type_lookup::kind_from_type_name;
use crate::kinds;

/// The concrete TV-series (Next Up) manager.
///
/// Holds its collaborating managers behind `Arc<dyn _>` so they can be injected
/// at the composition root; this crate depends only on the traits.
#[derive(Clone)]
pub struct FerrofinTvSeriesManager {
    user_manager: Arc<dyn UserManager>,
    library_manager: Arc<dyn LibraryManager>,
    next_up_service: Arc<dyn NextUpService>,
    dto_service: Arc<dyn DtoService>,
    configuration_manager: Arc<dyn ServerConfigurationManager>,
}

impl std::fmt::Debug for FerrofinTvSeriesManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinTvSeriesManager")
            .finish_non_exhaustive()
    }
}

/// A series' pick, an episode or a special of its batch result, whose full row
/// is read once the page is known, with its last watched episode's id and
/// played versions when those are alternates ([`played_alternates`]).
type Pick<'a> = (&'a NextUpEpisode, Option<(uuid::Uuid, &'a [uuid::Uuid])>);

/// A [`Pick`] and the date it is ordered by: C#'s
/// `(DateTime LastWatchedDate, Episode Episode)` tuple.
type DatedPick<'a> = (DateTime<Utc>, Pick<'a>);

impl FerrofinTvSeriesManager {
    /// Creates a TV-series manager from its injected collaborators.
    #[must_use]
    pub fn new(
        user_manager: Arc<dyn UserManager>,
        library_manager: Arc<dyn LibraryManager>,
        next_up_service: Arc<dyn NextUpService>,
        dto_service: Arc<dyn DtoService>,
        configuration_manager: Arc<dyn ServerConfigurationManager>,
    ) -> Self {
        Self {
            user_manager,
            library_manager,
            next_up_service,
            dto_service,
            configuration_manager,
        }
    }

    /// The keys statement's query for `user`, scoped to the parents the
    /// next-up scan covers, or `None` when there are none.
    ///
    /// When `parent_id` is set, that single parent is the scope (the C#
    /// `parents = [parent]` branch); the nil id is `InvalidInput`, as
    /// `GetItemById(Guid.Empty)` throws `ArgumentException`. A box set or a
    /// playlist is the query's `descendant_of_id`, which the service scopes by
    /// what it links when it links anything (`SetTopParentIdsOrAncestors`'
    /// linked arm, gl-36); any other parent is its `top_parent_ids`.
    /// Otherwise the scope is the user's library folders:
    /// `GetUserRootFolder().GetChildren(user, true)` — the user root's
    /// children the user may see — kept to `Folder`s and minus the views the
    /// user excluded from "latest" (`PreferenceKind.LatestItemExcludes`).
    ///
    /// These are the 3–7 library rows, never the library's folders at large:
    /// the keys statement's `TopParentId IN (…)` is evaluated per candidate
    /// row, and asking for every folder (seasons, albums, artists — 1,975 on
    /// the bench fixture) against a `CROSS JOIN` shape without today's `+`
    /// made that 10 M index probes and a 1.4 s home screen. The service maps each
    /// collection folder to its physical folders, and a view (a grouped view
    /// an explicit `parentId` names) to the libraries behind it, as
    /// `LibraryManager.GetNextUpSeriesKeys` does.
    async fn keys_scope(
        &self,
        parent_id: Option<uuid::Uuid>,
        user: &UserEntity,
    ) -> Result<Option<InternalItemsQuery>, ServiceError> {
        let mut scope = InternalItemsQuery {
            user: Some(Arc::new(user.clone())),
            ..InternalItemsQuery::default()
        };
        if let Some(parent) = parent_id {
            // `GetItemById(Guid.Empty)` throws `ArgumentException`: a 400.
            if parent.is_nil() {
                return Err(ServiceError::invalid_input("Guid can't be empty"));
            }
            // Only scope to it if it actually exists (C# `parent is not null`).
            let Some(row) = self.library_manager.get_item_by_id(parent).await? else {
                return Ok(None);
            };
            if matches!(
                kind_from_type_name(&row.type_),
                Some(BaseItemKind::BoxSet | BaseItemKind::Playlist)
            ) {
                scope.descendant_of_id = Some(parent);
            } else {
                scope.top_parent_ids = vec![parent];
            }
            return Ok(Some(scope));
        }

        // `user_root_children` is the repository's `GetChildren(user, true)`
        // branch: the user root's own rows plus the aggregate's virtual
        // children, filtered by the user's blocked-/enabled-folders. It needs
        // the repository's root ids, which the server always injects
        // (`with_root_ids`). On a repository built without them the branch is
        // inert and the query is scoped to the user's libraries instead — no
        // view row is *under* a library, so with the type list below that
        // answers no parents and Next Up is empty, rather than every folder
        // in the library.
        let query = InternalItemsQuery {
            user: Some(Arc::new(user.clone())),
            user_root_children: true,
            include_item_types: vec![
                BaseItemKind::CollectionFolder,
                BaseItemKind::UserView,
                BaseItemKind::PlaylistsFolder,
                BaseItemKind::ManualPlaylistsFolder,
            ],
            ..InternalItemsQuery::default()
        };
        let children = self.library_manager.query_items(&query).await?.items;

        // `user.GetPreferenceValues<Guid>(PreferenceKind.LatestItemExcludes)`.
        let excludes = self
            .user_manager
            .get_user_dto(user, None)
            .await?
            .configuration
            .map_or_default(|c| c.latest_items_excludes);

        scope.top_parent_ids = children
            .iter()
            .filter(|row| kind_from_type_name(&row.type_).is_some_and(kinds::is_folder))
            .filter_map(|row| uuid::Uuid::parse_str(&row.id).ok())
            .filter(|id| !excludes.contains(id))
            .collect();
        Ok((!scope.top_parent_ids.is_empty()).then_some(scope))
    }

    /// Runs the batched next-up algorithm for a set of series keys and pages
    /// its picks, ordered by their last-watched date, newest first.
    ///
    /// Port of `GetNextUpBatched`: it asks the [`NextUpService`] for each
    /// series' batch result, decides the pick with [`determine_next_episode`]
    /// (and, when rewatching is enabled, the "next played" pick), dates each
    /// pick by the last watched episode's most recent play date
    /// (`GetMostRecentlyPlayedVersion`), sorts the whole list by that date,
    /// and hands it to [`Self::to_result`], which applies `GetPreferredVersion`
    /// to the page.
    async fn next_up_batched(
        &self,
        request: &NextUpQuery,
        user: &UserEntity,
        series_keys: &[String],
        dto_options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        if series_keys.is_empty() {
            return self.to_result(Vec::new(), request, user, dto_options).await;
        }

        let include_specials = self
            .configuration_manager
            .configuration()
            .await?
            .display_specials_within_seasons;
        let include_rewatching = request.enable_rewatching;

        let query = InternalItemsQuery {
            user: Some(Arc::new(user.clone())),
            // The trait hands in `&DtoOptions`: one copy here, as before; the
            // query's own clones then share it.
            dto_options: Arc::new(dto_options.clone()),
            ..InternalItemsQuery::default()
        };

        let batch = self
            .next_up_service
            .get_next_up_episodes_batch(&query, series_keys, include_specials, include_rewatching)
            .await?;

        // Appended in series-key order (last-played-date descending from
        // `get_next_up_series_keys`), the fresh next-up before the rewatching
        // pick, exactly as the C# `nextUpList` is built.
        let mut next_up_list: Vec<DatedPick> = Vec::new();
        for key in series_keys {
            let Some(result) = batch.get(key) else {
                continue;
            };
            if let Some(next) =
                determine_next_episode(result, include_specials, request.enable_resumable, false)
            {
                next_up_list.push((
                    last_watched_date(result, false),
                    (next, played_alternates(result, false)),
                ));
            }
            if include_rewatching
                && let Some(next_played) =
                    determine_next_episode(result, include_specials, false, true)
            {
                next_up_list.push((
                    last_watched_date(result, true),
                    (next_played, played_alternates(result, true)),
                ));
            }
        }

        // `OrderByDescending` is stable, so ties keep the series-key order.
        next_up_list.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
        let picks = next_up_list.into_iter().map(|(_, pick)| pick).collect();
        self.to_result(picks, request, user, dto_options).await
    }

    /// Paginates the ordered picks into a DTO query result.
    ///
    /// Port of the static `GetResult`: the total is the pick count when
    /// `enable_total_record_count`, else `0` — never the page length — then
    /// `start_index`/`limit` are applied. Only the picks that survive those
    /// are materialised ([`Self::page_rows`]).
    async fn to_result(
        &self,
        picks: Vec<Pick<'_>>,
        request: &NextUpQuery,
        user: &UserEntity,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        let total_count = if request.enable_total_record_count {
            i32::try_from(picks.len()).unwrap_or(i32::MAX)
        } else {
            0
        };

        let start = request
            .start_index
            .and_then(|s| usize::try_from(s).ok())
            .unwrap_or(0);
        let mut page: Vec<Pick<'_>> = picks.into_iter().skip(start).collect();
        if let Some(limit) = request.limit
            && limit > 0
        {
            page.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }

        let rows = self.page_rows(&page).await?;
        let dtos = self
            .dto_service
            .get_base_item_dtos(&rows, options, Some(user), None, true)
            .await?;

        Ok(QueryResult::new(
            request.start_index,
            Some(total_count),
            dtos,
        ))
    }

    /// The full rows of a page's picks, in page order: one read of its
    /// episodes' and specials' rows, each moved out of the answer, where both
    /// of a series' picks can be the same one.
    ///
    /// A pick whose last watched episode was played as an alternate version
    /// is first swapped for its version of the same name
    /// ([`NextUpService::get_preferred_versions`], `GetPreferredVersion`).
    ///
    /// An episode or special deleted since the batch has no row: it drops out
    /// of the page, and the total, taken from the picks, still counts it.
    async fn page_rows(&self, page: &[Pick<'_>]) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut ids: Vec<Option<uuid::Uuid>> = page
            .iter()
            .map(|(pick, _)| uuid::Uuid::parse_str(&pick.id).ok())
            .collect();
        let asks: Vec<(usize, _)> = page
            .iter()
            .zip(&ids)
            .enumerate()
            .filter_map(|(at, ((_, played), id))| {
                let (last, versions) = (*played)?;
                Some((at, ((*id)?, last, versions)))
            })
            .collect();
        if !asks.is_empty() {
            let picks: Vec<_> = asks.iter().map(|(_, ask)| *ask).collect();
            let preferred = self.next_up_service.get_preferred_versions(&picks).await?;
            for ((at, _), version) in asks.iter().zip(preferred) {
                if version.is_some() {
                    ids[*at] = version;
                }
            }
        }

        let mut refs: HashMap<uuid::Uuid, usize> = HashMap::new();
        for id in ids.iter().flatten() {
            *refs.entry(*id).or_insert(0) += 1;
        }
        let wanted: Vec<uuid::Uuid> = refs.keys().copied().collect();
        let mut rows = if wanted.is_empty() {
            HashMap::new()
        } else {
            self.next_up_service
                .get_next_up_episode_rows(&wanted)
                .await?
        };

        Ok(ids
            .into_iter()
            .filter_map(|id| take_row(&mut rows, &mut refs, id?))
            .collect())
    }
}

/// Moves the row for `id` out of `rows`, cloning only while the page still
/// shows it again (a series key the caller repeated repeats its picks).
fn take_row(
    rows: &mut HashMap<uuid::Uuid, BaseItemEntity>,
    refs: &mut HashMap<uuid::Uuid, usize>,
    id: uuid::Uuid,
) -> Option<BaseItemEntity> {
    match refs.get_mut(&id) {
        Some(remaining) if *remaining > 1 => {
            *remaining -= 1;
            rows.get(&id).cloned()
        }
        _ => {
            refs.remove(&id);
            rows.remove(&id)
        }
    }
}

/// Port of `TVSeriesManager.DetermineNextEpisode`: the series' pick, after the
/// specials merge and the resumable rule.
///
/// With `include_played` the rewatching pair (`NextPlayedForRewatching` /
/// `LastWatchedForRewatching`) is decided instead of the fresh pair. When
/// specials are shown within seasons and the series has any, the specials
/// that air at a known position, the last watched episode and the pick are
/// sorted in aired order and the pick becomes the first row after the last
/// watched one (skipping played rows unless `include_played`). Then, unless
/// `include_resumable`, a pick with resume progress on any of its versions is
/// dropped.
fn determine_next_episode(
    result: &NextUpEpisodeBatchResult,
    include_specials: bool,
    include_resumable: bool,
    include_played: bool,
) -> Option<&NextUpEpisode> {
    let (mut next, last_watched) = if include_played {
        (
            result.next_played_for_rewatching.as_ref(),
            result.last_watched_for_rewatching.as_ref(),
        )
    } else {
        (result.next_up.as_ref(), result.last_watched.as_ref())
    };

    if include_specials && !result.specials.is_empty() {
        let mut considered: Vec<(AiredOrder, &NextUpEpisode)> = result
            .specials
            .iter()
            .map(|special| (episode_aired_order(special), special))
            .filter(|(order, _)| {
                order.airs_before_season.is_some() || order.airs_after_season.is_some()
            })
            .collect();
        considered.extend(
            last_watched
                .into_iter()
                .chain(next)
                .map(|episode| (episode_aired_order(episode), episode)),
        );

        if !considered.is_empty() {
            // `LibraryManager.Sort(…, AiredEpisodeOrder, Ascending)` — LINQ's
            // `OrderBy`: stable, and tolerant of the comparer not being a
            // total order (an unnumbered episode compares equal to a special
            // that airs before an episode of its season while ordering
            // strictly against its numbered siblings). `slice::sort_by` may
            // panic on such a comparator since Rust 1.81.
            stable_sort_by(&mut considered, |a, b| a.0.compare(&b.0));
            let mut sorted: Box<dyn Iterator<Item = &NextUpEpisode>> =
                Box::new(considered.into_iter().map(|(_, pick)| pick));
            if let Some(last) = last_watched {
                sorted = Box::new(sorted.skip_while(|pick| pick.id != last.id).skip(1));
            }
            if !include_played {
                sorted =
                    Box::new(sorted.filter(|pick| {
                        !result.user_data.get(&pick.id).is_some_and(|ud| ud.played)
                    }));
            }
            next = sorted.next();
        }
    }

    let next = next?;
    if !include_resumable
        && result
            .user_data
            .get(&next.id)
            .is_some_and(|ud| ud.playback_position_ticks > 0)
    {
        // The resume progress may live on an alternate version — the
        // service's facts already span `GetAllVersions()`.
        return None;
    }
    Some(next)
}

/// The last watched episode's id and its versions played last, when those are
/// alternates: the one case in which `GetPreferredVersion` looks for another
/// version of the pick.
fn played_alternates(
    result: &NextUpEpisodeBatchResult,
    rewatching: bool,
) -> Option<(uuid::Uuid, &[uuid::Uuid])> {
    let last = if rewatching {
        result.last_watched_for_rewatching.as_ref()
    } else {
        result.last_watched.as_ref()
    }?;
    let versions = &result.user_data.get(&last.id)?.played_versions;
    if versions.is_empty() {
        return None;
    }
    Some((uuid::Uuid::parse_str(&last.id).ok()?, versions))
}

/// The date a pick is ordered by — `GetNextUpBatched`'s `lastWatchedDate`:
/// `DateTime.MinValue` when the series has no last watched episode, else the
/// most recently played version's `LastPlayedDate`, or `MinValue + 1 day` when
/// no version carries a date (a series that *was* watched sorts above one that
/// was not).
fn last_watched_date(result: &NextUpEpisodeBatchResult, rewatching: bool) -> DateTime<Utc> {
    let last_watched = if rewatching {
        result.last_watched_for_rewatching.as_ref()
    } else {
        result.last_watched.as_ref()
    };
    let min = ferrofin_model::json::datetime::dotnet_min();
    let Some(last) = last_watched else {
        return min;
    };
    result
        .user_data
        .get(&last.id)
        .and_then(|ud| ud.last_played_date)
        .unwrap_or_else(|| min + chrono::Duration::days(1))
}

/// Read source aired-order fields once per entity. Only a special's `Airs*`
/// numbers are read: [`AiredOrder::compare`] reads them for specials only.
pub(crate) fn aired_order(episode: &BaseItemEntity) -> AiredOrder {
    let mut order = AiredOrder {
        season: episode.parent_index_number,
        episode: episode.index_number,
        premiere: episode.premiere_date,
        airs_before_season: None,
        airs_after_season: None,
        airs_before_episode: None,
    };
    if episode.parent_index_number == Some(0) {
        [
            order.airs_before_season,
            order.airs_after_season,
            order.airs_before_episode,
        ] = airs_numbers(episode.data.as_deref());
    }
    order
}

/// A batch episode's operand for the aired-order sort. Only a special carries
/// `Airs*` numbers.
fn episode_aired_order(episode: &NextUpEpisode) -> AiredOrder {
    AiredOrder {
        season: episode.parent_index_number,
        episode: episode.index_number,
        premiere: episode.premiere_date,
        airs_before_season: episode.airs_before_season_number,
        airs_after_season: episode.airs_after_season_number,
        airs_before_episode: episode.airs_before_episode_number,
    }
}

#[async_trait]
impl TvSeriesManager for FerrofinTvSeriesManager {
    async fn get_next_up(
        &self,
        query: &NextUpQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        // The caller's row when it read one (the request's own user, as its
        // authorization resolved it): upstream's query carries the `User`.
        let read;
        let user: &UserEntity = if let Some(user) = query.known_user() {
            user
        } else {
            read = self
                .user_manager
                .get_user_by_id(query.user_id)
                .await?
                .ok_or_else(|| ServiceError::not_found(format!("user {}", query.user_id)))?;
            &read
        };

        // Single-series path: resolve its presentation key and batch just it.
        // (`GetItemById(SeriesId) is Series` — when the id does not resolve to
        // a series, C# leaves presentationUniqueKey null and falls through to
        // the parent scan below.)
        if let Some(series_id) = query.series_id
            && let Some(series) = self.library_manager.get_item_by_id(series_id).await?
            && kind_from_type_name(&series.type_) == Some(BaseItemKind::Series)
        {
            let key = presentation_key(&series).to_owned();
            return self.next_up_batched(query, user, &[key], options).await;
        }

        // Library-wide path: find eligible series keys under the scoped parents.
        let Some(keys_query) = self.keys_scope(query.parent_id, user).await? else {
            return Ok(QueryResult::new(query.start_index, Some(0), Vec::new()));
        };

        let cutoff = query
            .next_up_date_cutoff
            .unwrap_or_else(ferrofin_model::json::datetime::dotnet_min);

        // No limit: C# only limits the keys (`limit + 10`) on the single-series
        // overload, which never reaches this statement. Capping the keys here
        // capped the *series* considered before the picks were decided, and
        // the resumable/specials rules can drop any of them — 12 items where
        // v12 answers 16.
        let series_keys = self
            .next_up_service
            .get_next_up_series_keys(&keys_query, cutoff)
            .await?;

        self.next_up_batched(query, user, &series_keys, options)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::dto::BaseItemDto;
    use rstest::rstest;
    use uuid::Uuid;

    use ferrofin_traits::configuration::ServerConfigurationManager;
    use ferrofin_traits::dto::DtoService;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::library::{LibraryManager, UserManager};
    use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
    use ferrofin_traits::persistence::{
        NextUpEpisode, NextUpEpisodeBatchResult, NextUpEpisodeUserData, NextUpService,
    };
    use ferrofin_traits::tv::{NextUpQuery, TvSeriesManager};

    use crate::item_type_lookup::stored_type_name;
    use crate::next_up_service::FerrofinNextUpService;
    use crate::test_support::{
        fetch_item, save_item, seed_episode, seed_user, seed_user_data, test_db,
    };

    use super::{AiredOrder, FerrofinTvSeriesManager, aired_order, determine_next_episode};

    // ── Minimal fakes for the injected collaborators ──
    //
    // `UserEntity` has no `Default`, so the fixtures seed a throwaway in-memory
    // `ferrofin-db` user and read it back; every item row is built in memory.

    /// Parses an RFC3339 timestamp.
    fn ts(s: &str) -> DateTime<Utc> {
        s.parse().expect("valid timestamp")
    }

    /// The stored `Type` name of a kind.
    fn type_name(kind: BaseItemKind) -> String {
        stored_type_name(kind).unwrap_or_default().to_owned()
    }

    /// An in-memory `Episode` row at `(season, episode)`.
    fn episode_row(id: Uuid, season: i64, index: i64) -> BaseItemEntity {
        BaseItemEntity {
            id: guid_to_db(id),
            type_: type_name(BaseItemKind::Episode),
            parent_index_number: Some(season),
            index_number: Some(index),
            ..BaseItemEntity::default()
        }
    }

    /// The batch's view of an episode at `(season, episode)`.
    fn episode(id: Uuid, season: i64, index: i64) -> NextUpEpisode {
        NextUpEpisode {
            id: guid_to_db(id),
            parent_index_number: Some(season),
            index_number: Some(index),
            ..NextUpEpisode::default()
        }
    }

    /// An in-memory row of any kind.
    fn item(id: Uuid, kind: BaseItemKind) -> BaseItemEntity {
        BaseItemEntity {
            id: guid_to_db(id),
            type_: type_name(kind),
            ..BaseItemEntity::default()
        }
    }

    /// A batch result whose next-up is `next`, last watched `last` (with the
    /// given play date), and which carries the given user-data facts.
    fn batch_result(
        last: Option<(NextUpEpisode, Option<DateTime<Utc>>)>,
        next: Option<NextUpEpisode>,
    ) -> NextUpEpisodeBatchResult {
        let mut result = NextUpEpisodeBatchResult::default();
        if let Some((row, date)) = last {
            result.user_data.insert(
                row.id.clone(),
                NextUpEpisodeUserData {
                    played: true,
                    playback_position_ticks: 0,
                    last_played_date: date,
                    ..NextUpEpisodeUserData::default()
                },
            );
            result.last_watched = Some(row);
        }
        if let Some(row) = next {
            result
                .user_data
                .insert(row.id.clone(), NextUpEpisodeUserData::default());
            result.next_up = Some(row);
        }
        result
    }

    struct FakeUserManager {
        user: UserEntity,
        latest_item_excludes: Vec<Uuid>,
    }
    #[async_trait]
    impl UserManager for FakeUserManager {
        async fn get_users(&self) -> Result<Vec<UserEntity>, ServiceError> {
            Ok(vec![self.user.clone()])
        }
        async fn initialize(&self) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_user_by_id(&self, id: Uuid) -> Result<Option<UserEntity>, ServiceError> {
            Ok((self.user.id == guid_to_db(id)).then(|| self.user.clone()))
        }
        async fn get_first_user(&self) -> Result<Option<UserEntity>, ServiceError> {
            Ok(Some(self.user.clone()))
        }
        async fn get_user_by_name(&self, _name: &str) -> Result<Option<UserEntity>, ServiceError> {
            Ok(Some(self.user.clone()))
        }
        async fn rename_user(
            &self,
            _id: Uuid,
            _old_name: &str,
            _new_name: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn update_user(&self, _user: &UserEntity) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn create_user(&self, _name: &str) -> Result<UserEntity, ServiceError> {
            Ok(self.user.clone())
        }
        async fn delete_user(&self, _user_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn reset_password(&self, _user_id: Uuid) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn change_password(
            &self,
            _user_id: Uuid,
            _new_password: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn authenticate_user(
            &self,
            _username: &str,
            _password: &str,
            _remote_endpoint: &str,
            _is_user_session: bool,
        ) -> Result<Option<UserEntity>, ServiceError> {
            Ok(Some(self.user.clone()))
        }
        async fn ensure_sign_in_allowed(
            &self,
            _user: &UserEntity,
            _remote_endpoint: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_authentication_providers(
            &self,
        ) -> Result<Vec<ferrofin_model::dto::NameIdPair>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_password_reset_providers(
            &self,
        ) -> Result<Vec<ferrofin_model::dto::NameIdPair>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_user_dto(
            &self,
            user: &UserEntity,
            server_id: Option<String>,
        ) -> Result<ferrofin_model::dto::UserDto, ServiceError> {
            Ok(ferrofin_model::dto::UserDto {
                id: Uuid::parse_str(&user.id).unwrap_or_else(|_| Uuid::nil()),
                name: Some(user.username.clone()),
                server_id,
                configuration: Some(ferrofin_model::configuration::UserConfiguration {
                    latest_items_excludes: self.latest_item_excludes.clone(),
                    ..ferrofin_model::configuration::UserConfiguration::default()
                }),
                ..ferrofin_model::dto::UserDto::default()
            })
        }
        async fn update_configuration(
            &self,
            _user_id: Uuid,
            _config: &ferrofin_model::configuration::UserConfiguration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn update_policy(
            &self,
            _user_id: Uuid,
            _policy: &ferrofin_model::users::UserPolicy,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn clear_profile_image(&self, _user: &UserEntity) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// The library: items by id, and the rows `GetUserRootFolder()
    /// .GetChildren(user, true)` answers with.
    struct FakeLibraryManager {
        items: HashMap<Uuid, BaseItemEntity>,
        root_children: Vec<BaseItemEntity>,
    }
    #[async_trait]
    impl LibraryManager for FakeLibraryManager {
        async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
            Ok(self.items.get(&id).cloned())
        }
        async fn get_item_images(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            Ok(vec![])
        }
        async fn query_items(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            assert!(
                query.user_root_children && query.user.is_some(),
                "the parents must come from the user root's children, for the user"
            );
            Ok(ferrofin_model::querying::QueryResult::from_items(
                self.root_children.clone(),
            ))
        }
        async fn get_item_ids(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unreachable!("the next-up scope is the root children, never an id scan")
        }
        async fn get_item_list(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(self.root_children.clone())
        }
        async fn get_latest_item_list(
            &self,
            _query: &InternalItemsQuery,
            _collection_type: ferrofin_model::data::CollectionType,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn update_items(
            &self,
            _items: &[BaseItemEntity],
            _parent_id: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn delete_item(
            &self,
            _id: Uuid,
            _options: &ferrofin_traits::options::DeleteOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_people(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_people_names(
            &self,
            _query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_count(&self, _query: &InternalItemsQuery) -> Result<i32, ServiceError> {
            Ok(0)
        }
        async fn get_item_counts(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            Ok(ferrofin_model::dto::ItemCounts::default())
        }
        async fn get_genres(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_studios(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_artists(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_music_genres(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_album_artists(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_query_filters_legacy(
            &self,
            _query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
            Ok(ferrofin_model::querying::QueryFiltersLegacy::default())
        }
        async fn get_media_stream_languages(
            &self,
            _stream_type: ferrofin_model::entities::MediaStreamType,
            _query: &InternalItemsQuery,
        ) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
        }
        async fn queue_library_scan(&self) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A `get_preferred_versions` pick: the episode, the last watched one, and its
    /// versions played last.
    type PreferredAsk = (Uuid, Uuid, Vec<Uuid>);

    /// A next-up service that answers with canned keys and batch results and
    /// records the keys query and the row reads it was handed.
    struct FakeNextUpService {
        keys: Vec<String>,
        batch: HashMap<String, NextUpEpisodeBatchResult>,
        keys_query: Mutex<Option<InternalItemsQuery>>,
        row_reads: Mutex<Vec<Vec<Uuid>>>,
        /// Episodes with no row left, as if deleted since the batch.
        deleted: Vec<Uuid>,
        /// The version `get_preferred_versions` names for a pick.
        preferred: HashMap<Uuid, Uuid>,
        /// Every `get_preferred_versions` call's picks.
        preferred_asks: Mutex<Vec<Vec<PreferredAsk>>>,
    }
    impl FakeNextUpService {
        fn new(keys: Vec<String>, batch: HashMap<String, NextUpEpisodeBatchResult>) -> Self {
            Self {
                keys,
                batch,
                keys_query: Mutex::new(None),
                row_reads: Mutex::new(Vec::new()),
                deleted: Vec::new(),
                preferred: HashMap::new(),
                preferred_asks: Mutex::new(Vec::new()),
            }
        }

        /// The ids of every row read so far, each read sorted.
        fn row_reads(&self) -> Vec<Vec<Uuid>> {
            self.row_reads.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl NextUpService for FakeNextUpService {
        async fn get_next_up_series_keys(
            &self,
            filter: &InternalItemsQuery,
            _date_cutoff: chrono::DateTime<chrono::Utc>,
        ) -> Result<Vec<String>, ServiceError> {
            *self.keys_query.lock().unwrap() = Some(filter.clone());
            Ok(self.keys.clone())
        }
        async fn get_next_up_episodes_batch(
            &self,
            _filter: &InternalItemsQuery,
            _series_keys: &[String],
            _include_specials: bool,
            _include_watched_for_rewatching: bool,
        ) -> Result<HashMap<String, NextUpEpisodeBatchResult>, ServiceError> {
            Ok(self.batch.clone())
        }
        async fn get_next_up_episode_rows(
            &self,
            ids: &[Uuid],
        ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
            let mut read = ids.to_vec();
            read.sort_unstable();
            self.row_reads.lock().unwrap().push(read);
            Ok(ids
                .iter()
                .filter(|id| !self.deleted.contains(id))
                .map(|id| (*id, episode_row(*id, 1, 1)))
                .collect())
        }
        async fn get_preferred_versions(
            &self,
            picks: &[(Uuid, Uuid, &[Uuid])],
        ) -> Result<Vec<Option<Uuid>>, ServiceError> {
            let asks = picks
                .iter()
                .map(|(next, last, played)| (*next, *last, played.to_vec()))
                .collect();
            self.preferred_asks.lock().unwrap().push(asks);
            Ok(picks
                .iter()
                .map(|(next, _, _)| self.preferred.get(next).copied())
                .collect())
        }
    }

    struct FakeDtoService;
    #[async_trait]
    impl DtoService for FakeDtoService {
        async fn get_base_item_dto(
            &self,
            item: &BaseItemEntity,
            _options: &DtoOptions,
            _user: Option<&UserEntity>,
            _owner_id: Option<Uuid>,
        ) -> Result<BaseItemDto, ServiceError> {
            Ok(BaseItemDto {
                id: Uuid::parse_str(&item.id).unwrap_or_default(),
                ..BaseItemDto::default()
            })
        }
        async fn get_base_item_dtos(
            &self,
            items: &[BaseItemEntity],
            _options: &DtoOptions,
            _user: Option<&UserEntity>,
            _owner_id: Option<Uuid>,
            _skip_visibility_check: bool,
        ) -> Result<Vec<BaseItemDto>, ServiceError> {
            Ok(items
                .iter()
                .map(|i| BaseItemDto {
                    id: Uuid::parse_str(&i.id).unwrap_or_default(),
                    ..BaseItemDto::default()
                })
                .collect())
        }
    }

    struct FakeConfigManager {
        include_specials: bool,
    }
    #[async_trait]
    impl ServerConfigurationManager for FakeConfigManager {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("application_paths not used in next-up tests")
        }
        async fn configuration(
            &self,
        ) -> Result<std::sync::Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError>
        {
            let mut c = crate::configuration_manager::default_server_configuration();
            c.display_specials_within_seasons = self.include_specials;
            Ok(std::sync::Arc::new(c))
        }
        async fn update_configuration(
            &self,
            _config: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            Ok(ferrofin_model::branding::BrandingOptions::default())
        }
        async fn update_branding(
            &self,
            _branding: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// One library folder as the user root's child, so the library-wide path
    /// has a scope.
    fn one_library() -> (Uuid, FakeLibraryManager) {
        let library = Uuid::new_v4();
        (
            library,
            FakeLibraryManager {
                items: HashMap::new(),
                root_children: vec![item(library, BaseItemKind::CollectionFolder)],
            },
        )
    }

    fn manager(
        user: UserEntity,
        library: FakeLibraryManager,
        next_up: Arc<FakeNextUpService>,
        include_specials: bool,
    ) -> FerrofinTvSeriesManager {
        FerrofinTvSeriesManager::new(
            Arc::new(FakeUserManager {
                user,
                latest_item_excludes: Vec::new(),
            }),
            Arc::new(library),
            next_up,
            Arc::new(FakeDtoService),
            Arc::new(FakeConfigManager { include_specials }),
        )
    }

    /// `n` series, each with a next-up, keyed `series-0` … `series-{n-1}`.
    fn series_with_next_up(n: usize) -> (Vec<String>, HashMap<String, NextUpEpisodeBatchResult>) {
        let mut batch = HashMap::new();
        for i in 0..n {
            batch.insert(
                format!("series-{i}"),
                batch_result(None, Some(episode(Uuid::new_v4(), 1, 1))),
            );
        }
        let keys: Vec<String> = Vec::from_fn(n, |i| format!("series-{i}"));
        (keys, batch)
    }

    #[tokio::test]
    async fn library_wide_next_up_projects_picked_episodes() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let ep = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let mut batch = HashMap::new();
        batch.insert(
            "series-a".to_owned(),
            batch_result(None, Some(episode(ep, 1, 1))),
        );
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(vec!["series-a".to_owned()], batch)),
            false,
        );

        let query = NextUpQuery {
            user_id,
            enable_total_record_count: true,
            ..NextUpQuery::default()
        };
        let result = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect("next up");

        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].id, ep);
        assert_eq!(result.total_record_count, 1);
    }

    #[tokio::test]
    async fn missing_user_is_not_found() {
        let db = test_db().await;
        // Seed a user, but query a *different* id → lookup misses.
        let user = seed_user(&db, Uuid::new_v4()).await;
        let (_, library) = one_library();
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new())),
            false,
        );
        let query = NextUpQuery {
            user_id: Uuid::new_v4(),
            ..NextUpQuery::default()
        };
        let err = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect_err("missing user");
        assert!(matches!(err, ServiceError::NotFound(_)));
    }

    /// The queue is computed from the user's row the caller read for the
    /// request, with no lookup (gl-2365): a row the user manager does not hold
    /// answers. A row of another user than the query's is not used.
    #[tokio::test]
    async fn the_callers_row_of_the_user_spares_the_lookup() {
        let db = test_db().await;
        let known = seed_user(&db, Uuid::new_v4()).await;
        let unsaved_id = Uuid::new_v4();
        let unsaved = Arc::new(UserEntity {
            id: guid_to_db(unsaved_id),
            ..known.clone()
        });
        let (_, library) = one_library();
        let mgr = manager(
            known,
            library,
            Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new())),
            false,
        );
        let next_up = |user_id: Uuid| {
            let (mgr, user) = (&mgr, Arc::clone(&unsaved));
            async move {
                let query = NextUpQuery {
                    user_id,
                    user: Some(user),
                    ..NextUpQuery::default()
                };
                mgr.get_next_up(&query, &DtoOptions::default()).await
            }
        };
        let queue = next_up(unsaved_id).await.expect("next up");
        assert_eq!(queue.items.len(), 0, "computed for the row given");
        let other = next_up(Uuid::new_v4()).await.expect_err("looked up");
        assert!(matches!(other, ServiceError::NotFound(_)), "{other:?}");
    }

    #[tokio::test]
    async fn limit_and_start_index_paginate() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();
        let (keys, batch) = series_with_next_up(3);
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(keys, batch)),
            false,
        );

        let query = NextUpQuery {
            user_id,
            start_index: Some(1),
            limit: Some(1),
            enable_total_record_count: true,
            ..NextUpQuery::default()
        };
        let result = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect("next up");

        // 3 total, skip 1, take 1.
        assert_eq!(result.total_record_count, 3);
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.start_index, 1);
    }

    /// gl-1006: the page is decided from the batch's facts, and only its
    /// episodes' rows are read, in one read: never a row outside the page.
    /// `GetResult`'s paging holds for every shape: a zero or negative limit
    /// takes everything, a negative start skips nothing.
    #[rstest]
    #[case::whole_queue(None, None, 0..5)]
    #[case::first_page(None, Some(2), 0..2)]
    #[case::middle_page(Some(1), Some(2), 1..3)]
    #[case::last_page(Some(3), Some(2), 3..5)]
    #[case::limit_past_the_end(Some(4), Some(5), 4..5)]
    #[case::start_past_the_end(Some(5), Some(1), 5..5)]
    #[case::zero_limit_takes_everything(Some(2), Some(0), 2..5)]
    #[case::negative_values_are_ignored(Some(-1), Some(-3), 0..5)]
    #[tokio::test]
    async fn only_the_rows_of_the_requested_page_are_read(
        #[case] start_index: Option<i32>,
        #[case] limit: Option<i32>,
        #[case] expected: std::ops::Range<usize>,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        // Five series played a day apart, newest first; the keys run the
        // other way, so the page comes off the sorted picks.
        let picks: Vec<Uuid> = Vec::from_fn(5, |_| Uuid::new_v4());
        let mut batch = HashMap::new();
        let mut keys = Vec::new();
        for (days_ago, pick) in (0_i64..).zip(&picks) {
            let key = format!("series-{days_ago}");
            let date = ts("2024-01-31T00:00:00Z") - chrono::Duration::days(days_ago);
            batch.insert(
                key.clone(),
                batch_result(
                    Some((episode(Uuid::new_v4(), 1, 1), Some(date))),
                    Some(episode(*pick, 1, 2)),
                ),
            );
            keys.insert(0, key);
        }
        let next_up = Arc::new(FakeNextUpService::new(keys, batch));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    start_index,
                    limit,
                    enable_total_record_count: true,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let page = &picks[expected];
        let ids: Vec<Uuid> = result.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, page);
        assert_eq!(result.total_record_count, 5, "the total counts every pick");
        assert_eq!(result.start_index, start_index.unwrap_or(0));
        let mut rows = page.to_vec();
        rows.sort_unstable();
        let reads = if rows.is_empty() {
            Vec::new()
        } else {
            vec![rows]
        };
        assert_eq!(next_up.row_reads(), reads, "one read, of this page");
    }

    /// `GetPreferredVersion`: a series whose last watched episode was played
    /// as an alternate version shows the pick's version of that name, asked
    /// for with the last watched episode and its played version; a series
    /// watched in the primary is not asked about.
    #[tokio::test]
    async fn a_pick_continues_in_the_alternate_version_played_last() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let (last, played, next, next_version) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let mut alternate = batch_result(
            Some((episode(last, 1, 1), Some(ts("2024-01-02T00:00:00Z")))),
            Some(episode(next, 1, 2)),
        );
        if let Some(facts) = alternate.user_data.get_mut(&guid_to_db(last)) {
            facts.played_versions = vec![played];
        }
        let primary_next = Uuid::new_v4();
        let primary = batch_result(
            Some((
                episode(Uuid::new_v4(), 1, 1),
                Some(ts("2024-01-01T00:00:00Z")),
            )),
            Some(episode(primary_next, 1, 2)),
        );
        let batch = HashMap::from([
            ("alternate".to_owned(), alternate),
            ("primary".to_owned(), primary),
        ]);
        let mut fake =
            FakeNextUpService::new(vec!["alternate".to_owned(), "primary".to_owned()], batch);
        fake.preferred = HashMap::from([(next, next_version)]);
        let next_up = Arc::new(fake);
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = result.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![next_version, primary_next]);
        assert_eq!(
            *next_up.preferred_asks.lock().unwrap(),
            vec![vec![(next, last, vec![played])]],
            "only the pick after an alternate is asked about"
        );
        let mut read = vec![next_version, primary_next];
        read.sort_unstable();
        assert_eq!(next_up.row_reads(), vec![read], "the version's row is read");
    }

    /// Of two alternate versions of the last watched episode played at one
    /// instant, the pick continues in the one `GetAllVersions` lists first (linked
    /// ones by sort name), here the one with the higher id.
    #[rstest]
    #[tokio::test]
    async fn a_pick_continues_in_the_first_listed_of_two_versions_played_together(
        #[values(false, true)] reversed: bool,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (top, library) = one_library();
        // (id, episode, version, its primary), the versions' labels in sort order.
        let mut episodes = [
            (0x10, 1, "1080p", None),
            (0x12, 1, "2160p", Some(0x10)),
            (0x11, 1, "720p", Some(0x10)),
            (0x20, 2, "1080p", None),
            (0x22, 2, "2160p", Some(0x20)),
            (0x21, 2, "720p", Some(0x20)),
        ];
        if reversed {
            episodes.reverse();
        }
        for (id, episode, version, _) in episodes {
            let id = Uuid::from_u128(id);
            seed_episode(&db, id, "a", 1, episode, false, Some(top)).await;
            if episode == 1 {
                let watched = (version != "1080p").then(|| ts("2024-01-02T00:00:00Z"));
                seed_user_data(&db, user_id, id, true, watched).await;
            }
        }
        for (id, episode, version, primary) in episodes {
            let mut row = fetch_item(&db, Uuid::from_u128(id)).await;
            row.path = Some(format!(
                "/tv/Show/Season 1/Show S01E0{episode} - {version}.mkv"
            ));
            row.sort_name = Some(version.to_owned());
            row.primary_version_id = primary.map(|primary| guid_to_db(Uuid::from_u128(primary)));
            save_item(&db, &row).await;
        }
        let mgr = FerrofinTvSeriesManager::new(
            Arc::new(FakeUserManager {
                user,
                latest_item_excludes: Vec::new(),
            }),
            Arc::new(library),
            Arc::new(FerrofinNextUpService::new(db)),
            Arc::new(FakeDtoService),
            Arc::new(FakeConfigManager {
                include_specials: false,
            }),
        );

        let query = NextUpQuery {
            user_id,
            ..NextUpQuery::default()
        };
        let result = mgr.get_next_up(&query, &DtoOptions::default()).await;
        let ids: Vec<Uuid> = result
            .expect("next up")
            .items
            .iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, vec![Uuid::from_u128(0x22)]);
    }

    /// The rewatching pick continues in the alternate version too, asked for
    /// with the episode last watched by date (`LastWatchedForRewatching`).
    #[tokio::test]
    async fn a_rewatching_pick_continues_in_the_alternate_version_played_last() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let (last, played, next, next_version) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let mut result = NextUpEpisodeBatchResult {
            last_watched_for_rewatching: Some(episode(last, 1, 1)),
            next_played_for_rewatching: Some(episode(next, 1, 2)),
            ..NextUpEpisodeBatchResult::default()
        };
        result.user_data.insert(
            guid_to_db(last),
            NextUpEpisodeUserData {
                played: true,
                last_played_date: Some(ts("2024-01-02T00:00:00Z")),
                played_versions: vec![played],
                ..NextUpEpisodeUserData::default()
            },
        );
        let mut fake = FakeNextUpService::new(
            vec!["series".to_owned()],
            HashMap::from([("series".to_owned(), result)]),
        );
        fake.preferred = HashMap::from([(next, next_version)]);
        let next_up = Arc::new(fake);
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    enable_rewatching: true,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = result.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![next_version]);
        assert_eq!(
            *next_up.preferred_asks.lock().unwrap(),
            vec![vec![(next, last, vec![played])]]
        );
    }

    /// Two series, the newest one's pick a special: its row is read with the
    /// page's, in the page's one read. A page of that special reads its row
    /// alone, and a page with the other series too reads both rows at once.
    #[rstest]
    #[case::the_special_alone(Some(1), false)]
    #[case::the_special_and_an_episode(None, true)]
    #[tokio::test]
    async fn a_picked_special_is_read_with_the_page(
        #[case] limit: Option<i32>,
        #[case] shows_the_episode: bool,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let sp = Uuid::new_v4();
        let other = Uuid::new_v4();
        let mut batch = HashMap::new();
        batch.insert(
            "series-a".to_owned(),
            with_special(
                batch_result(
                    Some((
                        episode(Uuid::new_v4(), 1, 5),
                        Some(ts("2024-02-01T00:00:00Z")),
                    )),
                    Some(episode(Uuid::new_v4(), 2, 1)),
                ),
                special(sp, 1, Some(2), None, None),
                false,
            ),
        );
        batch.insert(
            "series-b".to_owned(),
            batch_result(
                Some((
                    episode(Uuid::new_v4(), 1, 1),
                    Some(ts("2024-01-01T00:00:00Z")),
                )),
                Some(episode(other, 1, 2)),
            ),
        );
        let keys = vec!["series-a".to_owned(), "series-b".to_owned()];
        let next_up = Arc::new(FakeNextUpService::new(keys, batch));
        let mgr = manager(user, library, Arc::clone(&next_up), true);

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    limit,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = result.items.iter().map(|i| i.id).collect();
        if shows_the_episode {
            assert_eq!(ids, vec![sp, other]);
            let mut both = vec![sp, other];
            both.sort_unstable();
            assert_eq!(next_up.row_reads(), vec![both], "one read, of this page");
        } else {
            assert_eq!(ids, vec![sp]);
            assert_eq!(
                next_up.row_reads(),
                vec![vec![sp]],
                "the special's row alone"
            );
        }
    }

    /// Rewatching can pick the same special as the fresh pass (nothing was
    /// played after the last watched episode, so it comes next either way):
    /// C# lists it twice, and so does the page.
    #[tokio::test]
    async fn a_special_picked_by_both_passes_is_listed_twice() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let sp = Uuid::new_v4();
        let last = episode(Uuid::new_v4(), 1, 5);
        let mut result = with_special(
            batch_result(
                Some((last.clone(), Some(ts("2024-02-01T00:00:00Z")))),
                Some(episode(Uuid::new_v4(), 2, 1)),
            ),
            special(sp, 1, Some(2), None, None),
            false,
        );
        result.last_watched_for_rewatching = Some(last);
        let mut batch = HashMap::new();
        batch.insert("series-a".to_owned(), result);
        let next_up = Arc::new(FakeNextUpService::new(vec!["series-a".to_owned()], batch));
        let mgr = manager(user, library, Arc::clone(&next_up), true);

        let out = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    enable_rewatching: true,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = out.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![sp, sp]);
        assert_eq!(next_up.row_reads(), vec![vec![sp]], "one read of its row");
    }

    /// A repeated key repeats its pick, as C#'s loop over the keys does, and
    /// the page shows the row twice from one read.
    #[tokio::test]
    async fn a_repeated_series_key_repeats_its_pick() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let ep = Uuid::new_v4();
        let mut batch = HashMap::new();
        batch.insert(
            "series-a".to_owned(),
            batch_result(None, Some(episode(ep, 1, 1))),
        );
        let keys = vec!["series-a".to_owned(), "series-a".to_owned()];
        let next_up = Arc::new(FakeNextUpService::new(keys, batch));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let out = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = out.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![ep, ep]);
        assert_eq!(next_up.row_reads(), vec![vec![ep]]);
    }

    /// An episode or special deleted between the batch and the row read has
    /// no row: it drops out of the page, and the rest of the page still
    /// answers.
    #[rstest]
    #[case::an_episode(false)]
    #[case::a_special(true)]
    #[tokio::test]
    async fn a_pick_deleted_since_the_batch_drops_out_of_the_page(#[case] special_pick: bool) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let gone = Uuid::new_v4();
        let kept = Uuid::new_v4();
        let series_a = if special_pick {
            with_special(
                batch_result(
                    Some((episode(Uuid::new_v4(), 1, 5), None)),
                    Some(episode(Uuid::new_v4(), 2, 1)),
                ),
                special(gone, 1, Some(2), None, None),
                false,
            )
        } else {
            batch_result(None, Some(episode(gone, 1, 1)))
        };
        let mut batch = HashMap::new();
        batch.insert("series-a".to_owned(), series_a);
        batch.insert(
            "series-b".to_owned(),
            batch_result(None, Some(episode(kept, 1, 1))),
        );
        let keys = vec!["series-a".to_owned(), "series-b".to_owned()];
        let mut next_up = FakeNextUpService::new(keys, batch);
        next_up.deleted = vec![gone];
        let mgr = manager(user, library, Arc::new(next_up), true);

        let out = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    enable_total_record_count: true,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");

        let ids: Vec<Uuid> = out.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![kept]);
        assert_eq!(out.total_record_count, 2);
    }

    /// `GetResult`: `totalCount` stays `0` unless the total was asked for —
    /// never the page length. jellyfin-web's home screen sends
    /// `EnableTotalRecordCount=false` and v12 answers `TotalRecordCount: 0`.
    #[rstest]
    #[case(true, 3)]
    #[case(false, 0)]
    #[tokio::test]
    async fn total_record_count_is_zero_when_not_requested(
        #[case] enable_total_record_count: bool,
        #[case] expected_total: i32,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();
        let (keys, batch) = series_with_next_up(3);
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(keys, batch)),
            false,
        );

        let query = NextUpQuery {
            user_id,
            limit: Some(2),
            enable_total_record_count,
            ..NextUpQuery::default()
        };
        let result = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect("next up");
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.total_record_count, expected_total);
    }

    /// The series keys are never capped by the page limit: v12 limits them
    /// only on the single-series overload, and capping here decides the page
    /// before the resumable/specials rules have dropped any pick.
    #[tokio::test]
    async fn series_keys_are_not_truncated_by_the_limit() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (library_id, library) = one_library();
        let (keys, batch) = series_with_next_up(30);
        let next_up = Arc::new(FakeNextUpService::new(keys, batch));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let query = NextUpQuery {
            user_id,
            limit: Some(1),
            enable_total_record_count: true,
            ..NextUpQuery::default()
        };
        let result = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect("next up");

        let keys_query = next_up
            .keys_query
            .lock()
            .unwrap()
            .clone()
            .expect("keys queried");
        assert_eq!(
            keys_query.limit, None,
            "no `limit + 10` on the keys statement"
        );
        assert_eq!(keys_query.top_parent_ids, vec![library_id]);
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.total_record_count, 30, "every series was considered");
    }

    /// `DetermineNextEpisode`'s resumable rule: with `EnableResumable=false` a
    /// pick with resume progress — on any of its versions — is dropped.
    #[rstest]
    #[case(true, 2)]
    #[case(false, 1)]
    #[tokio::test]
    async fn resumable_pick_is_dropped_when_enable_resumable_is_false(
        #[case] enable_resumable: bool,
        #[case] expected_items: usize,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let fresh = Uuid::new_v4();
        let in_progress = Uuid::new_v4();
        let mut batch = HashMap::new();
        batch.insert(
            "series-a".to_owned(),
            batch_result(None, Some(episode(fresh, 1, 1))),
        );
        let mut b = batch_result(None, Some(episode(in_progress, 1, 1)));
        b.user_data.insert(
            guid_to_db(in_progress),
            NextUpEpisodeUserData {
                played: false,
                playback_position_ticks: 12_345,
                last_played_date: None,
                ..NextUpEpisodeUserData::default()
            },
        );
        batch.insert("series-b".to_owned(), b);
        let keys = vec!["series-a".to_owned(), "series-b".to_owned()];
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(keys, batch)),
            false,
        );

        let query = NextUpQuery {
            user_id,
            enable_resumable,
            enable_total_record_count: true,
            ..NextUpQuery::default()
        };
        let result = mgr
            .get_next_up(&query, &DtoOptions::default())
            .await
            .expect("next up");
        assert_eq!(result.items.len(), expected_items);
        assert_eq!(
            result.total_record_count,
            i32::try_from(expected_items).unwrap()
        );
        assert!(result.items.iter().any(|i| i.id == fresh));
        assert_eq!(
            result.items.iter().any(|i| i.id == in_progress),
            enable_resumable
        );
    }

    /// The queue is ordered by the last watched episode's play date, newest
    /// first — not by the series-key order the keys statement returned. A
    /// series with no last watched episode sorts last (`DateTime.MinValue`);
    /// one whose last watched carries no date sorts just above it
    /// (`MinValue + 1 day`).
    #[tokio::test]
    async fn picks_are_ordered_by_the_last_watched_episodes_play_date() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let older = Uuid::new_v4();
        let newer = Uuid::new_v4();
        let undated = Uuid::new_v4();
        let never_watched = Uuid::new_v4();
        let mut batch = HashMap::new();
        batch.insert(
            "series-older".to_owned(),
            batch_result(
                Some((
                    episode(Uuid::new_v4(), 1, 1),
                    Some(ts("2021-01-01T00:00:00Z")),
                )),
                Some(episode(older, 1, 2)),
            ),
        );
        batch.insert(
            "series-newer".to_owned(),
            batch_result(
                Some((
                    episode(Uuid::new_v4(), 1, 1),
                    Some(ts("2022-01-01T00:00:00Z")),
                )),
                Some(episode(newer, 1, 2)),
            ),
        );
        batch.insert(
            "series-undated".to_owned(),
            batch_result(
                Some((episode(Uuid::new_v4(), 1, 1), None)),
                Some(episode(undated, 1, 2)),
            ),
        );
        batch.insert(
            "series-never".to_owned(),
            batch_result(None, Some(episode(never_watched, 1, 1))),
        );
        // Keys deliberately in the wrong order.
        let keys = vec![
            "series-never".to_owned(),
            "series-undated".to_owned(),
            "series-older".to_owned(),
            "series-newer".to_owned(),
        ];
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(keys, batch)),
            false,
        );

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");
        let ids: Vec<Uuid> = result.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![newer, older, undated, never_watched]);
    }

    /// The parents are `GetUserRootFolder().GetChildren(user, true)` kept to
    /// `Folder`s and minus `LatestItemExcludes` — the library rows, never the
    /// library's folders at large.
    #[tokio::test]
    async fn parents_are_the_users_library_folders_minus_latest_excludes() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;

        let shows = Uuid::new_v4();
        let movies = Uuid::new_v4();
        let excluded = Uuid::new_v4();
        let playlists = Uuid::new_v4();
        let not_a_folder = Uuid::new_v4();
        let library = FakeLibraryManager {
            items: HashMap::new(),
            root_children: vec![
                item(shows, BaseItemKind::CollectionFolder),
                item(movies, BaseItemKind::CollectionFolder),
                item(excluded, BaseItemKind::CollectionFolder),
                item(playlists, BaseItemKind::PlaylistsFolder),
                item(not_a_folder, BaseItemKind::Movie),
            ],
        };
        let next_up = Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new()));
        let mgr = FerrofinTvSeriesManager::new(
            Arc::new(FakeUserManager {
                user,
                latest_item_excludes: vec![excluded],
            }),
            Arc::new(library),
            Arc::clone(&next_up) as Arc<dyn NextUpService>,
            Arc::new(FakeDtoService),
            Arc::new(FakeConfigManager {
                include_specials: false,
            }),
        );

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");
        assert!(result.items.is_empty(), "{:?}", result.items);
        assert_eq!(result.total_record_count, 0);

        let keys_query = next_up
            .keys_query
            .lock()
            .unwrap()
            .clone()
            .expect("keys queried");
        assert_eq!(keys_query.top_parent_ids, vec![shows, movies, playlists]);
    }

    /// An explicit `parentId` is the scope on its own — when it exists.
    #[rstest]
    #[case(true)]
    #[case(false)]
    #[tokio::test]
    async fn an_explicit_parent_scopes_the_scan_when_it_exists(#[case] exists: bool) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let parent = Uuid::new_v4();
        let mut items = HashMap::new();
        if exists {
            items.insert(parent, item(parent, BaseItemKind::CollectionFolder));
        }
        let library = FakeLibraryManager {
            items,
            root_children: vec![item(Uuid::new_v4(), BaseItemKind::CollectionFolder)],
        };
        let next_up = Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new()));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        mgr.get_next_up(
            &NextUpQuery {
                user_id,
                parent_id: Some(parent),
                ..NextUpQuery::default()
            },
            &DtoOptions::default(),
        )
        .await
        .expect("next up");

        let keys_query = next_up.keys_query.lock().unwrap().clone();
        if exists {
            assert_eq!(
                keys_query.expect("keys queried").top_parent_ids,
                vec![parent]
            );
        } else {
            assert!(keys_query.is_none(), "a missing parent scopes to nothing");
        }
    }

    /// gl-36: a box set or playlist `parentId` is the keys query's
    /// `descendant_of_id` (`SetTopParentIdsOrAncestors`' linked arm; the
    /// service checks it links anything), with no top parents, so the service
    /// adds the user's libraries as `AddUserToQuery` does. Any other parent is
    /// a top parent, as before.
    #[rstest]
    #[case(BaseItemKind::BoxSet, true)]
    #[case(BaseItemKind::Playlist, true)]
    #[case(BaseItemKind::Series, false)]
    #[case(BaseItemKind::Folder, false)]
    #[tokio::test]
    async fn a_box_set_or_playlist_parent_scopes_by_its_descendants(
        #[case] kind: BaseItemKind,
        #[case] linked: bool,
    ) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let parent = Uuid::new_v4();
        let library = FakeLibraryManager {
            items: HashMap::from([(parent, item(parent, kind))]),
            root_children: vec![item(Uuid::new_v4(), BaseItemKind::CollectionFolder)],
        };
        let next_up = Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new()));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        mgr.get_next_up(
            &NextUpQuery {
                user_id,
                parent_id: Some(parent),
                ..NextUpQuery::default()
            },
            &DtoOptions::default(),
        )
        .await
        .expect("next up");

        let keys_query = next_up
            .keys_query
            .lock()
            .unwrap()
            .clone()
            .expect("keys queried");
        if linked {
            assert_eq!(keys_query.descendant_of_id, Some(parent));
            assert!(keys_query.top_parent_ids.is_empty(), "{keys_query:?}");
        } else {
            assert_eq!(keys_query.descendant_of_id, None);
            assert_eq!(keys_query.top_parent_ids, vec![parent]);
        }
    }

    /// A nil `parentId` reaches `GetItemById(Guid.Empty)`, which throws
    /// `ArgumentException` (a 400), unless a `seriesId` naming a series
    /// answers first.
    #[rstest]
    #[case::alone(false)]
    #[case::after_a_series(true)]
    #[tokio::test]
    async fn a_nil_parent_is_invalid_input(#[case] with_series: bool) {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let series = Uuid::new_v4();
        let (_, mut library) = one_library();
        library
            .items
            .insert(series, item(series, BaseItemKind::Series));
        let next_up = Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new()));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        let result = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    parent_id: Some(Uuid::nil()),
                    series_id: with_series.then_some(series),
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await;
        if with_series {
            result.expect("the series answers before the parent is read");
        } else {
            assert!(
                matches!(result, Err(ServiceError::InvalidInput(ref why)) if why == "Guid can't be empty"),
                "{result:?}"
            );
            assert!(next_up.keys_query.lock().unwrap().is_none());
        }
    }

    /// `GetItemById(SeriesId) is Series`: a `seriesId` naming anything else
    /// leaves the key null and the library-wide scan runs instead.
    #[tokio::test]
    async fn a_series_id_that_is_not_a_series_falls_through_to_the_library_scan() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let season = Uuid::new_v4();
        let (library_id, mut library) = one_library();
        library
            .items
            .insert(season, item(season, BaseItemKind::Season));
        let next_up = Arc::new(FakeNextUpService::new(Vec::new(), HashMap::new()));
        let mgr = manager(user, library, Arc::clone(&next_up), false);

        mgr.get_next_up(
            &NextUpQuery {
                user_id,
                series_id: Some(season),
                ..NextUpQuery::default()
            },
            &DtoOptions::default(),
        )
        .await
        .expect("next up");

        let keys_query = next_up
            .keys_query
            .lock()
            .unwrap()
            .clone()
            .expect("keys queried");
        assert_eq!(keys_query.top_parent_ids, vec![library_id]);
    }

    // ── DetermineNextEpisode: the specials merge ──

    /// The batch's view of a special carrying the given `Airs*` numbers.
    fn special(
        id: Uuid,
        index: i64,
        before_season: Option<i64>,
        after_season: Option<i64>,
        before_episode: Option<i64>,
    ) -> NextUpEpisode {
        NextUpEpisode {
            airs_before_season_number: before_season,
            airs_after_season_number: after_season,
            airs_before_episode_number: before_episode,
            ..episode(id, 0, index)
        }
    }

    /// Adds a special to a batch result, with its played flag.
    fn with_special(
        mut result: NextUpEpisodeBatchResult,
        special: NextUpEpisode,
        played: bool,
    ) -> NextUpEpisodeBatchResult {
        result.user_data.insert(
            special.id.clone(),
            NextUpEpisodeUserData {
                played,
                ..NextUpEpisodeUserData::default()
            },
        );
        result.specials.push(special);
        result
    }

    /// Watched through S1E5, next up S2E1, and a special that airs after
    /// season 1: in aired order the special sits between them, so it is the
    /// pick — unless it was already played, or airs at no known position.
    #[rstest]
    #[case::airs_after_season_one(Some(1), None, false, true)]
    #[case::airs_before_season_two(None, Some(2), false, true)]
    #[case::played_special_is_skipped(Some(1), None, true, false)]
    #[case::unpositioned_special_is_ignored(None, None, false, false)]
    fn specials_merge_picks_a_special_airing_between_last_watched_and_next(
        #[case] airs_after: Option<i64>,
        #[case] airs_before: Option<i64>,
        #[case] played: bool,
        #[case] expect_special: bool,
    ) {
        let next = Uuid::new_v4();
        let sp = Uuid::new_v4();
        let result = with_special(
            batch_result(
                Some((episode(Uuid::new_v4(), 1, 5), None)),
                Some(episode(next, 2, 1)),
            ),
            special(sp, 1, airs_before, airs_after, None),
            played,
        );
        let pick = determine_next_episode(&result, true, true, false).expect("a pick");
        let expected = if expect_special { sp } else { next };
        assert_eq!(pick.id, guid_to_db(expected));
    }

    /// With `DisplaySpecialsWithinSeasons` off the specials are not consulted
    /// at all, even when the service fetched some.
    #[test]
    fn specials_are_ignored_unless_displayed_within_seasons() {
        let next = Uuid::new_v4();
        let result = with_special(
            batch_result(
                Some((episode(Uuid::new_v4(), 1, 5), None)),
                Some(episode(next, 2, 1)),
            ),
            special(Uuid::new_v4(), 1, Some(2), None, None),
            false,
        );
        let pick = determine_next_episode(&result, false, true, false).expect("a pick");
        assert_eq!(pick.id, guid_to_db(next));
    }

    /// A special that airs before the very episode the user stopped at is
    /// behind the last watched position and cannot be the pick.
    #[test]
    fn specials_behind_the_last_watched_position_are_skipped() {
        let next = Uuid::new_v4();
        let result = with_special(
            batch_result(
                Some((episode(Uuid::new_v4(), 1, 5), None)),
                Some(episode(next, 1, 6)),
            ),
            special(Uuid::new_v4(), 1, Some(1), None, Some(3)),
            false,
        );
        let pick = determine_next_episode(&result, true, true, false).expect("a pick");
        assert_eq!(pick.id, guid_to_db(next));
    }

    /// The resumable rule applies after the merge — to whatever the pick is.
    #[test]
    fn a_resumable_special_pick_is_dropped_too() {
        let sp = Uuid::new_v4();
        let mut result = with_special(
            batch_result(
                Some((episode(Uuid::new_v4(), 1, 5), None)),
                Some(episode(Uuid::new_v4(), 2, 1)),
            ),
            special(sp, 1, Some(2), None, None),
            false,
        );
        result
            .user_data
            .get_mut(&guid_to_db(sp))
            .expect("special facts")
            .playback_position_ticks = 1;
        assert!(determine_next_episode(&result, true, false, false).is_none());
        assert_eq!(
            determine_next_episode(&result, true, true, false).map(|pick| pick.id.clone()),
            Some(guid_to_db(sp))
        );
    }

    /// `DetermineNextEpisodeForRewatching` passes `includeResumable: false`
    /// unconditionally: a rewatch pick with resume progress is dropped even
    /// when the request allows resumable fresh picks.
    #[tokio::test]
    async fn a_resumable_rewatch_pick_is_dropped_regardless_of_enable_resumable() {
        let db = test_db().await;
        let user_id = Uuid::new_v4();
        let user = seed_user(&db, user_id).await;
        let (_, library) = one_library();

        let fresh = Uuid::new_v4();
        let rewatch = Uuid::new_v4();
        let mut result = batch_result(None, Some(episode(fresh, 3, 1)));
        result.last_watched_for_rewatching = Some(episode(Uuid::new_v4(), 1, 1));
        result.next_played_for_rewatching = Some(episode(rewatch, 1, 2));
        result.user_data.insert(
            guid_to_db(rewatch),
            NextUpEpisodeUserData {
                played: true,
                playback_position_ticks: 9,
                last_played_date: None,
                ..NextUpEpisodeUserData::default()
            },
        );
        let mut batch = HashMap::new();
        batch.insert("series-a".to_owned(), result);
        let mgr = manager(
            user,
            library,
            Arc::new(FakeNextUpService::new(vec!["series-a".to_owned()], batch)),
            false,
        );

        let out = mgr
            .get_next_up(
                &NextUpQuery {
                    user_id,
                    enable_resumable: true,
                    enable_rewatching: true,
                    ..NextUpQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("next up");
        let ids: Vec<Uuid> = out.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![fresh]);
    }

    /// The comparer is not a total order (an unnumbered episode compares
    /// equal to a positioned special while ordering strictly against its
    /// numbered siblings); the merge must sort such a list without panicking
    /// and keep it stable.
    #[test]
    fn specials_merge_survives_an_intransitive_comparison() {
        let next = Uuid::new_v4();
        let mut result = batch_result(
            Some((
                NextUpEpisode {
                    index_number: None,
                    ..episode(Uuid::new_v4(), 1, 0)
                },
                None,
            )),
            Some(episode(next, 1, 6)),
        );
        for i in 0..40 {
            result = with_special(
                result,
                special(Uuid::new_v4(), i, Some(1), None, Some(2)),
                false,
            );
        }
        // Stable: the specials keep their order, the unnumbered last watched
        // row stays behind them (it compares equal to each) and the numbered
        // next row sorts last, so the pick is that row — an unstable sort
        // could place the last watched row among the specials and pick one.
        assert_eq!(
            determine_next_episode(&result, true, true, false).map(|pick| pick.id.clone()),
            Some(guid_to_db(next))
        );
    }

    /// S1E1000 and S2E0 are one value to `CompareEpisodes`, so the premiere
    /// dates the batch carries decide them: the next episode premiered first,
    /// so it sorts ahead of the last watched one and the special behind both
    /// is the pick. With no dates the two keep their order and it is the
    /// episode.
    #[rstest]
    #[case::the_dates_break_the_tie(true, true)]
    #[case::no_dates_keep_the_order(false, false)]
    fn the_aired_order_tie_break_reads_the_batchs_premiere_dates(
        #[case] dated: bool,
        #[case] expect_special: bool,
    ) {
        let premiere = |date: &str| dated.then(|| ts(date));
        let next = Uuid::new_v4();
        let sp = Uuid::new_v4();
        let result = with_special(
            batch_result(
                Some((
                    NextUpEpisode {
                        premiere_date: premiere("2021-02-01T00:00:00Z"),
                        ..episode(Uuid::new_v4(), 1, 1000)
                    },
                    None,
                )),
                Some(NextUpEpisode {
                    premiere_date: premiere("2021-01-01T00:00:00Z"),
                    ..episode(next, 2, 0)
                }),
            ),
            special(sp, 1, None, Some(9), None),
            false,
        );
        let pick = determine_next_episode(&result, true, true, false).expect("a pick");
        let expected = if expect_special { sp } else { next };
        assert_eq!(pick.id, guid_to_db(expected));
    }

    /// Rewatching decides the `*ForRewatching` pair and keeps played rows.
    #[test]
    fn rewatching_pick_comes_from_the_rewatching_pair() {
        let next_played = Uuid::new_v4();
        let mut result = batch_result(None, Some(episode(Uuid::new_v4(), 3, 1)));
        result.last_watched_for_rewatching = Some(episode(Uuid::new_v4(), 1, 1));
        result.next_played_for_rewatching = Some(episode(next_played, 1, 2));
        result.user_data.insert(
            guid_to_db(next_played),
            NextUpEpisodeUserData {
                played: true,
                ..NextUpEpisodeUserData::default()
            },
        );
        let pick = determine_next_episode(&result, false, false, true).expect("a pick");
        assert_eq!(pick.id, guid_to_db(next_played));
    }

    // ── AiredEpisodeOrderComparer, transliterated from upstream's
    //    `AiredEpisodeOrderComparerTests.EpisodeTestData` (episode rows only;
    //    the `Movie` rows cannot occur here). ──

    /// A comparer operand: `(season, episode, before_season, after_season,
    /// before_episode, premiere)`.
    fn order(
        season: Option<i64>,
        episode: Option<i64>,
        before_season: Option<i64>,
        after_season: Option<i64>,
        before_episode: Option<i64>,
        premiere: Option<&str>,
    ) -> AiredOrder {
        AiredOrder {
            season,
            episode,
            premiere: premiere.map(ts),
            airs_before_season: before_season,
            airs_after_season: after_season,
            airs_before_episode: before_episode,
        }
    }

    #[rstest]
    #[case(
        order(None, None, None, None, None, None),
        order(None, None, None, None, None, None),
        Ordering::Equal
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, None),
        order(Some(1), Some(1), None, None, None, None),
        Ordering::Equal
    )]
    #[case(
        order(Some(1), Some(2), None, None, None, None),
        order(Some(1), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(2), Some(1), None, None, None, None),
        order(Some(1), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(0), Some(1), None, None, None, None),
        order(Some(0), Some(1), None, None, None, None),
        Ordering::Equal
    )]
    #[case(
        order(Some(0), Some(2), None, None, None, None),
        order(Some(0), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, None),
        order(Some(0), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, None),
        order(Some(0), Some(2), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(2), None, None, None, None),
        order(Some(0), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(0), Some(1), None, Some(1), None, None),
        order(Some(1), Some(1), None, None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(3), Some(1), None, None, None, None),
        order(Some(0), Some(1), None, Some(1), None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(3), Some(1), None, None, None, None),
        order(Some(0), Some(1), None, Some(1), Some(2), None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, None),
        order(Some(0), Some(1), Some(1), None, None, None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(2), None, None, None, None),
        order(Some(0), Some(1), Some(1), None, Some(2), None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), None, None, None, None, None),
        order(Some(0), Some(1), Some(1), None, Some(2), None),
        Ordering::Equal
    )]
    #[case(
        order(Some(1), Some(3), None, None, None, None),
        order(Some(0), Some(1), Some(1), None, Some(2), None),
        Ordering::Greater
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, Some("2021-09-12T00:00:00Z")),
        order(Some(1), Some(1), None, None, None, Some("2021-09-12T00:00:00Z")),
        Ordering::Equal
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, Some("2021-09-11T00:00:00Z")),
        order(Some(1), Some(1), None, None, None, Some("2021-09-12T00:00:00Z")),
        Ordering::Less
    )]
    #[case(
        order(Some(1), Some(1), None, None, None, Some("2021-09-12T00:00:00Z")),
        order(Some(1), Some(1), None, None, None, Some("2021-09-11T00:00:00Z")),
        Ordering::Greater
    )]
    fn aired_episode_order_compare(
        #[case] x: AiredOrder,
        #[case] y: AiredOrder,
        #[case] expected: Ordering,
    ) {
        assert_eq!(x.compare(&y), expected);
        assert_eq!(y.compare(&x), expected.reverse());
    }

    /// The `Airs*` numbers are read out of a special's `Data` blob, and only a
    /// special's.
    #[test]
    fn aired_order_reads_airs_numbers_from_the_data_blob_of_specials_only() {
        let sp = BaseItemEntity {
            data: Some(r#"{"AirsBeforeSeasonNumber":1,"AirsBeforeEpisodeNumber":2}"#.to_owned()),
            ..episode_row(Uuid::new_v4(), 0, 1)
        };
        let o = aired_order(&sp);
        assert_eq!(o.airs_before_season, Some(1));
        assert_eq!(o.airs_before_episode, Some(2));
        assert_eq!(o.airs_after_season, None);

        let regular = BaseItemEntity {
            data: Some(r#"{"AirsAfterSeasonNumber":7}"#.to_owned()),
            ..episode_row(Uuid::new_v4(), 1, 1)
        };
        assert_eq!(aired_order(&regular).airs_after_season, None);
    }
}
