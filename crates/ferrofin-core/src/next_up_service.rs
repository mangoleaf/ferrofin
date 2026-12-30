//! [`FerrofinNextUpService`] — the concrete [`NextUpService`] over `ferrofin-db`.
//!
//! Port of `NextUpService` (v12 `Jellyfin.Server.Implementations/Item/NextUpService.cs`).
//! Computes, per TV series, the "next up" episode for a user given their watch
//! history. The C# service returns deserialized domain `BaseItem`s via
//! `IItemQueryHelpers.DeserializeBaseItem`; the trait here returns
//! [`NextUpEpisode`]s and raw [`BaseItemEntity`] rows (deserialization is a
//! DTO-layer concern), so no query-helper sibling is taken. The result feeds
//! `TvSeriesManager`, which does the presentation-layer assembly.
//!
//! Every pool is access-filtered as C# `ApplyAccessFiltering` filters it
//! (v12.2 `QueryBuilding.cs:455-483`): the requested libraries, the user's
//! parental restrictions, versions hidden only behind a primary in the same
//! library, and owned non-extras dropped. Played is
//! `DescendantQueryHelper.IsPlayedBy`: a row of the episode's own, or of a
//! version linked under it. Episodes are ordered by `(ParentIndexNumber,
//! IndexNumber)` — season, then episode — exactly as C#.
//!
//! # Round-trip budget
//!
//! Every query here is batched over *all* requested series keys — nothing runs
//! per series. One next-up request costs:
//!
//! * 1 query mapping the scope's collection folders to their physical
//!   folders (none while the library set is cached), the views among the
//!   other parents from the library set when there are any (read once when
//!   none is cached, plus the grouping arm's own reads when one is a grouped
//!   view), then 1 for the eligible series keys
//!   ([`get_next_up_series_keys`]);
//! * 1 query for the specials' numbers, premiere dates and `Data` blobs, only
//!   when specials were requested ([`next_up_specials_sql`]);
//! * 1 query for the projection of the episodes of those series joined to the
//!   user's `UserData` — `(id, season, episode, premiere date, virtual,
//!   version group, played, resume position, last played)` — from which the
//!   played, unplayed and played-non-virtual pools, the rewatching "last played
//!   by date" pick, the per-episode user-data facts and the
//!   [`NextUpEpisode`]s the batch result names are all derived. With
//!   rewatching, and on PostgreSQL, it reads every episode. Otherwise it
//!   reads each series from its last watched episode to the next one the
//!   user has not played ([`next_up_last_watched_sql`], gl-2360), and then
//!   only what that leaves open: 1 query for all the episodes of the
//!   series that have no last watched episode with both numbers; 1 for the
//!   specials' rows, when there are specials; and, for the version groups of
//!   the rows read, 1 for the versions of those that have any and 1 for the
//!   primaries they name that were not read, per level of versions;
//! * 1 query for the full rows of the episodes, specials included, on the page
//!   the manager settled on ([`get_next_up_episode_rows`]), none when no
//!   episode is on it;
//! * only when a pick on that page follows a last watched episode played as
//!   an alternate version, `GetPreferredVersion`'s reads
//!   ([`get_preferred_versions`]): 1 for the rows of those picks and their
//!   last watched episodes, then their version groups (`VersionRows::load`,
//!   one read per level of versions, usually one or two).
//!
//! So 4 round-trips in the default configuration, 3 while the library set is
//! cached; with none cached, a scope holding a parent other than a library
//! with physical folders (the playlists folder the default scope lists, a
//! view) adds the set's read, and specials add one more. Without rewatching,
//! on SQLite, the specials the series have add a second, a series with no
//! last watched episode that has both numbers adds one, and versions among
//! the rows read one or two per level. A box set or
//! playlist scope (gl-36) adds its `LinkedChildren` check, one root
//! resolution read per level of linked folders, and the user's library scope
//! (`scope_to_user_libraries`) before the keys statement. Unlike
//! C#, the batch loads no full row: its picks and last watched episodes come
//! from the projection and its specials from their own narrow statement, so an
//! episode or special picked outside the requested page never has its row
//! read, and a last watched row is read only for `GetPreferredVersion`.
//!
//! [`get_next_up_episode_rows`]: NextUpService::get_next_up_episode_rows
//! [`get_preferred_versions`]: NextUpService::get_preferred_versions
//! [`get_next_up_series_keys`]: NextUpService::get_next_up_series_keys

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::date_time_text::DateTimeText;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::sql::{self, QueryBuilder};
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities_media::airs_numbers;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::{DescendantQueryRoots, InternalItemsQuery};
use ferrofin_traits::persistence::{
    NextUpEpisode, NextUpEpisodeBatchResult, NextUpEpisodeUserData, NextUpService,
};

use ferrofin_db::enums::LinkedChildType;

use crate::db_error::db_err;
use crate::item_repository::{
    has_linked_children, library_top_parents_by_view, resolve_descendant_query,
    scope_to_user_libraries, view_top_parent_ids,
};
use crate::item_type_lookup::{kind_from_type_name, stored_type_name};
use crate::media_source_manager::FerrofinMediaSourceManager;
use crate::translate_query::{
    LINKED_DESCENDANT_IDS, PLACEHOLDER_ID, TopParentTerm, linked_descendant_binds,
    push_access_filter,
};
use crate::video_versions::{DbVersionReader, VersionRows};

/// The concrete next-up service.
#[derive(Clone)]
pub struct FerrofinNextUpService {
    db: Database,
    /// Expands a library row stored tokenised before its options are read
    /// (see [`FerrofinNextUpService::with_virtual_paths`]).
    virtual_paths: crate::virtual_paths::VirtualPathExpander,
    /// The user-view manager the library scope runs `GetUserViews` through
    /// (see [`FerrofinNextUpService::with_user_views`]).
    user_views: crate::item_repository::UserViewsSlot,
}

impl std::fmt::Debug for FerrofinNextUpService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinNextUpService")
            .finish_non_exhaustive()
    }
}

impl FerrofinNextUpService {
    /// Creates a next-up service over the given database.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            virtual_paths: crate::virtual_paths::VirtualPathExpander::identity(),
            user_views: crate::item_repository::UserViewsSlot::default(),
        }
    }

    /// Installs the slot the composition root binds to the server's user-view
    /// manager, the same one the item repository holds, so the library scope
    /// writes the user's views exactly when a query's does (`AddUserToQuery`'s
    /// `GetUserViews`). Left empty, it writes none.
    #[must_use]
    pub fn with_user_views(mut self, slot: crate::item_repository::UserViewsSlot) -> Self {
        self.user_views = slot;
        self
    }

    /// Installs the server's [`VirtualPathExpander`](crate::virtual_paths::VirtualPathExpander),
    /// so a grouped view's libraries are read at their real paths, as the
    /// item queries read them.
    #[must_use]
    pub fn with_virtual_paths(
        mut self,
        virtual_paths: crate::virtual_paths::VirtualPathExpander,
    ) -> Self {
        self.virtual_paths = virtual_paths;
        self
    }

    /// The stored `Type` name for episodes, or an error if the lookup lacks it.
    fn episode_type() -> Result<&'static str, ServiceError> {
        stored_type_name(BaseItemKind::Episode)
            .ok_or_else(|| ServiceError::backend("no stored type name for Episode"))
    }

    /// Fetches full episode rows for the given ids, keyed by id.
    async fn episodes_by_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
        let mut map = HashMap::new();
        if ids.is_empty() {
            return Ok(map);
        }
        let ids = ferrofin_db::padded_in_list(ids);
        let mut sql = String::from(r#"SELECT * FROM "BaseItems" WHERE "Id" IN ("#);
        push_key_placeholders(&mut sql, ids.len());
        sql.push(')');
        let mut query = sql::query_as::<BaseItemEntity>(sql::AssertSqlSafe(sql));
        for id in ids {
            query = query.bind(guid_to_db(*id));
        }
        let rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;
        for row in rows {
            if let Ok(id) = Uuid::parse_str(&row.id) {
                map.insert(id, row);
            }
        }
        Ok(map)
    }

    /// The `TopParentId` values a set of scope parents stands for — C#
    /// `LibraryManager.GetNextUpSeriesKeys`'s `SetTopParentIdsOrAncestors`
    /// step, per parent (`GetTopParentIdsForQuery`): a collection folder
    /// contributes its `PhysicalFolderIds` and itself (what the rows a
    /// Ferrofin scan saved carry, `library_top_parents_by_view`); a
    /// `UserView` the libraries behind it (`view_top_parent_ids`: a grouped
    /// view the libraries `user` grouped into it, a view with a
    /// `DisplayParentId` that library, a Live TV view itself); anything else
    /// — a playlists folder, a physical folder, or a collection folder with
    /// no `PhysicalFolderIds` — contributes itself.
    ///
    /// A scope whose every parent is a view standing for no library matches
    /// nothing: upstream then sets `AncestorIds` and leaves `TopParentIds`
    /// empty, and its keys statement, which filters on `TopParentIds` alone,
    /// matches nothing. An empty list would match nothing in the keys statement
    /// here too, but the batch's access filter reads it as no scope, so the
    /// placeholder id stands in for it.
    ///
    /// The manager hands over the user's library folders (3–7 ids). The keys
    /// statement tests `TopParentId IN (…)` on each row it reads, one lookup
    /// whatever the list's length; scoping to every folder in the library
    /// (seasons, albums, artists — 1,975 on the bench fixture) once made a
    /// form of it without the `+` 10 M index probes and 1.4 s
    /// ([`next_up_series_keys_sql`]). A grouped view adds only the grouped
    /// libraries' ids.
    async fn top_parent_ids(
        &self,
        parents: &[Uuid],
        user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let by_library = library_top_parents_by_view(&self.db, parents).await?;
        let others: Vec<Uuid> = parents
            .iter()
            .filter(|id| !by_library.contains_key(id))
            .copied()
            .collect();
        let by_view =
            view_top_parent_ids(&self.db, &self.virtual_paths, &others, Some(user)).await?;
        let mut out = Vec::with_capacity(parents.len());
        for id in parents {
            match by_library.get(id).or_else(|| by_view.get(id)) {
                Some(folders) => out.extend(folders.iter().copied()),
                None => out.push(*id),
            }
        }
        if out.is_empty() && !parents.is_empty() {
            out.push(Uuid::parse_str(PLACEHOLDER_ID).unwrap_or_else(|_| Uuid::nil()));
        }
        Ok(out)
    }

    /// The scope of a box set or playlist `parentId` (gl-36): `None` when it
    /// has no linked children, else the libraries in scope and its descendant
    /// set.
    ///
    /// `SetTopParentIdsOrAncestors` sends a box set or playlist with linked
    /// children to `DescendantOfId` (the episodes it links, and those under a
    /// series or season it links), and any other one to `AncestorIds`. v12.4's
    /// keys statement reads `TopParentIds` alone: the ancestor arm matches
    /// nothing, and the descendant arm leaves `AddUserToQuery` to scope it to
    /// every library the user has, so upstream answers the user's whole Next Up
    /// there. Ferrofin keeps that library scope (the user's access) and also
    /// applies the descendant set, as upstream's comment intends: an owner
    /// decision (2026-11-02), recorded with the `/Shows/NextUp` parity row.
    async fn linked_container_scope(
        &self,
        filter: &InternalItemsQuery,
        user: &UserEntity,
        container: Uuid,
    ) -> Result<Option<(Vec<Uuid>, DescendantQueryRoots)>, ServiceError> {
        if !has_linked_children(&self.db, container).await? {
            return Ok(None);
        }
        let resolved = resolve_descendant_query(&self.db, filter).await?;
        let filter = resolved.as_ref().unwrap_or(filter);
        // Unresolved, the set must match nothing, never widen to every library.
        let Some(roots) = filter.descendant_roots.clone() else {
            return Ok(None);
        };
        let top_parents = if filter.top_parent_ids.is_empty() {
            // `AddUserToQuery`: `DescendantOfId` is not one of its guards. No
            // visibility evaluator: it only drops the playlists folder and a
            // box-set library, which hold no episodes.
            scope_to_user_libraries(
                &self.db,
                &self.virtual_paths,
                None,
                &self.user_views,
                filter,
            )
            .await?
            .map_or_default(|scoped| scoped.top_parent_ids)
        } else {
            self.top_parent_ids(&filter.top_parent_ids, user).await?
        };
        Ok(Some((top_parents, roots)))
    }
}

/// A lightweight `(id, season, episode, premiere date)` projection used to pick
/// the next/last episode without loading full rows (mirrors the C# anonymous
/// projection).
///
/// `is_real` mirrors the SQL `IsVirtualItem = 0` predicate: only *real* (on-disk)
/// episodes are eligible as a next-up pick, while the last-watched position is
/// taken over played episodes whether or not they are virtual.
#[derive(Clone, Copy)]
struct EpisodePos {
    id: Uuid,
    season: Option<i64>,
    episode: Option<i64>,
    /// `PremiereDate`, handed on in the [`NextUpEpisode`] for the aired-order
    /// sort; nothing here reads it. Decoded for every episode that is read, so
    /// a corrupt value fails the batch, as a corrupt `LastPlayedDate` does.
    premiere: Option<DateTime<Utc>>,
    is_real: bool,
    /// The latest play date credited to this row for rewatching mode's "last
    /// played by date" pick: C# `playedByGroupPrimary` credits every Played
    /// row to `PrimaryVersionId ?? Id`, so the row's own Played rows (when it
    /// is no version) and its versions' Played rows. The versions' half is
    /// read only when the batch is rewatching, the one time this is read.
    last_played: Option<DateTime<Utc>>,
}

impl EpisodePos {
    /// The `(season, episode)` position, or `None` when either number is missing
    /// — the same nullability rule the C# uses when comparing positions, so a
    /// last-watched episode with no numbers searches from the start of the series.
    fn position(self) -> Option<(i64, i64)> {
        Some((self.season?, self.episode?))
    }

    /// The episode as the batch result names it. It comes from a pool, so it
    /// is no special and carries no `Airs*` numbers.
    fn to_episode(self) -> NextUpEpisode {
        NextUpEpisode {
            id: guid_to_db(self.id),
            parent_index_number: self.season,
            index_number: self.episode,
            premiere_date: self.premiere,
            ..NextUpEpisode::default()
        }
    }
}

/// A row of the episode projection: `(series key, id, season, episode,
/// premiere date, is virtual, primary version id, played, resume position,
/// last played, accessible, played through a linked version (`FALSE` on a row
/// that is played itself, where nothing reads it), a version has a Played
/// row, the latest date of those rows, an item names it as its primary)`. The
/// three user-data columns come off a `LEFT JOIN`, so they are `NULL` for an
/// episode the user has no data on. The two before the last are `FALSE, NULL`
/// unless rewatching asked for them, and the last is `FALSE` unless the batch
/// reads its series in part.
type ProjectionRow = (
    String,
    String,
    Option<i64>,
    Option<i64>,
    DateTimeText,
    bool,
    Option<String>,
    Option<bool>,
    Option<i64>,
    DateTimeText,
    bool,
    bool,
    bool,
    DateTimeText,
    bool,
);

/// One episode of the projection after the per-id merge (a Jellyfin database
/// holds one `UserData` row per user-data *key* — id, provider id, series
/// position — so the join yields the same episode two or three times).
#[allow(clippy::struct_excessive_bools)] // one flag per upstream test the batch makes of a row
struct ProjectedEpisode {
    key: String,
    pos: EpisodePos,
    /// The id every version of this episode shares: its primary's — the
    /// primary of its `PrimaryVersionId` when that is itself a version — else
    /// its own id. C# `GetAllVersions` (`Video.GetAllItemsForMediaSources`,
    /// `Video.cs:845-884`) groups a primary with the versions linked onto it
    /// AND the local versions of each, which point at the version they sit
    /// beside, further down ([`version_groups`]).
    version_group: Uuid,
    /// Whether the row names a `PrimaryVersionId`: `GetPreferredVersion`
    /// continues in a played version only when it does.
    is_version: bool,
    /// Whether an item names this row as its primary. Read only where a
    /// statement left rows of the series out
    /// ([`FerrofinNextUpService::projection_from_last_watched`]).
    has_versions: bool,
    /// Whether the row may be picked at all — it passes C#
    /// `ApplyAccessFiltering` ([`push_access`]). Rows that do not (a version
    /// behind its primary, an owned non-extra, a row over the user's rating)
    /// are never last watched, next up or a special, though their user data
    /// still counts for the group.
    is_candidate: bool,
    /// `DescendantQueryHelper.IsPlayedBy`: a Played row of its own, or of a
    /// version linked under it (`LinkedChildren` types 2 and 3).
    played_by: bool,
    /// Whether any Played row is credited to this row for the rewatching pick
    /// (see [`EpisodePos::last_played`]); a row with none is not a candidate.
    /// Like that date, its versions' half is read only for rewatching.
    rewatch_played: bool,
    user_data: NextUpEpisodeUserData,
}

impl ProjectedEpisode {
    /// Whether the row is in a pool of its series: no special (C#
    /// `e.ParentIndexNumber != 0` under C# null semantics, so an unnumbered
    /// season is none) and one the user may be given.
    fn in_pools(&self) -> bool {
        self.pos.season != Some(0) && self.is_candidate
    }
}

/// The episode pools of one series, partitioned out of the single projection
/// query. `played` keeps virtual rows (the last-watched position may sit on a
/// virtual episode); `unplayed` holds only real, unplayed episodes.
#[derive(Default)]
struct SeriesEpisodes {
    /// Played, non-special episodes — virtual rows included.
    played: Vec<EpisodePos>,
    /// Unplayed, non-special, non-virtual episodes — the next-up candidates.
    unplayed: Vec<EpisodePos>,
}

