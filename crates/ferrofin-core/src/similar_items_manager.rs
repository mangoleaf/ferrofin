//! [`FerrofinSimilarItemsManager`] — the concrete [`SimilarItemsManager`].
//!
//! Port of `Emby.Server.Implementations.Library.SimilarItems` (the object-safe
//! subset). The C# `MovieSimilarItemsProvider` scores every candidate by a
//! **weighted overlap** with the seed and returns the top scorers; that scorer is
//! ported here as a single SQL query over `ItemValuesMap`/`ItemValues` (genres,
//! tags, studios) and `PeopleBaseItemMap`/`Peoples` (directors, actors), summing
//! the C# per-dimension weights per candidate.
//!
//! `get_movie_recommendations` ports `GetMovieRecommendationsAsync`: it builds
//! categories from the user's **watch state** — movies similar to recently-played
//! and to liked/favorited ones, plus the directors and actors of recently-played
//! movies — then round-robins them (recently-played and liked weighted double) and
//! orders by recommendation type. With no user or empty history it returns nothing,
//! matching C# (every category query is user-scoped).
//!
//! The weighted path runs in three phases, as C# `MovieSimilarItemsProvider`
//! does: the score pass above, then **one** `InternalItemsQuery` over the scored
//! ids carrying that provider's filter set (movie kinds — plus
//! `Trailer`/`LiveTvProgram` when `EnableExternalContentInSuggestions` —
//! `IsMovie`, unplayed only) and the user's library access, so the watch-state
//! and access rules are the query layer's, not a second copy, and finally the
//! best-scoring row of each presentation key. A kind C# has no
//! local provider for scores nothing, and the controller's `Episode` / by-name
//! short-circuit lives in [`SimilarItemsManager::get_similar_items`].
//!
//! Which scorer runs is chosen per kind, exactly as C#'s
//! `ILocalSimilarItemsProvider.Supports(type)` routing does: a `Movie`/`Trailer`
//! seed gets the weighted scorer above (`MovieSimilarItemsProvider`, the only
//! weighted provider upstream has), while `Series`, `MusicAlbum`, `MusicArtist`,
//! `Audio` and `LiveTvProgram` seeds get the plain genre-or-tag
//! `InternalItemsQuery` their own providers build (`SeriesSimilarItemsProvider`
//! and friends: `Genres = item.Genres`, `Tags = item.Tags`, their
//! `IncludeItemTypes`, `ExcludeItemIds`, plus `ExcludeArtistIds` for the music
//! ones). An empty `Genres`/`Tags` pair is NOT a predicate there, so an untagged
//! seed matches every other item of its kind — as it does in C#.
//!
//! The weighted path lists equal scores by item `Id`, which in practice is the
//! order Jellyfin's unordered candidate query returns them in, so the final cut
//! through a tie keeps the same items (owner decision 2026-10-24). The flat
//! path orders by `Random`, as C# does.

use ferrofin_util::directory_path::DirectoryPath;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::{RecommendationType, SortOrder};
use ferrofin_model::live_tv::ItemSortBy;
use uuid::Uuid;

use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    RemoteSimilarItemsProvider, SimilarItemReference, SimilarItemsManager, SimilarItemsQuery,
    SimilarItemsRecommendation,
};
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
use ferrofin_traits::persistence::ItemRepository;

use crate::item_type_lookup::stored_type_name;
use crate::kinds::supports_similarity;
use crate::similar_items_repository::SimilarItemsRepository;

/// Reads an unexpired reference cache, or `None` when it is missing, empty,
/// stale or unreadable — C# `TryReadSimilarItemsCacheAsync`.
///
/// A missing or empty entry, or one without references, is the normal cache
/// miss and says nothing. An entry that exists but cannot be read (permission
/// denied, a directory at its path, an I/O error) or will not parse is a miss
/// worth one warning, as upstream's `IOException` and `JsonException` arms log.
async fn read_reference_cache(
    path: &Path,
    provider: &str,
    item_id: Uuid,
) -> Option<Vec<SimilarItemReference>> {
    let raw = match tokio::fs::read(path).await {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(
                %err,
                provider,
                %item_id,
                path = %path.display(),
                "could not read similar-items cache"
            );
            return None;
        }
    };
    if raw.is_empty() {
        return None;
    }
    // A JSON `null` entry is C#'s null cache: a silent miss.
    let cache: SimilarItemsCache = match serde_json::from_slice::<Option<SimilarItemsCache>>(&raw) {
        Ok(cache) => cache?,
        Err(err) => {
            tracing::warn!(
                %err,
                provider,
                %item_id,
                path = %path.display(),
                "could not parse similar-items cache"
            );
            return None;
        }
    };
    if cache.expires_at <= chrono::Utc::now() {
        return None;
    }
    Some(
        cache
            .references?
            .into_iter()
            .map(|r| SimilarItemReference {
                provider_name: r.provider_name,
                provider_id: r.provider_id,
                score: r.score,
            })
            .collect(),
    )
}

/// Writes a reference cache entry, best-effort — a cache that cannot be written
/// only costs a re-fetch next time.
///
/// The new entry is renamed over the old one whole, on a blocking worker, as
/// `SaveSimilarItemsCacheAsync` moves its temporary file over it, so a request
/// reading the entry meanwhile never sees a partial one.
async fn write_reference_cache(path: &Path, references: &[SimilarItemReference], ttl: Duration) {
    // A plugin's cache days are an admin's setting, so a span past the
    // calendar's end is possible: no entry then, rather than a panic.
    let Some(expires_at) = chrono::Duration::from_std(ttl)
        .ok()
        .and_then(|ttl| chrono::Utc::now().checked_add_signed(ttl))
    else {
        return;
    };
    let cache = SimilarItemsCache {
        references: Some(
            references
                .iter()
                .map(|r| CachedReference {
                    provider_name: r.provider_name.clone(),
                    provider_id: r.provider_id.clone(),
                    score: r.score,
                })
                .collect(),
        ),
        expires_at,
    };
    let Ok(json) = serde_json::to_vec(&cache) else {
        return;
    };
    let target = path.to_path_buf();
    let written = tokio::task::spawn_blocking(move || {
        ferrofin_util::file_helper::atomic_write(&target, &json)
    })
    .await
    .unwrap_or_else(|err| Err(std::io::Error::other(err)));
    if let Err(err) = written {
        tracing::warn!(%err, path = %path.display(), "could not write similar-items cache");
    }
}

/// Splits one of the `|`-joined `BaseItems` value columns (`Genres`, `Tags`)
/// into the string list the C# `BaseItem.Genres`/`BaseItem.Tags` arrays hold.
///
/// Empty and whitespace-only entries drop out, so a row whose column is `""`
/// or `NULL` yields an empty list — which the flat provider then treats as "no
/// predicate", exactly as an empty C# array does.
fn pipe_values(field: Option<&str>) -> Vec<String> {
    field
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The similarity score of one result — port of
/// `SimilarItemsManager.CalculateScore`.
///
/// A provider that supplied no score of its own gets one derived from the
/// result's position, and every result gets a small boost for its provider's
/// rank so an earlier provider's hits outrank a later one's at equal position.
fn calculate_score(match_score: Option<f32>, provider_order: usize, position: usize) -> f32 {
    let position = u32::try_from(position).unwrap_or(u32::MAX);
    #[allow(clippy::cast_precision_loss)]
    let base = match_score.unwrap_or(1.0 - (position as f32 * POSITION_SCORE_STEP));
    let rank = PROVIDER_ORDER_HEADROOM.saturating_sub(provider_order);
    #[allow(clippy::cast_precision_loss)]
    let boost = rank as f32 * PROVIDER_ORDER_BOOST;
    (base + boost).clamp(0.0, 1.0)
}

/// How much each position down a provider's result list costs (C# `0.02f`).
const POSITION_SCORE_STEP: f32 = 0.02;
/// The provider ranks that earn a boost at all (C# `Math.Max(0, 10 - order)`).
const PROVIDER_ORDER_HEADROOM: usize = 10;
/// The per-rank boost an earlier provider's results get (C# `0.005f`).
const PROVIDER_ORDER_BOOST: f32 = 0.005;

/// One cached remote result set: the references plus their expiry.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SimilarItemsCache {
    /// The cached references; a missing or `null` list is a miss, as C#'s
    /// `cache?.References is not null` check makes it.
    references: Option<Vec<CachedReference>>,
    /// When the entry stops being usable; a missing one is C#'s
    /// `default(DateTime)`, already expired.
    #[serde(default)]
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// A [`SimilarItemReference`] in the on-disk shape Jellyfin writes.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CachedReference {
    /// The provider-id key.
    provider_name: String,
    /// The provider-id value.
    provider_id: String,
    /// The provider's own score, when it supplied one.
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f32>,
}

/// The best reference per lowercased (provider, id): higher score wins, and at
/// equal score the earlier position does — C# `ResolveRemoteReferences`'
/// `providerLookup`.
fn best_reference_per_id(
    references: &[SimilarItemReference],
) -> HashMap<(String, String), (Option<f32>, usize)> {
    let mut best: HashMap<(String, String), (Option<f32>, usize)> = HashMap::new();
    for (position, reference) in references.iter().enumerate() {
        let key = (
            reference.provider_name.to_lowercase(),
            reference.provider_id.to_lowercase(),
        );
        // C#'s `match.Score > existing.Score` is a *lifted* float comparison:
        // it is false whenever either side is null, so an unscored reference
        // never displaces a scored one and vice versa. `Option`'s own
        // ordering ranks `Some` above `None`, which would diverge — hence
        // the explicit both-present check.
        let better = match best.get(&key) {
            None => true,
            Some((score, at)) => match (reference.score, *score) {
                (Some(new), Some(old)) if new > old => true,
                _ => reference.score == *score && position < *at,
            },
        };
        if better {
            best.insert(key, (reference.score, position));
        }
    }
    best
}

/// The [`BaseItemKind`] of a row, defaulting to `Folder` for an unrecognized
/// stored `Type` (the crate-wide conservative default).
fn kind_of(entity: &BaseItemEntity) -> BaseItemKind {
    crate::item_type_lookup::kind_from_type_name(&entity.type_).unwrap_or(BaseItemKind::Folder)
}

/// The ids and presentation keys already spoken for, seeded with the item the
/// request is about.
///
/// C# keeps `excludeIds` AND `excludeKeys` (a `PresentationUniqueKey` set,
/// case-insensitive) and admits a result only when it is new to BOTH — that is
/// what stops a 4K and a 1080p row for the same film both showing up as
/// "similar".
struct Seen {
    ids: std::collections::HashSet<Uuid>,
    keys: std::collections::HashSet<String>,
}

impl Seen {
    /// The exclusion set for a request about `item_id`, whose own presentation
    /// key is `key`.
    fn new(item_id: Uuid, key: Option<&str>) -> Self {
        Self {
            ids: std::collections::HashSet::from([item_id]),
            keys: key.map(presentation_key).into_iter().collect(),
        }
    }

    /// Whether `entity` is new to both sets, claiming it when it is.
    fn claim(&mut self, id: Uuid, entity: &BaseItemEntity) -> bool {
        // Both `Add`s run in C# before the `&&`, so a rejected-on-id row still
        // burns its key. Matching that keeps the two implementations' output
        // identical on a duplicate-heavy library.
        let new_id = self.ids.insert(id);
        let new_key = entity
            .presentation_unique_key
            .as_deref()
            .is_none_or(|key| self.keys.insert(presentation_key(key)));
        new_id && new_key
    }

    /// The ids to hand a provider as `ExcludeItemIds`.
    fn ids(&self) -> Vec<Uuid> {
        self.ids.iter().copied().collect()
    }
}

/// A presentation key normalized for the case-insensitive comparison C# uses.
fn presentation_key(key: &str) -> String {
    key.to_lowercase()
}

/// Which providers serve one seed, and where the local scorer sits among them.
struct SimilarityPlan {
    /// The enabled remote providers, in the library's configured order.
    remote: Vec<Arc<dyn RemoteSimilarItemsProvider>>,
    /// How many of `remote` run before the local scorer; `0` when the library
    /// expressed no preference.
    local_order: usize,
}

impl SimilarityPlan {
    /// No remote provider runs, so the local scorer is the whole plan.
    fn local_only() -> Self {
        Self {
            remote: Vec::new(),
            local_order: 0,
        }
    }
}

/// A provider's position in a configured order list — port of
/// `GetConfiguredSimilarProviderOrder`, which sorts an unlisted provider LAST
/// but leaves everything first when no order was configured at all.
fn provider_rank(order: &[String], name: &str) -> usize {
    if order.is_empty() {
        return 0;
    }
    order
        .iter()
        .position(|n| n.eq_ignore_ascii_case(name))
        .unwrap_or(usize::MAX)
}

/// The display name of the built-in local similarity scorer — the string a
/// library's `SimilarItemProviders` order lists it under. Must match the name
/// `ferrofin-providers`' library-options registry advertises.
const LOCAL_SIMILARITY_PROVIDER: &str = "Local Genre/Tag";

/// The default number of similar items returned when the caller gives no limit.
///
/// C# `SimilarItemsManager.GetSimilarItemsAsync`: `var requestedLimit = limit ?? 50;`
/// (and `MovieSimilarItemsProvider`: `var limit = query.Limit ?? 50;`).
const DEFAULT_SIMILAR_LIMIT: i32 = 50;

/// How many remote references are resolved against the library at a time;
/// between two batches the manager checks whether it has enough (C#
/// `SimilarItemsManager.GetSimilarItemsAsync`: `const int BatchSize = 20;`,
/// TMDB's page size).
const REMOTE_REFERENCE_BATCH: usize = 20;

/// The most references one live fetch collects from a remote provider before
/// it stops paging, whatever resolved (C# `MaxRemoteReferenceFetchLimit`,
/// jellyfin/jellyfin#17590): on a small library the wanted count is never
/// reached, and the walk otherwise ran to TMDB's last page.
///
/// FLAGGED as a candidate setting — plausible range 100…2000, default 500.
const MAX_REMOTE_REFERENCES: usize = 500;

/// How many scored candidates the score pass keeps per result wanted, so the
/// access/played filter that follows can drop rows without under-filling the
/// page (C# `MovieSimilarItemsProvider`: `.Take(limit * 3)`).
const CANDIDATE_OVERSAMPLE: i32 = 3;

/// The filter a C# local similarity provider applies to its candidates — phase
/// 2 of `MovieSimilarItemsProvider.GetBatchSimilarItemsAsync`, or the
/// `InternalItemsQuery` the `Series`/`MusicAlbum`/`MusicArtist`/`Audio`/
/// `LiveTvProgram` providers build. The user's library access is added on top
/// by [`UserAccess::scope`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LocalFilter {
    /// Which C# provider shape serves this seed's kind.
    scorer: LocalScorer,
    /// The kinds a result may be (C# `IncludeItemTypes`); empty when no C#
    /// provider serves the seed's kind, in which case nothing is scored.
    include_item_types: Vec<BaseItemKind>,
    /// C# `IsMovie` (the movie provider sets it; the others leave it null).
    is_movie: Option<bool>,
    /// Whether only unplayed rows qualify (the movie provider's
    /// `IsPlayed = false`). Only meaningful with a user.
    unplayed_only: bool,
    /// Whether the request's `ExcludeArtistIds` apply (the music providers).
    honours_exclude_artist_ids: bool,
    /// C# `EnableGroupByMetadataKey` on the flat query, which only the
    /// movie-like programme branch sets: the repository then reads 4 rows past
    /// the limit, to replace the ones the id-and-key claim drops.
    enable_group_by_metadata_key: bool,
}

/// Which C# local similarity provider serves a seed's kind — the two shapes
/// upstream ships.
///
/// `MovieSimilarItemsProvider` (the `Movie`/`Trailer` seeds, and every
/// recommendation baseline) is the only weighted one; `SeriesSimilarItemsProvider`,
/// `MusicAlbum`/`MusicArtist`/`AudioSimilarItemsProvider` and
/// `LiveTvProgramSimilarItemsProvider` are each one flat `InternalItemsQuery`
/// over the seed's genres and tags.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LocalScorer {
    /// The flat `Genres`/`Tags` query — and the default, so a kind no provider
    /// serves stays governed by its (empty) `IncludeItemTypes`.
    #[default]
    GenreTag,
    /// `MovieSimilarItemsProvider`'s weighted overlap scorer.
    Weighted,
}

/// One similar-items request as the local provider sees it.
struct LocalRequest<'a> {
    /// The seed row.
    seed: &'a BaseItemEntity,
    /// The seed's id, parsed.
    seed_id: Uuid,
    /// The kind whose local provider serves the request: the seed's own, or
    /// `Movie` for a recommendation baseline.
    kind: BaseItemKind,
    /// The request's `ExcludeArtistIds`.
    exclude_artist_ids: &'a [Uuid],
    /// The requesting user's access, when the request is user-scoped.
    user: Option<&'a UserAccess>,
    /// How many results the request wants in all.
    wanted: i32,
}

/// One similar-items request as a remote provider sees it.
struct RemoteRequest<'a> {
    /// The seed row.
    seed: &'a BaseItemEntity,
    /// The seed's id.
    seed_id: Uuid,
    /// The seed's external ids, which key a remote provider's lookup.
    seed_provider_ids: &'a HashMap<String, String>,
    /// The query the provider is handed.
    query: &'a SimilarItemsQuery,
    /// The seed's kind, the only kind a reference resolves to.
    kind: BaseItemKind,
    /// The requesting user's access, when the request is user-scoped.
    user: Option<&'a UserAccess>,
}

/// A request's user and the libraries it may see, resolved once per request
/// and applied to every query it runs (C# `ConfigureUserAccess`, which reads
/// both from the `User` the request holds).
struct UserAccess {
    /// The user row the watch-state predicates key on.
    user: Arc<UserEntity>,
    /// The `TopParentId`s the user is confined to; `None` when every library
    /// is visible.
    top_parents: Option<Vec<Uuid>>,
}

impl UserAccess {
    /// Scopes `query` to the user. Returns `false` when the user can see no
    /// library at all — C# reaches for a `Guid.NewGuid()` scope there so the
    /// query matches nothing; the caller skips it instead.
    fn scope(&self, query: &mut InternalItemsQuery) -> bool {
        if let Some(scope) = &self.top_parents {
            if scope.is_empty() {
                return false;
            }
            query.top_parent_ids.clone_from(scope);
        }
        query.set_user(Arc::clone(&self.user));
        true
    }
}

impl LocalFilter {
    /// A flat genre/tag provider that only restricts the result kinds
    /// (`SeriesSimilarItemsProvider`, `LiveTvProgramSimilarItemsProvider`).
    fn of_kinds(include_item_types: Vec<BaseItemKind>) -> Self {
        Self {
            include_item_types,
            ..Self::default()
        }
    }

    /// A flat genre/tag music provider: one result kind, and the caller's
    /// artist exclusions (`MusicAlbum`/`MusicArtist`/`AudioSimilarItemsProvider`).
    fn music(kind: BaseItemKind) -> Self {
        Self {
            include_item_types: vec![kind],
            honours_exclude_artist_ids: true,
            ..Self::default()
        }
    }
}

/// Phase 2 of C# `GetBatchSimilarItemsAsync`: the one filter query over the
/// scored `ids` — the provider's kinds, `IsMovie`, `IsPlayed`, the
/// `ExcludeArtistIds` it honours; the caller adds the user's access.
///
/// Never grouped by presentation key: upstream builds it with
/// `PrepareFilterQuery`, `PrepareItemQuery` and `TranslateQuery` alone, without
/// `ApplyGroupingFilter`, so every accessible candidate comes back and phase 3
/// ([`best_scoring_per_key`]) picks each key's row by score.
fn score_filter_query(
    ids: Vec<Uuid>,
    filter: &LocalFilter,
    exclude_artist_ids: &[Uuid],
) -> InternalItemsQuery {
    InternalItemsQuery {
        item_ids: ids,
        include_item_types: filter.include_item_types.clone(),
        is_movie: filter.is_movie,
        is_played: filter.unplayed_only.then_some(false),
        exclude_artist_ids: if filter.honours_exclude_artist_ids {
            exclude_artist_ids.to_vec()
        } else {
            Vec::new()
        },
        group_by_presentation_unique_key: false,
        ..InternalItemsQuery::default()
    }
}

/// Phase 3 of C# `GetBatchSimilarItemsAsync`: the scored rows the filter
/// query kept, in score-then-`Id` order, by score with a primary ahead of the
/// versions it ties with (`OrderByDescending(score).ThenBy(x =>
/// x.PrimaryVersionId.HasValue)`), then the first row per raw presentation key
/// (`DistinctBy(x => x.PresentationUniqueKey)`), every keyless row sharing the
/// one `null` key.
fn best_scoring_per_key<E: std::borrow::Borrow<BaseItemEntity>>(mut kept: Vec<(E, i64)>) -> Vec<E> {
    // Stable: the score pass already broke ties by `Id` (the owner's tie rule
    // of 2026-10-24: upstream's unordered filter query returns ascending ids in
    // practice), so this only moves a primary forward.
    kept.sort_by_key(|(c, score)| {
        (
            std::cmp::Reverse(*score),
            c.borrow().primary_version_id.is_some(),
        )
    });
    let mut keys = std::collections::HashSet::new();
    kept.into_iter()
        .filter(|(c, _)| keys.insert(c.borrow().presentation_unique_key.clone()))
        .map(|(c, _)| c)
        .collect()
}