#[async_trait]
impl NextUpService for FerrofinNextUpService {
    async fn get_next_up_series_keys(
        &self,
        filter: &InternalItemsQuery,
        date_cutoff: DateTime<Utc>,
    ) -> Result<Vec<String>, ServiceError> {
        let Some(user) = filter.user.as_ref() else {
            return Err(ServiceError::invalid_input("next-up requires a user"));
        };
        let episode_type = Self::episode_type()?;
        let (top_parents, descendants) = match filter.descendant_of_id {
            Some(container) => match self.linked_container_scope(filter, user, container).await? {
                Some((top_parents, roots)) => (top_parents, Some(roots)),
                None => return Ok(Vec::new()),
            },
            None if filter.top_parent_ids.is_empty() => return Ok(Vec::new()),
            None => (
                self.top_parent_ids(&filter.top_parent_ids, user).await?,
                None,
            ),
        };

        // Series (by presentation key) whose most-recently-played episode within
        // the requested libraries (and box set) is at/after the cutoff, newest first.
        let query = series_keys_query(
            &user.id,
            episode_type,
            &top_parents,
            descendants.as_ref(),
            date_cutoff,
            filter.limit,
        );
        let keys = query.build_query_scalar().fetch_all(self.db.pool());
        keys.await.map_err(db_err)
    }

    async fn get_next_up_episodes_batch(
        &self,
        filter: &InternalItemsQuery,
        series_keys: &[String],
        include_specials: bool,
        include_watched_for_rewatching: bool,
    ) -> Result<HashMap<String, NextUpEpisodeBatchResult>, ServiceError> {
        // Rewatching continues after the episode played last, which may be
        // any of a series. PostgreSQL reads every episode too: it runs the two
        // probes of a step to the last watched episode as subplans, 2.4 µs a
        // step against 1.2 for a row of the whole read, where SQLite's step
        // takes 0.4. The home screen's 40 series on PostgreSQL 17 took 5.1 ms
        // against 6.9 with the last watched episodes near the end of their
        // series, 7.0 against 7.0 with them half way, and 9.2 against 7.0
        // near the start; SQLite gains wherever they are (gl-2360).
        // TODO(gl-2366, open work item): a read that does not walk, for
        // PostgreSQL too.
        let whole_series =
            include_watched_for_rewatching || self.db.backend() == sql::Backend::Postgres;
        self.batch(
            filter,
            series_keys,
            include_specials,
            include_watched_for_rewatching,
            whole_series,
        )
        .await
    }

    async fn get_next_up_episode_rows(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
        self.episodes_by_ids(ids).await
    }

    async fn get_preferred_versions(
        &self,
        picks: &[(Uuid, Uuid, &[Uuid])],
    ) -> Result<Vec<Option<Uuid>>, ServiceError> {
        if picks.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids: Vec<Uuid> = picks
            .iter()
            .flat_map(|(next, last, _)| [*next, *last])
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let rows = self.episodes_by_ids(&ids).await?;
        let queried: Vec<&BaseItemEntity> = rows.values().collect();
        let versions = VersionRows::load(&DbVersionReader(&self.db), &queried).await?;
        Ok(picks
            .iter()
            .map(|(next, last, played)| {
                let last = rows.get(last)?;
                // `SelectMostRecentlyPlayed`: the first listed wins a tie.
                let played = versions
                    .all_version_ids(last)
                    .into_iter()
                    .find(|version| played.contains(version))?;
                preferred_version(&versions, rows.get(next)?, last, played)
            })
            .collect())
    }
}

/// Port of `TVSeriesManager.GetPreferredVersion` (`TVSeriesManager.cs:
/// 284-321`) for a last watched episode played as the alternate version
/// `played`: the version of `next` whose media source has the name `last`'s
/// sources give `played` (compared `OrdinalIgnoreCase`), when that is another
/// episode; `None` keeps `next`, as does a played version with no name. Both
/// lists are `GetMediaSources(false)`'s: every version of the episode, named
/// over the group's common prefix and in upstream's order.
fn preferred_version(
    versions: &VersionRows,
    next: &BaseItemEntity,
    last: &BaseItemEntity,
    played: Uuid,
) -> Option<Uuid> {
    let sources = |row| {
        versions.media_sources(row, |version| {
            FerrofinMediaSourceManager::static_source(version, Vec::new(), Vec::new())
        })
    };
    let played_id = played.simple().to_string();
    let played_name = sources(last)
        .into_iter()
        .find(|source| {
            source
                .id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(&played_id))
        })?
        .name
        .filter(|name| !name.is_empty())?;
    let matching = sources(next).into_iter().find(|source| {
        source
            .name
            .as_deref()
            .is_some_and(|name| equals_ordinal_ignore_case(name, &played_name))
    })?;
    let id = Uuid::parse_str(matching.id.as_deref()?).ok()?;
    let version = versions.alternate_version(next, id)?;
    (Uuid::parse_str(&next.id).ok() != Some(id)
        && kind_from_type_name(&version.type_) == Some(BaseItemKind::Episode))
    .then_some(id)
}

impl FerrofinNextUpService {
    /// `NextUpService.GetNextUpEpisodesBatch`'s one flow, in its order.
    ///
    /// With `whole_series` it reads every episode of the series, as rewatching
    /// needs; without, only those that decide its answer
    /// ([`Self::projection_from_last_watched`]). Both give the same answer
    /// when rewatching is off, on either database.
    #[allow(clippy::too_many_lines)]
    async fn batch(
        &self,
        filter: &InternalItemsQuery,
        series_keys: &[String],
        include_specials: bool,
        include_watched_for_rewatching: bool,
        whole_series: bool,
    ) -> Result<HashMap<String, NextUpEpisodeBatchResult>, ServiceError> {
        // The episode played last may be any of a series.
        debug_assert!(whole_series || !include_watched_for_rewatching);
        let Some(user) = filter.user.as_ref() else {
            return Err(ServiceError::invalid_input("next-up requires a user"));
        };
        if series_keys.is_empty() {
            return Ok(HashMap::new());
        }
        let episode_type = Self::episode_type()?;
        // `PrepareFilterQuery`: the user's parental restrictions, and the
        // libraries the pools are confined to (`ApplyAccessFiltering`).
        let resolved = crate::query_restrictions::resolve(&self.db, filter).await?;
        let filter = resolved.as_ref().unwrap_or(filter);
        let top_parents = if filter.top_parent_ids.is_empty() {
            Vec::new()
        } else {
            self.top_parent_ids(&filter.top_parent_ids, user).await?
        };
        let access = Access {
            filter,
            top_parents: &top_parents,
        };

        // ── Specials (season 0), non-virtual ──
        let mut specials_by_key = if include_specials {
            self.fetch_specials(episode_type, series_keys, &access)
                .await?
        } else {
            HashMap::new()
        };

        // ── One projection feeds every position-based decision below ──
        let projected = if whole_series {
            self.episode_projection(
                episode_type,
                &user.id,
                series_keys,
                &access,
                include_watched_for_rewatching,
            )
            .await?
        } else {
            let specials: Vec<&str> = specials_by_key
                .values()
                .flatten()
                .map(|special| special.id.as_str())
                .collect();
            self.projection_from_last_watched(
                episode_type,
                &user.id,
                series_keys,
                &access,
                &specials,
            )
            .await?
        };

        // The user-data facts of every projected episode, with the resume
        // position and play date merged across each version group — the
        // `GetAllVersions` walk `DetermineNextEpisode` and
        // `GetMostRecentlyPlayedVersion` make, done once here.
        let user_data = merge_version_groups(&projected);

        let by_key = partition_pools(&projected);

        // Last watched: highest season/episode among played, non-special rows.
        let last_watched_by_key = pick_per_series(&by_key, highest_position);

        // ── Last watched by play date (rewatching mode) ──
        let last_watched_by_date = if include_watched_for_rewatching {
            last_played_per_series(&projected)
        } else {
            HashMap::new()
        };

        // ── Next up: first unplayed episode after the last-watched position ──
        let mut next_up_by_key: HashMap<&str, EpisodePos> = HashMap::new();
        for (key, episodes) in &by_key {
            let after = last_watched_by_key.get(key).and_then(|pos| pos.position());
            if let Some(next) = first_after(&episodes.unplayed, after) {
                next_up_by_key.insert(key, next);
            }
        }

        // ── Next played (rewatching): first played episode after last-by-date ──
        let mut next_played_by_key: HashMap<&str, EpisodePos> = HashMap::new();
        if include_watched_for_rewatching {
            for (key, last) in &last_watched_by_date {
                let Some(episodes) = by_key.get(key) else {
                    continue;
                };
                // The rewatching candidates are the *real* played episodes.
                let candidates: Vec<EpisodePos> = episodes
                    .played
                    .iter()
                    .copied()
                    .filter(|pos| pos.is_real)
                    .collect();
                if let Some(next) = first_after(&candidates, last.position()) {
                    next_played_by_key.insert(key, next);
                }
            }
        }

        // ── Assemble a batch result per series key ──
        let mut result: HashMap<String, NextUpEpisodeBatchResult> = HashMap::new();
        for key in series_keys {
            // A duplicate key would otherwise lose the specials moved out for
            // its first mention.
            if result.contains_key(key) {
                continue;
            }
            let episode_of = |picks: &HashMap<&str, EpisodePos>| {
                picks.get(key.as_str()).map(|pos| pos.to_episode())
            };
            let mut batch = NextUpEpisodeBatchResult {
                last_watched: episode_of(&last_watched_by_key),
                next_up: episode_of(&next_up_by_key),
                ..NextUpEpisodeBatchResult::default()
            };
            if include_specials {
                batch.specials = specials_by_key.remove(key).unwrap_or_default();
            }
            if include_watched_for_rewatching {
                batch.last_watched_for_rewatching = episode_of(&last_watched_by_date);
                batch.next_played_for_rewatching = episode_of(&next_played_by_key);
            }
            attach_user_data(&mut batch, &user_data);
            result.insert(key.clone(), batch);
        }
        Ok(result)
    }

    /// The non-virtual specials (season 0) per series key, as
    /// `ApplyAccessFiltering` leaves them (`NextUpService.cs:167-190`), each
    /// with what `DetermineNextEpisode` reads of it: its numbers, its premiere
    /// date and the `Airs*` members of its `Data` blob. C# reads them in full;
    /// here a special's row is read only when it is a pick on the requested
    /// page ([`NextUpService::get_next_up_episode_rows`]).
    ///
    /// Each series' specials come by number, those with the same one in the order
    /// they were added: a tie in the aired-order sort keeps it. They are sorted
    /// here because an `ORDER BY` would change the statement's plan on SQLite when
    /// `access` names several libraries.
    async fn fetch_specials(
        &self,
        episode_type: &'static str,
        series_keys: &[String],
        access: &Access<'_>,
    ) -> Result<HashMap<String, Vec<NextUpEpisode>>, ServiceError> {
        let mut rows: Vec<SpecialRow> = specials_query(episode_type, series_keys, access)
            .build_query_as()
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        rows.sort_unstable_by_key(|(_, _, _, episode, _, _, added)| (*episode, *added));
        let mut out: HashMap<String, Vec<NextUpEpisode>> = HashMap::new();
        for (key, id, season, episode, premiere, data, _) in rows {
            let Some(key) = key else {
                continue;
            };
            let [before_season, after_season, before_episode] = airs_numbers(data.as_deref());
            out.entry(key).or_default().push(NextUpEpisode {
                id,
                parent_index_number: season,
                index_number: episode,
                premiere_date: premiere.into(),
                airs_before_season_number: before_season,
                airs_after_season_number: after_season,
                airs_before_episode_number: before_episode,
            });
        }
        Ok(out)
    }

    /// Fetches the projection of every episode (specials included) of the
    /// given series, joined to the user's `UserData`, merged per episode id.
    ///
    /// This is deliberately **one** query covering every pool the batch
    /// algorithm needs (played incl. virtual, unplayed real, played real, the
    /// specials' played flags) *and* the user-data facts the manager's
    /// `DetermineNextEpisode` reads per pick (resume position, play date). The
    /// join is `LEFT`, so an episode with no user data is still a candidate.
    ///
    /// Every row of the series is projected — a version behind its primary
    /// still lends the group its resume position — with `accessible` saying
    /// whether it passes `ApplyAccessFiltering`. The two version columns are
    /// the `LinkedChildren` arm of `IsPlayedBy` and the version half of
    /// `playedByGroupPrimary` (`NextUpService.cs:134-150`); both read rows that
    /// may sit under another series key, so they are SQL, not a pass over the
    /// projection. The latter is read only for `rewatching`, as C# reads it.
    ///
    /// The statement names no order: what is picked from its rows decides a tie
    /// itself.
    async fn episode_projection(
        &self,
        episode_type: &'static str,
        user_id: &str,
        series_keys: &[String],
        access: &Access<'_>,
        rewatching: bool,
    ) -> Result<Vec<ProjectedEpisode>, ServiceError> {
        let query = projection_query(
            episode_type,
            user_id,
            series_keys,
            access,
            rewatching,
            Rows::All {
                version_probe: false,
            },
        );
        let mut projection = Projection::default();
        projection.add(self.projection_rows(query).await?);
        Ok(projection.finish())
    }

    /// The projection of the episodes that decide a batch without rewatching,
    /// which answers from them as from [`Self::episode_projection`]'s (gl-2360:
    /// the home screen's 40 series in progress have 1,921 episodes, and two
    /// or three of each decide).
    ///
    /// * Of each series, the episodes from its last watched one to the next
    ///   the user can be given ([`last_watched_query`]): those two and any
    ///   that ties with either. No other episode is in a pick.
    /// * All of a series that has no last watched episode, or one without a
    ///   season or episode number: the next is then looked for from the start
    ///   of the series. Such a series has no played episode among the rows
    ///   above.
    /// * The `specials`, by id: the manager reads whether each is played.
    /// * The version groups of the rows above: the primaries they name and
    ///   the versions of each, level by level until a level names none. A
    ///   pick's resume position and play date are its version group's.
    ///
    /// The last three are [`projection_query`]'s, so a row comes as it would
    /// with all the others.
    async fn projection_from_last_watched(
        &self,
        episode_type: &'static str,
        user_id: &str,
        series_keys: &[String],
        access: &Access<'_>,
        specials: &[&str],
    ) -> Result<Vec<ProjectedEpisode>, ServiceError> {
        let query = |keys: &[String], rows: Rows<'_>| {
            projection_query(episode_type, user_id, keys, access, false, rows)
        };
        let keys: BTreeSet<&str> = series_keys.iter().map(String::as_str).collect();
        let from_last = last_watched_query(episode_type, user_id, &keys, access);
        let mut projection = Projection::default();
        projection.add(self.projection_rows(from_last).await?);

        // shortcut: a series with no played episode is walked to its start for nothing before
        // it is read whole; look for its first unplayed episode from the start of the index
        // if one shows up in a measurement.
        let whole: Vec<String> = {
            let in_pools = projection.episodes.iter().filter(|ep| ep.in_pools());
            let watched: HashSet<&str> = in_pools
                .filter(|ep| ep.played_by)
                .map(|ep| ep.key.as_str())
                .collect();
            let unwatched = keys.iter().filter(|key| !watched.contains(*key));
            unwatched.map(|key| (*key).to_owned()).collect()
        };
        if !whole.is_empty() {
            let rows = Rows::All {
                version_probe: true,
            };
            projection.add(self.projection_rows(query(&whole, rows)).await?);
        }

        let specials = projection.unread(specials.iter().map(|id| (*id).to_owned()));
        if !specials.is_empty() {
            let by_id = query(series_keys, Rows::Ids(&specials));
            projection.add(self.projection_rows(by_id).await?);
        }

        // A level of the version groups: the primaries the rows name, and the
        // versions of those and of the rows that have any. A row that names an
        // item outside these series groups with the others that name it.
        let mut asked = HashSet::new();
        loop {
            let level = projection.groups_to_read(&asked);
            if level.is_empty() {
                break;
            }
            let primaries = projection.unread(level.iter().cloned());
            if !primaries.is_empty() {
                let by_id = query(series_keys, Rows::Ids(&primaries));
                projection.add(self.projection_rows(by_id).await?);
            }
            let versions = query(series_keys, Rows::VersionsOf(&level));
            projection.add(self.projection_rows(versions).await?);
            asked.extend(level);
        }
        Ok(projection.finish())
    }

    /// The rows of a projection statement.
    async fn projection_rows(
        &self,
        query: QueryBuilder<'_>,
    ) -> Result<Vec<ProjectionRow>, ServiceError> {
        let rows = query.build_query_as().fetch_all(self.db.pool());
        rows.await.map_err(db_err)
    }
}

/// The episodes of the projection statements of one batch, each once.
#[derive(Default)]
struct Projection {
    episodes: Vec<ProjectedEpisode>,
    /// Where each episode is in `episodes`.
    slot_of: HashMap<Uuid, usize>,
}

impl Projection {
    /// Of `ids`, each once, those of no episode that was read.
    fn unread(&self, ids: impl Iterator<Item = String>) -> Vec<String> {
        let read = |id: &str| Uuid::parse_str(id).is_ok_and(|id| self.slot_of.contains_key(&id));
        let ids: BTreeSet<String> = ids.filter(|id| !read(id)).collect();
        ids.into_iter().collect()
    }

    /// The ids, each once, whose versions decide a version group of the
    /// episodes read and were not `asked` for: an episode that has versions,
    /// and the primary an episode names.
    fn groups_to_read(&self, asked: &HashSet<String>) -> Vec<String> {
        let ids = self.episodes.iter().flat_map(|ep| {
            let own = ep.has_versions.then_some(ep.pos.id);
            let named = (ep.version_group != ep.pos.id).then_some(ep.version_group);
            own.into_iter().chain(named)
        });
        let ids: BTreeSet<String> = ids.map(guid_to_db).collect();
        ids.into_iter().filter(|id| !asked.contains(id)).collect()
    }