/// Recently-played movies sampled to seed the "similar to recently played"
/// categories (C# `GetMovieRecommendationsAsync`: `Limit = 7`). The query is
/// grouped by metadata key, so the repository reads 4 more rows.
const RECENTLY_PLAYED_LIMIT: i32 = 7;
/// Liked/favorited movies sampled for the "similar to liked" categories
/// (C#: `Limit = 10`), also read with 4 more rows.
const LIKED_LIMIT: i32 = 10;
/// How many of the most-recently-played movies contribute director/actor names
/// (C#: `Take(Math.Min(count, 6))`).
const PEOPLE_SOURCE_LIMIT: usize = 6;

/// The concrete similar-items manager.
#[derive(Clone)]
pub struct FerrofinSimilarItemsManager {
    repo: SimilarItemsRepository,
    items: Arc<dyn ItemRepository>,
    /// The registered remote similarity providers, in registration order. A
    /// provider only runs for a library that ticked it.
    remote: Vec<Arc<dyn RemoteSimilarItemsProvider>>,
    /// Resolves the seed's owning library so its `SimilarItemProviders`
    /// selection and order can be read. Absent → remote providers never run.
    library: Option<Arc<dyn ferrofin_traits::library::VirtualFolderManager>>,
    /// Where a remote provider's references are cached between requests.
    /// Absent → no caching, exactly as a `None` cache duration does.
    cache_dir: Option<DirectoryPath>,
    /// Reads `EnableExternalContentInSuggestions`, which widens movie
    /// suggestions to trailers and Live TV programs. Absent → Jellyfin's
    /// default for that setting (`true`).
    configuration: Option<Arc<dyn ServerConfigurationManager>>,
}

impl std::fmt::Debug for FerrofinSimilarItemsManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinSimilarItemsManager")
            .finish_non_exhaustive()
    }
}

impl FerrofinSimilarItemsManager {
    /// Creates a similar-items manager over the database + injected item repository.
    #[must_use]
    pub fn new(db: Database, items: Arc<dyn ItemRepository>) -> Self {
        Self {
            repo: SimilarItemsRepository::new(db),
            items,
            remote: Vec::new(),
            library: None,
            cache_dir: None,
            configuration: None,
        }
    }

    /// Reads the server configuration through `configuration` — the
    /// `EnableExternalContentInSuggestions` switch that lets trailers and Live
    /// TV programs stand in as "similar movies" (composition root only).
    #[must_use]
    pub fn with_configuration(
        mut self,
        configuration: Arc<dyn ServerConfigurationManager>,
    ) -> Self {
        self.configuration = Some(configuration);
        self
    }

    /// Registers the remote similarity providers and the library manager whose
    /// per-library `SimilarItemProviders` selection gates them.
    #[must_use]
    pub fn with_remote_providers(
        mut self,
        providers: Vec<Arc<dyn RemoteSimilarItemsProvider>>,
        library: Arc<dyn ferrofin_traits::library::VirtualFolderManager>,
    ) -> Self {
        self.remote = providers;
        self.library = Some(library);
        self
    }

    /// Points the remote-reference cache at `cache_dir` — the same
    /// `{cache}/{provider}-similar-{type}/{itemId}.json` layout Jellyfin uses,
    /// so a shared cache directory stays valid across the two.
    #[must_use]
    pub fn with_cache_dir(mut self, cache_dir: impl Into<DirectoryPath>) -> Self {
        self.cache_dir = Some(cache_dir.into());
        self
    }

    /// The similarity plan for one seed: the remote providers this library
    /// enabled for `kind`, in the admin's configured order, plus where the
    /// local scorer sits in that same order.
    ///
    /// Port of the `TypeOptions.SimilarItemProviders` /
    /// `SimilarItemProviderOrder` resolution in `SimilarItemsManager`, which
    /// sorts local and remote providers as ONE list. Reads the library exactly
    /// once, and not at all when no compiled provider serves this kind.
    async fn similarity_plan(&self, seed: &BaseItemEntity, kind: BaseItemKind) -> SimilarityPlan {
        // Narrow to the providers that could serve this kind at all first —
        // most kinds have none, and those must not resolve the library.
        let (Some(library), false) = (self.library.as_ref(), self.remote.is_empty()) else {
            return SimilarityPlan::local_only();
        };
        let candidates: Vec<&Arc<dyn RemoteSimilarItemsProvider>> =
            self.remote.iter().filter(|p| p.supports(kind)).collect();
        if candidates.is_empty() {
            return SimilarityPlan::local_only();
        }
        let Some(type_name) = seed.type_.rsplit('.').next() else {
            return SimilarityPlan::local_only();
        };
        // The snapshot, not `get_virtual_folders`: that rebuilds every
        // library's full listing (its image and existence reads included).
        let Ok(folders) = library.library_folders().await else {
            return SimilarityPlan::local_only();
        };
        // The seed's library: its location's (or, on a row an older scan
        // wrote, its collection folder's), as `GetLibraryOptions(item)`
        // resolves it.
        let options = ferrofin_model::entities_media::owning_library(
            &folders,
            seed.top_parent_id.as_deref(),
            seed.path.as_deref(),
        )
        .and_then(|f| f.library_options.as_ref())
        .and_then(|o| {
            o.type_options.iter().find(|t| {
                t.type_
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(type_name))
            })
        });
        let Some(options) = options else {
            // No saved selection: remote similarity is opt-in, so nothing runs
            // and the local scorer is the only provider there is.
            return SimilarityPlan::local_only();
        };
        let order = if options.similar_item_provider_order.is_empty() {
            &options.similar_item_providers
        } else {
            &options.similar_item_provider_order
        };
        let mut remote: Vec<Arc<dyn RemoteSimilarItemsProvider>> = Vec::new();
        for provider in candidates {
            let ticked = options
                .similar_item_providers
                .iter()
                .any(|n| n.eq_ignore_ascii_case(provider.name()));
            if ticked && provider.is_enabled().await {
                remote.push(Arc::clone(provider));
            }
        }
        remote.sort_by_key(|p| provider_rank(order, p.name()));
        // C# `GetConfiguredSimilarProviderOrder` returns `int.MaxValue` for a
        // provider absent from a non-empty order list, i.e. LAST — not first.
        // An admin who lists only TheMovieDb has unticked the local box, and
        // local must not then jump ahead of it.
        let local_rank = provider_rank(order, LOCAL_SIMILARITY_PROVIDER);
        SimilarityPlan {
            // C#'s stable `OrderBy` over [local, remote…] runs local ahead of
            // every remote provider ranked at or after it. Ranks index the
            // configured list, which may name providers that are not here.
            local_order: remote
                .iter()
                .take_while(|p| provider_rank(order, p.name()) < local_rank)
                .count(),
            remote,
        }
    }

    /// The kinds a "similar movie" may be: `Movie`, plus `Trailer` and
    /// `LiveTvProgram` when `EnableExternalContentInSuggestions` is on (the
    /// list C# `MovieSimilarItemsProvider` and `GetMovieRecommendationsAsync`
    /// both build). Unconfigured, the setting takes Jellyfin's default, `true`.
    async fn movie_candidate_kinds(&self) -> Vec<BaseItemKind> {
        let mut kinds = vec![BaseItemKind::Movie];
        let external = match self.configuration.as_ref() {
            None => true,
            Some(configuration) => match configuration.configuration().await {
                Ok(config) => config.enable_external_content_in_suggestions,
                Err(err) => {
                    tracing::warn!(%err, "reading the server configuration failed; assuming its default");
                    true
                }
            },
        };
        if external {
            kinds.push(BaseItemKind::Trailer);
            kinds.push(BaseItemKind::LiveTvProgram);
        }
        kinds
    }

    /// The filter set of the C# local provider that serves `seed` —
    /// `ILocalSimilarItemsProvider.Supports(type)` resolved per kind, with each
    /// provider's own `InternalItemsQuery` shape. A kind none of them serves
    /// gets an empty filter, i.e. no local results.
    async fn local_filter(&self, seed: &BaseItemEntity, kind: BaseItemKind) -> LocalFilter {
        match kind {
            // `MovieSimilarItemsProvider` (Movie + Trailer seeds, and every
            // recommendation baseline): movie kinds, `IsMovie = true`,
            // `IsPlayed = false`.
            BaseItemKind::Movie | BaseItemKind::Trailer => LocalFilter {
                scorer: LocalScorer::Weighted,
                include_item_types: self.movie_candidate_kinds().await,
                is_movie: Some(true),
                unplayed_only: true,
                ..LocalFilter::default()
            },
            BaseItemKind::Series => LocalFilter::of_kinds(vec![BaseItemKind::Series]),
            BaseItemKind::MusicAlbum => LocalFilter::music(BaseItemKind::MusicAlbum),
            BaseItemKind::MusicArtist => LocalFilter::music(BaseItemKind::MusicArtist),
            // `AudioBook : Audio`, so the audio provider's `Supports` admits it.
            BaseItemKind::Audio | BaseItemKind::AudioBook => {
                LocalFilter::music(BaseItemKind::Audio)
            }
            // `LiveTvProgramSimilarItemsProvider` picks the list by the
            // program's own flags; it sets neither `IsMovie` nor `IsPlayed`.
            BaseItemKind::LiveTvProgram if seed.is_movie => LocalFilter {
                enable_group_by_metadata_key: true,
                ..LocalFilter::of_kinds(self.movie_candidate_kinds().await)
            },
            BaseItemKind::LiveTvProgram if seed.is_series => {
                LocalFilter::of_kinds(vec![BaseItemKind::Series])
            }
            // The default source branch uses GetBaseItemKind(): the public
            // Program alias has no stored type mapping and therefore fails closed.
            BaseItemKind::LiveTvProgram => LocalFilter::of_kinds(vec![BaseItemKind::Program]),
            _ => LocalFilter::default(),
        }
    }

    /// Resolves `user_id`'s [`UserAccess`] the way C# `ConfigureUserAccess`
    /// (`AddUserToQuery`) derives it: a user who may not see every library is
    /// confined to the `TopParentId`s they may.
    ///
    /// An id that resolves to no user leaves the request unscoped (`None`), as
    /// the C# controller hands a null user through.
    async fn user_access(&self, user_id: Uuid) -> Result<Option<UserAccess>, ServiceError> {
        let Some(user) = self.repo.fetch_user(user_id).await? else {
            return Ok(None);
        };
        Ok(Some(self.access_of(Arc::new(user)).await?))
    }

    /// The [`UserAccess`] of an already-loaded `user`.
    async fn access_of(&self, user: Arc<UserEntity>) -> Result<UserAccess, ServiceError> {
        let top_parents = self.repo.accessible_top_parents(&user).await?;
        Ok(UserAccess { user, top_parents })
    }

    /// The flat genre-or-tag providers' results for `seed` — one
    /// `InternalItemsQuery`, as C# `SeriesSimilarItemsProvider`,
    /// `MusicAlbumSimilarItemsProvider`, `MusicArtistSimilarItemsProvider`,
    /// `AudioSimilarItemsProvider` and `LiveTvProgramSimilarItemsProvider` each
    /// build it:
    ///
    /// ```text
    /// new InternalItemsQuery(query.User) {
    ///     Genres = item.Genres, Tags = item.Tags, Limit = query.Limit,
    ///     ExcludeItemIds = [..query.ExcludeItemIds], IncludeItemTypes = [<kind>],
    ///     EnableGroupByMetadataKey = false, EnableTotalRecordCount = true
    ///     (true and false for a movie-like programme),
    ///     OrderBy = [(ItemSortBy.Random, SortOrder.Ascending)] }
    /// ```
    ///
    /// A seed with no genres AND no tags therefore carries **no** value
    /// predicate at all and matches every other item of the kind — C# leaves
    /// both collections empty, and an empty `InternalItemsQuery.Genres` is not
    /// a filter.
    ///
    /// The ordering is `Random`, as both C# trees emit it (v10.11.8
    /// `LibraryController.cs:801` builds the query inline; master's
    /// `SeriesSimilarItemsProvider.cs:49`, `MusicAlbumSimilarItemsProvider.cs:50`,
    /// `MusicArtistSimilarItemsProvider.cs:50`, `AudioSimilarItemsProvider.cs:50`
    /// and `LiveTvProgramSimilarItemsProvider.cs:89` each repeat it). It is
    /// deliberate upstream — the "More Like This" row is meant to vary between
    /// visits — so a stable order would be a client-visible divergence, not a
    /// nicety. `ferrofin_random()` is the connection-local draw
    /// (`ferrofin_db::sqlite_random`), the same permutation `RANDOM()` gives
    /// without SQLite's process-wide PRNG mutex.
    async fn flat_similar(
        &self,
        request: &LocalRequest<'_>,
        filter: &LocalFilter,
        exclude_ids: &[Uuid],
        wanted: i32,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let mut exclude = exclude_ids.to_vec();
        if !exclude.contains(&request.seed_id) {
            exclude.push(request.seed_id);
        }
        let mut query = InternalItemsQuery {
            genres: pipe_values(request.seed.genres.as_deref()),
            tags: pipe_values(request.seed.tags.as_deref()),
            include_item_types: filter.include_item_types.clone(),
            exclude_item_ids: exclude,
            exclude_artist_ids: if filter.honours_exclude_artist_ids {
                request.exclude_artist_ids.to_vec()
            } else {
                Vec::new()
            },
            limit: Some(wanted),
            // `OrderBy = [(ItemSortBy.Random, SortOrder.Ascending)]` — see the
            // doc comment above for the five C# call sites that emit it.
            order_by: vec![(ItemSortBy::Random, SortOrder::Ascending)],
            enable_group_by_metadata_key: filter.enable_group_by_metadata_key,
            ..InternalItemsQuery::default()
        };
        if let Some(user) = request.user
            && !user.scope(&mut query)
        {
            return Ok(Vec::new());
        }
        self.items.get_item_list(&query).await
    }

    /// The local provider's results for `seed`, in score order, over-sampled
    /// for `wanted`: the score pass, ONE access/played query over the scored
    /// ids, then one row per presentation key (C# phases 1–3 of
    /// `GetBatchSimilarItemsAsync`; see [`score_filter_query`] and
    /// [`best_scoring_per_key`]). The caller takes its fill after its own
    /// id-and-key claim.
    ///
    /// `exclude_ids` is handed to the score pass, so its limit yields that
    /// many *new* rows; the filter pass carries `ExcludeArtistIds` (for the
    /// kinds whose provider honours it), the kind set, `IsMovie`/`IsPlayed`
    /// and the user's access, all through the shared query translator.
    async fn local_similar(
        &self,
        request: &LocalRequest<'_>,
        exclude_ids: &[Uuid],
        wanted: i32,
    ) -> Result<Vec<BaseItemEntity>, ServiceError> {
        if wanted <= 0 {
            return Ok(Vec::new());
        }
        let filter = self.local_filter(request.seed, request.kind).await;
        if filter.include_item_types.is_empty() {
            return Ok(Vec::new());
        }
        if filter.scorer == LocalScorer::GenreTag {
            return self
                .flat_similar(request, &filter, exclude_ids, wanted)
                .await;
        }
        let candidate_types: Vec<&str> = filter
            .include_item_types
            .iter()
            .copied()
            .filter_map(stored_type_name)
            .collect();
        let scored = self
            .repo
            .weighted_similar_items(
                request.seed_id,
                &candidate_types,
                exclude_ids,
                wanted.saturating_mul(CANDIDATE_OVERSAMPLE),
            )
            .await?;
        if scored.is_empty() {
            return Ok(Vec::new());
        }

        let ids = scored
            .iter()
            .filter_map(|(c, _)| Uuid::parse_str(&c.id).ok())
            .collect();
        let mut access = score_filter_query(ids, &filter, request.exclude_artist_ids);
        if let Some(user) = request.user
            && !user.scope(&mut access)
        {
            return Ok(Vec::new());
        }
        let accessible: std::collections::HashSet<Uuid> = self
            .items
            .get_item_ids(&access)
            .await?
            .into_iter()
            .collect();
        Ok(best_scoring_per_key(
            scored
                .into_iter()
                .filter(|(c, _)| Uuid::parse_str(&c.id).is_ok_and(|id| accessible.contains(&id)))
                .collect(),
        ))
    }

    /// Runs the local provider and appends its results at `provider_order`,
    /// skipping anything already taken.
    ///
    /// A failure is logged and adds nothing, so the request goes on with the
    /// remote providers: C# `GetSimilarItemsAsync` catches every provider's
    /// exception and logs "Similar items provider {ProviderName} failed for
    /// item {ItemId}". The request then succeeds, so this is the one place the
    /// error is logged.
    async fn push_local_results(
        &self,
        request: &LocalRequest<'_>,
        provider_order: usize,
        claimed: &mut Seen,
        scored: &mut Vec<(BaseItemEntity, f32)>,
    ) {
        let remaining = request.wanted - i32::try_from(scored.len()).unwrap_or(0);
        if remaining <= 0 {
            return;
        }
        // C# hands the local provider `ExcludeItemIds`, so its `Limit` yields
        // that many *new* rows. Filtering in Rust instead would let each
        // duplicate burn a slot and under-fill the requested limit.
        let exclude: Vec<Uuid> = claimed.ids();
        let by_overlap = match self.local_similar(request, &exclude, remaining).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(
                    provider = LOCAL_SIMILARITY_PROVIDER,
                    item_id = %request.seed_id,
                    error = %error,
                    "similar items provider failed for item"
                );
                return;
            }
        };
        let wanted_len = usize::try_from(request.wanted).unwrap_or(0);
        for (position, entity) in by_overlap.into_iter().enumerate() {
            if scored.len() >= wanted_len {
                break;
            }
            if let Ok(id) = Uuid::parse_str(&entity.id)
                && claimed.claim(id, &entity)
            {
                scored.push((entity, calculate_score(None, provider_order, position)));
            }
        }
    }

    /// One remote provider's results for the request, resolved against the
    /// library and scored at `provider_order`.
    ///
    /// Port of the remote arm of `SimilarItemsManager.GetSimilarItemsAsync`.
    /// A fresh disk cache is resolved whole. Otherwise the provider is paged
    /// and its references are resolved in batches of
    /// [`REMOTE_REFERENCE_BATCH`]: the walk stops once the batches have
    /// resolved `remaining` items (jellyfin/jellyfin#15970) or
    /// [`MAX_REMOTE_REFERENCES`] references were collected (#17590), the last
    /// partial batch is resolved, and only the collected references are
    /// cached, so a later request with a larger limit reads that shorter list,
    /// as upstream's does.
    ///
    /// The cache is `TryReadSimilarItemsCacheAsync`/`SaveSimilarItemsCacheAsync`:
    /// the path and JSON shape match Jellyfin's, so a cache directory shared
    /// with a Jellyfin install stays valid for both.
    async fn remote_results(
        &self,
        provider: &dyn RemoteSimilarItemsProvider,
        request: &RemoteRequest<'_>,
        provider_order: usize,
        remaining: i32,
        claimed: &mut Seen,
    ) -> Vec<(BaseItemEntity, f32)> {
        let (kind, user) = (request.kind, request.user);
        let cache_path = self.cache_path(provider.name(), request.seed);
        if let Some(path) = cache_path.as_deref()
            && let Some(cached) = read_reference_cache(path, provider.name(), request.seed_id).await
        {
            return self
                .resolve_remote_references(&cached, provider_order, kind, user, claimed)
                .await;
        }
        let mut results = Vec::new();
        let mut remaining = remaining;
        let mut collected: Vec<SimilarItemReference> = Vec::new();
        // Where the batch not resolved yet starts in `collected`.
        let mut pending = 0;
        let mut page = 1;
        'pages: loop {
            let found = provider
                .similar_items_page(request.seed, request.seed_provider_ids, request.query, page)
                .await;
            if found.references.is_empty() {
                break;
            }
            for reference in found.references {
                collected.push(reference);
                if collected.len() - pending < REMOTE_REFERENCE_BATCH {
                    continue;
                }
                let resolved = self
                    .resolve_remote_references(
                        &collected[pending..],
                        provider_order,
                        kind,
                        user,
                        claimed,
                    )
                    .await;
                remaining -= i32::try_from(resolved.len()).unwrap_or(i32::MAX);
                results.extend(resolved);
                pending = collected.len();
                if remaining <= 0 || collected.len() >= MAX_REMOTE_REFERENCES {
                    break 'pages;
                }
            }
            if page >= found.total_pages {
                break;
            }
            page += 1;
        }
        if pending < collected.len() {
            results.extend(
                self.resolve_remote_references(
                    &collected[pending..],
                    provider_order,
                    kind,
                    user,
                    claimed,
                )
                .await,
            );
        }
        // C# `collectedReferences.Count > 0 && provider.CacheDuration is not null`.
        if let Some(path) = cache_path.as_deref()
            && !collected.is_empty()
            && let Some(ttl) = provider.cache_duration().await
        {
            write_reference_cache(path, &collected, ttl).await;
        }
        results
    }

    /// `{cache}/{provider}-similar-{type}/{itemId:N}.json`, lowercased exactly
    /// as C# `GetSimilarItemsCachePath` builds it. A plugin names its provider,
    /// so what no folder can be called is replaced: the name stays one folder of
    /// the cache.
    fn cache_path(&self, provider_name: &str, seed: &BaseItemEntity) -> Option<PathBuf> {
        let root = self.cache_dir.as_ref()?;
        let type_name = seed.type_.rsplit('.').next()?;
        let id = Uuid::parse_str(&seed.id).ok()?;
        Some(
            root.join(format!(
                "{}-similar-{}",
                ferrofin_util::path_helper::get_valid_filename(&provider_name.to_lowercase()),
                type_name.to_lowercase()
            ))
            .join(format!("{}.json", id.simple())),
        )
    }

    /// The rows of `ids` that are of `kind` and that `user` may see, keyed
    /// by id: C#'s `InternalItemsQuery(user) { IncludeItemTypes = [kind] }`.
    ///
    /// With a user, a kind that has versions is grouped by presentation key
    /// (C# `EnableGroupByPresentationUniqueKey`), so the copies of one film
    /// come back as their group head alone — as upstream's `GetItemList` does.
    async fn visible_rows(
        &self,
        ids: Vec<Uuid>,
        kind: BaseItemKind,
        user: Option<&UserAccess>,
    ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
        // An empty `item_ids` is no filter at all: it would load every row.
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut query = InternalItemsQuery {
            item_ids: ids,
            include_item_types: vec![kind],
            ..InternalItemsQuery::default()
        };
        if let Some(user) = user
            && !user.scope(&mut query)
        {
            return Ok(HashMap::new());
        }
        Ok(self
            .items
            .get_item_list(&query)
            .await?
            .into_iter()
            .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
            .collect())
    }

    /// Resolves a provider's references to library items of `kind`, scoring
    /// each and skipping anything already accounted for.
    ///
    /// Port of `SimilarItemsManager.ResolveRemoteReferences`: a reference is
    /// matched by looking its provider id up in `BaseItemProviders`, and the
    /// best (highest-scoring, else earliest) reference per id wins. The matched
    /// rows are then loaded through ONE `InternalItemsQuery(user) {
    /// IncludeItemTypes = [kind] }`, so the user's libraries, parental rating
    /// and tag policy apply exactly as on the local path.
    ///
    /// C#'s closing `FilterByLibraryAccessAsync` pass over the merged results
    /// is not repeated: both the local and this remote path already resolve
    /// through the user-scoped query, so it could drop nothing.
    async fn resolve_remote_references(
        &self,
        references: &[SimilarItemReference],
        provider_order: usize,
        kind: BaseItemKind,
        user: Option<&UserAccess>,
        claimed: &mut Seen,
    ) -> Vec<(BaseItemEntity, f32)> {
        let best = best_reference_per_id(references);

        // Keyed in first-seen order, not `HashMap` order: scores saturate at
        // 1.0 for the first few positions, so an arbitrary iteration order
        // would make two identical requests answer differently.
        let mut by_provider: Vec<(&str, Vec<String>)> = Vec::new();
        for reference in references {
            match by_provider
                .iter_mut()
                .find(|(name, _)| *name == reference.provider_name.as_str())
            {
                Some((_, values)) => values.push(reference.provider_id.clone()),
                None => by_provider.push((
                    reference.provider_name.as_str(),
                    vec![reference.provider_id.clone()],
                )),
            }
        }

        // Every (item, best reference) match, in provider-then-row order.
        let mut matches: Vec<(Uuid, Option<f32>, usize)> = Vec::new();
        for (provider_key, values) in by_provider {
            let rows = match self
                .repo
                .items_with_provider_values(provider_key, &values)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(
                        %err,
                        provider = provider_key,
                        "resolving similar-item references failed"
                    );
                    continue;
                }
            };
            for (item_id, value) in rows {
                let key = (provider_key.to_lowercase(), value.to_lowercase());
                let Some(&(score, position)) = best.get(&key) else {
                    continue;
                };
                if !claimed.ids.contains(&item_id) {
                    matches.push((item_id, score, position));
                }
            }
        }
        let ids: Vec<Uuid> = matches.iter().map(|(id, ..)| *id).collect();
        let mut rows = match self.visible_rows(ids, kind, user).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(
                    %err,
                    kind = ?kind,
                    user_id = user
                        .and_then(|u| Uuid::parse_str(&u.user.id).ok())
                        .map(tracing::field::display),
                    "loading similar-item references failed"
                );
                return Vec::new();
            }
        };

        // C# collects into `resolvedByKey`, a presentation-key-keyed map that
        // keeps the HIGHEST-scoring row per key, and only writes the winners
        // into the exclude sets once the whole batch is resolved. Claiming as
        // rows arrive instead would let an arbitrary DB row order decide which
        // copy of a film represents it. Only rows the user may see take part,
        // so a hidden copy never claims the key of a visible one. (For a
        // user, `visible_rows` has already collapsed copies to their group
        // head, so the choice between copies only arises without one.)
        let mut resolved: Vec<(String, Uuid, f32)> = Vec::new();
        for (item_id, score, position) in matches {
            let Some(entity) = rows.get(&item_id) else {
                continue;
            };
            // C# `GetPresentationUniqueKey()` falls back to the item id, so
            // a keyless row is its own bucket rather than colliding with
            // every other keyless row.
            let key = entity
                .presentation_unique_key
                .as_deref()
                .map_or_else(|| item_id.to_string(), presentation_key);
            if claimed.keys.contains(&key) {
                continue;
            }
            let score = calculate_score(score, provider_order, position);
            match resolved.iter_mut().find(|(seen, ..)| *seen == key) {
                Some(entry) if entry.2 < score => *entry = (key, item_id, score),
                Some(_) => {}
                None => resolved.push((key, item_id, score)),
            }
        }
        let mut out = Vec::with_capacity(resolved.len());
        for (key, item_id, score) in resolved {
            // Each id has exactly one key, so it wins at most one bucket.
            let Some(entity) = rows.remove(&item_id) else {
                continue;
            };
            claimed.ids.insert(item_id);
            claimed.keys.insert(key);
            out.push((entity, score));
        }
        out
    }

    /// One "similar to" category per baseline of a recommendation stream,
    /// skipping the baselines with no similar items — C#
    /// `GetSimilarItemsRecommendationsAsync`, which hands every baseline to the
    /// one `IBatchLocalSimilarItemsProvider`, `MovieSimilarItemsProvider`, and
    /// calls nothing else: no remote provider runs, so a category never fans
    /// out to TMDB, and a liked Live TV programme is weighted like a movie.
    ///
    /// Its `GetBatchSimilarItemsAsync` in one pass for all `seeds`: the scores
    /// ([`SimilarItemsRepository::weighted_scores`]), each baseline's top
    /// `item_limit * 3` by score then `Id`, ONE access/played filter over the
    /// union of those windows, and each category picked from the rows of that
    /// union its own baseline scored (`accessibleItems.Where(x =>
    /// scores.ContainsKey(x.Id))`), best per presentation key. So a baseline
    /// whose own window the filter emptied still fills from a film another
    /// baseline's window brought in. Upstream's 64-baseline cap never binds: a
    /// stream holds at most 14.
    async fn similar_categories(
        &self,
        seeds: Vec<BaseItemEntity>,
        user: &UserAccess,
        recommendation_type: RecommendationType,
        item_limit: i32,
    ) -> Result<Vec<SimilarItemsRecommendation>, ServiceError> {
        let seeds: Vec<(Uuid, BaseItemEntity)> = seeds
            .into_iter()
            .filter_map(|seed| Some((Uuid::parse_str(&seed.id).ok()?, seed)))
            .collect();
        let Some((_, first)) = seeds.first() else {
            return Ok(Vec::new());
        };
        if item_limit <= 0 {
            return Ok(Vec::new());
        }
        let filter = self.local_filter(first, BaseItemKind::Movie).await;
        let candidate_types: Vec<&str> = filter
            .include_item_types
            .iter()
            .copied()
            .filter_map(stored_type_name)
            .collect();
        let seed_ids: Vec<Uuid> = seeds.iter().map(|(id, _)| *id).collect();
        let mut by_seed: HashMap<Uuid, Vec<(Uuid, i64)>> = HashMap::new();
        for (seed, candidate, score) in self
            .repo
            .weighted_scores(&seed_ids, &candidate_types)
            .await?
        {
            by_seed.entry(seed).or_default().push((candidate, score));
        }
        // Each baseline's candidates by score, ties by `Id`, as the
        // single-seed pass orders them; its window is the first `limit * 3`.
        let window = usize::try_from(item_limit.saturating_mul(CANDIDATE_OVERSAMPLE)).unwrap_or(0);
        let mut union: Vec<Uuid> = Vec::new();
        let mut in_union = std::collections::HashSet::new();
        for scored in by_seed.values_mut() {
            scored.sort_unstable_by_key(|&(id, score)| (std::cmp::Reverse(score), id));
            union.extend(
                scored
                    .iter()
                    .take(window)
                    .map(|&(id, _)| id)
                    .filter(|id| in_union.insert(*id)),
            );
        }
        if union.is_empty() {
            return Ok(Vec::new());
        }
        let mut access = score_filter_query(union, &filter, &[]);
        if !user.scope(&mut access) {
            return Ok(Vec::new());
        }
        let rows: HashMap<Uuid, BaseItemEntity> = self
            .items
            .get_item_list(&access)
            .await?
            .into_iter()
            .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
            .collect();

        let item_limit_len = usize::try_from(item_limit).unwrap_or(0);
        let mut out = Vec::new();
        for (seed_id, seed) in seeds {
            let Some(scored) = by_seed.get(&seed_id) else {
                continue;
            };
            // By reference: only the rows a category keeps are cloned.
            let kept = scored
                .iter()
                .filter_map(|(id, score)| Some((rows.get(id)?, *score)))
                .collect();
            // `best_scoring_per_key` kept one row per raw key (C#
            // `DistinctBy(PresentationUniqueKey)`); the claim also leaves out
            // the baseline's own key and a key differing only in case.
            let mut claimed = Seen::new(seed_id, seed.presentation_unique_key.as_deref());
            let items: Vec<BaseItemEntity> = best_scoring_per_key(kept)
                .into_iter()
                .filter(|entity| {
                    Uuid::parse_str(&entity.id).is_ok_and(|id| claimed.claim(id, entity))
                })
                .take(item_limit_len)
                .cloned()
                .collect();
            if items.is_empty() {
                continue;
            }
            out.push(SimilarItemsRecommendation {
                baseline_item_name: seed.name.unwrap_or_default(),
                category_id: seed_id,
                recommendation_type,
                items,
            });
        }
        Ok(out)
    }

    /// The next non-empty person category of `cursor`, querying only as many
    /// names as it takes to find one.
    ///
    /// Port of C# `GetPersonRecommendations`, a `yield return` iterator the
    /// round-robin pulls with `MoveNext`: a person's movies are queried only
    /// when the round-robin needs another category of this type. A category is
    /// the person's unplayed movies (`Person = name`, `IsMovie`,
    /// `IsPlayed = false`, directors restricted to the `Director` credit type).
    /// Each query asks for `item_limit + 2` grouped by metadata key, and the
    /// repository adds 4 more rows (`PrepareFilterQuery`). The category then
    /// drops later movies sharing an IMDb id and keeps `item_limit`. The
    /// category id is `md5(name)`, as C#'s `name.GetMD5()`.
    async fn next_person_category(
        &self,
        cursor: &mut PersonCursor<'_>,
        person_query: &PersonQuery<'_>,
    ) -> Result<Option<SimilarItemsRecommendation>, ServiceError> {
        let PersonQuery {
            item_limit,
            user,
            movie_kinds,
        } = *person_query;
        let person_types =
            if cursor.recommendation_type == RecommendationType::HasDirectorFromRecentlyPlayed {
                vec!["Director".to_owned()]
            } else {
                Vec::new()
            };
        while let Some(name) = cursor.names.get(cursor.next) {
            cursor.next += 1;
            let mut query = InternalItemsQuery {
                include_item_types: movie_kinds.to_vec(),
                is_movie: Some(true),
                recursive: true,
                person: Some(name.clone()),
                person_types: person_types.clone(),
                is_played: Some(false),
                limit: Some(item_limit.saturating_add(2)),
                enable_group_by_metadata_key: true,
                ..Default::default()
            };
            query.set_user(Arc::clone(user));
            let items = self.items.get_item_list(&query).await?;
            let ids: Vec<Uuid> = items
                .iter()
                .filter_map(|i| Uuid::parse_str(&i.id).ok())
                .collect();
            let imdb = self.repo.imdb_ids_of(&ids).await?;
            let mut seen = std::collections::HashSet::new();
            let items: Vec<_> = items
                .into_iter()
                .filter(|i| {
                    // `?? Guid.NewGuid()`: an item with no IMDb id is never a
                    // duplicate.
                    Uuid::parse_str(&i.id)
                        .ok()
                        .and_then(|id| imdb.get(&id))
                        .is_none_or(|key| seen.insert(key.clone()))
                })
                .take(usize::try_from(item_limit.max(0)).unwrap_or(0))
                .collect();
            if !items.is_empty() {
                return Ok(Some(SimilarItemsRecommendation {
                    baseline_item_name: name.clone(),
                    category_id: ferrofin_common::extensions::get_md5(name),
                    recommendation_type: cursor.recommendation_type,
                    items,
                }));
            }
        }
        Ok(None)
    }

    /// Merges the four recommendation streams by round-robin — recently-played
    /// and liked are visited twice per pass so they carry double weight (C#'s
    /// duplicated enumerators) — up to `cat_limit`, then orders the result by
    /// recommendation type. The director and actor streams are pulled lazily,
    /// as C#'s `MoveNext` does.
    async fn round_robin_categories(
        &self,
        similar: [Vec<SimilarItemsRecommendation>; 2],
        people: [&mut PersonCursor<'_>; 2],
        cat_limit: usize,
        person_query: &PersonQuery<'_>,
    ) -> Result<Vec<SimilarItemsRecommendation>, ServiceError> {
        let [played, liked] = similar;
        let mut similar = [played.into_iter(), liked.into_iter()];
        let [directors, actors] = people;
        let visit_order = [0usize, 0, 1, 1, 2, 3];
        let mut out: Vec<SimilarItemsRecommendation> = Vec::with_capacity(cat_limit);
        'fill: loop {
            let mut advanced = false;
            for &stream in &visit_order {
                if out.len() >= cat_limit {
                    break 'fill;
                }
                let next = match stream {
                    0 | 1 => similar[stream].next(),
                    2 => self.next_person_category(directors, person_query).await?,
                    _ => self.next_person_category(actors, person_query).await?,
                };
                if let Some(category) = next {
                    out.push(category);
                    advanced = true;
                }
            }
            if !advanced {
                break;
            }
        }
        out.sort_by_key(|c| c.recommendation_type as i32);
        Ok(out)
    }
}