    /// Adds the rows of one statement, merged per episode id. A row that was
    /// added before changes nothing: every fact is merged as a maximum or an
    /// `or`.
    fn add(&mut self, rows: Vec<ProjectionRow>) {
        for (
            key,
            id,
            season,
            episode,
            premiere,
            is_virtual,
            primary,
            played,
            ticks,
            last_played,
            accessible,
            linked_version_played,
            version_played,
            version_last_played,
            has_versions,
        ) in rows
        {
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            let last_played: Option<DateTime<Utc>> = last_played.into();
            let version_last_played: Option<DateTime<Utc>> = version_last_played.into();
            let user_data = NextUpEpisodeUserData {
                played: played.unwrap_or(false),
                playback_position_ticks: ticks.unwrap_or(0),
                last_played_date: last_played,
                // Named over the version group (`merge_version_groups`).
                played_versions: Vec::new(),
            };
            // `PrimaryVersionId ?? Id`: the row's own Played rows are credited
            // to it only when it is no version.
            let own_played = user_data.played && primary.is_none();
            let own_date = last_played.filter(|_| own_played);
            if let Some(&slot) = self.slot_of.get(&id) {
                // Another user-data key of the same episode: merge the facts.
                let ep = &mut self.episodes[slot];
                ep.user_data = merge_user_data(&ep.user_data, &user_data);
                ep.played_by |= user_data.played;
                ep.rewatch_played |= own_played;
                ep.pos.last_played = ep.pos.last_played.max(own_date);
                continue;
            }
            self.slot_of.insert(id, self.episodes.len());
            let version_group = primary
                .as_deref()
                .and_then(|p| Uuid::parse_str(p).ok())
                .filter(|p| !p.is_nil())
                .unwrap_or(id);
            self.episodes.push(ProjectedEpisode {
                key,
                pos: EpisodePos {
                    id,
                    season,
                    episode,
                    premiere: premiere.into(),
                    is_real: !is_virtual,
                    last_played: own_date.max(version_last_played.filter(|_| version_played)),
                },
                version_group,
                is_version: primary.is_some(),
                has_versions,
                is_candidate: accessible,
                played_by: user_data.played || linked_version_played,
                rewatch_played: own_played || version_played,
                user_data,
            });
        }
    }

    /// The episodes, each version in the group of its primary.
    fn finish(mut self) -> Vec<ProjectedEpisode> {
        version_groups(&mut self.episodes);
        self.episodes
    }
}

/// Moves each projected version up to its group's primary — the root of its
/// `PrimaryVersionId` chain. A local version of a version merged onto
/// another primary points at the merged version (`ItemPersistenceService`'s
/// local-version save), and a merge onto a version a scan later grouped
/// under another primary sits one level further down; the candidate the
/// batch picks — the root — reaches them through its versions' own local
/// and linked versions (`GetAllItemsForMediaSources`, `Video.cs:845-884`).
/// A chain that loops has no root: every row reaching the loop groups at
/// its lowest id, so they still group together.
fn version_groups(projected: &mut [ProjectedEpisode]) {
    let primary_of: HashMap<Uuid, Uuid> = projected
        .iter()
        .filter(|ep| ep.version_group != ep.pos.id)
        .map(|ep| (ep.pos.id, ep.version_group))
        .collect();
    if primary_of.is_empty() {
        return;
    }
    for ep in projected {
        ep.version_group = chain_root(ep.pos.id, &primary_of);
    }
}

/// The root of `id`'s `PrimaryVersionId` chain in `primary_of`; for a chain
/// that loops, the lowest id of the loop.
fn chain_root(id: Uuid, primary_of: &HashMap<Uuid, Uuid>) -> Uuid {
    let mut path = vec![id];
    let mut current = id;
    while let Some(&next) = primary_of.get(&current) {
        if let Some(at) = path.iter().position(|seen| *seen == next) {
            return path[at..].iter().copied().min().unwrap_or(next);
        }
        path.push(next);
        current = next;
    }
    current
}