/// A position in the names a person category stream draws from: the names
/// before `next` have been queried.
struct PersonCursor<'a> {
    names: &'a [String],
    next: usize,
    recommendation_type: RecommendationType,
}

/// What every person-category query of one recommendations request shares.
#[derive(Clone, Copy)]
struct PersonQuery<'a> {
    item_limit: i32,
    user: &'a Arc<UserEntity>,
    movie_kinds: &'a [BaseItemKind],
}

impl<'a> PersonCursor<'a> {
    fn new(names: &'a [String], recommendation_type: RecommendationType) -> Self {
        Self {
            names,
            next: 0,
            recommendation_type,
        }
    }
}

#[async_trait]
impl SimilarItemsManager for FerrofinSimilarItemsManager {
    async fn get_similar_items(
        &self,
        item_id: Uuid,
        exclude_artist_ids: &[Uuid],
        user_id: Option<Uuid>,
        _dto_options: &DtoOptions,
        limit: Option<i32>,
    ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
        // C# `LibraryController.GetSimilarItems`: a seed that does not resolve
        // is a `404`, not an empty page — so the miss stays distinguishable
        // from the short-circuit below.
        let Some(seed) = self.items.retrieve_item(item_id).await? else {
            return Ok(None);
        };
        let kind = kind_of(&seed);
        // C# `LibraryController.GetSimilarItems`: an `Episode`, or an
        // `IItemByName` other than a `MusicArtist`, answers with an empty
        // result before any provider runs.
        if !supports_similarity(kind) {
            return Ok(Some(Vec::new()));
        }
        let wanted = limit.unwrap_or(DEFAULT_SIMILAR_LIMIT);
        // The local scorer is always enabled, but it takes its place in the
        // SAME order list as the remote providers (C# puts local and remote
        // into one `matchingProviders` list and sorts the lot by
        // `SimilarItemProviderOrder`), so a library that ranks TheMovieDb
        // above "Local Genre/Tag" really does get TMDB's results first.
        let SimilarityPlan {
            remote: providers,
            local_order,
        } = self.similarity_plan(&seed, kind).await;
        let remote_count = providers.len();
        let seed_provider_ids = if providers.is_empty() {
            HashMap::new()
        } else {
            // Upstream reads the ids off the loaded item, so it cannot fail
            // here; the remote providers then run without them, which must not
            // be silent.
            self.repo
                .provider_ids(item_id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        item_id = %item_id,
                        error = %error,
                        "reading the seed's provider ids failed; the remote similar items providers run without them"
                    );
                    HashMap::new()
                })
        };

        // Resolved once: every provider's queries share it.
        let access = match user_id {
            Some(user_id) => self.user_access(user_id).await?,
            None => None,
        };
        let local = LocalRequest {
            seed: &seed,
            seed_id: item_id,
            kind,
            exclude_artist_ids,
            user: access.as_ref(),
            wanted,
        };
        let mut claimed = Seen::new(item_id, seed.presentation_unique_key.as_deref());
        let mut scored: Vec<(BaseItemEntity, f32)> = Vec::new();
        let mut ran_local = false;
        let wanted_len = usize::try_from(wanted.max(0)).unwrap_or(0);

        for (index, provider) in providers.into_iter().enumerate() {
            // Run the local scorer once, at its configured position.
            if !ran_local && local_order <= index {
                ran_local = true;
                self.push_local_results(&local, index, &mut claimed, &mut scored)
                    .await;
            }
            if scored.len() >= wanted_len {
                break;
            }
            // This provider's position in the COMBINED list: it shifts down by
            // one only once the local scorer has taken a slot ahead of it.
            let order = index + usize::from(ran_local);
            let query = SimilarItemsQuery {
                user_id,
                limit: Some(wanted - i32::try_from(scored.len()).unwrap_or(0)),
                exclude_item_ids: claimed.ids(),
                exclude_artist_ids: exclude_artist_ids.to_vec(),
            };
            let request = RemoteRequest {
                seed: &seed,
                seed_id: item_id,
                seed_provider_ids: &seed_provider_ids,
                query: &query,
                kind,
                user: access.as_ref(),
            };
            let remaining = wanted - i32::try_from(scored.len()).unwrap_or(0);
            scored.extend(
                self.remote_results(provider.as_ref(), &request, order, remaining, &mut claimed)
                    .await,
            );
        }
        if !ran_local {
            // Local ranked last: its position in the combined list is the
            // number of remote providers ahead of it, which still earns the
            // rank boost C# gives it.
            self.push_local_results(&local, remote_count, &mut claimed, &mut scored)
                .await;
        }

        // Highest score first. The sort is deliberately left STABLE with no
        // tie-break: the score formula clamps to 1.0, so a provider's first few
        // results all tie, and their insertion order is the provider's own
        // ranking. C# relies on the same stability (`OrderByDescending` is a
        // stable sort in .NET) — adding a tie-break here would scramble the
        // most relevant results.
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(usize::try_from(wanted.max(0)).unwrap_or(0));
        Ok(Some(scored.into_iter().map(|(entity, _)| entity).collect()))
    }

    async fn get_movie_recommendations(
        &self,
        user_id: Option<Uuid>,
        parent_id: Uuid,
        category_limit: i32,
        item_limit: i32,
        // Upstream sets it on its item queries, where it only picks the columns
        // the repository loads; rows here are read whole and the caller builds
        // the DTOs with it.
        _dto_options: &DtoOptions,
    ) -> Result<Vec<SimilarItemsRecommendation>, ServiceError> {
        // Recommendations are built from the user's watch state (recently-played +
        // liked movies, and the directors/actors of those). With no user, or an
        // empty history, there is nothing to recommend — matching C#, whose every
        // category query is user-scoped and yields empty without played/liked items.
        let Some(uid) = user_id else {
            return Ok(Vec::new());
        };
        let Some(user) = self.repo.fetch_user(uid).await? else {
            return Ok(Vec::new());
        };
        let user = Arc::new(user);
        let cat_limit = usize::try_from(category_limit.max(0)).unwrap_or(0);
        if cat_limit == 0 {
            return Ok(Vec::new());
        }

        let mut recent_played_q = recently_played_query(parent_id);
        recent_played_q.set_user(Arc::clone(&user));
        let recently_played = self.items.get_item_list(&recent_played_q).await?;

        // Liked/favorited movies (C#: IsFavoriteOrLiked, Limit 10,
        // EnableGroupByMetadataKey, so 4 more, minus the above).
        let played_ids: Vec<Uuid> = recently_played
            .iter()
            .filter_map(|m| Uuid::parse_str(&m.id).ok())
            .collect();
        let movie_kinds = self.movie_candidate_kinds().await;
        let mut liked_q = liked_query(parent_id, movie_kinds.clone(), played_ids.clone());
        liked_q.set_user(Arc::clone(&user));
        let liked = self.items.get_item_list(&liked_q).await?;

        // Directors / actors of the six most-recently-played (C# GetPeopleNames).
        let people_source: Vec<Uuid> = played_ids
            .iter()
            .take(PEOPLE_SOURCE_LIMIT)
            .copied()
            .collect();
        let directors = self
            .repo
            .people_names_of(&people_source, &["Director"])
            .await?;
        let actors = self
            .repo
            .people_names_of(&people_source, &["Actor", "GuestStar"])
            .await?;

        // One category per baseline (empties skipped). Baselines are capped to
        // category_limit — the round-robin can't use more categories than that.
        // Each stream is one batch, and both share the one resolved access.
        let access = self.access_of(Arc::clone(&user)).await?;
        let similar_to_played = self
            .similar_categories(
                recently_played.into_iter().take(cat_limit).collect(),
                &access,
                RecommendationType::SimilarToRecentlyPlayed,
                item_limit,
            )
            .await?;
        let similar_to_liked = self
            .similar_categories(
                liked.into_iter().take(cat_limit).collect(),
                &access,
                RecommendationType::SimilarToLikedItem,
                item_limit,
            )
            .await?;
        let mut directors = PersonCursor::new(
            &directors,
            RecommendationType::HasDirectorFromRecentlyPlayed,
        );
        let mut actors = PersonCursor::new(&actors, RecommendationType::HasActorFromRecentlyPlayed);
        self.round_robin_categories(
            [similar_to_played, similar_to_liked],
            [&mut directors, &mut actors],
            cat_limit,
            &PersonQuery {
                item_limit,
                user: &user,
                movie_kinds: &movie_kinds,
            },
        )
        .await
    }
}