/// Which episodes of its series a [`projection_query`] reads.
#[derive(Clone, Copy)]
enum Rows<'a> {
    /// All of them. With `version_probe` each row says whether it has a
    /// version: for a batch that reads its other series in part.
    All { version_probe: bool },
    /// Those with these ids, each looked up by its id.
    Ids(&'a [String]),
    /// Those that name one of these ids as their primary, each looked up by
    /// that.
    VersionsOf(&'a [String]),
}

/// The index that lists the episodes of a series by season and episode number.
const BY_SERIES_AND_NUMBER: &str =
    "IX_BaseItems_Type_SeriesPresentationUniqueKey_ParentIndexNumber_IndexNumber";

/// The episode-projection statement of [`FerrofinNextUpService`]'s batch
/// (see `episode_projection`), for the `rows` of the series.
fn projection_query(
    episode_type: &'static str,
    user_id: &str,
    series_keys: &[String],
    access: &Access<'_>,
    rewatching: bool,
    rows: Rows<'_>,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new("SELECT ");
    let in_part = match rows {
        Rows::All { version_probe } => version_probe,
        Rows::Ids(_) | Rows::VersionsOf(_) => true,
    };
    push_projection_columns(&mut qb, user_id, access, rewatching, in_part);
    let user_data = r#"
           LEFT JOIN "UserData" ud ON ud."ItemId" = bi."Id" AND ud."UserId" = "#;
    let looked_up = match rows {
        Rows::All { .. } => None,
        Rows::Ids(ids) => Some((ids, r#""sqlite_autoindex_BaseItems_1" ON bi."Id""#)),
        Rows::VersionsOf(ids) => Some((
            ids,
            r#""IX_BaseItems_PrimaryVersionId" ON bi."PrimaryVersionId""#,
        )),
    };
    if let Some((ids, by)) = looked_up {
        // `CROSS JOIN` and `INDEXED BY`: plan pins. Left to itself SQLite reads
        // every episode of the series for its id, and PostgreSQL's plan would
        // depend on how many ids it expects.
        qb.push(" FROM json_each(")
            .push_bind(serde_json::json!(ids).to_string())
            .push(
                r#") AS k
           CROSS JOIN "BaseItems" bi INDEXED BY "#,
            )
            .push(by)
            .push(r#" = k.value AND bi."Type" = "#)
            .push_bind(episode_type);
        push_series_keys(&mut qb, series_keys);
        qb.push(user_data).push_bind(user_id.to_owned());
        return qb;
    }
    qb.push(
        r#"
           FROM "BaseItems" bi"#,
    )
    .push(user_data)
    .push_bind(user_id.to_owned())
    .push(r#" WHERE bi."Type" = "#)
    .push_bind(episode_type);
    push_series_keys(&mut qb, series_keys);
    if series_keys.len() > 1 {
        // A plan for any values expects ten series and many linked versions, and looks the
        // versions up for each episode. A user may have hundreds of series in progress, and a
        // library hardly has a linked version. The few episodes of one series are read as
        // quickly by that plan, so it is kept.
        qb.plan_each_time();
    }
    qb
}

/// Pushes the columns of a [`ProjectionRow`] for the episode `bi` and the
/// user's row `ud` of it. The played-version flag and its latest date
/// are probed only for `rewatching`, their one reader
/// (`last_played_per_series`), as C# builds `playedByGroupPrimary` only then;
/// otherwise they are `FALSE, NULL`. Whether an item names the episode as its
/// primary is probed only for a batch that reads its series `in_part`
/// (`projection_from_last_watched`). The flags are `TRUE` and `FALSE`, not
/// `1` and `0`: PostgreSQL reads a `bool` only from a boolean.
fn push_projection_columns(
    qb: &mut QueryBuilder<'_>,
    user_id: &str,
    access: &Access<'_>,
    rewatching: bool,
    in_part: bool,
) {
    qb.push(
        r#"bi."SeriesPresentationUniqueKey", bi."Id",
                  bi."ParentIndexNumber", bi."IndexNumber", bi."PremiereDate",
                  bi."IsVirtualItem", bi."PrimaryVersionId",
                  ud."Played", ud."PlaybackPositionTicks", ud."LastPlayedDate",
                  CASE WHEN 1 = 1"#,
    );
    push_access(qb, access);
    qb.push(" THEN TRUE ELSE FALSE END,");
    // The linked-version probe runs only for a row that is not played itself:
    // `Projection::add` reads the flag off an episode's first row, and only
    // when that row is not played.
    qb.push(
        r#"
            CASE WHEN ud."Played" = 1 THEN FALSE ELSE "#,
    );
    push_linked_version_played(qb, user_id);
    qb.push(" END,");
    if rewatching {
        // `CROSS JOIN`: a plan pin. Left to itself the planner starts the two
        // version probes from every Played row of the user's and filters by
        // `PrimaryVersionId`, costing each episode the whole watch history;
        // pinned, they seek the episode's versions and then each version's row.
        // The user is in the `ON` because PostgreSQL's text looks a row up by
        // that alone.
        qb.push(
            r#"
            EXISTS (SELECT 1 FROM "BaseItems" v
                    CROSS JOIN "UserData" r ON r."ItemId" = v."Id" AND r."UserId" = "#,
        )
        .push_bind(user_id.to_owned())
        .push(
            r#" AND r."Played" = 1 WHERE v."PrimaryVersionId" = bi."Id"),
            (SELECT MAX(r."LastPlayedDate") FROM "BaseItems" v
             CROSS JOIN "UserData" r ON r."ItemId" = v."Id" AND r."UserId" = "#,
        )
        .push_bind(user_id.to_owned())
        .push(r#" AND r."Played" = 1 WHERE v."PrimaryVersionId" = bi."Id"), FALSE"#);
    } else if in_part {
        // `IS NOT NULL` is the condition of the index of versions. PostgreSQL
        // may collect the primaries of all versions once instead of looking
        // each episode up, and without it would read every item for them.
        qb.push(
            r#" FALSE, NULL,
            EXISTS (SELECT 1 FROM "BaseItems" v WHERE v."PrimaryVersionId" = bi."Id"
                    AND v."PrimaryVersionId" IS NOT NULL)"#,
        );
    } else {
        qb.push(" FALSE, NULL, FALSE");
    }
}

/// Pushes the `LinkedChildren` arm of `DescendantQueryHelper.IsPlayedBy` for
/// the episode `bi`: a version linked under it has a Played row of the user's.
fn push_linked_version_played(qb: &mut QueryBuilder<'_>, user_id: &str) {
    qb.push(
        r#"EXISTS (SELECT 1 FROM "LinkedChildren" lc
                    JOIN "UserData" cu ON cu."ItemId" = lc."ChildId"
                    WHERE lc."ParentId" = bi."Id" AND lc."ChildType" IN ("#,
    )
    .push_bind(i32::from(LinkedChildType::LocalAlternateVersion))
    .push(", ")
    .push_bind(i32::from(LinkedChildType::LinkedAlternateVersion))
    .push(r#") AND cu."UserId" = "#)
    .push_bind(user_id.to_owned())
    .push(r#" AND cu."Played" = 1)"#);
}

/// The statement of a batch without rewatching
/// (`projection_from_last_watched`): the [`ProjectionRow`]s of each series in
/// `series_keys` from its last watched episode to the next one the user can
/// be given, both included, and none of a series that has no last watched
/// episode. Those are the rows the two picks are made from, however far into
/// the series the user is.
///
/// For each key it walks the series' index backwards, from the highest season
/// and episode number, to the first episode the user has played (`lw`): the
/// row `highest_position` picks from a whole series, or one that ties with
/// it. A missing number sorts lowest there as in `sort_key`. From that
/// episode it walks on to the first later one that is in the unplayed pool
/// (`nx`): the row `first_after` picks, or one that ties with it. The rows
/// from the first to the second are one range of the same index, which holds
/// every row that ties with either and no other row of a pool. Without a
/// later episode the range ends where it starts.
///
/// A row value with a missing number compares as unknown from that number on.
/// So a last watched episode without a season number yields no row, and one
/// without an episode number none that is played, and the batch then reads
/// the series whole, as it must: the next episode is then looked for from the
/// start. A next episode without an episode number would end the range before
/// itself, so it yields no row either.
///
/// shortcut: the walk to the last watched episode passes every episode after
/// it, 0.4 µs each on SQLite, so the read gains less the earlier in a series
/// the user is; gl-2366 is the read that does not walk.
///
/// `CROSS JOIN` and `INDEXED BY` are plan pins. No request sends the statement
/// to PostgreSQL yet (gl-2366), but its tests do: there the pins have it read
/// one series at a time through that index too, and the order is taken off a
/// nested query because PostgreSQL's text gives an order of `BaseItems` rows a
/// last key (`FerrofinSeq`), with which it sorts every played episode of the
/// series instead of stopping at the first.
fn last_watched_query(
    episode_type: &'static str,
    user_id: &str,
    series_keys: &BTreeSet<&str>,
    access: &Access<'_>,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new("SELECT ");
    push_projection_columns(&mut qb, user_id, access, false, true);
    qb.push(" FROM json_each(")
        .push_bind(serde_json::json!(series_keys).to_string())
        .push(
            r#") AS k
           CROSS JOIN "BaseItems" lw INDEXED BY "sqlite_autoindex_BaseItems_1"
             ON lw."Id" = "#,
        );
    push_pick(&mut qb, episode_type, user_id, access, Pick::LastWatched);
    qb.push(
        r#"
           CROSS JOIN "BaseItems" nx INDEXED BY "sqlite_autoindex_BaseItems_1"
             ON nx."IndexNumber" IS NOT NULL AND nx."Id" = COALESCE("#,
    );
    push_pick(&mut qb, episode_type, user_id, access, Pick::Next);
    qb.push(format!(
        r#", lw."Id")
           CROSS JOIN "BaseItems" bi INDEXED BY "{BY_SERIES_AND_NUMBER}"
             ON bi."Type" = "#
    ))
    .push_bind(episode_type)
    .push(
        r#" AND bi."SeriesPresentationUniqueKey" = k.value
             AND (bi."ParentIndexNumber", bi."IndexNumber")
                 >= (lw."ParentIndexNumber", lw."IndexNumber")
             AND (bi."ParentIndexNumber", bi."IndexNumber")
                 <= (nx."ParentIndexNumber", nx."IndexNumber")
           LEFT JOIN "UserData" ud ON ud."ItemId" = bi."Id" AND ud."UserId" = "#,
    )
    .push_bind(user_id.to_owned());
    qb
}

/// An episode [`last_watched_query`] looks for in the pools of a series.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// The played one with the highest season and episode number.
    LastWatched,
    /// The first after the episode `lw` that is on disk and not played.
    Next,
}

/// Pushes a query for the id of `pick` in the series `k.value`: the first
/// such episode on a walk of the series' index, backwards for the last
/// watched one and forwards from it for the next. An episode is in a pool
/// when it is no special and the user may be given it
/// ([`ProjectedEpisode::in_pools`]), and played as `played_by` says.
fn push_pick(
    qb: &mut QueryBuilder<'_>,
    episode_type: &'static str,
    user_id: &str,
    access: &Access<'_>,
    pick: Pick,
) {
    let next = pick == Pick::Next;
    qb.push(format!(
        r#"(
               SELECT x.id FROM (
                   SELECT bi."Id" AS id, bi."ParentIndexNumber" AS season,
                          bi."IndexNumber" AS episode
                   FROM "BaseItems" bi INDEXED BY "{BY_SERIES_AND_NUMBER}"
                   WHERE bi."Type" = "#
    ))
    .push_bind(episode_type)
    .push(
        r#" AND bi."SeriesPresentationUniqueKey" = k.value
                     AND (bi."ParentIndexNumber" IS NULL OR bi."ParentIndexNumber" <> 0)"#,
    );
    if next {
        qb.push(
            r#"
                     AND (bi."ParentIndexNumber", bi."IndexNumber")
                         > (lw."ParentIndexNumber", lw."IndexNumber")
                     AND bi."IsVirtualItem" = 0"#,
        );
    }
    push_access(qb, access);
    qb.push(if next { " AND NOT " } else { " AND " })
        .push(
            r#"(EXISTS (SELECT 1 FROM "UserData" pu WHERE pu."ItemId" = bi."Id"
                                  AND pu."UserId" = "#,
        )
        .push_bind(user_id.to_owned())
        .push(r#" AND pu."Played" = 1) OR "#);
    push_linked_version_played(qb, user_id);
    qb.push(if next {
        ")\n               ) AS x ORDER BY x.season, x.episode LIMIT 1)"
    } else {
        ")\n               ) AS x ORDER BY x.season DESC, x.episode DESC LIMIT 1)"
    });
}

/// The episode-projection statement the next-up batch sends for
/// `series_keys` keys, confined to `top_parents`, restricted as `filter`
/// says, with or without `rewatching` — the SQL text only, for the plan pin
/// in `tests/`.
#[must_use]
pub fn next_up_projection_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
    rewatching: bool,
) -> String {
    let keys: Vec<String> = Vec::from_fn(series_keys, |n| n.to_string());
    let access = Access {
        filter,
        top_parents,
    };
    let rows = Rows::All {
        version_probe: false,
    };
    projection_query("Episode", "user", &keys, &access, rewatching, rows)
        .sql()
        .to_owned()
}

/// The statement a next-up batch without rewatching reads its series from
/// their last watched episodes to the next ones with, confined to `top_parents` and
/// restricted as `filter` says: the SQL text only, for the plan pin in
/// `tests/`.
#[must_use]
pub fn next_up_last_watched_sql(filter: &InternalItemsQuery, top_parents: &[Uuid]) -> String {
    let access = Access {
        filter,
        top_parents,
    };
    last_watched_query("Episode", "user", &BTreeSet::new(), &access)
        .sql()
        .to_owned()
}

/// The episode-projection statement a next-up batch without rewatching sends
/// for `ids` episodes of `series_keys` series, each asked for by its id: the
/// SQL text only, for the plan pin in `tests/`.
#[must_use]
pub fn next_up_episodes_by_id_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
    ids: usize,
) -> String {
    let ids: Vec<String> = Vec::from_fn(ids, |n| n.to_string());
    projection_of_sql(filter, top_parents, series_keys, Rows::Ids(&ids))
}

/// The episode-projection statement a next-up batch without rewatching sends
/// for every episode of `series_keys` series that have no last watched
/// episode to read from: the SQL text only, for the plan pin in `tests/`.
#[must_use]
pub fn next_up_whole_series_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
) -> String {
    let rows = Rows::All {
        version_probe: true,
    };
    projection_of_sql(filter, top_parents, series_keys, rows)
}

/// The episode-projection statement a next-up batch without rewatching sends
/// for the versions of `ids` episodes among those of `series_keys` series:
/// the SQL text only, for the plan pin in `tests/`.
#[must_use]
pub fn next_up_versions_of_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
    ids: usize,
) -> String {
    let ids: Vec<String> = Vec::from_fn(ids, |n| n.to_string());
    projection_of_sql(filter, top_parents, series_keys, Rows::VersionsOf(&ids))
}

/// The text of [`projection_query`] without rewatching for `rows` of
/// `series_keys` series.
fn projection_of_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
    rows: Rows<'_>,
) -> String {
    let keys: Vec<String> = Vec::from_fn(series_keys, |n| n.to_string());
    let access = Access {
        filter,
        top_parents,
    };
    projection_query("Episode", "user", &keys, &access, false, rows)
        .sql()
        .to_owned()
}

/// A row of the specials statement: `(series key, id, season, episode,
/// premiere date, Data, place in the order the items were added)`.
type SpecialRow = (
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    DateTimeText,
    Option<String>,
    i64,
);

/// The specials statement of [`FerrofinNextUpService`]'s batch (see
/// `fetch_specials`): C#'s `specialsQuery` filter, selecting only the columns
/// the specials merge reads. It reads `Data` whole, not its three `Airs*`
/// members through `json_extract`: `serde_json`'s read, which `aired_order`
/// makes, and SQLite's JSON functions disagree on some blobs (a repeated
/// member, `-0`, `true`, an integer past `i64`, a blob `serde_json` rejects
/// elsewhere), and a blob that is no JSON at all would fail the statement.
fn specials_query(
    episode_type: &'static str,
    series_keys: &[String],
    access: &Access<'_>,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(
        r#"SELECT bi."SeriesPresentationUniqueKey", bi."Id",
                  bi."ParentIndexNumber", bi."IndexNumber", bi."PremiereDate",
                  bi."Data", bi.rowid
           FROM "BaseItems" bi WHERE bi."Type" = "#,
    );
    qb.push_bind(episode_type)
        .push(r#" AND bi."ParentIndexNumber" = 0 AND bi."IsVirtualItem" = 0"#);
    push_series_keys(&mut qb, series_keys);
    push_access(&mut qb, access);
    qb
}

/// The specials statement the next-up batch sends for `series_keys` keys,
/// confined to `top_parents` and restricted as `filter` says — the SQL text
/// only, for the plan pin in `tests/`.
#[must_use]
pub fn next_up_specials_sql(
    filter: &InternalItemsQuery,
    top_parents: &[Uuid],
    series_keys: usize,
) -> String {
    let keys: Vec<String> = Vec::from_fn(series_keys, |n| n.to_string());
    let access = Access {
        filter,
        top_parents,
    };
    specials_query("Episode", &keys, &access).sql().to_owned()
}

/// The access scope of one batch: the resolved query and the libraries its
/// pools are confined to.
struct Access<'a> {
    filter: &'a InternalItemsQuery,
    top_parents: &'a [Uuid],
}

/// Pushes C# `ApplyAccessFiltering` on `bi` for the batch's scope
/// ([`push_access_filter`]); its libraries may drive the pools' seeks.
fn push_access(qb: &mut QueryBuilder<'_>, access: &Access<'_>) {
    push_access_filter(qb, access.filter, access.top_parents, TopParentTerm::Seek);
}

/// Pushes ` AND bi."SeriesPresentationUniqueKey" IN (…)` (`NULL` when empty).
fn push_series_keys(qb: &mut QueryBuilder<'_>, series_keys: &[String]) {
    qb.push(r#" AND bi."SeriesPresentationUniqueKey" IN ("#);
    if series_keys.is_empty() {
        qb.push("NULL");
    } else {
        let mut keys = qb.separated(", ");
        for key in ferrofin_db::padded_in_list(series_keys) {
            keys.push_bind(key.clone());
        }
    }
    qb.push(")");
}

/// Partitions the non-special projected rows into each series' played /
/// unplayed pools ([`ProjectedEpisode::in_pools`]).
fn partition_pools(projected: &[ProjectedEpisode]) -> HashMap<&str, SeriesEpisodes> {
    let mut by_key: HashMap<&str, SeriesEpisodes> = HashMap::new();
    for ep in projected {
        if !ep.in_pools() {
            continue;
        }
        let bucket = by_key.entry(ep.key.as_str()).or_default();
        if ep.played_by {
            bucket.played.push(ep.pos);
        } else if ep.pos.is_real {
            bucket.unplayed.push(ep.pos);
        }
    }
    by_key
}

/// Applies `pick` to each series' played pool, keeping the series that have
/// an answer.
fn pick_per_series<'a>(
    by_key: &HashMap<&'a str, SeriesEpisodes>,
    pick: fn(&[EpisodePos]) -> Option<EpisodePos>,
) -> HashMap<&'a str, EpisodePos> {
    by_key
        .iter()
        .filter_map(|(key, episodes)| pick(&episodes.played).map(|pos| (*key, pos)))
        .collect()
}

/// Rewatching mode's "last watched by date" per series
/// (`NextUpService.cs:121-158`): among the accessible non-special rows —
/// virtual ones too — with a Played row credited to them, the most recently
/// played.
fn last_played_per_series(projected: &[ProjectedEpisode]) -> HashMap<&str, EpisodePos> {
    let mut by_key: HashMap<&str, Vec<EpisodePos>> = HashMap::new();
    for ep in projected {
        if ep.in_pools() && ep.rewatch_played {
            by_key.entry(ep.key.as_str()).or_default().push(ep.pos);
        }
    }
    by_key
        .into_iter()
        .filter_map(|(key, positions)| most_recently_played(&positions).map(|pos| (key, pos)))
        .collect()
}

/// Merges two user-data readings of the same episode: played if any key says
/// so, the furthest resume position, the most recent play date.
fn merge_user_data(a: &NextUpEpisodeUserData, b: &NextUpEpisodeUserData) -> NextUpEpisodeUserData {
    NextUpEpisodeUserData {
        played: a.played || b.played,
        playback_position_ticks: a.playback_position_ticks.max(b.playback_position_ticks),
        last_played_date: a.last_played_date.max(b.last_played_date),
        played_versions: Vec::new(),
    }
}

/// The per-episode user-data facts with the resume position and play date
/// taken over each episode's whole version group — C# `GetAllVersions()`:
/// `DetermineNextEpisode` drops a pick whose resume progress lives on an
/// alternate version, and `GetMostRecentlyPlayedVersion` dates the last
/// watched episode by whichever version was played last
/// (`VersionPlaybackSelector.SelectMostRecentlyPlayed`). The first that
/// `GetAllVersions` lists wins a tie: the episode itself, then its primary, then
/// the other alternates. When one of those two has the latest date, no other
/// alternate is kept; else every one with that date is, since only
/// [`VersionRows`] knows their order. `played` stays the episode's own row, as
/// `GetUserData(user, episode)` reads it.
fn merge_version_groups(projected: &[ProjectedEpisode]) -> HashMap<Uuid, NextUpEpisodeUserData> {
    // Of each group: the furthest position, the latest date, whether the primary
    // has that date, and the alternates that have it.
    type GroupFacts = (i64, Option<DateTime<Utc>>, bool, Vec<Uuid>);
    let mut groups: HashMap<Uuid, GroupFacts> = HashMap::new();
    for ep in projected {
        let (ticks, latest, primary, versions) = groups.entry(ep.version_group).or_default();
        let date = ep.user_data.last_played_date;
        *ticks = (*ticks).max(ep.user_data.playback_position_ticks);
        if date > *latest {
            *latest = date;
            *primary = false;
            versions.clear();
        }
        if date.is_some() && date == *latest {
            if ep.is_version {
                versions.push(ep.pos.id);
            } else {
                *primary = true;
            }
        }
    }
    projected
        .iter()
        .filter_map(|ep| {
            let (ticks, latest, primary, versions) = groups.get(&ep.version_group)?;
            let first = *primary || ep.user_data.last_played_date == *latest;
            let facts = NextUpEpisodeUserData {
                played: ep.user_data.played,
                playback_position_ticks: *ticks,
                last_played_date: *latest,
                played_versions: versions
                    .iter()
                    .copied()
                    .filter(|id| !first || *id == ep.pos.id)
                    .collect(),
            };
            Some((ep.pos.id, facts))
        })
        .collect()
}

/// Copies the user-data facts of every episode `batch` names into
/// [`NextUpEpisodeBatchResult::user_data`].
fn attach_user_data(
    batch: &mut NextUpEpisodeBatchResult,
    user_data: &HashMap<Uuid, NextUpEpisodeUserData>,
) {
    let ids = [
        &batch.last_watched,
        &batch.next_up,
        &batch.last_watched_for_rewatching,
        &batch.next_played_for_rewatching,
    ]
    .into_iter()
    .flatten()
    .chain(&batch.specials)
    .map(|episode| &episode.id);
    for id in ids {
        if let Some(facts) = Uuid::parse_str(id).ok().and_then(|id| user_data.get(&id)) {
            batch.user_data.insert(id.clone(), facts.clone());
        }
    }
}

/// Appends `?, ?, …` of length `n` (at least one, `NULL` when empty).
fn push_key_placeholders(sql: &mut String, n: usize) {
    if n == 0 {
        sql.push_str("NULL");
        return;
    }
    for i in 0..n {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
    }
}

/// The `(season, episode)` sort key of an episode row, missing numbers sorting
/// lowest (`i64::MIN`), matching the C# nullable ordering.
fn sort_key(season: Option<i64>, episode: Option<i64>) -> (i64, i64) {
    (season.unwrap_or(i64::MIN), episode.unwrap_or(i64::MIN))
}

// Two episodes can share both numbers, and a season marked as watched gives its
// episodes one date. Upstream then takes the row its statement reads first, and
// that statement names no order (`NextUpService.cs:113-117,152-155,237-240,
// 295-298`); a live v12.4 answers with the lowest id, so each pick below does too.

/// The highest-numbered episode in a group (last watched).
fn highest_position(positions: &[EpisodePos]) -> Option<EpisodePos> {
    positions
        .iter()
        .max_by_key(|p| (sort_key(p.season, p.episode), Reverse(p.id)))
        .copied()
}

/// The most recently played episode in a group (rewatching's "last watched by
/// date"): C# `OrderByDescending(LastPlayedDate).DistinctBy(key)`, so a dated
/// row beats an undated one.
fn most_recently_played(positions: &[EpisodePos]) -> Option<EpisodePos> {
    positions
        .iter()
        .max_by_key(|p| (p.last_played, Reverse(p.id)))
        .copied()
}

/// The first episode strictly after `after` (or the very first when `after` is
/// `None`), in season/episode order.
fn first_after(positions: &[EpisodePos], after: Option<(i64, i64)>) -> Option<EpisodePos> {
    positions
        .iter()
        .filter(|p| after.is_none_or(|pos| sort_key(p.season, p.episode) > pos))
        .min_by_key(|p| (sort_key(p.season, p.episode), p.id))
        .copied()
}

/// The statement of [`next_up_series_keys_sql`] with its binds.
fn series_keys_query(
    user_id: &str,
    episode_type: &str,
    top_parents: &[Uuid],
    descendants: Option<&DescendantQueryRoots>,
    date_cutoff: DateTime<Utc>,
    limit: Option<i32>,
) -> QueryBuilder<'static> {
    let top_parents = ferrofin_db::padded_in_list(top_parents);
    let sql = next_up_series_keys_sql(top_parents.len(), descendants.is_some(), limit.is_some());
    let mut query = sql::query(sql::AssertSqlSafe(sql))
        .bind(user_id.to_owned())
        .bind(episode_type.to_owned())
        .bind(PLACEHOLDER_ID);
    for id in top_parents {
        query = query.bind(guid_to_db(*id));
    }
    for bind in descendants.into_iter().flat_map(linked_descendant_binds) {
        query = query.bind(bind);
    }
    query = query.bind(datetime_to_db(date_cutoff));
    if let Some(limit) = limit {
        // C# `Take(n)` with `n <= 0` yields nothing; SQLite reads a
        // negative `LIMIT` as "no limit".
        query = query.bind(i64::from(limit.max(0)));
    }
    let (sql, binds) = query.into_parts();
    let mut query = QueryBuilder::with_arguments(sql.as_str(), binds);
    if descendants.is_none() {
        // After five runs PostgreSQL may keep a plan made for no particular user, which reads
        // whole tables: with ten items played the statement then takes 2.3 ms, not 0.3
        // (gl-2347). In a collection the user's own plan is no better, and costs its planning.
        query.plan_each_time();
    }
    query
}

/// The series-keys aggregate for next-up, with `parents` bound `TopParentId`
/// placeholders, when `descendants` the box set's descendant set
/// (`LINKED_DESCENDANT_IDS`, gl-36), and when `limited` a trailing bound
/// `LIMIT`.
///
/// Bind order: user id, episode type, placeholder id, the parents, the
/// descendant set's three binds, the cutoff, then the limit.
///
/// v12's rows (`NextUpService.GetNextUpSeriesKeys`: the episodes of the
/// libraries joined to the user's `UserData`, grouped by series key, those
/// whose newest `LastPlayedDate` is at or after the cutoff, newest first),
/// read from the user's side: the user's `UserData` rows off their covering
/// index, and the item of each one played since the cutoff by its primary
/// key.
///
/// - `CROSS JOIN`: a plan pin, it keeps the read on the user's rows. Left to
///   itself the planner walks every episode of the libraries and seeks
///   `UserData` for each: 3.1 ms for 7,490 episodes against 1.3 for a
///   4,886-row history, the statement alone on a copy of the bench corpus
///   database.
/// - The cost follows the user's history where it followed the libraries'
///   episodes: every row of the user is walked (no index puts the date
///   before the item), and each one since the cutoff is one item read. With
///   8,000 played tracks added to that history this statement takes 4.3 ms
///   and the one it replaces 3.3.
/// - `+bi."TopParentId"`: a plan pin, it makes the library list a test of
///   the row read, one lookup whatever its length. Without it the planner
///   seeks an index once per library per `UserData` row: 5,044 × 1,975
///   probes and 1.4 s when the scope was every folder of the bench fixture.
///   `tests/next_up_query_plan.rs` pins both.
/// - The cutoff is tested on the row: a series passes upstream's
///   `HAVING MAX(LastPlayedDate) >= cutoff` exactly when one of its rows
///   does, and that row holds the maximum.
/// - `key ASC` orders series played at the same instant (marked played
///   together) as the walk by series key ordered them.
/// - PostgreSQL has neither pin: its text is a plain `JOIN` without the `+`.
///   Outside a box set its planner picks the join for the user the
///   statement is planned for (`series_keys_query`): the item of each row
///   for a short history, as above, every episode of the libraries for a
///   long one. Both read three columns of rows that have more than seventy,
///   so the index `FerrofinIX_BaseItems_SeriesKeys` holds those three by
///   id, and the planner reads it in place of the rows once a vacuum has
///   marked their pages all-visible. From the rows, the long history's join
///   took 3.1 ms of a 6.9 ms request (gl-2361). The pin was tried on
///   PostgreSQL too (`CROSS JOIN LATERAL`, the statement alone): no faster
///   for a history of 4,096 dated rows, and for one of 12,096 it took
///   10.1 ms where the statement without it takes 3.4.
#[must_use]
pub fn next_up_series_keys_sql(parents: usize, descendants: bool, limited: bool) -> String {
    let mut sql = String::from(
        r#"SELECT bi."SeriesPresentationUniqueKey" AS key,
                  MAX(ud."LastPlayedDate") AS last_played
           FROM "UserData" ud
           CROSS JOIN "BaseItems" bi ON bi."Id" = ud."ItemId"
           WHERE ud."UserId" = ?
             AND bi."Type" = ?
             AND ud."ItemId" <> ?
             AND bi."SeriesPresentationUniqueKey" IS NOT NULL
             AND +bi."TopParentId" IN ("#,
    );
    push_key_placeholders(&mut sql, parents);
    sql.push(')');
    if descendants {
        sql.push_str(r#" AND bi."Id" IN ("#);
        sql.push_str(&LINKED_DESCENDANT_IDS.join("?"));
        sql.push_str("?)");
    }
    sql.push_str(
        r#" AND ud."LastPlayedDate" >= ?
           GROUP BY bi."SeriesPresentationUniqueKey"
           ORDER BY last_played DESC, key ASC"#,
    );
    if limited {
        sql.push_str(" LIMIT ?");
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::{EpisodePos, FerrofinNextUpService, ProjectedEpisode, merge_version_groups};
    use crate::test_support::{
        clear_index_number, corrupt_last_played_date, seed_episode, seed_folder_item,
        seed_item_with_data, seed_named_user, seed_user, seed_user_data, seed_user_with_defaults,
        test_db,
    };
    use chrono::{DateTime, TimeDelta, Utc};
    use ferrofin_db::Database;
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_db::enums::PreferenceKind;
    use ferrofin_db::sql;
    use ferrofin_db::store::{datetime_to_db, guid_to_db};
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::options::InternalItemsQuery;
    use ferrofin_traits::persistence::{
        NextUpEpisode, NextUpEpisodeBatchResult, NextUpEpisodeUserData, NextUpService,
    };
    use rstest::rstest;
    use uuid::Uuid;

    use crate::tv_series_manager::aired_order;

    /// Parses an RFC3339 timestamp into a UTC datetime for seeding user-data.
    fn ts(s: &str) -> DateTime<Utc> {
        s.parse().expect("valid timestamp")
    }

    fn query_for(user: UserEntity, top_parent: Uuid) -> InternalItemsQuery {
        InternalItemsQuery {
            user: Some(std::sync::Arc::new(user)),
            top_parent_ids: vec![top_parent],
            ..Default::default()
        }
    }

    /// Runs one fixture statement with string binds. A number goes in the
    /// statement's text: PostgreSQL takes no string for a number column.
    async fn exec(db: &Database, sql: impl sql::SqlSafeStr, binds: &[&str]) {
        let mut query = sql::query(sql);
        for bind in binds {
            query = query.bind((*bind).to_owned());
        }
        query.execute(db.writer()).await.expect("fixture statement");
    }

    /// Links `alternate` onto `primary` as an alternate version (what
    /// `MergeVersions` writes).
    async fn set_primary_version(db: &Database, alternate: Uuid, primary: Uuid) {
        exec(
            db,
            r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?1 WHERE "Id" = ?2"#,
            &[&guid_to_db(primary), &guid_to_db(alternate)],
        )
        .await;
    }

    /// Sets the user's resume position on an item's user-data row.
    async fn set_resume_position(db: &Database, user: Uuid, item: Uuid, ticks: i64) {
        exec(
            db,
            sql::AssertSqlSafe(format!(
                r#"UPDATE "UserData" SET "PlaybackPositionTicks" = {ticks}
                   WHERE "UserId" = ?1 AND "ItemId" = ?2"#
            )),
            &[&guid_to_db(user), &guid_to_db(item)],
        )
        .await;
    }

    #[tokio::test]
    async fn series_keys_ordered_by_recent_play() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let s1e1 = Uuid::new_v4();
        let s2e1 = Uuid::new_v4();
        let s3e1 = Uuid::new_v4();
        seed_episode(&db, s1e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, s2e1, "series-b", 1, 1, false, Some(top)).await;
        seed_episode(&db, s3e1, "series-c", 1, 1, false, Some(top)).await;
        // series-b and series-c watched most recently, at one instant (marked
        // played together): they come in key order.
        seed_user_data(&db, user_id, s3e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, s1e1, true, Some(ts("2020-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, s2e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let cutoff = "2000-01-01T00:00:00Z".parse().unwrap();
        let keys = svc
            .get_next_up_series_keys(&query_for(user, top), cutoff)
            .await
            .expect("keys");
        assert_eq!(keys, ["series-b", "series-c", "series-a"]);
    }

    /// The scope the manager hands over is the user's library folders; on a
    /// Jellyfin database those are virtual `CollectionFolder`s whose items hang
    /// off the `PhysicalFolderIds` in their `Data` blob — the
    /// `GetTopParentIdsForQuery` translation `LibraryManager.GetNextUpSeriesKeys`
    /// applies before the statement runs.
    #[tokio::test]
    async fn series_keys_scope_expands_a_collection_folder_to_its_physical_folders() {
        let db = test_db().await;
        let library = Uuid::new_v4();
        let physical = Uuid::new_v4();
        let other_physical = Uuid::new_v4();
        seed_item_with_data(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            "Shows",
            &format!(r#"{{"PhysicalFolderIds":["{}"]}}"#, physical.simple()),
        )
        .await;
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let inside = Uuid::new_v4();
        let outside = Uuid::new_v4();
        seed_episode(&db, inside, "series-a", 1, 1, false, Some(physical)).await;
        seed_episode(&db, outside, "series-b", 1, 1, false, Some(other_physical)).await;
        seed_user_data(&db, user_id, inside, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(
            &db,
            user_id,
            outside,
            true,
            Some(ts("2021-01-01T00:00:00Z")),
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let keys = svc
            .get_next_up_series_keys(&query_for(user, library), ts("2000-01-01T00:00:00Z"))
            .await
            .expect("keys");
        assert_eq!(keys, vec!["series-a".to_owned()]);
    }

    /// A view scope stands for the libraries behind it (`GetTopParentIdsForQuery`,
    /// which `SetTopParentIdsOrAncestors` runs on every parent): a grouped view
    /// for each library the user grouped into it, a view with a
    /// `DisplayParentId` for that library, each library by its
    /// `PhysicalFolderIds` and itself. No row carries a view as its
    /// `TopParentId`. A view that stands for no library — a movies view when
    /// only TV libraries are grouped — matches nothing, never the whole server,
    /// in the keys statement and in the batch alike.
    #[tokio::test]
    async fn series_keys_scope_resolves_a_view_to_the_libraries_behind_it() {
        let db = test_db().await;
        let id = |n: u128| Uuid::from_u128(0x1120_0000 + n);
        let (grouped_one, grouped_two, ungrouped) = (id(1), id(2), id(3));
        let (tv_view, movies_view, library_view) = (id(4), id(5), id(6));
        // An adopted library: its items hang off the physical folder.
        let physical = id(8);
        seed_item_with_data(
            &db,
            grouped_one,
            BaseItemKind::CollectionFolder,
            "Shows One",
            &format!(
                r#"{{"CollectionType":"tvshows","PhysicalFolderIds":["{}"]}}"#,
                physical.simple()
            ),
        )
        .await;
        for (library, name) in [(grouped_two, "Shows Two"), (ungrouped, "Shows Three")] {
            seed_item_with_data(
                &db,
                library,
                BaseItemKind::CollectionFolder,
                name,
                r#"{"CollectionType":"tvshows"}"#,
            )
            .await;
        }
        let user = seed_user_with_defaults(&db, id(7)).await;
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            PreferenceKind::GroupedFolders,
            &[guid_to_db(grouped_one), guid_to_db(grouped_two)],
        )
        .await
        .expect("group the libraries");
        for (view, data) in [
            (tv_view, r#"{"ViewType":"tvshows"}"#.to_owned()),
            (movies_view, r#"{"ViewType":"movies"}"#.to_owned()),
            (
                library_view,
                format!(r#"{{"ViewType":"tvshows","DisplayParentId":"{ungrouped}"}}"#),
            ),
        ] {
            seed_item_with_data(&db, view, BaseItemKind::UserView, "View", &data).await;
        }

        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (in_physical, in_grouped, in_ungrouped, next) = (id(10), id(11), id(12), id(13));
        seed_episode(&db, in_physical, "series-a", 1, 1, false, Some(physical)).await;
        seed_episode(&db, in_grouped, "series-b", 1, 1, false, Some(grouped_two)).await;
        seed_episode(&db, next, "series-b", 1, 2, false, Some(grouped_two)).await;
        seed_episode(&db, in_ungrouped, "series-c", 1, 1, false, Some(ungrouped)).await;
        for (episode, played) in [
            (in_physical, "2019-01-01T00:00:00Z"),
            (in_grouped, "2021-01-01T00:00:00Z"),
            (in_ungrouped, "2020-01-01T00:00:00Z"),
        ] {
            seed_user_data(&db, user_id, episode, true, Some(ts(played))).await;
        }

        let svc = FerrofinNextUpService::new(db);
        let keys = |view| {
            let query = query_for(user.clone(), view);
            let svc = svc.clone();
            async move {
                svc.get_next_up_series_keys(&query, ts("2000-01-01T00:00:00Z"))
                    .await
                    .expect("keys")
            }
        };
        assert_eq!(
            keys(tv_view).await,
            vec!["series-b".to_owned(), "series-a".to_owned()]
        );
        assert_eq!(keys(library_view).await, vec!["series-c".to_owned()]);
        assert_eq!(keys(movies_view).await, Vec::<String>::new());

        // A batch given a scope reads it the same way. The manager hands the
        // batch none (as upstream does), so this guards the service's contract.
        let next_up = |view| {
            let query = query_for(user.clone(), view);
            let svc = svc.clone();
            async move {
                svc.get_next_up_episodes_batch(&query, &["series-b".to_owned()], false, false)
                    .await
                    .expect("batch")
                    .get("series-b")
                    .and_then(|result| result.next_up.as_ref().map(|e| e.id.clone()))
            }
        };
        assert_eq!(next_up(tv_view).await, Some(guid_to_db(next)));
        assert_eq!(next_up(movies_view).await, None);
    }

    /// gl-36 (owner decision 2026-11-02): a box set or playlist scope with
    /// linked children answers the series under its descendant set — a linked
    /// series' episodes (through `AncestorIds`) and a linked episode itself —
    /// within the user's libraries (`AddUserToQuery`), where v12.4's keys
    /// statement ignores `DescendantOfId` and answers the user's whole Next Up.
    /// One with no links is the ancestor arm, which the statement ignores:
    /// nothing, as upstream.
    #[tokio::test]
    async fn series_keys_scope_a_linked_box_set_or_playlist_to_its_descendants() {
        use ferrofin_traits::persistence::LinkedChildrenService as _;
        let db = test_db().await;
        let id = |n: u128| Uuid::from_u128(0x0036_0000 + n);
        let (shows, blocked_shows) = (id(1), id(2));
        for (library, name) in [(shows, "Shows"), (blocked_shows, "Blocked")] {
            seed_item_with_data(
                &db,
                library,
                BaseItemKind::CollectionFolder,
                name,
                r#"{"CollectionType":"tvshows"}"#,
            )
            .await;
        }
        let user = seed_user_with_defaults(&db, id(3)).await;
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            PreferenceKind::BlockedMediaFolders,
            &[guid_to_db(blocked_shows)],
        )
        .await
        .expect("block");
        let user_id = Uuid::parse_str(&user.id).unwrap();

        // Three series, one episode of each played; the third in the library
        // the user is blocked from.
        let mut played = Vec::new();
        for (n, key, library) in [
            (10, "series-a", shows),
            (20, "series-b", shows),
            (30, "series-c", blocked_shows),
        ] {
            let series = id(n);
            seed_folder_item(&db, series, BaseItemKind::Series, key, Some(library)).await;
            for episode in 1..=2 {
                let row = id(n + episode);
                seed_episode(
                    &db,
                    row,
                    key,
                    1,
                    i64::try_from(episode).unwrap(),
                    false,
                    Some(library),
                )
                .await;
                exec(
                    &db,
                    r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#,
                    &[&guid_to_db(row), &guid_to_db(series)],
                )
                .await;
            }
            seed_user_data(
                &db,
                user_id,
                id(n + 1),
                true,
                Some(ts("2021-01-01T00:00:00Z")),
            )
            .await;
            played.push(id(n + 1));
        }

        let (box_set, playlist, empty_set) = (id(40), id(41), id(42));
        seed_folder_item(&db, box_set, BaseItemKind::BoxSet, "Set", None).await;
        seed_folder_item(&db, playlist, BaseItemKind::Playlist, "List", None).await;
        seed_folder_item(&db, empty_set, BaseItemKind::BoxSet, "Empty", None).await;
        let links = crate::FerrofinLinkedChildrenService::new(db.clone());
        for (parent, child) in [(box_set, id(10)), (box_set, id(30)), (playlist, played[1])] {
            links
                .upsert_linked_child(parent, child, 0)
                .await
                .expect("link");
        }

        let svc = FerrofinNextUpService::new(db);
        let keys_limited = |container, limit| {
            let query = InternalItemsQuery {
                user: Some(std::sync::Arc::new(user.clone())),
                descendant_of_id: Some(container),
                limit,
                ..Default::default()
            };
            let svc = svc.clone();
            async move {
                svc.get_next_up_series_keys(&query, ts("2000-01-01T00:00:00Z"))
                    .await
                    .expect("keys")
            }
        };
        let keys = |container| keys_limited(container, None);
        assert_eq!(
            keys(box_set).await,
            vec!["series-a".to_owned()],
            "the linked series' episodes, never the blocked library's"
        );
        assert_eq!(keys(playlist).await, vec!["series-b".to_owned()]);
        assert_eq!(keys(empty_set).await, Vec::<String>::new());
        // The limit binds after the descendant set's three binds and the cutoff.
        assert_eq!(
            keys_limited(box_set, Some(1)).await,
            vec!["series-a".to_owned()]
        );
        assert_eq!(keys_limited(box_set, Some(0)).await, Vec::<String>::new());
    }

    #[tokio::test]
    async fn next_up_picks_episode_after_last_watched() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        // Watched e1 and e2 → next up is e3.
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e2, true, Some(ts("2021-01-02T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
        // The manager's `IUserDataManager` reads, answered from the batch: the
        // last watched row's play date, and no resume progress on the pick.
        let last = series
            .user_data
            .get(&guid_to_db(e2))
            .expect("last watched facts");
        assert!(last.played);
        assert_eq!(last.last_played_date, Some(ts("2021-01-02T00:00:00Z")));
        let next = series
            .user_data
            .get(&guid_to_db(e3))
            .expect("next up facts");
        assert!(!next.played);
        assert_eq!(next.playback_position_ticks, 0);
        assert!(next.last_played_date.is_none());
    }

    /// `GetMostRecentlyPlayedVersion` and `GetPreferredVersion`
    /// (`TVSeriesManager.cs:142-143`, `:258-321`): episode 1 was watched in
    /// its 2160p version (the primary carries only the propagated Played), so
    /// the batch names that version for the last watched episode, and episode
    /// 2 continues in its own 2160p version, matched by the name the shared
    /// file-name prefix leaves, in any case; the rewatching pick's last watched
    /// episode names it too. The primary's source name, or one the pick has no
    /// version of, keeps the pick; so does the primary played at the same
    /// moment, which wins the tie.
    #[tokio::test]
    async fn next_up_continues_in_the_version_played_last() {
        async fn batch(
            svc: &FerrofinNextUpService,
            query: &InternalItemsQuery,
        ) -> ferrofin_traits::persistence::NextUpEpisodeBatchResult {
            svc.get_next_up_episodes_batch(query, &["series-a".to_owned()], false, false)
                .await
                .expect("batch")
                .remove("series-a")
                .expect("series present")
        }
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let (e1, e1_uhd, e2, e2_uhd, e3) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (id, episode, file) in [
            (e1, 1, "Show S01E01 - 1080p.mkv"),
            (e1_uhd, 1, "Show S01E01 - 2160p.mkv"),
            (e2, 2, "Show S01E02 - 1080p.mkv"),
            (e2_uhd, 2, "Show S01E02 - 2160P.mkv"),
            (e3, 3, "Show S01E03.mkv"),
        ] {
            seed_episode(&db, id, "series-a", 1, episode, false, Some(top)).await;
            let path = format!("/tv/Show/Season 1/{file}");
            exec(
                &db,
                r#"UPDATE "BaseItems" SET "Path" = ?1 WHERE "Id" = ?2"#,
                &[&path, &guid_to_db(id)],
            )
            .await;
        }
        set_primary_version(&db, e1_uhd, e1).await;
        set_primary_version(&db, e2_uhd, e2).await;
        seed_user_data(&db, user_id, e1, true, None).await;
        seed_user_data(&db, user_id, e1_uhd, true, Some(ts("2021-01-02T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db.clone());
        let query = query_for(user, top);
        let series = batch(&svc, &query).await;
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        let last = series
            .user_data
            .get(&guid_to_db(e1))
            .expect("last watched facts");
        assert_eq!(last.played_versions, [e1_uhd]);
        assert_eq!(last.last_played_date, Some(ts("2021-01-02T00:00:00Z")));

        let preferred = svc
            .get_preferred_versions(&[(e2, e1, &[e1_uhd]), (e2, e1, &[e1]), (e3, e1, &[e1_uhd])])
            .await
            .expect("preferred versions");
        assert_eq!(preferred, vec![Some(e2_uhd), None, None]);

        // Rewatching: the last watched episode by date carries it too.
        let series = svc
            .get_next_up_episodes_batch(&query, &["series-a".to_owned()], false, true)
            .await
            .expect("batch")
            .remove("series-a")
            .expect("series present");
        let last = series
            .last_watched_for_rewatching
            .as_ref()
            .and_then(|e| series.user_data.get(&e.id))
            .expect("last watched for rewatching facts");
        assert_eq!(last.played_versions, [e1_uhd]);

        // The primary played at the same moment: the episode itself wins the
        // tie, so there is no alternate to continue in.
        exec(
            &db,
            r#"UPDATE "UserData" SET "LastPlayedDate" = ?1 WHERE "ItemId" = ?2"#,
            &[&datetime_to_db(ts("2021-01-02T00:00:00Z")), &guid_to_db(e1)],
        )
        .await;
        let series = batch(&svc, &query).await;
        let last = series
            .user_data
            .get(&guid_to_db(e1))
            .expect("last watched facts");
        assert!(last.played_versions.is_empty(), "{last:?}");
    }

    /// `DetermineNextEpisode` walks `nextEpisode.GetAllVersions()` for resume
    /// progress, so the position must be merged across the version group.
    #[tokio::test]
    async fn resume_position_on_an_alternate_version_reaches_the_primary() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e2_alt = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e2_alt, "series-a", 1, 2, false, Some(top)).await;
        set_primary_version(&db, e2_alt, e2).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        // Half-way through the 4K version of episode 2.
        seed_user_data(
            &db,
            user_id,
            e2_alt,
            false,
            Some(ts("2021-01-02T00:00:00Z")),
        )
        .await;
        set_resume_position(&db, user_id, e2_alt, 5_000).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        let next_id = series
            .next_up
            .as_ref()
            .map(|e| e.id.clone())
            .expect("next up");
        let next = series.user_data.get(&next_id).expect("next up facts");
        assert_eq!(next.playback_position_ticks, 5_000);
        assert!(!next.played);
    }

    /// `GetAllVersions` reaches the local versions of a version merged onto
    /// the primary (they point at the merged version): progress on one is
    /// the primary's too.
    #[tokio::test]
    async fn resume_position_on_a_merged_versions_local_version_reaches_the_primary() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let (e1, e2, merged, local) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for id in [e2, merged, local] {
            seed_episode(&db, id, "series-a", 1, 2, false, Some(top)).await;
        }
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        set_primary_version(&db, merged, e2).await;
        set_primary_version(&db, local, merged).await;
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "OwnerId" = ?1 WHERE "Id" = ?2"#,
            &[&guid_to_db(merged), &guid_to_db(local)],
        )
        .await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, local, false, Some(ts("2021-01-02T00:00:00Z"))).await;
        set_resume_position(&db, user_id, local, 7_000).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        let next_id = series
            .next_up
            .as_ref()
            .map(|e| e.id.clone())
            .expect("next up");
        assert_eq!(next_id, guid_to_db(e2));
        let next = series.user_data.get(&next_id).expect("next up facts");
        assert_eq!(next.playback_position_ticks, 7_000);
        assert_eq!(next.last_played_date, Some(ts("2021-01-02T00:00:00Z")));
    }

    /// Three levels deep — a copy merged onto a version a scan later grouped
    /// as the primary's local version — the copy's progress still reaches
    /// the primary, the root of its chain.
    #[tokio::test]
    async fn resume_position_three_levels_down_reaches_the_root() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (e1, root, local, copy) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        for id in [root, local, copy] {
            seed_episode(&db, id, "series-a", 1, 2, false, Some(top)).await;
        }
        set_primary_version(&db, local, root).await;
        set_primary_version(&db, copy, local).await;
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "OwnerId" = ?1 WHERE "Id" = ?2"#,
            &[&guid_to_db(root), &guid_to_db(local)],
        )
        .await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, copy, false, Some(ts("2021-01-02T00:00:00Z"))).await;
        set_resume_position(&db, user_id, copy, 9_000).await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        let next_id = series.next_up.as_ref().map(|e| e.id.clone());
        assert_eq!(next_id, Some(guid_to_db(root)));
        let next = series.user_data.get(&guid_to_db(root)).expect("facts");
        assert_eq!(next.playback_position_ticks, 9_000);
    }

    /// A pointer chain that loops has no root: its rows group at the loop's
    /// lowest id, from wherever they start.
    #[test]
    fn a_looping_chain_groups_at_its_lowest_id() {
        let (a, b, c) = (Uuid::from_u128(3), Uuid::from_u128(1), Uuid::from_u128(2));
        let primary_of = std::collections::HashMap::from([(a, b), (b, c), (c, b)]);
        for id in [a, b, c] {
            assert_eq!(super::chain_root(id, &primary_of), b);
        }
        let straight = std::collections::HashMap::from([(a, b), (b, c)]);
        assert_eq!(super::chain_root(a, &straight), c);
    }

    /// `ApplyAccessFiltering` keeps the batch rows to primaries (and owned
    /// rows only when they are extras): an alternate version is never the
    /// last watched, the next up or a special — even when only the alternate
    /// was played, the primary carries the propagated played state.
    #[tokio::test]
    async fn alternate_versions_and_owned_items_are_never_picks() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e1_alt = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e2_alt = Uuid::new_v4();
        let owned = Uuid::new_v4();
        let sp = Uuid::new_v4();
        let sp_alt = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e1_alt, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e2_alt, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, owned, "series-a", 1, 3, false, Some(top)).await;
        seed_episode(&db, sp, "series-a", 0, 1, false, Some(top)).await;
        seed_episode(&db, sp_alt, "series-a", 0, 1, false, Some(top)).await;
        set_primary_version(&db, e1_alt, e1).await;
        set_primary_version(&db, e2_alt, e2).await;
        set_primary_version(&db, sp_alt, sp).await;
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "OwnerId" = ?1 WHERE "Id" = ?2"#,
            &[&guid_to_db(e1), &guid_to_db(owned)],
        )
        .await;
        // "No owner" is NULL: 10.11.8 stored the zero GUID, but 0032 (12.0's
        // ChangeOwnerIdToGuid) nulls it and the OwnerId foreign key forbids it
        // from ever being written again.
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "OwnerId" = NULL WHERE "Id" IN (?1, ?2)"#,
            &[&guid_to_db(e2), &guid_to_db(sp)],
        )
        .await;
        seed_user_data(&db, user_id, e1, true, None).await;
        seed_user_data(&db, user_id, e1_alt, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                true,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert_eq!(
            series
                .specials
                .iter()
                .map(|e| e.id.clone())
                .collect::<Vec<_>>(),
            vec![guid_to_db(sp)]
        );
    }

    /// `GetMostRecentlyPlayedVersion` dates the last watched episode by the
    /// version that was played last, whichever row that is.
    #[tokio::test]
    async fn last_watched_date_comes_from_its_most_recently_played_version() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e1_alt = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e1_alt, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        set_primary_version(&db, e1_alt, e1).await;
        // The played state propagated to the primary carries no date; the
        // alternate that was actually played does.
        seed_user_data(&db, user_id, e1, true, None).await;
        seed_user_data(&db, user_id, e1_alt, true, Some(ts("2021-03-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        let last_id = series
            .last_watched
            .as_ref()
            .map(|e| e.id.clone())
            .expect("last watched");
        let last = series.user_data.get(&last_id).expect("last watched facts");
        assert_eq!(last.last_played_date, Some(ts("2021-03-01T00:00:00Z")));
    }

    /// A Jellyfin database holds one `UserData` row per user-data key (id,
    /// provider id, series position), so the projection sees the same episode
    /// more than once and must merge, not duplicate.
    #[tokio::test]
    async fn several_user_data_keys_of_one_episode_merge_into_one_reading() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        // Two keys for episode 1: the id key says played (dated), the
        // series-position key carries the resume position only.
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        exec(
            &db,
            r#"INSERT INTO "UserData"
               ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "LastPlayedDate",
                "PlayCount", "PlaybackPositionTicks", "Played")
               VALUES (?1, ?2, '100001001', 0, NULL, 0, 777, 0)"#,
            &[&guid_to_db(e1), &guid_to_db(user_id)],
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        let last = series.user_data.get(&guid_to_db(e1)).expect("facts");
        assert!(last.played);
        assert_eq!(last.playback_position_ticks, 777);
        assert_eq!(last.last_played_date, Some(ts("2021-01-01T00:00:00Z")));
    }

    #[tokio::test]
    async fn specials_included_when_requested() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let special = Uuid::new_v4();
        let played_special = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, special, "series-a", 0, 1, false, Some(top)).await;
        seed_episode(&db, played_special, "series-a", 0, 2, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(
            &db,
            user_id,
            played_special,
            true,
            Some(ts("2021-01-03T00:00:00Z")),
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                true,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(series.specials.len(), 2);
        // The specials merge filters played specials through user data too.
        let facts = |id: Uuid| series.user_data.get(&guid_to_db(id)).cloned();
        assert_eq!(facts(special).map(|f| f.played), Some(false));
        assert_eq!(facts(played_special).map(|f| f.played), Some(true));
    }

    // ── Semantics pinned below: which episode is "next", and over which pool ──

    /// Runs the batch with specials and rewatching off — the default shape.
    async fn batch_of(
        svc: &FerrofinNextUpService,
        user: UserEntity,
        top: Uuid,
        keys: &[&str],
    ) -> std::collections::HashMap<String, ferrofin_traits::persistence::NextUpEpisodeBatchResult>
    {
        let keys: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
        svc.get_next_up_episodes_batch(&query_for(user, top), &keys, false, false)
            .await
            .expect("batch")
    }

    #[tokio::test]
    async fn next_up_never_picks_a_virtual_episode() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2_virtual = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2_virtual, "series-a", 1, 2, true, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        // The unwatched season-1 episode 2 exists only as a virtual (missing
        // file) row, so the pick skips past it to episode 3.
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
    }

    #[tokio::test]
    async fn last_watched_position_counts_virtual_played_episodes() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2_virtual = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2_virtual, "series-a", 1, 2, true, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        // Only the *virtual* episode 2 is played; episode 1 is still unwatched.
        seed_user_data(
            &db,
            user_id,
            e2_virtual,
            true,
            Some(ts("2021-01-01T00:00:00Z")),
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        // The last-watched pool is *not* filtered to real rows, so the position
        // to search past is (1, 2) — episode 1 is behind it and episode 3 wins.
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2_virtual))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
    }

    #[tokio::test]
    async fn unnumbered_last_watched_searches_from_the_start() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let watched = Uuid::new_v4();
        let unnumbered = Uuid::new_v4();
        seed_episode(&db, watched, "series-a", 1, 5, false, Some(top)).await;
        seed_episode(&db, unnumbered, "series-a", 1, 9, false, Some(top)).await;
        clear_index_number(&db, watched).await;
        clear_index_number(&db, unnumbered).await;
        seed_user_data(
            &db,
            user_id,
            watched,
            true,
            Some(ts("2021-01-01T00:00:00Z")),
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        // A half-known position yields no comparison point at all (`None`), so
        // the first unplayed candidate is taken even though it does not sort
        // strictly after the last-watched sort key.
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(unnumbered))
        );
    }

    #[tokio::test]
    async fn specials_are_not_next_up_candidates() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let special = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, special, "series-a", 0, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;

        let svc = FerrofinNextUpService::new(db.clone());

        // Nothing is played yet, so there is no last-watched position to search
        // past and the pick is simply the lowest-sorting candidate. Season 0
        // sorts *below* every real season, so the special would win outright
        // unless the pools exclude it: this is the shape where the season-0
        // guard — not the ordering — is load-bearing.
        let batch = batch_of(&svc, user.clone(), top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        assert!(series.last_watched.is_none(), "nothing has been played");
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1)),
            "an unwatched series starts at its first real episode, not its special"
        );

        // And mid-series the special is still not a candidate.
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
    }

    #[tokio::test]
    async fn fully_watched_series_has_no_next_up() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e2, true, Some(ts("2021-01-02T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = batch.get("series-a").expect("series present");
        assert!(series.next_up.is_none());
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
    }

    #[tokio::test]
    async fn each_series_in_a_batch_is_resolved_independently() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let a1 = Uuid::new_v4();
        let a2 = Uuid::new_v4();
        let b1 = Uuid::new_v4();
        let b2 = Uuid::new_v4();
        seed_episode(&db, a1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, a2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, b1, "series-b", 2, 7, false, Some(top)).await;
        seed_episode(&db, b2, "series-b", 2, 8, false, Some(top)).await;
        seed_user_data(&db, user_id, a1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, b1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a", "series-b"]).await;
        assert_eq!(
            batch["series-a"].next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(a2))
        );
        assert_eq!(
            batch["series-b"].next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(b2))
        );
        // Neither series' pool leaks into the other's last-watched position.
        assert_eq!(
            batch["series-b"]
                .last_watched
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(b1))
        );
    }

    #[tokio::test]
    async fn repeated_series_key_still_yields_the_full_result() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let special = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, special, "series-a", 0, 1, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let keys = vec!["series-a".to_owned(), "series-a".to_owned()];
        let batch = svc
            .get_next_up_episodes_batch(&query_for(user, top), &keys, true, false)
            .await
            .expect("batch");
        assert_eq!(batch.len(), 1);
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(series.specials.len(), 1);
    }

    /// The versions an episode was played last in, by the days its primary and two
    /// alternates were played on: `expected` are those facts of each of the three.
    #[rstest]
    #[case::alternates_tie([None, Some(1), Some(1)], [vec![2, 3], vec![2], vec![3]])]
    #[case::a_later_date_wins([Some(1), Some(1), Some(2)], [vec![3], vec![3], vec![3]])]
    #[case::later_than_the_primary([Some(1), Some(2), Some(2)], [vec![2, 3], vec![2], vec![3]])]
    #[case::the_primary_ties([Some(2), Some(2), Some(1)], [vec![], vec![2], vec![]])]
    #[case::never_dated([None; 3], [vec![], vec![], vec![]])]
    fn versions_played_last_are_kept_when_they_tie(
        #[case] days: [Option<i64>; 3],
        #[case] expected: [Vec<u128>; 3],
        #[values(false, true)] reversed: bool,
    ) {
        let mut projected: Vec<ProjectedEpisode> = (1..)
            .zip(days)
            .map(|(id, day)| ProjectedEpisode {
                key: "a".to_owned(),
                pos: EpisodePos {
                    id: Uuid::from_u128(id),
                    season: Some(1),
                    episode: Some(1),
                    premiere: None,
                    is_real: true,
                    last_played: None,
                },
                version_group: Uuid::from_u128(1),
                is_version: id > 1,
                has_versions: false,
                is_candidate: id == 1,
                played_by: false,
                rewatch_played: false,
                user_data: NextUpEpisodeUserData {
                    last_played_date: day
                        .map(|day| ts("2024-01-01T00:00:00Z") + TimeDelta::days(day)),
                    ..NextUpEpisodeUserData::default()
                },
            })
            .collect();
        if reversed {
            projected.reverse();
        }
        let facts = merge_version_groups(&projected);
        for (id, expected) in (1..).zip(expected) {
            let mut versions = facts[&Uuid::from_u128(id)].played_versions.clone();
            versions.sort_unstable();
            let expected: Vec<Uuid> = expected.into_iter().map(Uuid::from_u128).collect();
            assert_eq!(versions, expected, "episode {id}");
        }
    }

    /// Two files can carry one season and episode number, and a season marked as
    /// watched gives all its episodes one date. The picks are then the lowest ids,
    /// whatever order the rows were added or edited in, for one series (its own
    /// page) as for several (the home row).
    #[rstest]
    #[tokio::test]
    async fn tied_episodes_are_picked_alike(
        #[values(false, true)] reversed: bool,
        #[values(&["a"], &["a", "b"])] keys: &[&str],
    ) {
        let db = test_db().await;
        let top = Uuid::from_u128(0x700);
        let user = seed_user(&db, Uuid::from_u128(0x800)).await;
        let watched = Some(ts("2021-01-01T00:00:00Z"));
        // (id, season, episode, play date): each number twice.
        let mut episodes = [
            (0x11, 1, 2, watched),
            (0x12, 1, 2, watched),
            (0x21, 1, 1, watched),
            (0x22, 1, 1, watched),
            (0x31, 1, 3, watched),
            (0x32, 1, 3, watched),
            (0x41, 1, 4, None),
            (0x42, 1, 4, None),
            (0x50, 0, 2, None),
            (0x51, 0, 1, None),
            (0x52, 0, 1, None),
        ];
        if reversed {
            episodes.reverse();
        }
        for (id, season, episode, watched) in episodes {
            let id = Uuid::from_u128(id);
            seed_episode(&db, id, "a", season, episode, false, Some(top)).await;
            if watched.is_some() {
                seed_user_data(&db, Uuid::from_u128(0x800), id, true, watched).await;
            }
        }
        seed_episode(&db, Uuid::from_u128(0x61), "b", 1, 1, false, Some(top)).await;
        // PostgreSQL moves an edited row to the end of its table.
        for (id, ..) in &episodes[..7] {
            exec(
                &db,
                r#"UPDATE "BaseItems" SET "Overview" = 'edited' WHERE "Id" = ?1"#,
                &[&guid_to_db(Uuid::from_u128(*id))],
            )
            .await;
        }

        let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(&query_for(user, top), &keys, true, true)
            .await
            .expect("batch");
        let series = &batch["a"];
        let id = |pick: &Option<ferrofin_traits::persistence::NextUpEpisode>| {
            pick.as_ref()
                .map(|pick| Uuid::parse_str(&pick.id).expect("id").as_u128())
        };
        assert_eq!(id(&series.last_watched), Some(0x31), "last watched");
        assert_eq!(id(&series.next_up), Some(0x41), "next up");
        assert_eq!(
            id(&series.last_watched_for_rewatching),
            Some(0x11),
            "by date"
        );
        assert_eq!(
            id(&series.next_played_for_rewatching),
            Some(0x31),
            "rewatch"
        );
        let specials: Vec<_> = series
            .specials
            .iter()
            .map(|special| id(&Some(special.clone())).expect("id"))
            .collect();
        let added = if reversed { [0x52, 0x51] } else { [0x51, 0x52] };
        assert_eq!(specials, [added[0], added[1], 0x50], "specials");
    }

    #[tokio::test]
    async fn rewatching_resumes_after_the_most_recently_played_episode() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        // Whole series watched, then episode 1 re-watched most recently.
        seed_user_data(&db, user_id, e2, true, Some(ts("2021-01-02T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e3, true, Some(ts("2021-01-03T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-06-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                true,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert!(series.next_up.is_none(), "nothing is unwatched");
        // Highest position is still episode 3 …
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
        // … but the rewatch pick follows the most recent *play date* (episode 1).
        assert_eq!(
            series
                .last_watched_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series
                .next_played_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
    }

    #[tokio::test]
    async fn rewatching_never_picks_a_virtual_episode() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2_virtual = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2_virtual, "series-a", 1, 2, true, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        seed_user_data(
            &db,
            user_id,
            e2_virtual,
            true,
            Some(ts("2021-01-02T00:00:00Z")),
        )
        .await;
        seed_user_data(&db, user_id, e3, true, Some(ts("2021-01-03T00:00:00Z"))).await;
        // Episode 1 re-watched last, so the rewatch search starts after (1, 1).
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-06-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                true,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        // Episode 2 is played but virtual, so the rewatch pick skips to 3 — the
        // rewatch candidate pool is filtered to real rows even though the
        // last-watched pool is not.
        assert_eq!(
            series
                .next_played_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
    }

    /// Seeds `series-a` as watched through episode 2 with episode 1 re-watched
    /// most recently, so both rewatching fields have a real answer to report
    /// (`last_watched_for_rewatching` = e1, `next_played_for_rewatching` = e2),
    /// and returns `(user, top parent, e1, e2)`. Episode 3 stays unplayed so the
    /// non-rewatching `next_up` still has an answer too.
    async fn seed_rewatched_series(db: &Database) -> (UserEntity, Uuid, Uuid, Uuid) {
        let top = Uuid::new_v4();
        let user = seed_user(db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        let e3 = Uuid::new_v4();
        seed_episode(db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(db, e3, "series-a", 1, 3, false, Some(top)).await;
        seed_user_data(db, user_id, e2, true, Some(ts("2021-01-02T00:00:00Z"))).await;
        seed_user_data(db, user_id, e1, true, Some(ts("2021-06-01T00:00:00Z"))).await;
        (user, top, e1, e2)
    }

    /// `corrupt_last_played_date` (in `test_support`) is what this rests on:
    /// the manager sorts the queue by the last watched episode's play date, so
    /// the projection must read `LastPlayedDate` on every batch — with or
    /// without rewatching — and a batch that fails against the corrupted column
    /// is proof the column was read. The date is the last watched episode's:
    /// without rewatching no episode before that one is read (gl-2360).
    #[tokio::test]
    async fn last_played_date_is_read_on_every_batch() {
        let db = test_db().await;
        let (user, top, _e1, e2) = seed_rewatched_series(&db).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        corrupt_last_played_date(&db, user_id, e2).await;

        let svc = FerrofinNextUpService::new(db);
        let keys = ["series-a".to_owned()];
        for rewatching in [false, true] {
            let err = svc
                .get_next_up_episodes_batch(&query_for(user.clone(), top), &keys, false, rewatching)
                .await;
            assert!(
                err.is_err(),
                "the play date feeds the queue order, so it is read (rewatching = {rewatching})"
            );
        }
    }

    /// gl-2360: without rewatching the batch reads a series from its last
    /// watched episode to the next one, nothing before the first and nothing
    /// after the second, with specials shown within seasons too (the default,
    /// so the home screen's call). The play dates of the other episodes are
    /// corrupted, so a batch that answers has not read their rows. One of
    /// those before is a version of the other: no row that is read is in a
    /// version group, so no version group is read either. Of a series
    /// watched to the end it reads the last episode alone. With rewatching it
    /// reads them all, for the episode played last, and so does a request on
    /// PostgreSQL.
    #[tokio::test]
    async fn the_batch_reads_a_series_from_its_last_watched_episode_to_the_next() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let episodes: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        for (number, id) in (1..).zip(&episodes) {
            seed_episode(&db, *id, "series-a", 1, number, false, Some(top)).await;
        }
        for id in &episodes[..3] {
            seed_user_data(&db, user_id, *id, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        }
        seed_user_data(&db, user_id, episodes[4], false, None).await;
        for id in [episodes[0], episodes[1], episodes[4]] {
            corrupt_last_played_date(&db, user_id, id).await;
        }
        set_primary_version(&db, episodes[0], episodes[1]).await;
        let finished: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        for (number, id) in (1..).zip(&finished) {
            seed_episode(&db, *id, "series-b", 1, number, false, Some(top)).await;
            seed_user_data(&db, user_id, *id, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        }
        for id in &finished[..2] {
            corrupt_last_played_date(&db, user_id, *id).await;
        }

        let svc = FerrofinNextUpService::new(db);
        let keys = ["series-a".to_owned(), "series-b".to_owned()];
        let query = query_for(user, top);
        let batch = svc
            .batch(&query, &keys, true, false, false)
            .await
            .expect("no row before the last watched episode or after the next is read");
        let id = |pick: &Option<NextUpEpisode>| pick.as_ref().map(|e| e.id.clone());
        let series = &batch["series-a"];
        assert_eq!(id(&series.last_watched), Some(guid_to_db(episodes[2])));
        assert_eq!(id(&series.next_up), Some(guid_to_db(episodes[3])));
        let series = &batch["series-b"];
        assert_eq!(id(&series.last_watched), Some(guid_to_db(finished[2])));
        assert_eq!(id(&series.next_up), None);

        // A request reads that way on SQLite, and every episode on PostgreSQL.
        let on_postgres = svc.db.backend() == sql::Backend::Postgres;
        let request = svc
            .get_next_up_episodes_batch(&query, &keys, true, false)
            .await;
        assert_eq!(request.is_err(), on_postgres, "{:?}", request.err());
        let rewatching = svc
            .get_next_up_episodes_batch(&query, &keys, true, true)
            .await;
        assert!(rewatching.is_err(), "rewatching reads every episode");
    }

    /// What a batch says of one series, in an order that can be compared: its
    /// last watched and next episodes, its specials, and the user data of
    /// each, the versions played last sorted.
    type Answer = (
        [Option<NextUpEpisode>; 2],
        Vec<NextUpEpisode>,
        std::collections::BTreeMap<String, (bool, i64, Option<DateTime<Utc>>, Vec<Uuid>)>,
    );

    fn answer(result: &NextUpEpisodeBatchResult) -> Answer {
        let facts = |facts: &NextUpEpisodeUserData| {
            let mut versions = facts.played_versions.clone();
            versions.sort_unstable();
            let ticks = facts.playback_position_ticks;
            (facts.played, ticks, facts.last_played_date, versions)
        };
        let user_data = result.user_data.iter();
        let user_data = user_data.map(|(id, data)| (id.clone(), facts(data)));
        let picks = [result.last_watched.clone(), result.next_up.clone()];
        (picks, result.specials.clone(), user_data.collect())
    }

    /// The libraries of a generated database, the first of them in scope.
    const LIBRARIES: [Uuid; 2] = [Uuid::from_u128(0xB001), Uuid::from_u128(0xB002)];

    /// A database of `series` series (`s0`, `s1`, …) for `seed`, and its user.
    ///
    /// Seasons and episodes come without a number, in season 0 and with
    /// numbers that other episodes have; some are virtual, some in the library
    /// out of scope. An episode has up to two user-data rows. Versions name a
    /// primary in their series, in another, one that is gone or themselves, in
    /// a chain and in a loop; others are linked under an episode. A series is
    /// watched not at all, in part or to the end. Every other seed has many
    /// versions, the others two: there a pick with a version is often the one
    /// row read that has any.
    async fn generated_library(seed: u64, series: usize) -> (Database, UserEntity) {
        use rand::rngs::StdRng;
        use rand::{RngExt as _, SeedableRng};

        let mut rng = StdRng::seed_from_u64(seed);
        let db = test_db().await;
        let user_id = Uuid::from_u128(0xA000);
        let user = seed_user(&db, user_id).await;
        let mut episodes: Vec<Uuid> = Vec::new();
        for series in 0..series {
            let key = format!("s{series}");
            let watched = [0.0, 1.0, 0.3, 0.6][rng.random_range(0..4)];
            for _ in 0..rng.random_range(1..=14) {
                let id = Uuid::from_u128(rng.random());
                let season = [0, 1, 1, 2, 2, 3][rng.random_range(0..6)];
                let episode = rng.random_range(1..=4);
                let library = LIBRARIES[usize::from(rng.random_bool(0.1))];
                let is_virtual = rng.random_bool(0.2);
                seed_episode(&db, id, &key, season, episode, is_virtual, Some(library)).await;
                if rng.random_bool(0.08) {
                    clear_index_number(&db, id).await;
                }
                if rng.random_bool(0.08) {
                    let unnumbered =
                        r#"UPDATE "BaseItems" SET "ParentIndexNumber" = NULL WHERE "Id" = ?1"#;
                    exec(&db, unnumbered, &[&guid_to_db(id)]).await;
                }
                for row in 0..rng.random_range(0..3) {
                    let played = i32::from(rng.random_bool(watched));
                    let ticks = [0, 0, 500, 900][rng.random_range(0..4)];
                    let day = rng.random_range(1..4);
                    let date = datetime_to_db(ts(&format!("2021-01-0{day}T00:00:00Z")));
                    let insert = format!(
                        r#"INSERT INTO "UserData"
                           ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "LastPlayedDate",
                            "PlayCount", "PlaybackPositionTicks", "Played")
                           VALUES (?1, ?2, 'key{row}', 0, {}, 0, {ticks}, {played})"#,
                        if rng.random_bool(0.2) { "NULL" } else { "?3" }
                    );
                    let binds = [&guid_to_db(id), &guid_to_db(user_id), &date];
                    let binds = &binds[..insert.matches('?').count()];
                    let binds: Vec<&str> = binds.iter().map(|bind| bind.as_str()).collect();
                    exec(&db, sql::AssertSqlSafe(insert), &binds).await;
                }
                episodes.push(id);
            }
        }
        let any = |rng: &mut StdRng| episodes[rng.random_range(0..episodes.len())];
        let many = seed.is_multiple_of(2);
        for _ in 0..if many { episodes.len() / 5 } else { 2 } {
            let version = any(&mut rng);
            let primary = match rng.random_range(0..8) {
                0 => Uuid::from_u128(rng.random()),
                1 => version,
                _ => any(&mut rng),
            };
            set_primary_version(&db, version, primary).await;
        }
        if many {
            let [first, second, third] = [any(&mut rng), any(&mut rng), any(&mut rng)];
            set_primary_version(&db, first, second).await;
            set_primary_version(&db, second, third).await;
            let [first, second] = [any(&mut rng), any(&mut rng)];
            set_primary_version(&db, first, second).await;
            set_primary_version(&db, second, first).await;
        }
        let mut linked = std::collections::HashSet::new();
        for _ in 0..episodes.len() / 8 {
            let parent = any(&mut rng);
            if linked.insert(parent) {
                link_child(&db, parent, any(&mut rng), rng.random_range(0..4)).await;
            }
        }
        (db, user)
    }

    /// gl-2360: a batch without rewatching names the same episodes, with the
    /// same user data, from the rows it reads as from every row of its series,
    /// in generated libraries ([`generated_library`]). It is asked for all
    /// their series and one that has no episode, for some (the others then
    /// hold versions and primaries of theirs) and for one, with a library
    /// scope and without, with specials and without.
    #[tokio::test]
    async fn the_episodes_from_the_last_watched_one_on_answer_as_every_episode() {
        const SERIES: usize = 14;
        // What the libraries held: series read from an episode on and read
        // whole, picks dated by a version, specials, and series with no next
        // episode after the last watched one.
        let mut seen = [0; 5];
        for seed in 0..12 {
            let (db, user) = generated_library(seed, SERIES).await;
            let svc = FerrofinNextUpService::new(db);
            let keys: Vec<String> = (0..=SERIES).map(|series| format!("s{series}")).collect();
            let scoped = query_for(user, LIBRARIES[0]);
            let unscoped = InternalItemsQuery {
                top_parent_ids: Vec::new(),
                ..scoped.clone()
            };
            let batches = [&keys[..], &keys[..9], &keys[3..4], &keys[11..12]];
            let asked = [(&scoped, false), (&scoped, true), (&unscoped, true)];
            for (keys, (query, specials)) in batches
                .into_iter()
                .flat_map(|keys| asked.into_iter().map(move |asked| (keys, asked)))
            {
                let every = svc.batch(query, keys, specials, false, true).await;
                let every = every.expect("from every episode");
                let from_last = svc.batch(query, keys, specials, false, false).await;
                let from_last = from_last.expect("from the last watched episodes");
                assert_eq!(every.len(), keys.len());
                for key in keys {
                    let (expected, got) = (answer(&every[key]), answer(&from_last[key]));
                    assert_eq!(got, expected, "seed {seed}, {key} of {keys:?}, {specials}");
                    let numbered = |last: &NextUpEpisode| {
                        last.parent_index_number.and(last.index_number).is_some()
                    };
                    let from_an_episode = expected.0[0].as_ref().is_some_and(numbered);
                    seen[usize::from(!from_an_episode)] += 1;
                    let by_version = expected.2.values().any(|facts| !facts.3.is_empty());
                    seen[2] += usize::from(by_version);
                    seen[3] += usize::from(!expected.1.is_empty());
                    let [last, next] = &expected.0;
                    seen[4] += usize::from(last.is_some() && next.is_none());
                }
            }
        }
        assert!(seen.iter().all(|count| *count > 20), "{seen:?}");
    }

    /// gl-2360: the next episode may have no episode number: in a later
    /// season such a one comes before the numbered ones. A read that ends at
    /// the next episode cannot end at that one, so the series is read whole.
    #[tokio::test]
    async fn the_next_episode_may_have_no_episode_number() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let [watched, unnumbered, numbered] = [0x21, 0x22, 0x23].map(Uuid::from_u128);
        seed_episode(&db, watched, "series-a", 1, 3, false, Some(top)).await;
        seed_episode(&db, unnumbered, "series-a", 2, 1, false, Some(top)).await;
        clear_index_number(&db, unnumbered).await;
        seed_episode(&db, numbered, "series-a", 2, 1, false, Some(top)).await;
        seed_user_data(
            &db,
            user_id,
            watched,
            true,
            Some(ts("2021-01-01T00:00:00Z")),
        )
        .await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let id = |pick: &Option<NextUpEpisode>| pick.as_ref().map(|e| e.id.clone());
        let series = &batch["series-a"];
        assert_eq!(id(&series.last_watched), Some(guid_to_db(watched)));
        assert_eq!(id(&series.next_up), Some(guid_to_db(unnumbered)));
    }

    /// gl-2360: a batch counts the plays of the user it is asked for alone,
    /// from the rows it reads as from every row. Another user has played the
    /// next episode, and a version linked under it. A walk that counted those
    /// plays would end one episode on, whose play date is corrupted: the
    /// batch would then read that row and fail.
    #[rstest]
    #[case::from_the_last_watched_episode(false)]
    #[case::from_every_episode(true)]
    #[tokio::test]
    async fn the_plays_of_another_user_move_no_pick(#[case] whole_series: bool) {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let other = Uuid::new_v4();
        seed_named_user(&db, other, "other").await;
        let [watched, next, after, linked] = [0x31, 0x32, 0x33, 0x34].map(Uuid::from_u128);
        for (number, id) in (1..).zip([watched, next, after]) {
            seed_episode(&db, id, "series-a", 1, number, false, Some(top)).await;
        }
        seed_episode(&db, linked, "series-b", 1, 1, false, Some(top)).await;
        link_child(&db, next, linked, 2).await;
        let played = Some(ts("2021-01-01T00:00:00Z"));
        seed_user_data(&db, user_id, watched, true, played).await;
        for id in [next, linked] {
            seed_user_data(&db, other, id, true, played).await;
        }
        if !whole_series {
            seed_user_data(&db, user_id, after, false, None).await;
            corrupt_last_played_date(&db, user_id, after).await;
        }

        let batch = FerrofinNextUpService::new(db)
            .batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
                whole_series,
            )
            .await
            .expect("batch");
        let id = |pick: &Option<NextUpEpisode>| pick.as_ref().map(|e| e.id.clone());
        let series = &batch["series-a"];
        assert_eq!(id(&series.last_watched), Some(guid_to_db(watched)));
        assert_eq!(id(&series.next_up), Some(guid_to_db(next)));
        let data = series.user_data.get(&guid_to_db(next));
        assert!(data.is_none_or(|data| !data.played), "{data:?}");
    }

    /// gl-2360: a pick's resume position is its version group's, and the
    /// batch reads the rest of the group when the rows from the last watched
    /// episode on do not hold it: a version of the pick that comes before
    /// that episode, and the primary of a pick that is a version, in another
    /// library so that the version is no hidden one.
    #[rstest]
    #[case::a_version_before_the_last_watched_episode(false)]
    #[case::the_primary_before_the_last_watched_episode(true)]
    #[tokio::test]
    async fn a_pick_has_the_resume_position_of_a_version_before_the_last_watched_episode(
        #[case] pick_is_the_version: bool,
    ) {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let [watched, next, other] = [0x11, 0x12, 0x13].map(Uuid::from_u128);
        seed_episode(&db, watched, "series-a", 1, 5, false, Some(top)).await;
        seed_episode(&db, next, "series-a", 1, 6, false, Some(top)).await;
        // The other of the pick's group, before the last watched episode.
        let elsewhere = pick_is_the_version.then(Uuid::new_v4).unwrap_or(top);
        seed_episode(&db, other, "series-a", 1, 2, false, Some(elsewhere)).await;
        let (version, primary) = if pick_is_the_version {
            (next, other)
        } else {
            (other, next)
        };
        set_primary_version(&db, version, primary).await;
        seed_user_data(
            &db,
            user_id,
            watched,
            true,
            Some(ts("2021-01-01T00:00:00Z")),
        )
        .await;
        seed_user_data(&db, user_id, other, false, None).await;
        set_resume_position(&db, user_id, other, 700).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = batch_of(&svc, user, top, &["series-a"]).await;
        let series = &batch["series-a"];
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(next))
        );
        let facts = &series.user_data[&guid_to_db(next)];
        assert_eq!(facts.playback_position_ticks, 700);
    }

    /// gl-1006: the batch names its episodes from the projection and reads
    /// none of their full rows; gl-1065: nor its specials'. A column only the
    /// full row carries (`DateLastSaved`) is corrupted on every episode of the
    /// series, so on every row the batch names (the last watched, the next up,
    /// both rewatching picks and the special), and the batch still answers,
    /// specials and rewatching on.
    #[tokio::test]
    async fn the_batch_reads_no_full_episode_row() {
        let db = test_db().await;
        let (user, top, e1, e2) = seed_rewatched_series(&db).await;
        let special = Uuid::new_v4();
        seed_episode(&db, special, "series-a", 0, 1, false, Some(top)).await;
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "DateLastSaved" = 'not-a-timestamp'
               WHERE "SeriesPresentationUniqueKey" = ?1"#,
            &["series-a"],
        )
        .await;

        let svc = FerrofinNextUpService::new(db);
        let keys = ["series-a".to_owned()];
        let batch = svc
            .get_next_up_episodes_batch(&query_for(user, top), &keys, true, true)
            .await
            .expect("the batch reads no full episode row");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        let next_up = series.next_up.as_ref().map(|e| e.id.clone());
        assert!(
            next_up.is_some() && next_up != Some(guid_to_db(e1)) && next_up != Some(guid_to_db(e2)),
            "episode 3 is next up: {next_up:?}"
        );
        assert_eq!(
            series
                .last_watched_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series
                .next_played_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert_eq!(
            series
                .specials
                .iter()
                .map(|e| e.id.clone())
                .collect::<Vec<_>>(),
            vec![guid_to_db(special)]
        );
        // The corruption bites where a row really is read.
        assert!(svc.get_next_up_episode_rows(&[e2]).await.is_err());
        assert!(svc.get_next_up_episode_rows(&[special]).await.is_err());
    }

    /// gl-1065: the batch's specials carry what the specials merge reads of
    /// them, off a narrow statement: the numbers, the premiere date, and the
    /// three `Airs*` members of `Data` exactly as `aired_order` reads them off
    /// the full row. A member that is missing, is no integer in `i64` range, or
    /// sits in a blob `serde_json` rejects is `None`; a repeated member is its
    /// last occurrence.
    #[rstest]
    #[case::integers(
        Some(r#"{"AirsBeforeSeasonNumber":2,"AirsAfterSeasonNumber":1,"AirsBeforeEpisodeNumber":3}"#),
        [Some(2), Some(1), Some(3)]
    )]
    #[case::among_others(
        Some(r#"{"Overview":"x","AirsAfterSeasonNumber":-1,"Tags":["a"]}"#),
        [None, Some(-1), None]
    )]
    #[case::missing(Some("{}"), [None, None, None])]
    #[case::string(
        Some(r#"{"AirsBeforeSeasonNumber":"2","AirsAfterSeasonNumber":1}"#),
        [None, Some(1), None]
    )]
    #[case::boolean(Some(r#"{"AirsBeforeSeasonNumber":true}"#), [None, None, None])]
    #[case::null(Some(r#"{"AirsBeforeSeasonNumber":null}"#), [None, None, None])]
    #[case::float(Some(r#"{"AirsBeforeSeasonNumber":2.0}"#), [None, None, None])]
    #[case::negative_zero(Some(r#"{"AirsBeforeSeasonNumber":-0}"#), [None, None, None])]
    #[case::too_large(
        Some(r#"{"AirsBeforeSeasonNumber":9223372036854775808}"#),
        [None, None, None]
    )]
    #[case::other_case(Some(r#"{"airsBeforeSeasonNumber":2}"#), [None, None, None])]
    #[case::duplicate(
        Some(r#"{"AirsBeforeSeasonNumber":5,"AirsBeforeSeasonNumber":2}"#),
        [Some(2), None, None]
    )]
    #[case::rejected_elsewhere(
        Some(r#"{"Overview":"\ud800","AirsBeforeSeasonNumber":1}"#),
        [None, None, None]
    )]
    #[case::not_json(Some("broken"), [None, None, None])]
    #[case::no_blob(None, [None, None, None])]
    #[tokio::test]
    async fn specials_carry_what_aired_order_reads_off_their_rows(
        #[case] data: Option<&str>,
        #[case] airs: [Option<i64>; 3],
    ) {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let e1 = Uuid::new_v4();
        let special = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, special, "series-a", 0, 4, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        let premiere = ts("2020-03-04T05:06:07Z");
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "PremiereDate" = ?1 WHERE "Id" = ?2"#,
            &[&datetime_to_db(premiere), &guid_to_db(special)],
        )
        .await;
        if let Some(data) = data {
            exec(
                &db,
                r#"UPDATE "BaseItems" SET "Data" = ?1 WHERE "Id" = ?2"#,
                &[data, &guid_to_db(special)],
            )
            .await;
        }

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                true,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        let [before_season, after_season, before_episode] = airs;
        assert_eq!(
            series.specials,
            vec![NextUpEpisode {
                id: guid_to_db(special),
                parent_index_number: Some(0),
                index_number: Some(4),
                premiere_date: Some(premiere),
                airs_before_season_number: before_season,
                airs_after_season_number: after_season,
                airs_before_episode_number: before_episode,
            }]
        );

        let rows = svc
            .get_next_up_episode_rows(&[special])
            .await
            .expect("rows");
        let order = aired_order(&rows[&special]);
        assert_eq!(
            [
                order.airs_before_season,
                order.airs_after_season,
                order.airs_before_episode,
            ],
            airs,
            "the full row reads the same numbers"
        );
    }

    /// The batch's episodes carry what the aired-order sort reads, off the
    /// projection: the numbers and the premiere date.
    #[tokio::test]
    async fn batch_episodes_carry_their_numbers_and_premiere_date() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        let premiere = ts("2020-03-04T05:06:07Z");
        exec(
            &db,
            r#"UPDATE "BaseItems" SET "PremiereDate" = ?1 WHERE "Id" = ?2"#,
            &[&datetime_to_db(premiere), &guid_to_db(e2)],
        )
        .await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.next_up,
            Some(NextUpEpisode {
                id: guid_to_db(e2),
                parent_index_number: Some(1),
                index_number: Some(2),
                premiere_date: Some(premiere),
                ..NextUpEpisode::default()
            })
        );
        assert_eq!(
            series.last_watched,
            Some(NextUpEpisode {
                id: guid_to_db(e1),
                parent_index_number: Some(1),
                index_number: Some(1),
                ..NextUpEpisode::default()
            })
        );
    }

    /// The row read answers the ids that have a row, and reads nothing for
    /// no ids.
    #[tokio::test]
    async fn episode_rows_are_read_by_id() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let e1 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        let svc = FerrofinNextUpService::new(db);

        let rows = svc
            .get_next_up_episode_rows(&[e1, Uuid::new_v4()])
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1, "{:?}", rows.keys());
        assert_eq!(rows[&e1].id, guid_to_db(e1));
        assert_eq!(rows[&e1].index_number, Some(1));

        let none = svc.get_next_up_episode_rows(&[]).await.expect("no ids");
        assert!(none.is_empty(), "{:?}", none.keys());
    }

    /// The *assembly* gate: the rewatching fields of the batch result are filled
    /// in exactly when rewatching was requested. Same database, same seeded
    /// history, only the flag differs.
    #[tokio::test]
    async fn rewatching_fields_follow_the_request_flag() {
        let db = test_db().await;
        let (user, top, e1, e2) = seed_rewatched_series(&db).await;

        let svc = FerrofinNextUpService::new(db);
        let keys = ["series-a".to_owned()];

        let batch = svc
            .get_next_up_episodes_batch(&query_for(user.clone(), top), &keys, false, false)
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert!(series.last_watched_for_rewatching.is_none());
        assert!(series.next_played_for_rewatching.is_none());
        assert!(series.specials.is_empty(), "specials were not requested");

        let batch = svc
            .get_next_up_episodes_batch(&query_for(user, top), &keys, false, true)
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series
                .last_watched_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series
                .next_played_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        // The rewatching pick's resumable check reads its facts from the same map.
        assert!(series.user_data.contains_key(&guid_to_db(e2)));
    }

    #[tokio::test]
    async fn last_watched_and_rewatch_pick_can_be_the_same_row() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let e1 = Uuid::new_v4();
        let e2 = Uuid::new_v4();
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        // Episode 2 is both the highest played and the most recently played, so
        // `last_watched` and `last_watched_for_rewatching` name the same row.
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e2, true, Some(ts("2021-01-02T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let batch = svc
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                true,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert_eq!(
            series
                .last_watched_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
        assert!(series.next_played_for_rewatching.is_none());
    }

    #[tokio::test]
    async fn series_keys_respect_the_date_cutoff_and_limit() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        seed_episode(&db, a, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, b, "series-b", 1, 1, false, Some(top)).await;
        seed_episode(&db, c, "series-c", 1, 1, false, Some(top)).await;
        seed_user_data(&db, user_id, a, true, Some(ts("2019-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, b, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, c, true, Some(ts("2022-01-01T00:00:00Z"))).await;

        let svc = FerrofinNextUpService::new(db);
        let mut query = query_for(user, top);
        query.limit = Some(1);
        let keys = svc
            .get_next_up_series_keys(&query, ts("2020-01-01T00:00:00Z"))
            .await
            .expect("keys");
        // series-a is behind the cutoff; the limit keeps only the newest of the
        // remaining two, newest-first.
        assert_eq!(keys, vec!["series-c".to_owned()]);
    }

    /// The cutoff is tested on each `UserData` row, where upstream tests the
    /// series' newest (`HAVING MAX(LastPlayedDate) >= cutoff`): a series with
    /// a row on each side passes, one whose only row has no date does not, and
    /// two rows of one item (two `CustomDataKey`s) list its series once.
    #[tokio::test]
    async fn series_keys_test_the_cutoff_on_each_row() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();

        let (a1, a2, b, c, d) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_episode(&db, a1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, a2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, b, "series-b", 1, 1, false, Some(top)).await;
        seed_episode(&db, c, "series-c", 1, 1, false, Some(top)).await;
        seed_episode(&db, d, "series-d", 1, 1, false, Some(top)).await;
        seed_user_data(&db, user_id, a1, true, Some(ts("2019-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, a2, true, Some(ts("2023-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, b, true, None).await;
        seed_user_data(&db, user_id, c, true, Some(ts("2022-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, d, true, Some(ts("2021-06-01T00:00:00Z"))).await;
        exec(
            &db,
            r#"INSERT INTO "UserData"
               ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "LastPlayedDate",
                "PlayCount", "PlaybackPositionTicks", "Played")
               VALUES (?1, ?2, 'second-key', 0, ?3, 0, 0, 1)"#,
            &[
                &guid_to_db(d),
                &guid_to_db(user_id),
                &datetime_to_db(ts("2021-01-01T00:00:00Z")),
            ],
        )
        .await;

        let keys = FerrofinNextUpService::new(db)
            .get_next_up_series_keys(&query_for(user, top), ts("2020-01-01T00:00:00Z"))
            .await
            .expect("keys");
        assert_eq!(keys, ["series-a", "series-c", "series-d"]);
    }

    /// Links `child` under `parent` in `LinkedChildren` (the row the scanner
    /// writes beside `PrimaryVersionId` for a local alternate, `ChildType` 2).
    async fn link_child(db: &Database, parent: Uuid, child: Uuid, child_type: i32) {
        exec(
            db,
            sql::AssertSqlSafe(format!(
                r#"INSERT INTO "LinkedChildren" ("ParentId", "ChildId", "ChildType", "SortOrder")
                   VALUES (?1, ?2, {child_type}, 0)"#
            )),
            &[&guid_to_db(parent), &guid_to_db(child)],
        )
        .await;
    }

    /// Port of v12.2 `NextUpServiceTests`
    /// `GetNextUpEpisodesBatch_EpisodePlayedThroughItsAlternateVersion_OffersTheOneAfterIt`:
    /// `DescendantQueryHelper.IsPlayedBy` counts an episode played when a
    /// version linked under it (`LinkedChildren` type 2/3) is played, whether
    /// or not it has an unplayed row of its own.
    #[rstest]
    #[case::no_row_of_its_own(false)]
    #[case::an_unplayed_row_of_its_own(true)]
    #[tokio::test]
    async fn an_episode_played_through_its_alternate_version_is_last_watched(
        #[case] own_row: bool,
    ) {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (e1, e2, e1_alt) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e1_alt, "series-a", 1, 1, false, Some(top)).await;
        set_primary_version(&db, e1_alt, e1).await;
        link_child(&db, e1, e1_alt, 2).await;
        seed_user_data(&db, user_id, e1_alt, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        if own_row {
            seed_user_data(&db, user_id, e1, false, None).await;
        }

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.last_watched.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
    }

    /// v12.2 `playedByGroupPrimary` (`NextUpService.cs:134-150`): a play
    /// recorded against an alternate version dates its primary for the
    /// rewatching pick, and only Played rows date anything.
    #[tokio::test]
    async fn a_rewatch_dated_on_an_alternate_version_dates_its_primary() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (e1, e2, e3, e1_alt) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        seed_episode(&db, e1_alt, "series-a", 1, 1, false, Some(top)).await;
        set_primary_version(&db, e1_alt, e1).await;
        link_child(&db, e1, e1_alt, 2).await;
        // e1 was watched in 2020 and rewatched in 2023 through its 4K file;
        // e2 was watched in 2021; e3 has an unplayed row with a newer date.
        seed_user_data(&db, user_id, e1, true, Some(ts("2020-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e1_alt, true, Some(ts("2023-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e2, true, Some(ts("2021-01-01T00:00:00Z"))).await;
        seed_user_data(&db, user_id, e3, false, Some(ts("2024-01-01T00:00:00Z"))).await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                false,
                true,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series
                .last_watched_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e1))
        );
        assert_eq!(
            series
                .next_played_for_rewatching
                .as_ref()
                .map(|e| e.id.clone()),
            Some(guid_to_db(e2))
        );
    }

    /// v12.2 `ApplyAccessFiltering` on every pool (`NextUpService.cs:99,
    /// 127, 176, 211, 259`): the requested libraries only, and a version is
    /// hidden only while its primary is in the same library (911edfb64d), so
    /// a version in another library than its primary is a candidate.
    #[tokio::test]
    async fn a_version_in_another_library_than_its_primary_is_a_candidate() {
        let db = test_db().await;
        let (library_a, library_b) = (Uuid::new_v4(), Uuid::new_v4());
        let user = seed_user(&db, Uuid::new_v4()).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (e1, e2, e2_b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(library_b)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(library_a)).await;
        seed_episode(&db, e2_b, "series-a", 1, 2, false, Some(library_b)).await;
        set_primary_version(&db, e2_b, e2).await;
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, library_b),
                &["series-a".to_owned()],
                false,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e2_b))
        );
    }

    /// v12.2 `ApplyAccessFiltering` applies the user's parental restrictions
    /// (`ApplyParentalRestrictions`) to the unplayed candidates and the
    /// specials: an episode over the user's maximum rating is never offered.
    #[tokio::test]
    async fn an_episode_over_the_users_rating_limit_is_never_offered() {
        let db = test_db().await;
        let top = Uuid::new_v4();
        let mut user = seed_user(&db, Uuid::new_v4()).await;
        user.max_parental_rating_score = Some(10);
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let (e1, e2, e3, special) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_episode(&db, e1, "series-a", 1, 1, false, Some(top)).await;
        seed_episode(&db, e2, "series-a", 1, 2, false, Some(top)).await;
        seed_episode(&db, e3, "series-a", 1, 3, false, Some(top)).await;
        seed_episode(&db, special, "series-a", 0, 1, false, Some(top)).await;
        for id in [e2, special] {
            exec(
                &db,
                r#"UPDATE "BaseItems" SET "InheritedParentalRatingValue" = 18 WHERE "Id" = ?1"#,
                &[&guid_to_db(id)],
            )
            .await;
        }
        seed_user_data(&db, user_id, e1, true, Some(ts("2021-01-01T00:00:00Z"))).await;

        let batch = FerrofinNextUpService::new(db)
            .get_next_up_episodes_batch(
                &query_for(user, top),
                &["series-a".to_owned()],
                true,
                false,
            )
            .await
            .expect("batch");
        let series = batch.get("series-a").expect("series present");
        assert_eq!(
            series.next_up.as_ref().map(|e| e.id.clone()),
            Some(guid_to_db(e3))
        );
        assert!(series.specials.is_empty(), "{:?}", series.specials);
    }

    mod postgres {
        use ferrofin_db::test_support::postgres::{TestServer, plan, runs_with_kept_plan};

        use super::*;

        #[tokio::test]
        async fn the_episodes_of_many_series_are_always_planned_for_them() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let database = server.migrated().await;
            // 300 series of four episodes, a quarter of them played, beside other items. All
            // links are a playlist's (kind 0).
            let fill = r#"
                SET session_replication_role = replica;
                INSERT INTO "BaseItems" ("Id", "Type", "SeriesPresentationUniqueKey", "IsFolder",
                  "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem")
                SELECT 'episode' || n, 'Episode', 'series' || n % 300, false, false, false, false,
                  false, false, false FROM generate_series(1, 1200) AS n
                UNION ALL SELECT 'track' || n, 'Audio', NULL, false, false, false, false, false,
                  false, false FROM generate_series(1, 8000) AS n;
                INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                  "PlayCount", "PlaybackPositionTicks", "Played")
                SELECT 'episode' || n, 'user', key, false, 1, 0, true
                FROM generate_series(1, 300) AS n, (VALUES ('a'), ('b')) AS keys (key);
                INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
                SELECT 'playlist', n, 'track' || n, 0 FROM generate_series(1, 100) AS n;
                ANALYZE"#;
            database.execute(fill).await;
            let db = database.open().await;
            let filter = InternalItemsQuery::default();
            let access = super::super::Access {
                filter: &filter,
                top_parents: &[],
            };
            let keys: Vec<String> = (0..300).map(|n| format!("series{n}")).collect();
            let episodes = || {
                let rows = super::super::Rows::All {
                    version_probe: false,
                };
                super::super::projection_query("Episode", "user", &keys, &access, false, rows)
                    .build()
            };
            assert_eq!(runs_with_kept_plan(db.pool(), episodes).await, (0, 3));
        }

        #[tokio::test]
        async fn the_series_of_a_user_are_always_planned_for_them() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let database = server.migrated().await;
            // For a user who has watched the whole library, PostgreSQL finds the plan for any
            // user no more costly than theirs.
            let fill = r#"
                SET session_replication_role = replica;
                INSERT INTO "BaseItems" ("Id", "Type", "SeriesPresentationUniqueKey", "TopParentId",
                  "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries",
                  "IsVirtualItem")
                SELECT 'episode' || n, 'Episode', 'series' || n % 100,
                  '00000000-0000-0000-0000-000000002347', false, false, false, false, false, false,
                  false FROM generate_series(1, 4000) AS n;
                INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                  "PlayCount", "PlaybackPositionTicks", "Played", "LastPlayedDate")
                SELECT 'episode' || n, 'user', 'key', false, 1, 0, true, '2026-01-01 00:00:00'
                FROM generate_series(1, 4000) AS n;
                ANALYZE"#;
            database.execute(fill).await;
            let db = database.open().await;
            let keys = || {
                let library = [Uuid::from_u128(0x2347)];
                let since = DateTime::UNIX_EPOCH;
                super::super::series_keys_query("user", "Episode", &library, None, since, None)
                    .build()
            };
            assert_eq!(runs_with_kept_plan(db.pool(), keys).await, (0, 3));
        }

        #[tokio::test]
        async fn the_items_of_a_long_and_a_short_history_come_from_the_series_key_index() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let database = server.migrated().await;
            // 4,000 episodes of 100 series, as in the test above, beside 8,000 tracks. Each row
            // is padded with 800 bytes, to about the width of an item of the bench library (950
            // bytes), so that reading the table costs what it does there. One user has played
            // every episode, the other twenty of them.
            //
            // The last statement tells the planner that every page of the items is all-visible,
            // as after a vacuum: only then does it read an index without the table. It is
            // written to `pg_class`, where the planner reads it: a `VACUUM` cannot run in a
            // fill of several statements, and what one counts depends on what else runs in the
            // database. Autovacuum is kept off the table so that it does not count again.
            let fill = r#"
                SET session_replication_role = replica;
                ALTER TABLE "BaseItems" SET (autovacuum_enabled = off);
                INSERT INTO "BaseItems" ("Id", "Type", "SeriesPresentationUniqueKey", "TopParentId",
                  "Data", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat",
                  "IsSeries", "IsVirtualItem")
                SELECT 'episode' || n, 'Episode', 'series' || n % 100,
                  '00000000-0000-0000-0000-000000002361', repeat('x', 800), false, false, false,
                  false, false, false, false FROM generate_series(1, 4000) AS n
                UNION ALL SELECT 'track' || n, 'Audio', NULL,
                  '00000000-0000-0000-0000-000000002361', repeat('x', 800), false, false, false,
                  false, false, false, false FROM generate_series(1, 8000) AS n;
                INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                  "PlayCount", "PlaybackPositionTicks", "Played", "LastPlayedDate")
                SELECT 'episode' || n, 'long', 'key', false, 1, 0, true, '2026-01-01 00:00:00'
                FROM generate_series(1, 4000) AS n
                UNION ALL SELECT 'episode' || n, 'short', 'key', false, 1, 0, true,
                  '2026-01-01 00:00:00' FROM generate_series(1, 20) AS n;
                ANALYZE;
                UPDATE pg_class SET relallvisible = relpages WHERE oid = '"BaseItems"'::regclass"#;
            database.execute(fill).await;
            let db = database.open().await;
            let keys = |user: &str| {
                let library = [Uuid::from_u128(0x2361)];
                let since = DateTime::UNIX_EPOCH;
                super::super::series_keys_query(user, "Episode", &library, None, since, None)
                    .build()
            };
            let from_the_index =
                r#"->  Index Only Scan using "FerrofinIX_BaseItems_SeriesKeys" on "BaseItems" bi"#;
            let items = |steps: &[String]| -> Vec<String> {
                let of_items = steps
                    .iter()
                    .filter(|step| step.contains(r#" on "BaseItems""#));
                of_items.map(|step| step.trim().to_owned()).collect()
            };
            let by_id = r#"Index Cond: ("Id" = ud."ItemId")"#;

            // The index is read through once, and no item from the table.
            let long = plan(db.pool(), keys("long")).await;
            assert_eq!(items(&long), [from_the_index], "{long:#?}");
            assert!(!long.iter().any(|step| step.contains(by_id)), "{long:#?}");

            // As on SQLite, the item of each of the user's rows, here from the index too.
            let short = plan(db.pool(), keys("short")).await;
            assert_eq!(items(&short), [from_the_index], "{short:#?}");
            assert!(short.iter().any(|step| step.contains(by_id)), "{short:#?}");
        }
    }
}