/// The recently-played baseline of `GetMovieRecommendationsAsync`
/// (`SimilarItemsManager.cs:316-325`): played movies, most recently played
/// first and ties shuffled, up to [`RECENTLY_PLAYED_LIMIT`]. It is grouped by
/// metadata key (`EnableGroupByMetadataKey`), so `PrepareFilterQuery` reads 4
/// more.
fn recently_played_query(parent_id: Uuid) -> InternalItemsQuery {
    InternalItemsQuery {
        parent_id,
        include_item_types: vec![BaseItemKind::Movie],
        recursive: true,
        is_played: Some(true),
        limit: Some(RECENTLY_PLAYED_LIMIT),
        order_by: vec![
            (ItemSortBy::DatePlayed, SortOrder::Descending),
            (ItemSortBy::Random, SortOrder::Descending),
        ],
        enable_group_by_metadata_key: true,
        ..Default::default()
    }
}

/// The liked baseline of `GetMovieRecommendationsAsync`
/// (`SimilarItemsManager.cs:335-347`): favourite or liked movies of `kinds`,
/// a random [`LIKED_LIMIT`] of them, without the recently played ones.
/// Grouped by metadata key too, so 4 more are read.
fn liked_query(
    parent_id: Uuid,
    kinds: Vec<BaseItemKind>,
    played_ids: Vec<Uuid>,
) -> InternalItemsQuery {
    InternalItemsQuery {
        parent_id,
        include_item_types: kinds,
        is_movie: Some(true),
        recursive: true,
        is_favorite_or_liked: Some(true),
        limit: Some(LIKED_LIMIT),
        exclude_item_ids: played_ids,
        order_by: vec![(ItemSortBy::Random, SortOrder::Descending)],
        enable_group_by_metadata_key: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use crate::item_repository::FerrofinItemRepository;
    use crate::item_type_lookup::{ItemTypeLookup, stored_type_name};
    use crate::people_repository::FerrofinPeopleRepository;
    use crate::test_support::{
        seed_item_genre, seed_item_value, seed_named_user, seed_user, seed_user_data, test_db,
    };
    use ferrofin_db::Database;
    use ferrofin_db::entities::base_items::PeopleEntity;
    use ferrofin_traits::library::SimilarItemsPage;
    use ferrofin_traits::persistence::{ItemPersistenceService, PeopleRepository};
    use std::time::Duration;

    fn manager(db: &Database) -> FerrofinSimilarItemsManager {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinSimilarItemsManager::new(
            db.clone(),
            Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
        )
    }

    /// Credits `name` (with `person_type`) on `item` through the people
    /// repository — same name ⇒ the same person row across items, so two items
    /// crediting "Chris Director" share a person.
    async fn credit_person(db: &Database, item: Uuid, name: &str, person_type: &str) {
        FerrofinPeopleRepository::new(db.clone())
            .update_people(
                item,
                &[PeopleEntity {
                    id: String::new(),
                    name: name.to_owned(),
                    person_type: Some(person_type.to_owned()),
                    ..PeopleEntity::default()
                }],
            )
            .await
            .expect("credit person");
    }

    /// Seeds a movie (pipe-separated `genres` stored on the row) and attaches
    /// each genre through `ItemValues` (the genre filter the similar-items
    /// query applies reads that join).
    async fn seed_movie(db: &Database, id: Uuid, name: &str, genres: &str) {
        seed_movie_in(db, id, name, genres, None).await;
    }

    /// [`seed_movie`] under a collection folder, so the per-library similarity
    /// provider selection resolves.
    async fn seed_movie_in(
        db: &Database,
        id: Uuid,
        name: &str,
        genres: &str,
        library: Option<Uuid>,
    ) {
        seed_movie_keyed(db, id, name, genres, library, None).await;
    }

    /// `seed_movie_in`, plus the `PresentationUniqueKey` two rows for the same
    /// film share.
    async fn seed_movie_keyed(
        db: &Database,
        id: Uuid,
        name: &str,
        genres: &str,
        library: Option<Uuid>,
        presentation_unique_key: Option<&str>,
    ) {
        let movie = ferrofin_db::entities::base_items::BaseItemEntity {
            // The DB GUID form, as every writer in the crate uses — a display
            // form here only agrees with the rest of the schema for ids that
            // happen to contain no hex letters.
            id: ferrofin_db::store::guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Movie)
                .expect("movie type name")
                .to_owned(),
            name: Some(name.to_owned()),
            genres: Some(genres.to_owned()),
            // The scanner writes this through `guid_to_db`, i.e. the uppercase
            // hyphenated DB form — NOT the lowercase display form. A test that
            // seeds the display form hides any format mismatch in the lookup.
            top_parent_id: library.map(ferrofin_db::store::guid_to_db),
            ..Default::default()
        };
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[movie])
            .await
            .expect("seed movie");
        if let Some(key) = presentation_unique_key {
            // After the save: the writer recomputes the key from the row (C#
            // `MetadataService`), so a shared key has to be stamped on top.
            crate::item_persistence_service::seed_presentation_key(db, id, key).await;
        }
        for genre in genres.split('|').filter(|g| !g.is_empty()) {
            seed_item_genre(db, id, genre).await;
        }
    }

    /// Gives `user` the `EnableAllFolders` permission every Jellyfin-created
    /// user holds by default (`seed_user` writes the bare row only).
    async fn grant_all_folders(db: &Database, user: &UserEntity) {
        crate::user_entity_ext::set_permission(
            db,
            &user.id,
            ferrofin_db::enums::PermissionKind::EnableAllFolders,
            true,
        )
        .await
        .expect("grant EnableAllFolders");
    }

    /// Confines `user` to `folders` (`EnableAllFolders = false`, `EnabledFolders
    /// = folders`) — the dashboard's "Library access" checkboxes.
    async fn restrict_to_folders(db: &Database, user: &UserEntity, folders: &[Uuid]) {
        crate::user_entity_ext::set_permission(
            db,
            &user.id,
            ferrofin_db::enums::PermissionKind::EnableAllFolders,
            false,
        )
        .await
        .expect("revoke EnableAllFolders");
        let ids: Vec<String> = folders.iter().map(ToString::to_string).collect();
        crate::user_entity_ext::set_preference(
            db,
            &user.id,
            ferrofin_db::enums::PreferenceKind::EnabledFolders,
            &ids,
        )
        .await
        .expect("set EnabledFolders");
    }

    /// Seeds a `kind` row named `name` with `genres` attached through
    /// `ItemValues`, for the non-movie providers.
    async fn seed_kind(db: &Database, id: Uuid, kind: BaseItemKind, name: &str, genres: &str) {
        let row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: stored_type_name(kind).expect("type name").to_owned(),
            name: Some(name.to_owned()),
            clean_name: Some(crate::text_util::get_clean_value(name)),
            genres: Some(genres.to_owned()),
            ..Default::default()
        };
        FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[row])
            .await
            .expect("seed item");
        for genre in genres.split('|').filter(|g| !g.is_empty()) {
            seed_item_genre(db, id, genre).await;
        }
    }

    /// Attaches an `AlbumArtist` item value to `item` (what the scanner writes
    /// for an album's artist), appending to its existing values.
    async fn seed_album_artist(db: &Database, item: Uuid, artist: &str) {
        seed_item_value(
            db,
            item,
            ferrofin_db::enums::ItemValueType::AlbumArtist,
            artist,
        )
        .await;
    }

    /// The names of `rows`, in order.
    fn names(rows: &[BaseItemEntity]) -> Vec<String> {
        rows.iter().filter_map(|r| r.name.clone()).collect()
    }

    /// `names`, sorted — for the flat genre/tag providers, whose C# `OrderBy`
    /// is `Random` (see `flat_similar`). Their answer is a SET; asserting a
    /// fixed order there would be asserting a divergence from the C#.
    fn sorted_names(rows: &[BaseItemEntity]) -> Vec<String> {
        let mut out = names(rows);
        out.sort();
        out
    }

    /// A configuration manager with one knob: `EnableExternalContentInSuggestions`.
    struct FakeConfig {
        external: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ServerConfigurationManager for FakeConfig {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("application paths are not read by similar items")
        }
        async fn configuration(
            &self,
        ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
            let mut config = crate::configuration_manager::default_server_configuration();
            config.enable_external_content_in_suggestions =
                self.external.load(std::sync::atomic::Ordering::SeqCst);
            Ok(Arc::new(config))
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

    /// How many references a [`FakeRemote`] page holds: TMDB's page size.
    const FAKE_PAGE_SIZE: usize = 20;

    /// A remote provider serving a fixed reference list in pages of
    /// [`FAKE_PAGE_SIZE`], counting the pages it was asked for.
    struct FakeRemote {
        name: &'static str,
        kind: BaseItemKind,
        references: Vec<SimilarItemReference>,
        cache: Option<Duration>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl RemoteSimilarItemsProvider for FakeRemote {
        fn name(&self) -> &str {
            self.name
        }
        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == self.kind
        }
        async fn cache_duration(&self) -> Option<Duration> {
            self.cache
        }
        async fn similar_items_page(
            &self,
            _seed: &BaseItemEntity,
            _seed_provider_ids: &HashMap<String, String>,
            _query: &SimilarItemsQuery,
            page: i32,
        ) -> SimilarItemsPage {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let start = usize::try_from(page - 1).unwrap_or(0) * FAKE_PAGE_SIZE;
            SimilarItemsPage {
                references: self
                    .references
                    .iter()
                    .skip(start)
                    .take(FAKE_PAGE_SIZE)
                    .cloned()
                    .collect(),
                total_pages: i32::try_from(self.references.len().div_ceil(FAKE_PAGE_SIZE).max(1))
                    .unwrap_or(i32::MAX),
            }
        }
    }

    /// A virtual-folder manager serving one library whose `Movie` type options
    /// list `providers` as its similarity providers.
    struct FakeFolders {
        library_id: Uuid,
        providers: Vec<String>,
    }

    #[async_trait]
    impl ferrofin_traits::library::VirtualFolderManager for FakeFolders {
        async fn get_virtual_folders(
            &self,
        ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
            Ok(vec![ferrofin_model::entities_media::VirtualFolderInfo {
                // The real `VirtualFolderManager` reports the display form
                // (lowercase), while rows store the DB form — the two must
                // still resolve to the same library.
                item_id: Some(self.library_id.to_string()),
                library_options: Some(ferrofin_model::configuration::LibraryOptions {
                    type_options: vec![ferrofin_model::configuration::TypeOptions {
                        type_: Some("Movie".to_owned()),
                        similar_item_providers: self.providers.clone(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }])
        }
        async fn add_virtual_folder(
            &self,
            _name: &str,
            _collection_type: Option<ferrofin_model::entities::CollectionTypeOptions>,
            _options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<Option<uuid::Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn remove_virtual_folder(&self, _name: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn rename_virtual_folder(
            &self,
            _name: &str,
            _new_name: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn add_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn remove_media_path(
            &self,
            _virtual_folder_name: &str,
            _path: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_library_options(
            &self,
            _virtual_folder_name: &str,
            _options: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn physical_library_selection_and_order_change_without_restart() {
        use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo, TypeOptions};
        use ferrofin_model::entities::CollectionTypeOptions;
        use ferrofin_traits::library::VirtualFolderManager;
        let db = test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let folders = Arc::new(
            crate::FerrofinVirtualFolderManager::new(tmp.path().join("config"))
                .with_item_store(Arc::new(FerrofinItemPersistenceService::new(db.clone()))),
        );
        let mut options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            type_options: vec![TypeOptions {
                type_: Some("Movie".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        folders
            .add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();
        // An adopted physical location has an ID distinct from the collection folder.
        let seed = BaseItemEntity {
            type_: stored_type_name(BaseItemKind::Movie).unwrap().into(),
            top_parent_id: Some(Uuid::new_v4().to_string()),
            path: Some(media.join("Alien/Alien.mkv").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let providers: Vec<Arc<dyn RemoteSimilarItemsProvider>> = ["Alpha", "Beta"]
            .into_iter()
            .map(|name| {
                Arc::new(FakeRemote {
                    name,
                    kind: BaseItemKind::Movie,
                    references: Vec::new(),
                    cache: None,
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }) as Arc<dyn RemoteSimilarItemsProvider>
            })
            .collect();
        let manager = manager(&db).with_remote_providers(providers, folders.clone());
        assert!(
            manager
                .similarity_plan(&seed, BaseItemKind::Movie)
                .await
                .remote
                .is_empty()
        );
        options.type_options[0].similar_item_providers = vec!["aLpHa".into(), "bEtA".into()];
        options.type_options[0].similar_item_provider_order = vec![
            "BETA".into(),
            LOCAL_SIMILARITY_PROVIDER.into(),
            "ALPHA".into(),
        ];
        folders
            .update_library_options("Movies", &options)
            .await
            .unwrap();
        let plan = manager.similarity_plan(&seed, BaseItemKind::Movie).await;
        assert_eq!(
            plan.remote
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            ["Beta", "Alpha"]
        );
        assert_eq!(plan.local_order, 1);
        options.type_options[0].similar_item_provider_order.clear();
        folders
            .update_library_options("Movies", &options)
            .await
            .unwrap();
        let plan = manager.similarity_plan(&seed, BaseItemKind::Movie).await;
        assert_eq!(
            plan.remote
                .iter()
                .map(|provider| provider.name())
                .collect::<Vec<_>>(),
            ["Alpha", "Beta"]
        );
        assert_eq!(plan.local_order, 2, "local is unlisted: after both");
        // Naming none of them ties all last: C#'s stable sort keeps local first.
        options.type_options[0].similar_item_provider_order = vec!["Other".into()];
        folders
            .update_library_options("Movies", &options)
            .await
            .unwrap();
        let plan = manager.similarity_plan(&seed, BaseItemKind::Movie).await;
        assert_eq!(plan.local_order, 0);
        options.type_options[0].similar_item_providers.clear();
        folders
            .update_library_options("Movies", &options)
            .await
            .unwrap();
        assert!(
            manager
                .similarity_plan(&seed, BaseItemKind::Movie)
                .await
                .remote
                .is_empty()
        );
    }

    // The C# score formula, verbatim: a provider-supplied score wins, else the
    // position decays it, and an earlier provider gets a small boost.
    #[test]
    fn scores_follow_the_upstream_formula() {
        // Local provider (order 0), first result: 1.0 - 0 + 10*0.005, clamped.
        assert!((calculate_score(None, 0, 0) - 1.0).abs() < f32::EPSILON);
        // Fifth result of provider order 1: 1.0 - 4*0.02 + 9*0.005.
        let expected = 1.0 - 4.0 * 0.02 + 9.0 * 0.005;
        assert!((calculate_score(None, 1, 4) - expected).abs() < 1e-6);
        // A provider-supplied score replaces the position decay.
        let expected = 0.5 + 9.0 * 0.005;
        assert!((calculate_score(Some(0.5), 1, 4) - expected).abs() < 1e-6);
        // Never outside 0..=1.
        assert!((calculate_score(Some(9.0), 0, 0) - 1.0).abs() < f32::EPSILON);
        assert!(calculate_score(Some(0.0), 30, 0).abs() < f32::EPSILON);
    }

    #[tokio::test]
    async fn a_remote_provider_a_library_did_not_tick_never_runs() {
        let db = test_db().await;
        let seed = Uuid::from_u128(0x901);
        seed_movie(&db, seed, "Alien", "SciFi").await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: Vec::new(),
                cache: None,
                calls: Arc::clone(&calls),
            })],
            Arc::new(FakeFolders {
                library_id: Uuid::from_u128(0x9ab_cdd),
                // Saved options that do NOT list the provider.
                providers: vec!["Local Genre/Tag".to_owned()],
            }),
        );
        mgr.get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_ticked_remote_providers_matches_join_the_results() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_cde);
        let seed = Uuid::from_u128(0x911);
        let remote_match = Uuid::from_u128(0x912);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        // No genre overlap, so only the remote provider can surface it.
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "348".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::clone(&calls),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let names: Vec<_> = similar.iter().filter_map(|r| r.name.clone()).collect();
        assert!(
            names.contains(&"Solaris".to_owned()),
            "the remote match resolved into the results: {names:?}"
        );
    }

    /// Remote matches with the same score come by id, whatever order their rows
    /// were stored in.
    #[rstest::rstest]
    #[tokio::test]
    async fn remote_matches_with_one_score_come_by_id(#[values(false, true)] reversed: bool) {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_cde);
        let seed = Uuid::from_u128(0x921);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        let mut matches = [0x922, 0x923, 0x924].map(Uuid::from_u128);
        let references = matches
            .iter()
            .map(|id| SimilarItemReference {
                provider_name: "Tmdb".to_owned(),
                provider_id: id.simple().to_string(),
                score: Some(0.5),
            })
            .collect();
        if reversed {
            matches.reverse();
        }
        for id in matches {
            // No genre overlap, so only the remote provider can surface it.
            seed_movie_in(&db, id, "Solaris", "Drama", Some(library)).await;
            FerrofinItemPersistenceService::new(db.clone())
                .save_provider_id(id, "Tmdb", &id.simple().to_string())
                .await
                .expect("save id");
        }
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references,
                cache: None,
                calls: Arc::default(),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        matches.sort_unstable();
        assert_eq!(
            similar.iter().map(|row| &row.id).collect::<Vec<_>>(),
            matches
                .map(ferrofin_db::store::guid_to_db)
                .iter()
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn a_failing_local_scorer_is_logged_and_the_remote_matches_still_answer() {
        // C# `GetSimilarItemsAsync` runs each provider inside a catch that logs
        // "Similar items provider {ProviderName} failed for item {ItemId}" and
        // goes on, so the request answers the other providers' matches.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_cdf);
        let seed = Uuid::from_u128(0x921);
        let remote_match = Uuid::from_u128(0x922);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");
        crate::similar_items_repository::test_hooks::break_the_score_pass(&db).await;

        // The local scorer ranked last, then first: both call sites.
        for providers in [vec!["TheMovieDb"], vec!["Local Genre/Tag", "TheMovieDb"]] {
            let mgr = manager(&db).with_remote_providers(
                vec![Arc::new(FakeRemote {
                    name: "TheMovieDb",
                    kind: BaseItemKind::Movie,
                    references: vec![SimilarItemReference {
                        provider_name: "Tmdb".to_owned(),
                        provider_id: "348".to_owned(),
                        score: None,
                    }],
                    cache: None,
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                })],
                Arc::new(FakeFolders {
                    library_id: library,
                    providers: providers.iter().map(|&p| p.to_owned()).collect(),
                }),
            );
            let logs = crate::test_support::CapturedLogs::default();
            let similar = {
                let _guard = tracing::subscriber::set_default(
                    tracing_subscriber::fmt()
                        .with_writer(logs.clone())
                        .with_ansi(false)
                        .finish(),
                );
                mgr.get_similar_items(seed, &[], None, &DtoOptions::default(), None)
                    .await
                    .expect("a failing local scorer does not fail the request")
                    .expect("seed resolves")
            };
            assert_eq!(names(&similar), ["Solaris"], "{providers:?}");
            let text = logs.text();
            let warned = text
                .lines()
                .filter(|line| line.contains("similar items provider failed"))
                .collect::<Vec<_>>();
            assert_eq!(warned.len(), 1, "logged once: {providers:?}: {text}");
            assert!(
                warned[0].contains("WARN")
                    && warned[0].contains(r#"provider="Local Genre/Tag""#)
                    && warned[0].contains(&format!("item_id={seed}")),
                "{providers:?}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn external_content_switch_keeps_the_selected_remote_provider_running() {
        let db = test_db().await;
        let library = Uuid::from_u128(0xD049);
        let seed = Uuid::from_u128(0xD04A);
        let candidate = Uuid::from_u128(0xD04B);
        seed_movie_in(&db, seed, "Seed", "SciFi", Some(library)).await;
        seed_movie_in(&db, candidate, "Remote Match", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(candidate, "Tmdb", "348")
            .await
            .unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let config = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let mgr = manager(&db)
            .with_configuration(config.clone())
            .with_remote_providers(
                vec![Arc::new(FakeRemote {
                    name: "TheMovieDb",
                    kind: BaseItemKind::Movie,
                    references: vec![SimilarItemReference {
                        provider_name: "Tmdb".into(),
                        provider_id: "348".into(),
                        score: None,
                    }],
                    cache: None,
                    calls: calls.clone(),
                })],
                Arc::new(FakeFolders {
                    library_id: library,
                    providers: vec!["TheMovieDb".into()],
                }),
            );
        for (index, enabled) in [false, true, false].into_iter().enumerate() {
            config
                .external
                .store(enabled, std::sync::atomic::Ordering::SeqCst);
            let rows = mgr
                .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sorted_names(&rows), ["Remote Match"]);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), index + 1);
        }
    }

    /// `n` TMDB references, ids `1..=n`, in TMDB's order.
    fn tmdb_references(n: usize) -> Vec<SimilarItemReference> {
        (1..=n)
            .map(|id| SimilarItemReference {
                provider_name: "Tmdb".to_owned(),
                provider_id: id.to_string(),
                score: None,
            })
            .collect()
    }

    /// jellyfin/jellyfin#15970: the manager resolves the remote references in
    /// batches of 20 and stops paging the provider once enough library items
    /// have resolved, instead of walking every page TMDB reports first.
    #[tokio::test]
    async fn remote_paging_stops_once_enough_library_items_resolve() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_d01);
        let seed = Uuid::from_u128(0x9d0);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        // Twenty-five library films TMDB lists first, with no genre overlap:
        // only the remote provider can surface them.
        for n in 1..=25_u128 {
            let id = Uuid::from_u128(0x9d0_000 + n);
            seed_movie_in(&db, id, &format!("Film {n}"), "Drama", Some(library)).await;
            FerrofinItemPersistenceService::new(db.clone())
                .save_provider_id(id, "Tmdb", &n.to_string())
                .await
                .expect("save id");
        }
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                // A hundred pages, as a popular seed's list runs to.
                references: tmdb_references(100 * FAKE_PAGE_SIZE),
                cache: None,
                calls: Arc::clone(&pages),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(10))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(similar.len(), 10);
        assert_eq!(
            pages.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the first batch resolved more than the ten wanted, so no second page"
        );
    }

    /// A provider whose pages are not batch-sized: TMDB's twenty, but this
    /// one's seven, counting the pages it was asked for.
    struct SevenPerPage {
        references: Vec<SimilarItemReference>,
        pages: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl RemoteSimilarItemsProvider for SevenPerPage {
        #[allow(clippy::unnecessary_literal_bound)]
        fn name(&self) -> &str {
            "TheMovieDb"
        }
        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == BaseItemKind::Movie
        }
        async fn similar_items_page(
            &self,
            _seed: &BaseItemEntity,
            _seed_provider_ids: &HashMap<String, String>,
            _query: &SimilarItemsQuery,
            page: i32,
        ) -> SimilarItemsPage {
            self.pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let start = usize::try_from(page - 1).unwrap_or(0) * 7;
            SimilarItemsPage {
                references: self
                    .references
                    .iter()
                    .skip(start)
                    .take(7)
                    .cloned()
                    .collect(),
                total_pages: i32::try_from(self.references.len().div_ceil(7)).unwrap_or(i32::MAX),
            }
        }
    }

    /// A batch is twenty references, whatever the pages hold: the first spans
    /// three pages, and the last, partial one is resolved once the provider
    /// runs out, so every resolvable reference lands.
    #[tokio::test]
    async fn remote_batches_span_pages_and_the_last_partial_batch_resolves() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_d03);
        let seed = Uuid::from_u128(0x9f0);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        for n in 1..=30_u128 {
            let id = Uuid::from_u128(0x9f0_000 + n);
            seed_movie_in(&db, id, &format!("Film {n}"), "Drama", Some(library)).await;
            FerrofinItemPersistenceService::new(db.clone())
                .save_provider_id(id, "Tmdb", &n.to_string())
                .await
                .expect("save id");
        }
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(SevenPerPage {
                references: tmdb_references(30),
                pages: Arc::clone(&pages),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(40))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(similar.len(), 30, "the last ten resolve too");
        assert_eq!(pages.load(std::sync::atomic::Ordering::SeqCst), 5);
    }

    /// jellyfin/jellyfin#17590: on a library that never resolves enough, the
    /// walk still stops after 500 collected references, and only those are
    /// cached.
    #[tokio::test]
    async fn remote_paging_stops_after_500_references() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_d02);
        let seed = Uuid::from_u128(0x9e0);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        let cache = tempfile::tempdir().expect("cache dir");
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db)
            .with_cache_dir(cache.path().to_path_buf())
            .with_remote_providers(
                vec![Arc::new(FakeRemote {
                    name: "TheMovieDb",
                    kind: BaseItemKind::Movie,
                    // A thousand pages, none of whose titles the library holds.
                    references: tmdb_references(1000 * FAKE_PAGE_SIZE),
                    cache: Some(Duration::from_secs(3600)),
                    calls: Arc::clone(&pages),
                })],
                Arc::new(FakeFolders {
                    library_id: library,
                    providers: vec!["TheMovieDb".to_owned()],
                }),
            );
        mgr.get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            pages.load(std::sync::atomic::Ordering::SeqCst),
            500 / FAKE_PAGE_SIZE
        );
        let seed_row = mgr
            .items
            .retrieve_item(seed)
            .await
            .expect("seed")
            .expect("seed row");
        let cached = read_reference_cache(
            &mgr.cache_path("TheMovieDb", &seed_row).expect("cache path"),
            "TheMovieDb",
            seed,
        )
        .await
        .expect("cached references");
        assert_eq!(cached, tmdb_references(500));
    }

    #[tokio::test]
    async fn the_cache_path_matches_jellyfins_layout() {
        // `{cache}/{provider}-similar-{type}/{itemId:N}.json`, all lowercased —
        // a shared cache directory has to stay valid for both servers.
        let db = test_db().await;
        let id = Uuid::from_u128(0x930);
        let mgr = manager(&db).with_cache_dir(PathBuf::from("/cache"));
        let seed = ferrofin_db::entities::base_items::BaseItemEntity {
            id: id.to_string(),
            type_: stored_type_name(BaseItemKind::Movie)
                .expect("movie type name")
                .to_owned(),
            ..Default::default()
        };
        assert_eq!(
            mgr.cache_path("TheMovieDb", &seed),
            Some(PathBuf::from(format!(
                "/cache/themoviedb-similar-movie/{}.json",
                id.simple()
            )))
        );
        // A plugin's name, which may be anything, stays one folder in there.
        assert_eq!(
            mgr.cache_path("../../Etc", &seed),
            Some(PathBuf::from(format!(
                "/cache/.. .. etc-similar-movie/{}.json",
                id.simple()
            )))
        );
    }

    /// A remote provider of a disabled plugin.
    struct SwitchedOff;

    #[async_trait]
    impl RemoteSimilarItemsProvider for SwitchedOff {
        #[allow(clippy::unnecessary_literal_bound)]
        fn name(&self) -> &str {
            "Off"
        }
        fn supports(&self, _item_kind: BaseItemKind) -> bool {
            true
        }
        async fn is_enabled(&self) -> bool {
            false
        }
        async fn similar_items_page(
            &self,
            _seed: &BaseItemEntity,
            _seed_provider_ids: &HashMap<String, String>,
            _query: &SimilarItemsQuery,
            _page: i32,
        ) -> SimilarItemsPage {
            panic!("a disabled provider was asked")
        }
    }

    /// Upstream never loads a disabled plugin's provider, so what is cached of
    /// it is not used either: the plan leaves it out.
    #[tokio::test]
    async fn a_ticked_provider_that_is_disabled_is_not_planned() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_cea);
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(SwitchedOff)],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["Off".to_owned(), "Local Genre/Tag".to_owned()],
            }),
        );
        let seed = BaseItemEntity {
            type_: stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
            top_parent_id: Some(ferrofin_db::store::guid_to_db(library)),
            ..Default::default()
        };
        let plan = mgr.similarity_plan(&seed, BaseItemKind::Movie).await;
        assert!(plan.remote.is_empty());
        assert_eq!(plan.local_order, 0);
    }

    #[tokio::test]
    async fn the_library_order_can_rank_a_remote_provider_above_the_local_scorer() {
        // A library that lists TheMovieDb before "Local Genre/Tag" must get
        // TMDB's match first, even though the local scorer also has results.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_ce0);
        let seed = Uuid::from_u128(0x941);
        let local_match = Uuid::from_u128(0x942);
        let remote_match = Uuid::from_u128(0x943);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, local_match, "Aliens", "SciFi", Some(library)).await;
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");

        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "348".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned(), "Local Genre/Tag".to_owned()],
            }),
        );
        let names: Vec<_> = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(
            names,
            ["Solaris"],
            "the remote provider was ranked first, so its match wins the single slot"
        );
    }

    #[tokio::test]
    async fn an_order_naming_an_absent_provider_still_ranks_the_local_scorer_first() {
        // C# sorts local and remote providers as one list by their rank in the
        // configured order. A name no compiled provider answers to (a plugin
        // an adopted library listed) holds rank 0 here, so "Local Genre/Tag"
        // (rank 1) still runs before TheMovieDb (rank 2).
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_ce6);
        let seed = Uuid::from_u128(0x9ab_ce7);
        let local_match = Uuid::from_u128(0x9ab_ce8);
        let remote_match = Uuid::from_u128(0x9ab_ce9);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, local_match, "Aliens", "SciFi", Some(library)).await;
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");

        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "348".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec![
                    "Some Plugin".to_owned(),
                    "Local Genre/Tag".to_owned(),
                    "TheMovieDb".to_owned(),
                ],
            }),
        );
        let names: Vec<_> = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(
            names,
            ["Aliens"],
            "the local scorer ranks before TheMovieDb"
        );
    }

    #[tokio::test]
    async fn the_best_scoring_copy_represents_a_remote_match() {
        // C# `ResolveRemoteReferences` buckets the batch by PresentationUniqueKey
        // and keeps the HIGHEST-scoring row per bucket, writing the winners into
        // the exclude sets only once the whole batch is resolved. Keeping
        // whichever row the DB happened to return first would make the answer
        // depend on row order.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_da1);
        let seed = Uuid::from_u128(0x9ab_da2);
        let hd = Uuid::from_u128(0x9ab_da3);
        let uhd = Uuid::from_u128(0x9ab_da4);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_keyed(&db, hd, "Aliens HD", "Drama", Some(library), Some("aliens")).await;
        seed_movie_keyed(
            &db,
            uhd,
            "Aliens UHD",
            "Drama",
            Some(library),
            Some("aliens"),
        )
        .await;
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        persistence
            .save_provider_id(hd, "Tmdb", "679-hd")
            .await
            .expect("save hd id");
        persistence
            .save_provider_id(uhd, "Tmdb", "679-uhd")
            .await
            .expect("save uhd id");

        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![
                    // The lower-scoring copy is listed FIRST, so first-wins and
                    // best-wins give different answers.
                    SimilarItemReference {
                        provider_name: "Tmdb".to_owned(),
                        provider_id: "679-hd".to_owned(),
                        score: Some(0.2),
                    },
                    SimilarItemReference {
                        provider_name: "Tmdb".to_owned(),
                        provider_id: "679-uhd".to_owned(),
                        score: Some(0.9),
                    },
                ],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let names: Vec<_> = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(10))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(names, ["Aliens UHD"], "the higher-scoring copy must win");
    }

    #[tokio::test]
    async fn remote_matches_in_a_library_the_user_cannot_access_are_dropped() {
        // C# `ResolveRemoteReferences` loads the matches through
        // `InternalItemsQuery(user)`, so a remote reference never surfaces a
        // row the user's library access hides — and a hidden copy of a film
        // must not claim the presentation key of the copy the user can see.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x9ac_001)).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let mine = Uuid::from_u128(0x9ac_0a1);
        let theirs = Uuid::from_u128(0x9ac_0a2);
        restrict_to_folders(&db, &user, &[mine]).await;
        let seed = Uuid::from_u128(0x9ac_002);
        let visible = Uuid::from_u128(0x9ac_003);
        let hidden_copy = Uuid::from_u128(0x9ac_004);
        let hidden = Uuid::from_u128(0x9ac_005);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(mine)).await;
        seed_movie_keyed(
            &db,
            visible,
            "Aliens HD",
            "Drama",
            Some(mine),
            Some("aliens"),
        )
        .await;
        seed_movie_keyed(
            &db,
            hidden_copy,
            "Aliens UHD",
            "Drama",
            Some(theirs),
            Some("aliens"),
        )
        .await;
        seed_movie_in(&db, hidden, "Solaris", "Drama", Some(theirs)).await;
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        for (id, tmdb) in [
            (visible, "679-hd"),
            (hidden_copy, "679-uhd"),
            (hidden, "348"),
        ] {
            persistence
                .save_provider_id(id, "Tmdb", tmdb)
                .await
                .expect("save id");
        }
        let reference = |id: &str, score| SimilarItemReference {
            provider_name: "Tmdb".to_owned(),
            provider_id: id.to_owned(),
            score: Some(score),
        };
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![
                    reference("348", 0.95),
                    reference("679-hd", 0.2),
                    reference("679-uhd", 0.9),
                ],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: mine,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );

        let for_user = mgr
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), Some(10))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&for_user), vec!["Aliens HD".to_owned()]);

        let admin = seed_named_user(&db, Uuid::from_u128(0x9ac_006), "admin").await;
        grant_all_folders(&db, &admin).await;
        let for_admin = mgr
            .get_similar_items(
                seed,
                &[],
                Uuid::parse_str(&admin.id).ok(),
                &DtoOptions::default(),
                Some(10),
            )
            .await
            .expect("similar")
            .expect("seed resolves");
        // A user-scoped query groups by presentation key (C#
        // `EnableGroupByPresentationUniqueKey`), so the two copies of "Aliens"
        // arrive as one row — the group head, not the better-scored copy.
        let names = names(&for_admin);
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(names[0], "Solaris");
        assert!(names[1].starts_with("Aliens "), "{names:?}");
    }

    #[tokio::test]
    async fn two_rows_for_the_same_film_are_returned_once() {
        // C# admits a result only when it is new to BOTH `excludeIds` and
        // `excludeKeys`. A 4K and a 1080p copy of the same film share a
        // PresentationUniqueKey, so only one of them may appear.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x9ab_cf1);
        let hd = Uuid::from_u128(0x9ab_cf2);
        let uhd = Uuid::from_u128(0x9ab_cf3);
        seed_movie_in(&db, seed, "Alien", "SciFi", None).await;
        seed_movie_keyed(&db, hd, "Aliens", "SciFi", None, Some("aliens-1986")).await;
        seed_movie_keyed(&db, uhd, "Aliens", "SciFi", None, Some("ALIENS-1986")).await;
        let names: Vec<_> = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(10))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(
            names,
            ["Aliens"],
            "the duplicate row must be dropped, case-insensitively"
        );
    }

    #[tokio::test]
    async fn the_best_scoring_row_represents_its_presentation_key() {
        // C# `GetBatchSimilarItemsAsync` filters its candidates through
        // `TranslateQuery` alone (no `ApplyGroupingFilter`), then orders them by
        // score and keeps the first row per raw `PresentationUniqueKey`
        // (`DistinctBy`), every keyless row sharing the one `null` key. So each
        // key is represented by its best-scoring row, not by its primary or
        // lowest-id one, and only the best-scoring keyless row survives.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE00)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let seed = Uuid::from_u128(0xE01);
        let copy_sd = Uuid::from_u128(0xE02);
        let copy_uhd = Uuid::from_u128(0xE03);
        let keyless_sd = Uuid::from_u128(0xE04);
        let keyless_uhd = Uuid::from_u128(0xE05);
        seed_movie(&db, seed, "Seed", "SciFi|Drama").await;
        credit_person(&db, seed, "Dee Director", "Director").await;
        // Scores: Film 4K 70 (two genres and the director), Keyless 4K 20, and
        // 10 for the two lower-id rows, which the old grouping kept instead.
        seed_movie(&db, copy_sd, "Film SD", "SciFi").await;
        seed_movie(&db, copy_uhd, "Film 4K", "SciFi|Drama").await;
        credit_person(&db, copy_uhd, "Dee Director", "Director").await;
        seed_movie(&db, keyless_sd, "Keyless SD", "SciFi").await;
        seed_movie(&db, keyless_uhd, "Keyless 4K", "SciFi|Drama").await;
        // The recently-played lookup below is confined to the user's libraries.
        // That save writes the keys back, so they are stamped after it.
        crate::test_support::seed_library_over(
            &db,
            &[seed, copy_sd, copy_uhd, keyless_sd, keyless_uhd],
        )
        .await;
        for id in [copy_sd, copy_uhd] {
            crate::item_persistence_service::seed_presentation_key(&db, id, "film-x").await;
        }
        for id in [keyless_sd, keyless_uhd] {
            crate::similar_items_repository::test_hooks::clear_presentation_key(&db, id).await;
        }

        let rows = manager(&db)
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), ["Film 4K", "Keyless 4K"]);

        // A "similar to recently played" category scores through the same
        // provider, so it picks the same rows.
        seed_user_data(&db, user_id, seed, true, None).await;
        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 8, &DtoOptions::default())
            .await
            .expect("recommendations");
        let played = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::SimilarToRecentlyPlayed)
            .expect("a recently-played category");
        assert_eq!(names(&played.items), ["Film 4K", "Keyless 4K"]);
    }

    #[tokio::test]
    async fn the_score_filter_query_seeks_its_candidates_by_id_ungrouped() {
        // The phase-2 filter query a user's movie seed runs. Ungrouped, it
        // reads each scored id through the `BaseItems` primary key and builds
        // no GROUP BY over presentation keys.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE20)).await;
        grant_all_folders(&db, &user).await;
        let mgr = manager(&db);
        let filter = mgr
            .local_filter(&BaseItemEntity::default(), BaseItemKind::Movie)
            .await;
        let access = mgr.access_of(Arc::new(user)).await.expect("access");
        let mut query = score_filter_query(
            vec![Uuid::from_u128(0xE21), Uuid::from_u128(0xE22)],
            &filter,
            &[],
        );
        assert!(access.scope(&mut query));
        let plan = crate::latest_tv_repository::explain(
            &db,
            crate::translate_query::build_query(
                &query,
                crate::translate_query::QueryShape::IdsOnly,
            ),
        )
        .await;
        assert!(
            plan.contains("SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"),
            "{plan}"
        );
        assert!(!plan.contains("GROUP BY"), "{plan}");
        assert!(!plan.contains("SCAN"), "{plan}");
        // Its unplayed filter tests each leaf candidate with a seek of its
        // own. The list form has no such line: its probes of the same index
        // read `SEARCH ud EXISTS` (SQLite 3.54's wording, which this rests on;
        // `an_id_list_tests_the_played_state_row_by_row` fails if it moves).
        assert!(
            plan.contains(
                "SEARCH ud USING COVERING INDEX IX_UserData_UserId_Played_ItemId \
                 (UserId=? AND Played=? AND ItemId=?)"
            ),
            "{plan}"
        );
    }

    #[test]
    fn phase_three_keys_on_the_raw_presentation_key() {
        // `DistinctBy(x => x.PresentationUniqueKey)` compares the stored string:
        // `null` and `""` are two keys, and so are keys differing only in case
        // (the manager's claim folds case afterwards).
        let row = |id: u128, key: Option<&str>| {
            (
                BaseItemEntity {
                    id: ferrofin_db::store::guid_to_db(Uuid::from_u128(id)),
                    presentation_unique_key: key.map(str::to_owned),
                    ..BaseItemEntity::default()
                },
                10,
            )
        };
        let scored = vec![
            row(1, None),
            row(2, Some("")),
            row(3, Some("film")),
            row(4, Some("FILM")),
            row(5, None),
            row(6, Some("film")),
        ];
        let kept: Vec<_> = best_scoring_per_key(scored)
            .into_iter()
            .map(|row| row.id)
            .collect();
        let expected: Vec<_> = [1, 2, 3, 4]
            .into_iter()
            .map(|id| ferrofin_db::store::guid_to_db(Uuid::from_u128(id)))
            .collect();
        assert_eq!(kept, expected);
    }

    #[tokio::test]
    async fn a_primary_represents_its_key_on_a_tied_score() {
        // C# phase 3: `OrderByDescending(score).ThenBy(x =>
        // x.PrimaryVersionId.HasValue)` before `DistinctBy`, so of two
        // versions that score the same the primary represents the film, even
        // when the alternate (in another library, so not hidden) has the lower id.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE10)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let seed = Uuid::from_u128(0xE11);
        let alternate = Uuid::from_u128(0xE12);
        let primary = Uuid::from_u128(0xE13);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        seed_movie_in(
            &db,
            alternate,
            "Alternate Cut",
            "SciFi",
            Some(Uuid::from_u128(0xE1A)),
        )
        .await;
        seed_movie_in(
            &db,
            primary,
            "Primary Cut",
            "SciFi",
            Some(Uuid::from_u128(0xE1B)),
        )
        .await;
        crate::test_support::link_alternate_version(&db, alternate, primary).await;
        for id in [alternate, primary] {
            crate::item_persistence_service::seed_presentation_key(&db, id, "film-y").await;
        }

        let rows = manager(&db)
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), ["Primary Cut"]);
    }

    #[tokio::test]
    async fn a_version_hidden_behind_its_primary_is_never_scored() {
        // C# `ComputeBatchScoresAsync` leaves `hiddenVersionIds` (a version
        // whose primary is in the same library) out of every candidate row,
        // so they take no place in the `limit * 3` window. Here three such
        // versions tie with their primary and sort first by id: scored, they
        // filled a one-item request's window of three and the access filter
        // then dropped all of them.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE3F)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let seed = Uuid::from_u128(0xE30);
        let versions = [0xE31, 0xE32, 0xE33].map(Uuid::from_u128);
        let primary = Uuid::from_u128(0xE34);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        for id in versions {
            seed_movie(&db, id, "Version", "SciFi").await;
        }
        seed_movie(&db, primary, "Primary", "SciFi").await;
        crate::test_support::seed_library_over(
            &db,
            &[seed, primary, versions[0], versions[1], versions[2]],
        )
        .await;
        for id in versions {
            crate::test_support::link_alternate_version(&db, id, primary).await;
        }

        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), ["Primary"]);

        // The batched score pass behind the recommendations scores the same way.
        seed_user_data(&db, user_id, seed, true, None).await;
        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        let played = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::SimilarToRecentlyPlayed)
            .map(|r| names(&r.items));
        assert_eq!(played, Some(vec!["Primary".to_owned()]));

        // Through the people too, and only behind a primary in the same
        // library: a version in another library is an item of its own there,
        // so it is scored, and here it outscores the primary.
        let (elsewhere, other_library) = (Uuid::from_u128(0xE35), Uuid::from_u128(0xE3A));
        crate::test_support::seed_named_item(
            &db,
            other_library,
            BaseItemKind::CollectionFolder,
            "Other",
        )
        .await;
        seed_movie_in(&db, elsewhere, "Elsewhere", "SciFi", Some(other_library)).await;
        crate::test_support::link_alternate_version(&db, elsewhere, primary).await;
        for id in [seed, versions[0], versions[1], versions[2], elsewhere] {
            credit_person(&db, id, "Dee Director", "Director").await;
        }
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), ["Elsewhere"]);
        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        let played = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::SimilarToRecentlyPlayed)
            .map(|r| names(&r.items));
        assert_eq!(played, Some(vec!["Elsewhere".to_owned()]));
    }

    #[test]
    fn an_unlisted_provider_sorts_last_not_first() {
        // C# `GetConfiguredSimilarProviderOrder` returns int.MaxValue for a
        // provider missing from a NON-EMPTY order list. Returning 0 there put
        // the local scorer ahead of the very provider the admin listed.
        let configured = ["TheMovieDb".to_owned()];
        assert_eq!(super::provider_rank(&configured, "TheMovieDb"), 0);
        assert_eq!(
            super::provider_rank(&configured, super::LOCAL_SIMILARITY_PROVIDER),
            usize::MAX
        );
        // No configuration at all leaves everything first.
        assert_eq!(
            super::provider_rank(&[], super::LOCAL_SIMILARITY_PROVIDER),
            0
        );
    }

    #[tokio::test]
    async fn unticking_the_local_box_lets_the_remote_provider_run() {
        // The admin listed only TheMovieDb, i.e. unticked "Local Genre/Tag".
        // The local scorer must not run first and eat the whole limit.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_ce2);
        let seed = Uuid::from_u128(0x9ab_ce3);
        let local_match = Uuid::from_u128(0x9ab_ce4);
        let remote_match = Uuid::from_u128(0x9ab_ce5);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, local_match, "Aliens", "SciFi", Some(library)).await;
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "348".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::clone(&calls),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let names: Vec<_> = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(names, ["Solaris"]);
    }

    #[tokio::test]
    async fn recommendations_never_reach_a_remote_provider() {
        // C# builds recommendation categories from the local batch provider
        // alone; fanning out to TMDB once per baseline would be a new network
        // cost on an endpoint that has none today.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_ce6);
        let user = Uuid::from_u128(0x9ab_ce7);
        let seed = Uuid::from_u128(0x9ab_ce8);
        let other = Uuid::from_u128(0x9ab_ce9);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, other, "Aliens", "SciFi", Some(library)).await;
        seed_user(&db, user).await;
        seed_user_data(&db, user, seed, true, Some(chrono::Utc::now())).await;

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: Vec::new(),
                cache: None,
                calls: Arc::clone(&calls),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        mgr.get_movie_recommendations(Some(user), Uuid::nil(), 5, 5, &DtoOptions::default())
            .await
            .expect("recommendations");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no remote provider may be consulted for recommendations"
        );
    }

    #[tokio::test]
    async fn the_local_scorer_still_wins_when_it_is_ranked_first() {
        // The mirror of the test above: same data, opposite order.
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_ce1);
        let seed = Uuid::from_u128(0x951);
        let local_match = Uuid::from_u128(0x952);
        let remote_match = Uuid::from_u128(0x953);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        seed_movie_in(&db, local_match, "Aliens", "SciFi", Some(library)).await;
        seed_movie_in(&db, remote_match, "Solaris", "Drama", Some(library)).await;
        FerrofinItemPersistenceService::new(db.clone())
            .save_provider_id(remote_match, "Tmdb", "348")
            .await
            .expect("save id");

        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "348".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["Local Genre/Tag".to_owned(), "TheMovieDb".to_owned()],
            }),
        );
        let names: Vec<_> = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(1))
            .await
            .expect("similar")
            .expect("seed resolves")
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        assert_eq!(names, ["Aliens"]);
    }

    #[tokio::test]
    async fn a_reference_that_matches_no_library_item_is_dropped() {
        let db = test_db().await;
        let library = Uuid::from_u128(0x9ab_cdf);
        let seed = Uuid::from_u128(0x921);
        seed_movie_in(&db, seed, "Alien", "SciFi", Some(library)).await;
        let mgr = manager(&db).with_remote_providers(
            vec![Arc::new(FakeRemote {
                name: "TheMovieDb",
                kind: BaseItemKind::Movie,
                references: vec![SimilarItemReference {
                    provider_name: "Tmdb".to_owned(),
                    provider_id: "does-not-exist".to_owned(),
                    score: None,
                }],
                cache: None,
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            })],
            Arc::new(FakeFolders {
                library_id: library,
                providers: vec!["TheMovieDb".to_owned()],
            }),
        );
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert!(similar.is_empty(), "{similar:?}");
    }

    #[tokio::test]
    async fn cached_references_are_reused_and_expire() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("themoviedb-similar-movie").join("x.json");
        let references = vec![SimilarItemReference {
            provider_name: "Tmdb".to_owned(),
            provider_id: "348".to_owned(),
            score: Some(0.5),
        }];
        super::write_reference_cache(&path, &references, Duration::from_mins(1)).await;
        assert_eq!(
            super::read_reference_cache(&path, "TheMovieDb", Uuid::nil())
                .await
                .as_deref(),
            Some(&references[..])
        );

        // An expired entry is ignored rather than served stale.
        super::write_reference_cache(&path, &references, Duration::from_secs(0)).await;
        assert_eq!(
            super::read_reference_cache(&path, "TheMovieDb", Uuid::nil()).await,
            None
        );
        // A span past the calendar's end (the largest `SimilarItemsCacheDays`
        // a client can save) writes nothing, rather than panicking.
        let far = dir.path().join("themoviedb-similar-movie").join("far.json");
        super::write_reference_cache(
            &far,
            &references,
            Duration::from_secs(u64::from(i32::MAX.unsigned_abs()) * 24 * 60 * 60),
        )
        .await;
        assert!(!far.exists());
        // A missing file is simply a miss.
        assert_eq!(
            super::read_reference_cache(
                dir.path().join("nope.json").as_path(),
                "TheMovieDb",
                Uuid::nil()
            )
            .await,
            None
        );
    }

    /// A rewrite renames a complete new entry over the old one, as
    /// `SaveSimilarItemsCacheAsync` does, so a reader that opened the entry
    /// before it keeps reading the whole previous entry. An in-place write
    /// changes the bytes under that reader, which is how a concurrent request
    /// read a truncated entry.
    #[tokio::test]
    async fn a_cache_rewrite_leaves_an_open_entry_whole() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("themoviedb-similar-movie").join("x.json");
        let reference = |id: &str| SimilarItemReference {
            provider_name: "Tmdb".to_owned(),
            provider_id: id.to_owned(),
            score: None,
        };
        super::write_reference_cache(&path, &[reference("348")], Duration::from_mins(1)).await;
        let mut held = std::fs::File::open(&path).expect("open the entry");
        super::write_reference_cache(&path, &[reference("1091")], Duration::from_mins(1)).await;

        let mut before = String::new();
        held.read_to_string(&mut before)
            .expect("read the open entry");
        let before: super::SimilarItemsCache =
            serde_json::from_str(&before).expect("the open entry parses");
        assert_eq!(before.references.expect("references")[0].provider_id, "348");
        assert_eq!(
            super::read_reference_cache(&path, "TheMovieDb", Uuid::nil())
                .await
                .as_deref(),
            Some(&[reference("1091")][..])
        );
        // No temporary file is left beside the entry.
        let entries = std::fs::read_dir(dir.path().join("themoviedb-similar-movie"))
            .expect("list the cache directory")
            .count();
        assert_eq!(entries, 1);
    }

    /// Reads a cache entry under a scoped subscriber, returning the result
    /// and the lines that read logged at warn.
    async fn read_logging(path: &Path) -> (Option<Vec<SimilarItemReference>>, Vec<String>) {
        let logs = crate::test_support::CapturedLogs::default();
        let read = {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .finish(),
            );
            super::read_reference_cache(path, "TheMovieDb", Uuid::from_u128(0x1652)).await
        };
        let warned = logs
            .text()
            .lines()
            .filter(|line| line.contains("WARN"))
            .map(str::to_owned)
            .collect();
        (read, warned)
    }

    /// `TryReadSimilarItemsCacheAsync`'s cases (gl-1652): a missing, empty or
    /// `null` entry, or one without references or expiry, is a silent miss; a
    /// non-empty entry that will not parse is a miss that warns once.
    #[rstest::rstest]
    #[case::missing(None, None)]
    #[case::empty(Some(""), None)]
    #[case::null(Some("null"), None)]
    #[case::null_references(
        Some(r#"{"References":null,"ExpiresAt":"2999-01-01T00:00:00Z"}"#),
        None
    )]
    #[case::no_references(Some(r#"{"ExpiresAt":"2999-01-01T00:00:00Z"}"#), None)]
    #[case::no_expiry(Some(r#"{"References":[]}"#), None)]
    #[case::truncated(
        Some(r#"{"References":["#),
        Some("could not parse similar-items cache")
    )]
    #[tokio::test]
    async fn a_cache_read_warns_only_when_an_entry_fails(
        #[case] content: Option<&str>,
        #[case] warning: Option<&str>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.json");
        if let Some(content) = content {
            std::fs::write(&path, content).expect("write the entry");
        }
        let (read, warned) = read_logging(&path).await;
        assert_eq!(read, None);
        match warning {
            None => assert!(warned.is_empty(), "{warned:?}"),
            Some(message) => {
                assert_eq!(warned.len(), 1, "{warned:?}");
                assert!(warned[0].contains(message), "{warned:?}");
                assert!(
                    warned[0].contains(&path.display().to_string()),
                    "{warned:?}"
                );
            }
        }
    }

    /// An entry that exists but cannot be read is an I/O error, not a miss to
    /// keep quiet about: a directory at the entry's path (as an unreadable
    /// cache directory would) warns once with the path, provider and item, and
    /// the request goes on as a miss.
    #[tokio::test]
    async fn an_unreadable_cache_entry_warns_with_its_context() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.json");
        std::fs::create_dir(&path).expect("a directory at the entry's path");
        let (read, warned) = read_logging(&path).await;
        assert_eq!(read, None);
        assert_eq!(warned.len(), 1, "{warned:?}");
        let line = &warned[0];
        assert!(
            line.contains("could not read similar-items cache"),
            "{line}"
        );
        assert!(line.contains(&path.display().to_string()), "{line}");
        assert!(line.contains(r#"provider="TheMovieDb""#), "{line}");
        assert!(
            line.contains(&format!("item_id={}", Uuid::from_u128(0x1652))),
            "{line}"
        );
    }

    #[tokio::test]
    async fn similar_items_share_a_genre_and_exclude_the_seed() {
        let db = test_db().await;
        // Ids avoid 1 (the query translator's placeholder row id).
        let seed = Uuid::from_u128(0x101);
        seed_movie(&db, seed, "Alien", "SciFi|Horror").await;
        seed_movie(&db, Uuid::from_u128(0x102), "Aliens", "SciFi|Action").await;
        // No genre overlap — excluded.
        seed_movie(&db, Uuid::from_u128(0x103), "Amelie", "Romance").await;
        let mgr = manager(&db);

        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        let names: Vec<_> = similar.iter().filter_map(|r| r.name.clone()).collect();
        assert!(names.contains(&"Aliens".to_owned()));
        assert!(!names.contains(&"Alien".to_owned()));
        assert!(!names.contains(&"Amelie".to_owned()));
    }

    #[tokio::test]
    async fn weighted_score_ranks_shared_director_over_shared_genre() {
        // Seed shares a director (weight 50) with A and a single genre (weight 10)
        // with B. A must outrank B; C shares nothing and is absent.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x201);
        let a = Uuid::from_u128(0x202);
        let b = Uuid::from_u128(0x203);
        let c = Uuid::from_u128(0x204);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        seed_movie(&db, a, "SharesDirector", "Drama").await; // no genre overlap
        seed_movie(&db, b, "SharesGenre", "SciFi").await;
        seed_movie(&db, c, "SharesNothing", "Romance").await;

        credit_person(&db, seed, "Chris Director", "Director").await;
        credit_person(&db, a, "Chris Director", "Director").await;

        let mgr = manager(&db);
        let similar = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        let names: Vec<_> = similar.iter().filter_map(|r| r.name.clone()).collect();
        assert_eq!(
            names,
            vec!["SharesDirector".to_owned(), "SharesGenre".to_owned()],
            "shared director (50) must outrank shared genre (10); non-sharer absent"
        );
    }

    /// `MovieSimilarItemsProvider` builds the seed's people as a `HashSet` of
    /// person ids per item, so an actor credited in two roles on the seed
    /// counts once (15), not once per credit row (30). The candidate sharing
    /// two genres (20) therefore outranks the one sharing only that actor.
    #[tokio::test]
    async fn a_seed_actor_with_two_roles_counts_once() {
        let db = test_db().await;
        let seed = Uuid::from_u128(0x251);
        let shares_actor = Uuid::from_u128(0x252);
        let shares_genres = Uuid::from_u128(0x253);
        seed_movie(&db, seed, "Seed", "SciFi|Horror").await;
        seed_movie(&db, shares_actor, "SharesActor", "Romance").await;
        seed_movie(&db, shares_genres, "SharesGenres", "SciFi|Horror").await;
        let actor = |role: &str| PeopleEntity {
            id: String::new(),
            name: "Pat Actor".to_owned(),
            person_type: Some("Actor".to_owned()),
            role: Some(role.to_owned()),
            ..PeopleEntity::default()
        };
        FerrofinPeopleRepository::new(db.clone())
            .update_people(seed, &[actor("Twin A"), actor("Twin B")])
            .await
            .expect("credit two roles");
        credit_person(&db, shares_actor, "Pat Actor", "Actor").await;

        let similar = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        let names: Vec<_> = similar.iter().filter_map(|r| r.name.clone()).collect();
        assert_eq!(names, ["SharesGenres", "SharesActor"]);
    }

    #[tokio::test]
    async fn a_missing_seed_is_reported_as_absent_not_empty() {
        // C# `LibraryController.GetSimilarItems`: `if (item is null) return
        // NotFound();`. An empty `Vec` would make the handler answer 200 to a
        // seed that does not exist, which Jellyfin 404s.
        let db = test_db().await;
        let mgr = manager(&db);
        let similar = mgr
            .get_similar_items(Uuid::from_u128(99), &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar");
        assert!(similar.is_none());
    }

    /// `GetMovieRecommendationsAsync`'s baseline orders: recently played by
    /// `DatePlayed` descending then `Random` (`:319`), liked by `Random` alone
    /// (`:339`), so a user with more than ten favourites gets a different
    /// liked set on each load.
    #[test]
    fn the_recommendation_baselines_order_as_upstream() {
        assert_eq!(
            super::recently_played_query(Uuid::nil()).order_by,
            vec![
                (ItemSortBy::DatePlayed, SortOrder::Descending),
                (ItemSortBy::Random, SortOrder::Descending),
            ]
        );
        assert_eq!(
            super::liked_query(Uuid::nil(), vec![BaseItemKind::Movie], Vec::new()).order_by,
            vec![(ItemSortBy::Random, SortOrder::Descending)]
        );
    }

    #[tokio::test]
    async fn recommendations_are_empty_without_watch_history() {
        // The parity fix: recommendations are built from watch state, so a user
        // who has played/favorited nothing gets no categories (matching Jellyfin,
        // where Ferrofin previously returned DateCreated-recency categories).
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x301)).await;
        seed_movie(&db, Uuid::from_u128(0x302), "Unwatched A", "SciFi").await;
        seed_movie(&db, Uuid::from_u128(0x303), "Unwatched B", "SciFi").await;

        let recs = manager(&db)
            .get_movie_recommendations(
                Uuid::parse_str(&user.id).ok(),
                Uuid::nil(),
                6,
                5,
                &DtoOptions::default(),
            )
            .await
            .expect("recommendations");
        assert!(recs.is_empty(), "no watch history ⇒ no recommendations");
    }

    #[tokio::test]
    async fn recommendations_from_recently_played() {
        // A played movie seeds a "similar to recently played" category holding a
        // genre-sharing candidate.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x311)).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        grant_all_folders(&db, &user).await;
        let played = Uuid::from_u128(0x312);
        let similar = Uuid::from_u128(0x313);
        seed_movie(&db, played, "Played", "SciFi|Horror").await;
        seed_movie(&db, similar, "Similar", "SciFi").await;
        seed_user_data(&db, user_id, played, true, None).await;
        // The recently-played lookup names no scope, so it is confined to the
        // user's libraries (C# `AddUserToQuery`).
        crate::test_support::seed_library_over(&db, &[played, similar]).await;

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 5, &DtoOptions::default())
            .await
            .expect("recommendations");

        let played_cat = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::SimilarToRecentlyPlayed)
            .expect("a recently-played category");
        assert_eq!(played_cat.baseline_item_name, "Played");
        let item_names: Vec<_> = played_cat
            .items
            .iter()
            .filter_map(|i| i.name.clone())
            .collect();
        assert!(
            item_names.contains(&"Similar".to_owned()),
            "the genre-sharing movie is recommended; got {item_names:?}"
        );
    }

    #[tokio::test]
    async fn a_played_movie_is_not_suggested_to_the_user_who_played_it() {
        // C# `MovieSimilarItemsProvider` phase 2: `IsPlayed = false`.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x401)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let seed = Uuid::from_u128(0x402);
        let unplayed = Uuid::from_u128(0x403);
        let played = Uuid::from_u128(0x404);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        seed_movie(&db, unplayed, "Unplayed", "SciFi").await;
        seed_movie(&db, played, "Played", "SciFi").await;
        seed_user_data(&db, user_id, played, true, None).await;
        let mgr = manager(&db);

        let for_user = mgr
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&for_user), vec!["Unplayed".to_owned()]);

        // Without a user there is no watch state to filter on (C# skips the
        // predicate when `User` is null). Both share the seed's one genre, so
        // the similarity scores tie and the item id breaks it: `Unplayed`
        // (0x403) before `Played` (0x404), whatever their names.
        let anonymous = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            names(&anonymous),
            vec!["Unplayed".to_owned(), "Played".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_library_the_user_cannot_access_contributes_nothing() {
        // C# `ConfigureUserAccess`: the query is scoped to the user's
        // `TopParentIds`. The inaccessible row is the best match (shared
        // director, +50) and must vanish; the accessible rows keep their
        // score order (director before genre).
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x411)).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let mine = Uuid::from_u128(0x4A1);
        let theirs = Uuid::from_u128(0x4A2);
        restrict_to_folders(&db, &user, &[mine]).await;
        let seed = Uuid::from_u128(0x412);
        let by_director = Uuid::from_u128(0x413);
        let by_genre = Uuid::from_u128(0x414);
        let hidden = Uuid::from_u128(0x415);
        seed_movie_in(&db, seed, "Seed", "SciFi", Some(mine)).await;
        seed_movie_in(&db, by_director, "SharesDirector", "Drama", Some(mine)).await;
        seed_movie_in(&db, by_genre, "SharesGenre", "SciFi", Some(mine)).await;
        seed_movie_in(&db, hidden, "HiddenLibrary", "SciFi", Some(theirs)).await;
        credit_person(&db, seed, "Chris Director", "Director").await;
        credit_person(&db, by_director, "Chris Director", "Director").await;
        credit_person(&db, hidden, "Chris Director", "Director").await;
        let mgr = manager(&db);

        let for_user = mgr
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            names(&for_user),
            vec!["SharesDirector".to_owned(), "SharesGenre".to_owned()]
        );

        // An admin (every folder enabled) sees the hidden library's row too,
        // still in score order.
        let admin = seed_named_user(&db, Uuid::from_u128(0x416), "admin").await;
        grant_all_folders(&db, &admin).await;
        let for_admin = mgr
            .get_similar_items(
                seed,
                &[],
                Uuid::parse_str(&admin.id).ok(),
                &DtoOptions::default(),
                None,
            )
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            names(&for_admin),
            vec![
                "HiddenLibrary".to_owned(),
                "SharesDirector".to_owned(),
                "SharesGenre".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn a_blocked_media_folder_hides_its_rows() {
        // `Folder.IsVisible`: a non-empty `BlockedMediaFolders` blocks exactly
        // those folders, whatever `EnableAllFolders` says.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x421)).await;
        grant_all_folders(&db, &user).await;
        let open = Uuid::from_u128(0x4B1);
        let blocked = Uuid::from_u128(0x4B2);
        for folder in [open, blocked] {
            crate::test_support::seed_item(&db, folder, BaseItemKind::CollectionFolder).await;
        }
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            ferrofin_db::enums::PreferenceKind::BlockedMediaFolders,
            &[blocked.to_string()],
        )
        .await
        .expect("block folder");
        let seed = Uuid::from_u128(0x422);
        seed_movie_in(&db, seed, "Seed", "SciFi", Some(open)).await;
        seed_movie_in(&db, Uuid::from_u128(0x423), "Visible", "SciFi", Some(open)).await;
        seed_movie_in(
            &db,
            Uuid::from_u128(0x424),
            "Blocked",
            "SciFi",
            Some(blocked),
        )
        .await;

        let rows = manager(&db)
            .get_similar_items(
                seed,
                &[],
                Uuid::parse_str(&user.id).ok(),
                &DtoOptions::default(),
                None,
            )
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Visible".to_owned()]);
    }

    #[tokio::test]
    async fn the_access_filter_does_not_starve_the_page() {
        // The score pass over-samples (C# `limit * 3`) so rows the filter
        // drops do not leave the page short.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x431)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let seed = Uuid::from_u128(0x432);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        // Four played rows outrank (by id) the two unplayed ones.
        for (id, name) in [(0x440, "A"), (0x441, "B"), (0x442, "C"), (0x443, "D")] {
            let id = Uuid::from_u128(id);
            seed_movie(&db, id, name, "SciFi").await;
            seed_user_data(&db, user_id, id, true, None).await;
        }
        seed_movie(&db, Uuid::from_u128(0x450), "Y", "SciFi").await;
        seed_movie(&db, Uuid::from_u128(0x451), "Z", "SciFi").await;

        let rows = manager(&db)
            .get_similar_items(seed, &[], Some(user_id), &DtoOptions::default(), Some(2))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Y".to_owned(), "Z".to_owned()]);
    }

    #[tokio::test]
    async fn an_episode_or_by_name_seed_short_circuits_but_an_artist_does_not() {
        // C# `LibraryController.GetSimilarItems`: `item is Episode ||
        // (item is IItemByName && item is not MusicArtist)` ⇒ empty.
        let db = test_db().await;
        let episode = Uuid::from_u128(0x501);
        let genre = Uuid::from_u128(0x502);
        seed_kind(&db, episode, BaseItemKind::Episode, "Pilot", "Drama").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x503),
            BaseItemKind::Episode,
            "Ep 2",
            "Drama",
        )
        .await;
        seed_kind(&db, genre, BaseItemKind::Genre, "Drama", "Drama").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x504),
            BaseItemKind::Genre,
            "Dramedy",
            "Drama",
        )
        .await;
        let artist = Uuid::from_u128(0x505);
        seed_kind(&db, artist, BaseItemKind::MusicArtist, "The Band", "Rock").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x506),
            BaseItemKind::MusicArtist,
            "The Other Band",
            "Rock",
        )
        .await;
        let mgr = manager(&db);

        for seed in [episode, genre] {
            let rows = mgr
                .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
                .await
                .expect("similar")
                .expect("seed resolves");
            assert!(
                rows.is_empty(),
                "{seed} must short-circuit; got {:?}",
                names(&rows)
            );
        }
        let rows = mgr
            .get_similar_items(artist, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["The Other Band".to_owned()]);
    }

    #[tokio::test]
    async fn an_untagged_artist_seed_still_matches_every_other_artist() {
        // C# `MusicArtistSimilarItemsProvider` is a flat
        // `InternalItemsQuery { Genres = item.Genres, Tags = item.Tags, ... }`.
        // Both are empty on an untagged artist, and an empty collection is NOT
        // a predicate — so every other `MusicArtist` qualifies. The weighted
        // movie scorer needs a positive overlap and returned nothing here,
        // which is what made a real untagged music library answer empty where
        // Jellyfin answered with the rest of the library.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x5A1);
        seed_kind(&db, seed, BaseItemKind::MusicArtist, "Artist 01", "").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x5A2),
            BaseItemKind::MusicArtist,
            "Artist 02",
            "",
        )
        .await;
        seed_kind(
            &db,
            Uuid::from_u128(0x5A3),
            BaseItemKind::MusicArtist,
            "Artist 03",
            "",
        )
        .await;
        // A different kind must not leak in: `IncludeItemTypes = [MusicArtist]`.
        seed_kind(
            &db,
            Uuid::from_u128(0x5A4),
            BaseItemKind::MusicAlbum,
            "Album 01",
            "",
        )
        .await;
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            sorted_names(&rows),
            vec!["Artist 02".to_owned(), "Artist 03".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_series_seed_matches_on_genre_only_never_on_studio_or_people() {
        // `SeriesSimilarItemsProvider` filters on `Genres`/`Tags` alone. The
        // weighted movie scorer also credits a shared studio (+5) and shared
        // people, which pulled genre-unrelated series into the answer — a
        // divergence from BOTH 10.11.8 and upstream master.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x5B1);
        seed_kind(&db, seed, BaseItemKind::Series, "Series 01", "Drama").await;
        let same_genre = Uuid::from_u128(0x5B2);
        seed_kind(&db, same_genre, BaseItemKind::Series, "Series 06", "Drama").await;
        let studio_only = Uuid::from_u128(0x5B3);
        seed_kind(
            &db,
            studio_only,
            BaseItemKind::Series,
            "Series 03",
            "Thriller",
        )
        .await;
        for item in [seed, studio_only] {
            seed_item_value(
                &db,
                item,
                ferrofin_db::enums::ItemValueType::Studios,
                "Ferrofin Studios",
            )
            .await;
        }
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Series 06".to_owned()]);
    }

    #[tokio::test]
    async fn an_album_seed_matches_albums_sharing_a_genre_only() {
        // `MusicAlbumSimilarItemsProvider`: the same flat `Genres`/`Tags` query
        // with `IncludeItemTypes = [MusicAlbum]` and `ExcludeArtistIds`. The
        // fixture's albums each had a UNIQUE genre, so this endpoint answered
        // empty on both servers and diffed "clean" while proving nothing —
        // hence a unit test with two albums that DO share one.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x5D1);
        seed_kind(&db, seed, BaseItemKind::MusicAlbum, "Album A", "Jazz").await;
        let same = Uuid::from_u128(0x5D2);
        seed_kind(&db, same, BaseItemKind::MusicAlbum, "Album C", "Jazz").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x5D3),
            BaseItemKind::MusicAlbum,
            "Album B",
            "Rock",
        )
        .await;
        // A track sharing the genre must NOT come back: IncludeItemTypes is
        // [MusicAlbum] alone.
        seed_kind(
            &db,
            Uuid::from_u128(0x5D4),
            BaseItemKind::Audio,
            "A Track",
            "Jazz",
        )
        .await;
        let mgr = manager(&db);
        let rows = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Album C".to_owned()]);

        // `ExcludeArtistIds` is honoured for the music providers (and only
        // them): excluding Album C's artist empties the result.
        seed_album_artist(&db, same, "The Band").await;
        let artist_id = mgr
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::MusicArtist],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("artists")
            .first()
            .and_then(|r| Uuid::parse_str(&r.id).ok())
            .expect("the album artist materialized a MusicArtist row");
        // Still returned when nothing is excluded — so the assertion below is
        // about the exclusion, not about the album having vanished.
        let rows = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Album C".to_owned()]);
        let rows = mgr
            .get_similar_items(seed, &[artist_id], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert!(rows.is_empty(), "got {:?}", names(&rows));
    }

    #[tokio::test]
    async fn the_flat_provider_orders_random_not_by_name() {
        // Every C# flat provider ends its query with
        // `OrderBy = [(ItemSortBy.Random, SortOrder.Ascending)]` (v10.11.8
        // `LibraryController.cs:801`; master `SeriesSimilarItemsProvider.cs:49`
        // and siblings). Ferrofin used to order `SortName`, which is stable —
        // and stable is exactly what a client sees as wrong: Jellyfin's "More
        // Like This" row varies between visits, and at `limit < |candidates|`
        // a fixed order also picks a DIFFERENT ITEM every time (measured on the
        // lab pair: `/Items/{audio}/Similar?limit=1` answered "Track 02" on
        // five consecutive Ferrofin calls while Jellyfin alternated 02/03).
        //
        // Asserted as "not always the sorted order over eight draws": with 30
        // candidates a random permutation equals the sorted one with
        // probability 1/30!, so eight sorted draws in a row is not a flake, it
        // is a regression back to a fixed sort.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x5E0);
        seed_kind(&db, seed, BaseItemKind::Series, "Series 000", "Drama").await;
        for i in 1..=30u128 {
            seed_kind(
                &db,
                Uuid::from_u128(0x5E0 + i),
                BaseItemKind::Series,
                &format!("Series {i:03}"),
                "Drama",
            )
            .await;
        }
        let mgr = manager(&db);
        let mut saw_unsorted = false;
        for _ in 0..8 {
            let rows = mgr
                .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
                .await
                .expect("similar")
                .expect("seed resolves");
            // The SET is fully determined and must not move.
            assert_eq!(sorted_names(&rows).len(), 30);
            assert_eq!(sorted_names(&rows), sorted_names(&rows));
            if names(&rows) != sorted_names(&rows) {
                saw_unsorted = true;
                break;
            }
        }
        assert!(
            saw_unsorted,
            "eight draws all came back in SortName order — the flat provider is \
             not ordering Random"
        );
    }

    #[tokio::test]
    async fn a_seed_with_no_limit_returns_up_to_the_csharp_default_of_fifty() {
        // C# `SimilarItemsManager`: `var requestedLimit = limit ?? 50;`
        // (`MovieSimilarItemsProvider`: `query.Limit ?? 50`). Ferrofin capped
        // an unlimited request at 10, so a client that omits `limit` saw a
        // fifth of the results Jellyfin sends.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x5C0);
        seed_kind(&db, seed, BaseItemKind::Series, "Series 00", "Drama").await;
        for i in 1..=60u128 {
            seed_kind(
                &db,
                Uuid::from_u128(0x5C0 + i),
                BaseItemKind::Series,
                &format!("Series {i:03}"),
                "Drama",
            )
            .await;
        }
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(rows.len(), 50);
        // And an explicit limit still wins.
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(12))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(rows.len(), 12);
    }

    #[tokio::test]
    async fn a_kind_without_a_local_provider_scores_nothing() {
        // C# registers no `ILocalSimilarItemsProvider` for a box set, so the
        // request proceeds past the controller guard and finds no provider.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x511);
        seed_kind(&db, seed, BaseItemKind::BoxSet, "Alien Collection", "SciFi").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x512),
            BaseItemKind::BoxSet,
            "Predator Collection",
            "SciFi",
        )
        .await;
        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert!(rows.is_empty(), "got {:?}", names(&rows));
    }

    #[tokio::test]
    async fn exclude_artist_ids_drops_that_artists_albums_not_the_artist_row() {
        // `ExcludeArtistIds` (C# `WhereReferencedItemMultipleTypes(Artist |
        // AlbumArtist, ids, invert: true)`) removes candidates credited to the
        // artist; it is not an item-id exclusion.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x601);
        let by_band = Uuid::from_u128(0x602);
        let by_other = Uuid::from_u128(0x603);
        let band = Uuid::from_u128(0x604);
        seed_kind(&db, seed, BaseItemKind::MusicAlbum, "Seed Album", "Rock").await;
        seed_kind(&db, by_band, BaseItemKind::MusicAlbum, "Band Album", "Rock").await;
        seed_kind(
            &db,
            by_other,
            BaseItemKind::MusicAlbum,
            "Other Album",
            "Rock",
        )
        .await;
        seed_kind(&db, band, BaseItemKind::MusicArtist, "The Band", "Rock").await;
        seed_album_artist(&db, by_band, "The Band").await;
        seed_album_artist(&db, by_other, "Someone Else").await;
        let mgr = manager(&db);

        let all = mgr
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(
            sorted_names(&all),
            vec!["Band Album".to_owned(), "Other Album".to_owned()]
        );
        let without_band = mgr
            .get_similar_items(seed, &[band], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&without_band), vec!["Other Album".to_owned()]);
    }

    #[tokio::test]
    async fn exclude_artist_ids_is_ignored_for_movies() {
        // Only the music providers honour `ExcludeArtistIds`; a movie request
        // carrying one (clients send it on every alias) is unaffected.
        let db = test_db().await;
        let seed = Uuid::from_u128(0x611);
        let other = Uuid::from_u128(0x612);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        seed_movie(&db, other, "Other", "SciFi").await;
        let rows = manager(&db)
            .get_similar_items(seed, &[other], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Other".to_owned()]);
    }

    #[tokio::test]
    async fn external_content_widens_movie_suggestions_when_enabled() {
        // `EnableExternalContentInSuggestions` folds trailers and Live TV
        // programs into the movie provider's kinds (and nothing else — a
        // series sharing the genre never qualifies).
        let db = test_db().await;
        let seed = Uuid::from_u128(0x621);
        seed_movie(&db, seed, "Seed", "SciFi").await;
        seed_kind(
            &db,
            Uuid::from_u128(0x622),
            BaseItemKind::Trailer,
            "Trailer",
            "SciFi",
        )
        .await;
        seed_kind(
            &db,
            Uuid::from_u128(0x623),
            BaseItemKind::Series,
            "Series",
            "SciFi",
        )
        .await;

        let on = manager(&db).with_configuration(Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(true),
        }));
        let rows = on
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(names(&rows), vec!["Trailer".to_owned()]);

        let off = manager(&db).with_configuration(Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        }));
        let rows = off
            .get_similar_items(seed, &[], None, &DtoOptions::default(), None)
            .await
            .expect("similar")
            .expect("seed resolves");
        assert!(rows.is_empty(), "got {:?}", names(&rows));
    }

    /// All three source consumers share the live server switch, while the
    /// non-movie Live TV branches continue selecting their own source kinds.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn live_external_setting_reaches_movie_program_and_recommendation_consumers() {
        use ferrofin_traits::library::UserDataManager;
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xD040)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let played = Uuid::from_u128(0xD041);
        let movie = Uuid::from_u128(0xD042);
        let trailer = Uuid::from_u128(0xD043);
        let program = Uuid::from_u128(0xD044);
        let series = Uuid::from_u128(0xD045);
        let show_program = Uuid::from_u128(0xD046);
        let plain_program = Uuid::from_u128(0xD047);
        seed_movie(&db, played, "Played", "SciFi").await;
        seed_movie(&db, movie, "Movie", "SciFi").await;
        for (id, kind, name) in [
            (trailer, BaseItemKind::Trailer, "Trailer"),
            (program, BaseItemKind::LiveTvProgram, "Movie Program"),
            (series, BaseItemKind::Series, "Series"),
            (show_program, BaseItemKind::LiveTvProgram, "Series Program"),
            (plain_program, BaseItemKind::LiveTvProgram, "Plain Program"),
        ] {
            seed_kind(&db, id, kind, name, "SciFi").await;
        }
        // This consumer matrix uses explicitly adopted, distinct Program keys,
        // as the native fixture does. Normal keyless guide grouping is separate.
        let mut movie_program = crate::test_support::fetch_item(&db, program).await;
        movie_program.is_movie = true;
        movie_program.is_virtual_item = true;
        movie_program.presentation_unique_key = Some(program.as_simple().to_string());
        crate::test_support::save_item(&db, &movie_program).await;
        let mut series_program = crate::test_support::fetch_item(&db, show_program).await;
        series_program.is_series = true;
        series_program.is_virtual_item = true;
        series_program.presentation_unique_key = Some(show_program.as_simple().to_string());
        crate::test_support::save_item(&db, &series_program).await;
        let mut guide_program = crate::test_support::fetch_item(&db, plain_program).await;
        guide_program.is_virtual_item = true;
        guide_program.presentation_unique_key = Some(plain_program.as_simple().to_string());
        crate::test_support::save_item(&db, &guide_program).await;
        let library = crate::test_support::seed_library_over(
            &db,
            &[
                played,
                movie,
                trailer,
                program,
                series,
                show_program,
                plain_program,
            ],
        )
        .await;
        let hidden_library = Uuid::from_u128(0xD04C);
        crate::test_support::seed_item(&db, hidden_library, BaseItemKind::CollectionFolder).await;
        for (id, kind, name) in [
            (
                Uuid::from_u128(0xD04D),
                BaseItemKind::Trailer,
                "Hidden Trailer",
            ),
            (
                Uuid::from_u128(0xD04E),
                BaseItemKind::LiveTvProgram,
                "Hidden Program",
            ),
        ] {
            seed_kind(&db, id, kind, name, "SciFi").await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.top_parent_id = Some(ferrofin_db::store::guid_to_db(hidden_library));
            row.is_movie = true;
            row.is_virtual_item = kind == BaseItemKind::LiveTvProgram;
            crate::test_support::save_item(&db, &row).await;
        }
        restrict_to_folders(&db, &user, &[library]).await;
        seed_user_data(&db, user_id, played, true, Some(chrono::Utc::now())).await;
        let config = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let config_trait: Arc<dyn ServerConfigurationManager> = config.clone();
        let mgr = manager(&db).with_configuration(config_trait.clone());
        crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), config_trait)
            .save_user_data(
                user_id,
                trailer,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    is_favorite: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        for enabled in [false, true, false] {
            config
                .external
                .store(enabled, std::sync::atomic::Ordering::SeqCst);
            let rows = mgr
                .get_similar_items(played, &[], Some(user_id), &DtoOptions::default(), None)
                .await
                .unwrap()
                .unwrap();
            let expected = if enabled {
                vec![
                    "Movie",
                    "Movie Program",
                    "Plain Program",
                    "Series Program",
                    "Trailer",
                ]
            } else {
                vec!["Movie"]
            };
            assert_eq!(sorted_names(&rows), expected);
            // Program's movie flag selects a flat provider, so played movies
            // remain eligible here (the movie scorer deliberately excludes them).
            let rows = mgr
                .get_similar_items(program, &[], Some(user_id), &DtoOptions::default(), None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                sorted_names(&rows),
                if enabled {
                    vec![
                        "Movie",
                        "Plain Program",
                        "Played",
                        "Series Program",
                        "Trailer",
                    ]
                } else {
                    vec!["Movie", "Played"]
                }
            );
            let rows = mgr
                .get_similar_items(
                    show_program,
                    &[],
                    Some(user_id),
                    &DtoOptions::default(),
                    None,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(sorted_names(&rows), ["Series"]);
            let rows = mgr
                .get_similar_items(
                    plain_program,
                    &[],
                    Some(user_id),
                    &DtoOptions::default(),
                    None,
                )
                .await
                .unwrap()
                .unwrap();
            assert!(
                rows.is_empty(),
                "the public Program kind is not a stored type"
            );
            let recommendations = mgr
                .get_movie_recommendations(
                    Some(user_id),
                    Uuid::nil(),
                    20,
                    20,
                    &DtoOptions::default(),
                )
                .await
                .unwrap();
            let played_category = recommendations
                .iter()
                .find(|category| {
                    category.recommendation_type == RecommendationType::SimilarToRecentlyPlayed
                        && category.baseline_item_name == "Played"
                })
                .unwrap();
            assert_eq!(sorted_names(&played_category.items), expected);
            assert_eq!(
                recommendations
                    .iter()
                    .any(|category| category.recommendation_type
                        == RecommendationType::SimilarToLikedItem
                        && category.baseline_item_name == "Trailer"),
                enabled,
                "liked external baseline follows source movie-kind pool"
            );
        }
        grant_all_folders(&db, &user).await;
        config
            .external
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let rows = mgr
            .get_similar_items(played, &[], Some(user_id), &DtoOptions::default(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sorted_names(&rows),
            [
                "Hidden Program",
                "Hidden Trailer",
                "Movie",
                "Movie Program",
                "Plain Program",
                "Series Program",
                "Trailer"
            ]
        );
    }

    #[tokio::test]
    async fn external_movie_program_query_keeps_keyless_guide_grouping() {
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xD050)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).unwrap();
        let movie = Uuid::from_u128(0xD051);
        let program = Uuid::from_u128(0xD052);
        let plain = Uuid::from_u128(0xD053);
        let series = Uuid::from_u128(0xD054);
        seed_movie(&db, movie, "Movie", "SciFi").await;
        for (id, name, is_movie, is_series) in [
            (program, "Movie Program", true, false),
            (plain, "Plain Program", false, false),
            (series, "Series Program", false, true),
        ] {
            seed_kind(&db, id, BaseItemKind::LiveTvProgram, name, "SciFi").await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.is_movie = is_movie;
            row.is_series = is_series;
            row.is_virtual_item = true;
            crate::test_support::save_item(&db, &row).await;
            assert!(
                crate::test_support::fetch_item(&db, id)
                    .await
                    .presentation_unique_key
                    .is_none()
            );
        }
        crate::test_support::seed_library_over(&db, &[movie, program, plain, series]).await;
        let config = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let mgr = manager(&db).with_configuration(config.clone());
        for enabled in [false, true, false] {
            config
                .external
                .store(enabled, std::sync::atomic::Ordering::SeqCst);
            let rows = mgr
                .get_similar_items(program, &[], Some(user_id), &DtoOptions::default(), None)
                .await
                .unwrap()
                .unwrap();
            let mut names = sorted_names(&rows);
            assert!(names.iter().any(|name| name == "Movie"));
            names.retain(|name| name != "Movie");
            if enabled {
                assert_eq!(names.len(), 1, "NULL guide keys form one movie-kind group");
                assert!(matches!(
                    names[0].as_str(),
                    "Plain Program" | "Series Program"
                ));
            } else {
                assert!(names.is_empty(), "{names:?}");
            }
            // The ordinary Program branch uses its public Program alias; the
            // source storage lookup has no mapping, so it matches nothing.
            let rows = mgr
                .get_similar_items(plain, &[], Some(user_id), &DtoOptions::default(), None)
                .await
                .unwrap()
                .unwrap();
            assert!(
                rows.is_empty(),
                "the public Program kind is not a stored type"
            );
        }
    }

    #[tokio::test]
    async fn a_movie_like_programme_reads_four_rows_past_its_limit() {
        // C# `LiveTvProgramSimilarItemsProvider`: the `IsMovie` branch sets
        // `EnableGroupByMetadataKey`, which `PrepareFilterQuery` turns into
        // `Limit + 4`, so the 4 other airings the claim drops (they share the
        // seed's presentation key) are replaced. No user, so the query does not
        // group them itself. Without the 4, a Random read of 6 of these 10
        // rows fills the page only 1 time in 210.
        let db = test_db().await;
        let seed = Uuid::from_u128(0xE100);
        let mut airings = vec![seed];
        airings.extend((0..4).map(|i| Uuid::from_u128(0xE110 + i)));
        for &id in &airings {
            seed_kind(&db, id, BaseItemKind::LiveTvProgram, "Airing", "SciFi").await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.is_movie = true;
            row.presentation_unique_key = Some("one-film".to_owned());
            crate::test_support::save_item(&db, &row).await;
        }
        let films: Vec<String> = Vec::from_fn(6, |i| format!("Film {i}"));
        for (i, name) in (0..).zip(&films) {
            seed_movie(&db, Uuid::from_u128(0xE120 + i), name, "SciFi").await;
        }

        let rows = manager(&db)
            .get_similar_items(seed, &[], None, &DtoOptions::default(), Some(6))
            .await
            .expect("similar")
            .expect("seed resolves");
        assert_eq!(sorted_names(&rows), films);
    }

    #[tokio::test]
    async fn recommendations_skip_the_users_played_movies() {
        // The batch provider is handed the user, so a category never
        // recommends a film the user already watched.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x631)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let played = Uuid::from_u128(0x632);
        let also_played = Uuid::from_u128(0x633);
        let fresh = Uuid::from_u128(0x634);
        seed_movie(&db, played, "Played", "SciFi").await;
        seed_movie(&db, also_played, "AlsoPlayed", "SciFi").await;
        seed_movie(&db, fresh, "Fresh", "SciFi").await;
        seed_user_data(&db, user_id, played, true, None).await;
        seed_user_data(&db, user_id, also_played, true, None).await;

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 5, &DtoOptions::default())
            .await
            .expect("recommendations");
        for category in recs
            .iter()
            .filter(|r| r.recommendation_type == RecommendationType::SimilarToRecentlyPlayed)
        {
            assert_eq!(
                names(&category.items),
                vec!["Fresh".to_owned()],
                "category {:?}",
                category.baseline_item_name
            );
        }
    }

    /// Credits `people` on `item` in billing order (`ListOrder` 0, 1, …).
    async fn credit_people(db: &Database, item: Uuid, people: &[(&str, &str)]) {
        let credits: Vec<PeopleEntity> = people
            .iter()
            .map(|(name, person_type)| PeopleEntity {
                id: String::new(),
                name: (*name).to_owned(),
                person_type: Some((*person_type).to_owned()),
                ..PeopleEntity::default()
            })
            .collect();
        FerrofinPeopleRepository::new(db.clone())
            .update_people(item, &credits)
            .await
            .expect("credit people");
    }

    #[tokio::test]
    async fn recommendation_people_come_in_billing_order() {
        // C# `GetPeopleNamesByItems` orders credits by `ListOrder` and groups
        // them per item; `GetPeopleNames` flattens with a stable `Distinct`. So
        // the lead of each film comes before its supporting cast, whatever
        // order the names or person ids sort in. Equal `ListOrder`s on
        // different films come back in ascending item id: SQLite walks the
        // statement's `IN` list in sorted order and its sorter keeps that
        // order for ties, whatever order the ids were passed in (gl-1799).
        let db = test_db().await;
        let first = Uuid::from_u128(0x701);
        let second = Uuid::from_u128(0x702);
        seed_movie(&db, first, "First", "SciFi").await;
        seed_movie(&db, second, "Second", "SciFi").await;
        credit_people(
            &db,
            first,
            &[
                ("Zed Lead", "Actor"),
                ("Amy Support", "Actor"),
                ("Dee Director", "Director"),
            ],
        )
        .await;
        credit_people(
            &db,
            second,
            &[
                ("Yan Lead", "Actor"),
                ("Bob Guest", "GuestStar"),
                ("Zed Lead", "Actor"),
            ],
        )
        .await;

        // `second` was played most recently, but `first` has the lower id, so
        // its lead takes the first tie and its cast leads; `Zed Lead` keeps
        // the place of his first credit.
        let names = manager(&db)
            .repo
            .people_names_of(&[second, first], &["Actor", "GuestStar"])
            .await
            .expect("names");
        assert_eq!(
            names,
            vec!["Zed Lead", "Amy Support", "Yan Lead", "Bob Guest"],
            "billing order per film, the lower item id first on a tie, each name once"
        );
        let reversed = manager(&db)
            .repo
            .people_names_of(&[first, second], &["Actor", "GuestStar"])
            .await
            .expect("names");
        assert_eq!(reversed, names, "the caller's item order breaks no tie");
    }

    #[tokio::test]
    async fn a_director_category_lists_only_films_the_person_directed() {
        // C# `GetPersonRecommendations` sets `PersonTypes = [Director]`, and
        // TranslateQuery restricts the credit to it; it also over-fetches (by
        // two, plus `PrepareFilterQuery`'s four) and drops a second film with
        // the same IMDb id.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x711)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let played = Uuid::from_u128(0x712);
        let acted = Uuid::from_u128(0x713);
        let directed = Uuid::from_u128(0x714);
        let same_film = Uuid::from_u128(0x715);
        seed_movie(&db, played, "Played", "Drama").await;
        seed_movie(&db, acted, "Acted", "Western").await;
        seed_movie(&db, directed, "Directed", "Western").await;
        seed_movie(&db, same_film, "Directed (Extended)", "Western").await;
        let another = Uuid::from_u128(0x716);
        seed_movie(&db, another, "Zulu Directed", "Western").await;
        crate::test_support::seed_library_over(&db, &[played, acted, directed, same_film, another])
            .await;
        credit_person(&db, played, "Chris Maker", "Director").await;
        credit_person(&db, acted, "Chris Maker", "Actor").await;
        credit_person(&db, directed, "Chris Maker", "Director").await;
        credit_person(&db, same_film, "Chris Maker", "Director").await;
        credit_person(&db, another, "Chris Maker", "Director").await;
        crate::test_support::seed_provider_id(&db, directed, "Imdb", "tt0000001").await;
        crate::test_support::seed_provider_id(&db, same_film, "Imdb", "tt0000001").await;
        seed_user_data(&db, user_id, played, true, None).await;

        // `itemLimit` 2: the two editions of one film take the first two rows,
        // so only the over-fetch leaves room for the second film.
        // `a_person_category_reads_four_rows_more_for_its_imdb_de_duplication`
        // pins the `+ 4` on its own.
        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 2, &DtoOptions::default())
            .await
            .expect("recommendations");
        let directed_by = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::HasDirectorFromRecentlyPlayed)
            .expect("a directed-by category");
        assert_eq!(directed_by.baseline_item_name, "Chris Maker");
        let films = names(&directed_by.items);
        assert!(
            !films.contains(&"Acted".to_owned()),
            "an acting credit is not directing: {films:?}"
        );
        assert_eq!(
            films.len(),
            2,
            "one edition per IMDb id, then the next film: {films:?}"
        );
        assert!(films.contains(&"Zulu Directed".to_owned()), "{films:?}");
    }

    #[tokio::test]
    async fn a_person_category_reads_four_rows_more_for_its_imdb_de_duplication() {
        // C# `GetPersonRecommendations` asks for `itemLimit + 2` with
        // `EnableGroupByMetadataKey`, and `PrepareFilterQuery` adds 4 more:
        // `itemLimit + 6` rows reach `DistinctBy(Imdb).Take(itemLimit)`.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x7a1)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let played = Uuid::from_u128(0x7a2);
        seed_movie(&db, played, "Played", "Drama").await;
        credit_person(&db, played, "Chris Maker", "Director").await;
        // Four editions of one film take the first four rows: `itemLimit + 2`
        // reads only them, so the second film needs the `+ 4`.
        let editions: Vec<Uuid> = (0..4).map(|i| Uuid::from_u128(0x7a3 + i)).collect();
        for (i, &edition) in editions.iter().enumerate() {
            seed_movie(&db, edition, &format!("Directed (Edition {i})"), "Western").await;
            credit_person(&db, edition, "Chris Maker", "Director").await;
            crate::test_support::seed_provider_id(&db, edition, "Imdb", "tt0000001").await;
        }
        let another = Uuid::from_u128(0x7a8);
        seed_movie(&db, another, "Zulu Directed", "Western").await;
        credit_person(&db, another, "Chris Maker", "Director").await;
        let mut library = editions.clone();
        library.extend([played, another]);
        crate::test_support::seed_library_over(&db, &library).await;
        seed_user_data(&db, user_id, played, true, None).await;

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 6, 2, &DtoOptions::default())
            .await
            .expect("recommendations");
        let directed_by = recs
            .iter()
            .find(|r| r.recommendation_type == RecommendationType::HasDirectorFromRecentlyPlayed)
            .expect("a directed-by category");
        let films = names(&directed_by.items);
        assert_eq!(films.len(), 2, "one edition, then the next film: {films:?}");
        assert!(films.contains(&"Zulu Directed".to_owned()), "{films:?}");
    }

    /// Seeds `count` movies named `<prefix> <i>`, each in a genre of its own
    /// that one unplayed candidate shares, so each makes one "similar to"
    /// category. Returns the baselines and every seeded id.
    async fn baselines_with_candidates(
        db: &Database,
        prefix: &str,
        first_id: u128,
        count: u128,
    ) -> (Vec<Uuid>, Vec<Uuid>) {
        let mut baselines = Vec::new();
        let mut all = Vec::new();
        for i in 0..count {
            let baseline = Uuid::from_u128(first_id + 2 * i);
            let candidate = Uuid::from_u128(first_id + 2 * i + 1);
            let genre = format!("{prefix} Genre {i}");
            seed_movie(db, baseline, &format!("{prefix} {i}"), &genre).await;
            seed_movie(db, candidate, &format!("{prefix} Candidate {i}"), &genre).await;
            baselines.push(baseline);
            all.extend([baseline, candidate]);
        }
        (baselines, all)
    }

    /// How many categories of `kind` the recommendations hold.
    fn categories_of(recs: &[SimilarItemsRecommendation], kind: RecommendationType) -> usize {
        recs.iter()
            .filter(|r| r.recommendation_type == kind)
            .count()
    }

    #[tokio::test]
    async fn the_recently_played_baselines_read_four_rows_past_their_limit() {
        // C# `GetMovieRecommendationsAsync`: `Limit = 7` with
        // `EnableGroupByMetadataKey`, which `PrepareFilterQuery` makes 11.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x7b0)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let (played, all) = baselines_with_candidates(&db, "Played", 0x7c00, 9).await;
        crate::test_support::seed_library_over(&db, &all).await;
        for &movie in &played {
            seed_user_data(&db, user_id, movie, true, Some(chrono::Utc::now())).await;
        }

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 20, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        assert_eq!(
            categories_of(&recs, RecommendationType::SimilarToRecentlyPlayed),
            9,
            "all nine played movies fit in 7 + 4 rows"
        );
    }

    #[tokio::test]
    async fn the_liked_baselines_read_four_rows_past_their_limit() {
        // C# `GetMovieRecommendationsAsync`: `Limit = 10` with
        // `EnableGroupByMetadataKey`, which `PrepareFilterQuery` makes 14.
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x7d0)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let (liked, all) = baselines_with_candidates(&db, "Liked", 0x7e00, 12).await;
        crate::test_support::seed_library_over(&db, &all).await;
        let config: Arc<dyn ServerConfigurationManager> = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let user_data = crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), config);
        for &movie in &liked {
            user_data
                .save_user_data(
                    user_id,
                    movie,
                    &ferrofin_model::dto::UpdateUserItemDataDto {
                        is_favorite: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("favourite");
        }

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 20, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        assert_eq!(
            categories_of(&recs, RecommendationType::SimilarToLikedItem),
            12,
            "all twelve liked movies fit in 10 + 4 rows"
        );
    }

    #[tokio::test]
    async fn a_liked_movie_like_programme_baseline_is_scored_as_a_movie() {
        // C# `GetSimilarItemsRecommendationsAsync` hands every baseline to the
        // one batch provider, `MovieSimilarItemsProvider`: weighted, unplayed
        // only. The programme's own flat genre/tag provider would answer the
        // played genre match and miss the director match.
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE200)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let programme = Uuid::from_u128(0xE201);
        let genre_match = Uuid::from_u128(0xE202);
        let director_match = Uuid::from_u128(0xE203);
        seed_kind(
            &db,
            programme,
            BaseItemKind::LiveTvProgram,
            "Liked Airing",
            "SciFi",
        )
        .await;
        let mut row = crate::test_support::fetch_item(&db, programme).await;
        row.is_movie = true;
        crate::test_support::save_item(&db, &row).await;
        seed_movie(&db, genre_match, "Genre Match", "SciFi").await;
        seed_movie(&db, director_match, "Director Match", "Drama").await;
        credit_person(&db, programme, "Shared Director", "Director").await;
        credit_person(&db, director_match, "Shared Director", "Director").await;
        crate::test_support::seed_library_over(&db, &[programme, genre_match, director_match])
            .await;
        seed_user_data(&db, user_id, genre_match, true, Some(chrono::Utc::now())).await;
        let config: Arc<dyn ServerConfigurationManager> = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(true),
        });
        crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), config.clone())
            .save_user_data(
                user_id,
                programme,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    is_favorite: Some(true),
                    ..Default::default()
                },
            )
            .await
            .expect("favourite");

        let recs = manager(&db)
            .with_configuration(config)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 20, 8, &DtoOptions::default())
            .await
            .expect("recommendations");
        let liked = recs
            .iter()
            .find(|c| c.recommendation_type == RecommendationType::SimilarToLikedItem)
            .expect("a category for the liked programme");
        assert_eq!(liked.baseline_item_name, "Liked Airing");
        assert_eq!(names(&liked.items), ["Director Match"]);
    }

    #[tokio::test]
    async fn a_category_fills_from_any_baselines_window_its_baseline_scored() {
        // C# `GetBatchSimilarItemsAsync` filters the union of every baseline's
        // top `limit * 3` once, then picks each category from the accessible
        // rows its own baseline scored (`MovieSimilarItemsProvider.cs:191-199`),
        // not from its own window alone. Alpha's window (limit 1, so 3 rows) is
        // three played films; Bravo's window brings in the unplayed one Alpha
        // also scored, so Alpha's category is that film, not empty.
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE300)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let alpha = Uuid::from_u128(0xE301);
        let bravo = Uuid::from_u128(0xE302);
        let shared = Uuid::from_u128(0xE303);
        let played = [0xE304, 0xE305, 0xE306].map(Uuid::from_u128);
        seed_movie(&db, alpha, "Alpha", "Western").await;
        credit_person(&db, alpha, "Alpha Director", "Director").await;
        for (i, &id) in played.iter().enumerate() {
            seed_movie(&db, id, &format!("Watched {i}"), "Western").await;
            credit_person(&db, id, "Alpha Director", "Director").await;
            seed_user_data(&db, user_id, id, true, Some(chrono::Utc::now())).await;
        }
        seed_movie(&db, bravo, "Bravo", "Noir").await;
        credit_person(&db, bravo, "Bravo Director", "Director").await;
        // Alpha scores it 10 (the genre), Bravo 50 (the director).
        seed_movie(&db, shared, "Shared", "Western").await;
        credit_person(&db, shared, "Bravo Director", "Director").await;
        let mut all = vec![alpha, bravo, shared];
        all.extend(played);
        crate::test_support::seed_library_over(&db, &all).await;
        let config: Arc<dyn ServerConfigurationManager> = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let user_data = crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), config);
        for liked in [alpha, bravo] {
            user_data
                .save_user_data(
                    user_id,
                    liked,
                    &ferrofin_model::dto::UpdateUserItemDataDto {
                        is_favorite: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("favourite");
        }

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 20, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        let mut liked: Vec<(String, Vec<String>)> = recs
            .iter()
            .filter(|c| c.recommendation_type == RecommendationType::SimilarToLikedItem)
            .map(|c| (c.baseline_item_name.clone(), names(&c.items)))
            .collect();
        liked.sort();
        assert_eq!(
            liked,
            [
                ("Alpha".to_owned(), vec!["Shared".to_owned()]),
                ("Bravo".to_owned(), vec!["Shared".to_owned()]),
            ]
        );
    }

    #[tokio::test]
    async fn a_category_reaches_no_further_than_the_windows_and_ties_go_by_id() {
        // The union is cut from each baseline's top `limit * 3` by score, ties
        // by `Id`: past every window nothing is picked, so Alpha (three played
        // films ahead of `Outside`) gets no category, as upstream's batch
        // answers. Charlie's two equal candidates come in `Id` order.
        use ferrofin_traits::library::UserDataManager as _;
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0xE320)).await;
        grant_all_folders(&db, &user).await;
        let user_id = Uuid::parse_str(&user.id).expect("user id");
        let alpha = Uuid::from_u128(0xE321);
        let outside = Uuid::from_u128(0xE322);
        let charlie = Uuid::from_u128(0xE323);
        let (tie_first, tie_second) = (Uuid::from_u128(0xE324), Uuid::from_u128(0xE325));
        let played = [0xE326, 0xE327, 0xE328].map(Uuid::from_u128);
        seed_movie(&db, alpha, "Alpha", "Western").await;
        credit_person(&db, alpha, "Alpha Director", "Director").await;
        for (i, &id) in played.iter().enumerate() {
            seed_movie(&db, id, &format!("Watched {i}"), "Western").await;
            credit_person(&db, id, "Alpha Director", "Director").await;
            seed_user_data(&db, user_id, id, true, Some(chrono::Utc::now())).await;
        }
        seed_movie(&db, outside, "Outside", "Western").await;
        seed_movie(&db, charlie, "Charlie", "Mystery").await;
        // Seeded in reverse, so neither the save order nor the name decides.
        seed_movie(&db, tie_second, "Tie Second", "Mystery").await;
        seed_movie(&db, tie_first, "Tie First", "Mystery").await;
        let mut all = vec![alpha, outside, charlie, tie_first, tie_second];
        all.extend(played);
        crate::test_support::seed_library_over(&db, &all).await;
        let config: Arc<dyn ServerConfigurationManager> = Arc::new(FakeConfig {
            external: std::sync::atomic::AtomicBool::new(false),
        });
        let user_data = crate::user_data_manager::FerrofinUserDataManager::new(db.clone(), config);
        for liked in [alpha, charlie] {
            user_data
                .save_user_data(
                    user_id,
                    liked,
                    &ferrofin_model::dto::UpdateUserItemDataDto {
                        is_favorite: Some(true),
                        ..Default::default()
                    },
                )
                .await
                .expect("favourite");
        }

        let recs = manager(&db)
            .get_movie_recommendations(Some(user_id), Uuid::nil(), 20, 1, &DtoOptions::default())
            .await
            .expect("recommendations");
        let liked: Vec<(String, Vec<String>)> = recs
            .iter()
            .filter(|c| c.recommendation_type == RecommendationType::SimilarToLikedItem)
            .map(|c| (c.baseline_item_name.clone(), names(&c.items)))
            .collect();
        assert_eq!(
            liked,
            [("Charlie".to_owned(), vec!["Tie First".to_owned()])]
        );
    }

    #[tokio::test]
    async fn person_categories_are_queried_only_as_the_round_robin_needs_them() {
        // C# `GetPersonRecommendations` is a `yield return` iterator pulled by
        // `MoveNext`: with one category wanted, one actor is looked up, not ten.
        let db = test_db().await;
        let user = seed_user(&db, Uuid::from_u128(0x721)).await;
        grant_all_folders(&db, &user).await;
        let film = Uuid::from_u128(0x722);
        seed_movie(&db, film, "Film", "Drama").await;
        crate::test_support::seed_library_over(&db, &[film]).await;
        credit_person(&db, film, "Actor 0", "Actor").await;
        let actors: Vec<String> = Vec::from_fn(10, |i| format!("Actor {i}"));
        let mut directors =
            PersonCursor::new(&[], RecommendationType::HasDirectorFromRecentlyPlayed);
        let mut actor_cursor =
            PersonCursor::new(&actors, RecommendationType::HasActorFromRecentlyPlayed);

        let mgr = manager(&db);
        let kinds = mgr.movie_candidate_kinds().await;
        let out = mgr
            .round_robin_categories(
                [Vec::new(), Vec::new()],
                [&mut directors, &mut actor_cursor],
                1,
                &PersonQuery {
                    item_limit: 5,
                    user: &Arc::new(user),
                    movie_kinds: &kinds,
                },
            )
            .await
            .expect("round robin");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].baseline_item_name, "Actor 0");
        assert_eq!(actor_cursor.next, 1, "only the first actor was queried");
    }
}
