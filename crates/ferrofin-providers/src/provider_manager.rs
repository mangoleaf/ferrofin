//! The [`ProviderManager`] trait implementation — port of the
//! `MediaBrowser.Providers.Manager.ProviderManager` surface.
//!
//! Scope note: the C# `ProviderManager` couples metadata *refresh orchestration*
//! to the library item store and the image-saving pipeline. Ferrofin splits that
//! — the scan/refresh pipeline lives in `ferrofin-core`'s library scanner, and
//! this type carries the client-facing surface: remote search ("Identify"),
//! remote images ("Choose Image"), the external-id descriptor set, and the
//! external-URL ("Links") table.

/// The folder (under the item-art root) where earlier builds stored every
/// album's cover as an immutable copy that the album and each of its tracks
/// named. No build writes there any more: a library scan replaces each row
/// still naming one with the image upstream gives the item. Its files are
/// kept when a row is removed, as an album's rows not yet scanned again may
/// still name the same file.
pub const SHARED_ALBUM_ARTWORK_DIR: &str = "album-covers";

/// Whether `path` is one of the shared album covers in
/// [`SHARED_ALBUM_ARTWORK_DIR`] (`…/album-covers/{album}/{file}`), told by
/// that layout rather than today's metadata root, which may have moved since
/// the row was stored.
#[must_use]
pub fn is_shared_album_artwork(path: &str) -> bool {
    std::path::Path::new(path)
        .parent()
        .and_then(std::path::Path::parent)
        .and_then(std::path::Path::file_name)
        .is_some_and(|name| name == SHARED_ALBUM_ARTWORK_DIR)
}

/// `FileSystem.DeleteFile` of an image's file, which `BaseItem.DeleteImageAsync`
/// runs before it removes the image ([`settle_image_unlink`]).
fn delete_image_file(path: &str) -> Result<(), ServiceError> {
    let file = std::path::Path::new(path);
    settle_image_unlink(file, std::fs::remove_file(file))
}

/// The answer `File.Delete` gives on Linux for `unlinked`, the unlink of
/// `file` (dotnet/runtime `FileSystem.Unix` `DeleteFile`, as the subtitle
/// delete ports it): a file already gone is nothing to do while its folder
/// exists; a missing folder, or a folder in the path that is a file, is the
/// `DirectoryNotFoundException` `ExceptionMiddleware` answers with `404`;
/// anything else fails the delete.
fn settle_image_unlink(
    file: &std::path::Path,
    unlinked: std::io::Result<()>,
) -> Result<(), ServiceError> {
    use std::io::ErrorKind;
    let folder_missing = |reason: &str| {
        // The 404 is not logged where it is answered; name the file here.
        tracing::debug!(path = %file.display(), reason, "image folder not found");
        ServiceError::not_found("image folder not found")
    };
    match unlinked {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if file.parent().is_some_and(std::path::Path::is_dir) {
                Ok(())
            } else {
                Err(folder_missing("no such folder"))
            }
        }
        Err(error) if error.kind() == ErrorKind::NotADirectory => {
            Err(folder_missing("a folder in the path is a file"))
        }
        // A read-only mount answers `EROFS` before it looks the file up, so a
        // file already gone is no error when an `lstat` finds nothing either
        // (dotnet/runtime issue 22382); anything else at the path still fails.
        Err(error)
            if error.kind() == ErrorKind::ReadOnlyFilesystem
                && std::fs::symlink_metadata(file)
                    .is_err_and(|stat| stat.kind() == ErrorKind::NotFound) =>
        {
            Ok(())
        }
        Err(error) => Err(ServiceError::backend(format!(
            "delete image file {}: {error}",
            file.display()
        ))),
    }
}

use ferrofin_util::directory_path::DirectoryPath;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_model::configuration::{MetadataOptions, MetadataPluginSummary};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::entities::{ImageType, MetadataField};
use ferrofin_model::extensions::order_by_language_descending;
use ferrofin_model::net::mime_types;
use ferrofin_model::providers::{
    ExternalIdInfo, ImageProviderInfo, RemoteImageInfo, RemoteImageQuery, RemoteSearchResult,
};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::{ItemImageInfo, file_date_modified};
use ferrofin_traits::persistence::{
    ChapterRepository, ItemPersistenceService, ItemRepository, ItemTypeLookup, OwnerExtrasRefresh,
    PlaylistMember, ScannedPlaylist,
};
use ferrofin_traits::providers::{
    GeneratedImageProvider, ItemUpdateType, MetadataRefreshMode, MetadataRefreshOptions,
    ProviderManager, RefreshPriority, RemoteSearchRequest,
};
use ferrofin_traits::stubs::{
    ImageDownloadFailureAction, SchedulesDirectImages, is_schedules_direct_url,
};
use uuid::Uuid;

use crate::error::ProvidersError;
use crate::image_download::ImageFetchError;
use crate::library_options::{
    channel_fetcher_override, fetcher_names, image_fetcher_enabled, metadata_fetcher_enabled,
};
use crate::long_text::{self, FileNames};
use crate::metadata_merge::MetadataResult;
use crate::refresh_plan::{
    FileFacts, ImageFetch, ItemRefreshPlan, LocalMetadataFile, LocalMetadataFormat, PassOutcome,
    ProbeKind, RefreshRequest, StoredState, decide_save, plan_item_refresh,
};
use crate::remote_fold::{RemoteAnswer, RemoteFold, ask_dynamic, dynamic_sources, provider_order};
use crate::tmdb::{TmdbClient, TmdbDetails, TmdbImage, TmdbKind};
use ferrofin_db::entities::base_items::{BaseItemEntity, item_values_of};

/// A [`RemoteSearchProvider`] backed by TMDB (the "Identify" flow). One instance
/// searches a single kind (movie or series), so it is registered once per kind.
pub struct TmdbSearchProvider {
    tmdb: Arc<TmdbClient>,
    kind: TmdbKind,
    supported: BaseItemKind,
}

impl TmdbSearchProvider {
    /// A TMDB search provider for `kind` (`Movie` or `Series`).
    #[must_use]
    pub fn new(tmdb: Arc<TmdbClient>, kind: TmdbKind) -> Self {
        let supported = match kind {
            TmdbKind::Movie => BaseItemKind::Movie,
            TmdbKind::Series => BaseItemKind::Series,
        };
        Self {
            tmdb,
            kind,
            supported,
        }
    }
}

#[async_trait]
impl RemoteSearchProvider for TmdbSearchProvider {
    // The trait fixes the return as `&str`; the literal is unavoidably behind it.
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "TheMovieDb"
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == self.supported
    }

    /// `TmdbMovieProvider.Order => 1` (`Movies/TmdbMovieProvider.cs:48`) and
    /// `TmdbSeriesProvider.Order => 1` (`TV/TmdbSeriesProvider.cs:52`) — the
    /// two kinds this instance can be built for both declare 1.
    fn default_order(&self) -> i32 {
        1
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let search_info = &request.search_info;
        let language = crate::tmdb::normalize_language(
            search_info.metadata_language.as_deref(),
            search_info.metadata_country_code.as_deref(),
        );
        let language = language.as_deref();
        let ids = search_info.provider_ids.as_ref();

        // 1. A `Tmdb` id already on the item pins the title exactly — one
        //    result, straight from `/movie|tv/{id}`, and no name search.
        //    A padded id (` 603 `) still pins it: see
        //    `parse_numeric_provider_id` for why `int.Parse`/`Convert.ToInt32`
        //    accept the whitespace that `str::parse` alone rejects.
        //    (Those same C# calls THROW on a NON-NUMERIC value and take the
        //    whole provider down with it; we fall through to the remaining
        //    branches instead — Jellyfin bug, not a behaviour to port.)
        if let Some(tmdb_id) = provider_id_of(ids, "Tmdb").and_then(parse_numeric_provider_id)
            && let Some(details) = self
                .tmdb
                .details_for_locale(
                    self.kind,
                    tmdb_id,
                    language,
                    search_info.metadata_country_code.as_deref(),
                )
                .await
        {
            return Ok(vec![self.pinned_result(tmdb_id, details)]);
        }

        // 2./3. Else an `Imdb` id, else a `Tvdb` id, resolved through TMDB's
        //       `/find` — the order both `TmdbMovieProvider` and
        //       `TmdbSeriesProvider` use. Once `/find` answers, even with no
        //       rows, the C# provider returns them rather than falling back to
        //       a name search (`if (movieResults is null)` / `if (tvResults is
        //       not null)`); only a request that produced no payload at all
        //       moves on to the next branch.
        // `FindByExternalIdAsync`'s `language` argument is NOT the same value on
        // the two providers: `TmdbMovieProvider.cs:96-101`/`:106-111` pass
        // `TmdbUtils.GetImageLanguagesParam(...)` (so TMDB's `/find` sees
        // `language=en,null`), while `TmdbSeriesProvider.cs:73` passes the bare
        // `MetadataLanguage`. Upstream's asymmetry, ported as-is, and so is
        // `FindByExternalIdAsync`'s own `NormalizeLanguage` over the whole
        // string, which upper-cases what follows a region's hyphen
        // (`pt-BR,null,en` → `pt-BR,NULL,EN`).
        let country = search_info.metadata_country_code.as_deref();
        let find_language = match self.kind {
            TmdbKind::Movie => crate::tmdb::normalize_language(
                Some(&crate::tmdb::image_languages_param(
                    search_info.metadata_language.as_deref(),
                    country,
                )),
                country,
            ),
            TmdbKind::Series => language.map(ToOwned::to_owned),
        };
        for (key, source) in [("Imdb", "imdb_id"), ("Tvdb", "tvdb_id")] {
            let Some(external) = provider_id_of(ids, key) else {
                continue;
            };
            let Some(hits) = self
                .tmdb
                .find_by_external_id(self.kind, source, external, find_language.as_deref())
                .await
            else {
                continue;
            };
            return Ok(hits
                .into_iter()
                .map(|hit| {
                    let mut result = Self::hit_result(hit);
                    // `TmdbSeriesProvider` stamps the id it searched by back
                    // onto each row; `TmdbMovieProvider` does not.
                    if self.kind == TmdbKind::Series {
                        result
                            .provider_ids
                            .get_or_insert_with(indexmap::IndexMap::new)
                            .insert(key.to_owned(), external.to_owned());
                    }
                    result
                })
                .collect());
        }

        // 4. Nothing identifies the item: search by name.
        let Some(name) = search_info.name.as_deref().filter(|n| !n.is_empty()) else {
            return Ok(Vec::new());
        };
        // `TmdbMovieProvider` passes `searchInfo.Year` to `/search/movie`;
        // `TmdbSeriesProvider` leaves `SearchSeriesAsync`'s `year` at its `0`
        // default, so a series Identify search is deliberately unfiltered.
        let year = match self.kind {
            TmdbKind::Movie => search_info.year,
            TmdbKind::Series => None,
        };
        let hits = self.tmdb.search(self.kind, name, year, language).await;
        Ok(hits.into_iter().map(Self::hit_result).collect())
    }
}

impl TmdbSearchProvider {
    /// One `/search/*` or `/find/*` row as an Identify candidate — the C#
    /// name-search loop for movies, `MapSearchTvToRemoteSearchResult` for
    /// series. Both set `PremiereDate` and `ProductionYear` from the same date:
    /// the release date for a movie, the first air date for a series
    /// (jellyfin/jellyfin#16144).
    fn hit_result(hit: crate::tmdb::TmdbSearchHit) -> RemoteSearchResult {
        RemoteSearchResult {
            name: hit.name,
            production_year: hit.year,
            premiere_date: hit.premiere_date.as_deref().and_then(parse_ymd),
            image_url: hit.poster_url,
            overview: hit.overview,
            provider_ids: Some(indexmap::IndexMap::from([(
                "Tmdb".to_owned(),
                hit.tmdb_id.to_string(),
            )])),
            search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
            ..RemoteSearchResult::default()
        }
    }

    /// The single candidate a `Tmdb` id resolves to — the C# `GetMovieAsync`
    /// branch / `MapTvShowToRemoteSearchResult`. Both carry the IMDb id when
    /// TMDB knows it; the series mapper adds the TVDB id too. Both set
    /// `ProductionYear` from the release / first air date.
    fn pinned_result(&self, tmdb_id: i64, details: TmdbDetails) -> RemoteSearchResult {
        let mut provider_ids = indexmap::IndexMap::from([("Tmdb".to_owned(), tmdb_id.to_string())]);
        // `TrySetProviderId` — only when TMDB actually has the id.
        if let Some(imdb) = details.imdb_id.filter(|v| !v.is_empty()) {
            provider_ids.insert("Imdb".to_owned(), imdb);
        }
        if self.kind == TmdbKind::Series
            && let Some(tvdb) = details.tvdb_id.filter(|v| !v.is_empty())
        {
            provider_ids.insert("Tvdb".to_owned(), tvdb);
        }
        RemoteSearchResult {
            name: details.name,
            production_year: details.production_year,
            premiere_date: details.premiere_date.as_deref().and_then(parse_ymd),
            image_url: details.poster_url,
            overview: details.overview,
            provider_ids: Some(provider_ids),
            search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
            ..RemoteSearchResult::default()
        }
    }
}

/// A [`RemoteSearchProvider`] backed by TheTVDB — the "Identify" flow for TV
/// series. Returns candidates carrying their `Tvdb` provider id.
pub struct TvdbSearchProvider {
    tvdb: Arc<crate::tvdb::TvdbClient>,
    localization: Option<Arc<dyn ferrofin_traits::localization::LocalizationManager>>,
}

impl TvdbSearchProvider {
    /// A TVDB series search provider.
    #[must_use]
    pub fn new(tvdb: Arc<crate::tvdb::TvdbClient>) -> Self {
        Self {
            tvdb,
            localization: None,
        }
    }

    /// The culture table that maps the lookup's metadata language onto
    /// TheTVDB's ISO 639-2 translation keys, so results rank by their name in
    /// that language. Without it they rank by their own name.
    #[must_use]
    pub fn with_localization(
        mut self,
        localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    ) -> Self {
        self.localization = Some(localization);
        self
    }
}

#[async_trait]
impl RemoteSearchProvider for TvdbSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "TheTVDB"
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == BaseItemKind::Series
    }

    /// No oracle value exists: 10.11.8 ships **no** TVDB provider (TheTVDB is
    /// an out-of-tree .NET plugin upstream, and compiled in here), so there is
    /// no `IHasOrder` to port. It therefore takes `GetDefaultOrder`'s value for
    /// a provider that declares none — the inherited 50, spelled out rather
    /// than inherited silently so the absence of an oracle is on the record.
    fn default_order(&self) -> i32 {
        50
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let search_info = &request.search_info;
        let ids = search_info.provider_ids.as_ref();
        let mut pinned = provider_id_of(ids, "Tvdb")
            .and_then(parse_numeric_provider_id)
            .filter(|id| *id > 0);
        let mut has_remote_id = false;
        for source in ["Imdb", "Zap2It", "Tmdb"] {
            if pinned.is_some() {
                break;
            }
            if let Some(id) = provider_id_of(ids, source).filter(|id| !id.trim().is_empty()) {
                has_remote_id = true;
                pinned = self.tvdb.series_by_remote_id(id).await;
            }
        }
        if let Some(id) = pinned {
            let Some(details) = self.tvdb.series_details(id, "usa").await else {
                return Ok(Vec::new());
            };
            let images = self.tvdb.series_images(&details).await;
            let mut provider_ids = indexmap::IndexMap::from([("Tvdb".to_owned(), id.to_string())]);
            for (key, value) in [
                ("Imdb", details.imdb_id),
                ("Tmdb", details.tmdb_id),
                ("Zap2It", details.zap2it_id),
            ] {
                if let Some(value) = value {
                    provider_ids.insert(key.to_owned(), value);
                }
            }
            return Ok(vec![RemoteSearchResult {
                name: details.name,
                overview: details.overview,
                production_year: details.production_year,
                image_url: images
                    .into_iter()
                    .find(|image| image.image_type == ImageType::Primary)
                    .map(|image| image.url),
                provider_ids: Some(provider_ids),
                search_provider_name: Some(self.name().to_owned()),
                ..RemoteSearchResult::default()
            }]);
        }
        if has_remote_id {
            return Ok(Vec::new());
        }

        let Some(name) = search_info.name.as_deref().filter(|n| !n.is_empty()) else {
            return Ok(Vec::new());
        };
        let language = search_info.metadata_language.clone().unwrap_or_default();
        let names = self.localization.as_ref().map_or_else(Vec::new, |l| {
            crate::tvdb::three_letter_language_names(&l.get_cultures(), &language)
        });
        Ok(self
            .tvdb
            .search(name, search_info.year, &language, &names)
            .await
            .into_iter()
            .map(|hit| RemoteSearchResult {
                name: Some(hit.name),
                production_year: hit.year,
                image_url: hit.image_url,
                overview: hit.overview,
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tvdb".to_owned(),
                    hit.tvdb_id.to_string(),
                )])),
                search_provider_name: Some("TheTVDB".to_owned()),
                ..RemoteSearchResult::default()
            })
            .collect())
    }
}

/// A [`RemoteSearchProvider`] over TMDB's *collections* — the "Identify" flow
/// for a box set. Port of `TmdbBoxSetProvider.GetSearchResults`.
pub struct TmdbBoxSetSearchProvider {
    tmdb: Arc<TmdbClient>,
}

impl TmdbBoxSetSearchProvider {
    /// A TMDB collection search provider.
    #[must_use]
    pub fn new(tmdb: Arc<TmdbClient>) -> Self {
        Self { tmdb }
    }
}

#[async_trait]
impl RemoteSearchProvider for TmdbBoxSetSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "TheMovieDb"
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == BaseItemKind::BoxSet
    }

    /// `TmdbBoxSetProvider` implements `IRemoteMetadataProvider<BoxSet,…>` and
    /// **not** `IHasOrder` (`BoxSets/TmdbBoxSetProvider.cs:20`), so upstream
    /// gives it `GetDefaultOrder`'s 50 — deliberately NOT the 1 its sibling
    /// movie/series providers declare.
    fn default_order(&self) -> i32 {
        50
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let search_info = &request.search_info;
        let language = crate::tmdb::normalize_language(
            search_info.metadata_language.as_deref(),
            search_info.metadata_country_code.as_deref(),
        );
        let language = language.as_deref();

        // A `Tmdb` collection id pins the box set exactly: `TmdbBoxSetProvider`
        // short-circuits on `tmdbId > 0` and returns that one collection — or
        // nothing at all when TMDB has no such collection — without ever
        // running the name search. A padded id still pins it — see
        // `parse_numeric_provider_id`. (C#'s `Convert.ToInt32` throws on a
        // NON-NUMERIC id and takes the provider down with it; we fall through
        // to the name search instead — Jellyfin bug, not a behaviour to port.)
        if let Some(tmdb_id) = provider_id_of(search_info.provider_ids.as_ref(), "Tmdb")
            .and_then(parse_numeric_provider_id)
            .filter(|id| *id > 0)
        {
            let Some(collection) = self.tmdb.collection(tmdb_id, language).await else {
                return Ok(Vec::new());
            };
            return Ok(vec![RemoteSearchResult {
                name: Some(collection.name),
                // `GetPosterUrl(collection.PosterPath)` — TMDB's own pick only.
                image_url: collection.poster_url,
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    collection.tmdb_id.to_string(),
                )])),
                search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
                ..RemoteSearchResult::default()
            }]);
        }

        let Some(name) = search_info.name.as_deref().filter(|n| !n.is_empty()) else {
            return Ok(Vec::new());
        };
        Ok(self
            .tmdb
            .search_collection(name, language)
            .await
            .into_iter()
            .map(|hit| RemoteSearchResult {
                name: Some(hit.name),
                // No `Overview`: `TmdbBoxSetProvider.GetSearchResults` builds
                // its rows from Name/SearchProviderName/ImageUrl/Tmdb only —
                // the collection's overview is applied to the BoxSet entity in
                // `GetMetadata`, never to a search DTO.
                image_url: hit.poster_url,
                // C# `TmdbBoxSetProvider` sets `MetadataProvider.Tmdb` on the
                // box set itself — `TmdbCollection` is the key a *movie* uses
                // to point at its collection, and is not read back for a
                // BoxSet by the links table or the image path.
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    hit.tmdb_id.to_string(),
                )])),
                search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
                ..RemoteSearchResult::default()
            })
            .collect())
    }
}

/// A [`RemoteSearchProvider`] backed by OMDb — the "Identify" flow's IMDb-keyed
/// candidates. Port of `OmdbItemProvider.GetSearchResults`, using the shared
/// API key unless the operator supplies an override.
pub struct OmdbSearchProvider {
    omdb: Arc<crate::omdb::OmdbClient>,
    kind: crate::omdb::OmdbKind,
    supported: BaseItemKind,
}

impl OmdbSearchProvider {
    /// An OMDb search provider for `kind` (movie, series or episode).
    #[must_use]
    pub fn new(omdb: Arc<crate::omdb::OmdbClient>, kind: crate::omdb::OmdbKind) -> Self {
        let supported = match kind {
            crate::omdb::OmdbKind::Movie => BaseItemKind::Movie,
            crate::omdb::OmdbKind::Series => BaseItemKind::Series,
            crate::omdb::OmdbKind::Episode => BaseItemKind::Episode,
        };
        Self {
            omdb,
            kind,
            supported,
        }
    }

    /// An OMDb search provider for trailers — the
    /// `IRemoteMetadataProvider<Trailer, TrailerInfo>` face of
    /// `OmdbItemProvider`, whose `GetSearchResultsInternal` maps a
    /// `TrailerInfo` to OMDb's `type=movie` (the `_ => "movie"` arm).
    #[must_use]
    pub fn for_trailers(omdb: Arc<crate::omdb::OmdbClient>) -> Self {
        Self {
            omdb,
            kind: crate::omdb::OmdbKind::Movie,
            supported: BaseItemKind::Trailer,
        }
    }
}

#[async_trait]
impl RemoteSearchProvider for OmdbSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "The Open Movie Database"
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == self.supported
    }

    /// Two different C# classes, two different orders:
    /// `OmdbItemProvider.Order => 2` (`Omdb/OmdbItemProvider.cs:56`) serves
    /// movie/series/trailer, while `OmdbEpisodeProvider.Order => 1`
    /// (`Omdb/OmdbEpisodeProvider.cs:33`) serves episodes.
    fn default_order(&self) -> i32 {
        if self.supported == BaseItemKind::Episode {
            1
        } else {
            2
        }
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let search_info = &request.search_info;
        // An id already on the item resolves it exactly; only a nameless item
        // with no id has nothing to search on at all.
        // Season/Episode narrow the query ONLY for an episode search; on a
        // movie or series they would ask OMDb for a record that does not
        // exist. Note that an episode search additionally needs the SERIES'
        // IMDb id (C# reads `SeriesProviderIds`, not the episode's own, because
        // OMDb keys a season listing by the series) — `ItemLookupInfo` carries
        // no such field and no `OmdbKind::Episode` provider is registered, so
        // that branch is unreachable until both exist.
        let is_episode = self.kind == crate::OmdbKind::Episode;
        let known = crate::OmdbSearchKey {
            // A blank id is no id (`string.IsNullOrWhiteSpace(imdbId)`); jellyfin-web
            // sends "" for every id field left empty.
            imdb_id: provider_id_of(search_info.provider_ids.as_ref(), "Imdb")
                .filter(|_| !is_episode),
            season: is_episode
                .then_some(search_info.parent_index_number)
                .flatten(),
            episode: is_episode.then_some(search_info.index_number).flatten(),
        };
        let raw_name = search_info.name.as_deref().unwrap_or_default();
        if raw_name.is_empty() && known.imdb_id.is_none() {
            return Ok(Vec::new());
        }
        // `_libraryManager.ParseName(name)` — the raw name reaches OMDb only
        // after the year and the release clutter have been lifted out of it,
        // and an in-title year becomes the `&y=` filter when the caller did not
        // supply one. Skipped on the id branch, exactly as in C#, where the
        // whole block sits under `if (string.IsNullOrWhiteSpace(imdbId))`.
        let (name, year) = if known.imdb_id.is_none() && !raw_name.trim().is_empty() {
            let parsed =
                ferrofin_naming::video::video_resolver::parse_name(raw_name, naming_options());
            (parsed.name, search_info.year.or(parsed.year))
        } else {
            (raw_name.to_owned(), search_info.year)
        };
        Ok(self
            .omdb
            .search(self.kind, &name, year, &known)
            .await
            .into_iter()
            .map(|hit| RemoteSearchResult {
                production_year: hit.production_year(),
                premiere_date: hit.premiere_date(),
                image_url: hit.poster.clone(),
                provider_ids: hit
                    .imdb_id
                    .clone()
                    .map(|id| indexmap::IndexMap::from([("Imdb".to_owned(), id)])),
                name: hit.title,
                // `ResultToMetadataResult` echoes the caller's index numbers
                // back on every row (the Identify dialog carries an episode's
                // season/episode through the candidate list).
                index_number: search_info.index_number,
                parent_index_number: search_info.parent_index_number,
                search_provider_name: Some(OMDB_PROVIDER_NAME.to_owned()),
                ..RemoteSearchResult::default()
            })
            .collect())
    }
}

/// The shared naming options the providers' `ParseName` runs by (the OMDb
/// Identify search, the TVDB search, the box-set refresh).
pub(crate) fn naming_options() -> &'static ferrofin_naming::common::NamingOptions {
    ferrofin_naming::common::NamingOptions::shared()
}

/// The display name of the MusicBrainz providers (`Plugin.Name`).
const MUSICBRAINZ_PROVIDER_NAME: &str = fetcher_names::MUSICBRAINZ;
/// The display name of the TheAudioDb providers.
const AUDIODB_PROVIDER_NAME: &str = fetcher_names::AUDIODB;
/// The display name of the TMDB providers (`TmdbUtils.ProviderName`).
const TMDB_PROVIDER_NAME: &str = fetcher_names::TMDB;
/// The display name of the fanart.tv providers.
const FANART_PROVIDER_NAME: &str = fetcher_names::FANART;
/// The display name of the OMDb providers.
const OMDB_PROVIDER_NAME: &str = fetcher_names::OMDB;

/// `SaveInternal`'s restat of the path it saves (`MetadataService.cs:244-249`),
/// its directory arm: a directory has no `DateModified` (D2), as a person's or a
/// by-name item's metadata folder (gl-1586), the Playlists folder and a user's
/// Playlists view (gl-1625). A path that cannot be read keeps
/// the value, as upstream's missing entry does. A file's mtime is the scan's to
/// read.
pub async fn restat_directory(row: &mut BaseItemEntity) {
    if let Some(path) = row.path.as_deref().filter(|p| !p.is_empty())
        && tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir())
    {
        row.date_modified = None;
    }
}

/// A case-insensitive, non-empty provider-id lookup — the C# provider-id
/// dictionaries are `OrdinalIgnoreCase` and every `Get*Id` helper treats an
/// empty value as absent.
fn provider_id_of<'a>(ids: Option<&'a HashMap<String, String>>, key: &str) -> Option<&'a str> {
    ids?.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.trim().is_empty())
}

/// A numeric provider id parsed the way .NET parses it.
///
/// Every TMDB provider turns the stored id into an `int` with
/// `int.Parse(id, CultureInfo.InvariantCulture)` (`TmdbMovieProvider.cs:59`,
/// `TmdbPersonProvider.cs`) or `Convert.ToInt32(id, CultureInfo.InvariantCulture)`
/// (`TmdbSeriesProvider.cs:58`, `TmdbBoxSetProvider.cs:44`). Both resolve to
/// `NumberStyles.Integer` — `AllowLeadingWhite | AllowTrailingWhite | AllowLeadingSign`
/// — so a padded id (` 603 `, which is what pasting into the Identify dialog produces)
/// pins the title upstream. Rust's `str::parse` already takes the leading sign but
/// rejects the surrounding whitespace, so the trim is the whole difference: without it
/// a padded id silently falls through to the name search and Identify answers with the
/// wrong title.
fn parse_numeric_provider_id(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok()
}

/// `AlbumInfoExtensions.MusicBrainzId` (`AlbumInfoExtensions.cs:87-88`): the
/// `key` id in `ids` only when it can be one of that provider's
/// (`IsValidProviderId`), so another service's id under a MusicBrainz key
/// reads as no id and the caller falls back to the next source.
fn musicbrainz_id_of<'a>(ids: Option<&'a HashMap<String, String>>, key: &str) -> Option<&'a str> {
    provider_id_of(ids, key).filter(|id| crate::metadata_merge::is_valid_provider_id(key, id))
}

/// `AlbumInfoExtensions.GetReleaseId` / `GetReleaseGroupId`: the album's own
/// `key`, else the first contained song that carries one.
fn album_id_or_song_id(request: &RemoteSearchRequest, key: &str) -> Option<String> {
    musicbrainz_id_of(request.search_info.provider_ids.as_ref(), key)
        .or_else(|| {
            request
                .song_infos
                .iter()
                .find_map(|song| musicbrainz_id_of(song.base.provider_ids.as_ref(), key))
        })
        .map(str::to_owned)
}

/// `AlbumInfoExtensions.GetMusicBrainzArtistId(AlbumInfo)`: the album's
/// `MusicBrainzAlbumArtist`, else the artist's `MusicBrainzArtist` (from
/// `ArtistProviderIds`), else the first song's `MusicBrainzAlbumArtist`.
fn album_artist_mbid(request: &RemoteSearchRequest) -> Option<String> {
    musicbrainz_id_of(
        request.search_info.provider_ids.as_ref(),
        "MusicBrainzAlbumArtist",
    )
    .or_else(|| musicbrainz_id_of(request.artist_provider_ids.as_ref(), "MusicBrainzArtist"))
    .or_else(|| {
        request.song_infos.iter().find_map(|song| {
            musicbrainz_id_of(song.base.provider_ids.as_ref(), "MusicBrainzAlbumArtist")
        })
    })
    .map(str::to_owned)
}

/// `AlbumInfoExtensions.GetAlbumArtist`: the first non-empty album artist
/// across the contained songs, else the album's own first album artist.
fn album_artist_name(request: &RemoteSearchRequest) -> Option<&str> {
    request
        .song_infos
        .iter()
        .flat_map(|song| song.album_artists.iter())
        .map(String::as_str)
        .find(|name| !name.is_empty())
        .or_else(|| request.album_artists.first().map(String::as_str))
}

/// `AlbumInfoExtensions.GetMusicBrainzArtistId(ArtistInfo)`: the artist's own
/// `MusicBrainzArtist`, else the first song's `MusicBrainzAlbumArtist`.
fn artist_mbid(request: &RemoteSearchRequest) -> Option<String> {
    musicbrainz_id_of(
        request.search_info.provider_ids.as_ref(),
        "MusicBrainzArtist",
    )
    .or_else(|| {
        request.song_infos.iter().find_map(|song| {
            musicbrainz_id_of(song.base.provider_ids.as_ref(), "MusicBrainzAlbumArtist")
        })
    })
    .map(str::to_owned)
}

/// A MusicBrainz request of the "Identify" flow, failing the provider when
/// it fails, as the C# `HttpError` does (`MusicBrainzQueryExtensions.cs`).
/// A by-id lookup MusicBrainz answers with a 404 (or never sends, for a
/// malformed id) is no failure but `None` (`NotFoundAsNullAsync`), and the
/// search goes on to its next step. `what` names the request in the error.
async fn or_failed<T>(
    what: &str,
    request: impl std::future::Future<Output = T>,
) -> Result<T, ServiceError> {
    match crate::rate_limit::count_request_failures(request).await {
        (output, 0) => Ok(output),
        _ => Err(ServiceError::backend(format!("MusicBrainz {what} failed"))),
    }
}

/// Maps one MusicBrainz release hit into the "Identify" result shape — port of
/// `MusicBrainzAlbumProvider.GetReleaseResult`: title/date, the artist credits
/// (first = album artist, each with its `MusicBrainzArtist` id), and the
/// `MusicBrainzAlbum` + `MusicBrainzReleaseGroup` ids.
fn release_search_result(hit: crate::musicbrainz::ReleaseHit) -> RemoteSearchResult {
    let artists: Vec<RemoteSearchResult> = hit
        .artist_credits
        .into_iter()
        .map(|credit| RemoteSearchResult {
            name: credit.name,
            provider_ids: credit
                .artist_id
                .map(|id| indexmap::IndexMap::from([("MusicBrainzArtist".to_owned(), id)])),
            ..RemoteSearchResult::default()
        })
        .collect();
    let mut provider_ids = indexmap::IndexMap::from([("MusicBrainzAlbum".to_owned(), hit.id)]);
    if let Some(rg) = hit.release_group_id {
        provider_ids.insert("MusicBrainzReleaseGroup".to_owned(), rg);
    }
    RemoteSearchResult {
        name: hit.title,
        // `ProductionYear = Date?.Year`, `PremiereDate = Date?.NearestDate` —
        // NOT the same nullability: a release MusicBrainz dates as `""` has no
        // year but still carries `DateTime.MinValue` as its nearest date.
        production_year: hit.date.year(),
        premiere_date: hit
            .date
            .nearest()
            .and_then(crate::musicbrainz::PartialDate::to_utc),
        search_provider_name: Some(MUSICBRAINZ_PROVIDER_NAME.to_owned()),
        album_artist: artists.first().cloned().map(Box::new),
        artists,
        provider_ids: Some(provider_ids),
        ..RemoteSearchResult::default()
    }
}

/// Maps one MusicBrainz artist hit into the "Identify" result shape — port of
/// `MusicBrainzArtistProvider.GetResultFromResponse`.
fn artist_search_result(hit: crate::musicbrainz::ArtistHit) -> RemoteSearchResult {
    RemoteSearchResult {
        name: hit.name,
        // `LifeSpan?.Begin?.Year` / `.NearestDate` — same split as the album
        // arm above.
        production_year: hit.begin.year(),
        premiere_date: hit
            .begin
            .nearest()
            .and_then(crate::musicbrainz::PartialDate::to_utc),
        search_provider_name: Some(MUSICBRAINZ_PROVIDER_NAME.to_owned()),
        provider_ids: Some(indexmap::IndexMap::from([(
            "MusicBrainzArtist".to_owned(),
            hit.id,
        )])),
        ..RemoteSearchResult::default()
    }
}

/// A [`RemoteSearchProvider`] over MusicBrainz releases — the "Identify" flow
/// for a `MusicAlbum`. Port of `MusicBrainzAlbumProvider.GetSearchResults`:
/// a known release id resolves exactly, a known release-group id expands to
/// its releases, else a lucene search by album title narrowed by the album
/// artist's MBID (`arid:`) or name (`artist:`).
pub struct MusicBrainzAlbumSearchProvider {
    musicbrainz: Arc<crate::musicbrainz::MusicBrainzClient>,
}

impl MusicBrainzAlbumSearchProvider {
    /// A MusicBrainz album search provider.
    #[must_use]
    pub fn new(musicbrainz: Arc<crate::musicbrainz::MusicBrainzClient>) -> Self {
        Self { musicbrainz }
    }
}

#[async_trait]
impl RemoteSearchProvider for MusicBrainzAlbumSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        MUSICBRAINZ_PROVIDER_NAME
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == BaseItemKind::MusicAlbum
    }

    /// `MusicBrainzAlbumProvider.Order => 0`
    /// (`MusicBrainz/MusicBrainzAlbumProvider.cs:41`) — it wants to be first.
    fn default_order(&self) -> i32 {
        0
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        // A release id on the item resolves it exactly
        // (`LookupReleaseOrNullAsync`); one MusicBrainz does not know (404)
        // or that is malformed falls through to the release group.
        if let Some(release_id) = album_id_or_song_id(request, "MusicBrainzAlbum")
            && let Some(hit) = or_failed(
                "release lookup",
                self.musicbrainz.lookup_release(&release_id),
            )
            .await?
        {
            return Ok(vec![release_search_result(hit)]);
        }
        // A release group MusicBrainz knows expands to every release in it,
        // even none; an unknown one falls through to the name search.
        if let Some(group_id) = album_id_or_song_id(request, "MusicBrainzReleaseGroup")
            && let Some(releases) = or_failed(
                "release group lookup",
                Box::pin(self.musicbrainz.release_group_releases(&group_id)),
            )
            .await?
        {
            return Ok(releases.into_iter().map(release_search_result).collect());
        }
        let name = request.search_info.name.as_deref().unwrap_or_default();
        let query = if let Some(arid) = album_artist_mbid(request) {
            format!("\"{name}\" AND arid:{arid}")
        } else {
            // "resolves search for 12\" Mixes": strip embedded quotes from the
            // title before phrasing it. (The C# appends a stray `c` after the
            // artist phrase — a typo that would add a bare term to the lucene
            // query; not reproduced.)
            let query_name = name.replace('"', "");
            let artist = album_artist_name(request).unwrap_or_default();
            format!("\"{query_name}\" AND artist:\"{artist}\"")
        };
        Ok(
            or_failed("release search", self.musicbrainz.find_releases(&query))
                .await?
                .into_iter()
                .map(release_search_result)
                .collect(),
        )
    }
}

/// A [`RemoteSearchProvider`] over MusicBrainz artists — the "Identify" flow
/// for a `MusicArtist`. Port of `MusicBrainzArtistProvider.GetSearchResults`:
/// a known artist id resolves exactly, else a phrase search by a non-blank
/// name, retried through `artistaccent:` when the name carries diacritics.
pub struct MusicBrainzArtistSearchProvider {
    musicbrainz: Arc<crate::musicbrainz::MusicBrainzClient>,
}

impl MusicBrainzArtistSearchProvider {
    /// A MusicBrainz artist search provider.
    #[must_use]
    pub fn new(musicbrainz: Arc<crate::musicbrainz::MusicBrainzClient>) -> Self {
        Self { musicbrainz }
    }
}

#[async_trait]
impl RemoteSearchProvider for MusicBrainzArtistSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        MUSICBRAINZ_PROVIDER_NAME
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == BaseItemKind::MusicArtist
    }

    /// `MusicBrainzArtistProvider.Order => 0`
    /// (`MusicBrainz/MusicBrainzArtistProvider.cs:41`, `IHasOrder` since
    /// v12.0) — first, like its album sibling.
    fn default_order(&self) -> i32 {
        0
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        // `LookupArtistOrNullAsync`: an id MusicBrainz does not know (404)
        // falls through to the name search.
        if let Some(artist_id) = artist_mbid(request)
            && let Some(hit) =
                or_failed("artist lookup", self.musicbrainz.lookup_artist(&artist_id)).await?
        {
            return Ok(vec![artist_search_result(hit)]);
        }
        let name = request.search_info.name.as_deref().unwrap_or_default();
        if name.trim().is_empty() {
            return Ok(Vec::new());
        }
        let phrase = format!("\"{name}\"");
        let hits = or_failed("artist search", self.musicbrainz.find_artists(&phrase)).await?;
        if !hits.is_empty() {
            return Ok(hits.into_iter().map(artist_search_result).collect());
        }
        if ferrofin_util::string_extensions::has_diacritics(name) {
            // Retry through the accent-preserving field.
            let accent = format!("artistaccent:\"{name}\"");
            let hits = or_failed("artist search", self.musicbrainz.find_artists(&accent)).await?;
            return Ok(hits.into_iter().map(artist_search_result).collect());
        }
        Ok(Vec::new())
    }
}

/// The TheAudioDb face of the "Identify" flow for a `MusicAlbum` /
/// `MusicArtist`. For an album, a port of `AudioDbAlbumProvider.
/// GetSearchResults`, which returns an empty set: TheAudioDb contributes to an
/// album only during the metadata fetch. For an artist, a port of v12.4's
/// `AudioDbArtistProvider.GetSearchResults`: by the artist's `AudioDbArtist`
/// id, else its MusicBrainz id, else its name.
pub struct AudioDbSearchProvider {
    supported: BaseItemKind,
    audiodb: Arc<crate::audiodb::AudioDbClient>,
}

impl AudioDbSearchProvider {
    /// A TheAudioDb search provider for `kind` (`MusicAlbum` or `MusicArtist`).
    #[must_use]
    pub fn new(kind: BaseItemKind, audiodb: Arc<crate::audiodb::AudioDbClient>) -> Self {
        Self {
            supported: kind,
            audiodb,
        }
    }
}

#[async_trait]
impl RemoteSearchProvider for AudioDbSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        AUDIODB_PROVIDER_NAME
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == self.supported
    }

    /// `AudioDbArtistProvider.Order => 1` (`AudioDb/AudioDbArtistProvider.cs:55`)
    /// and `AudioDbAlbumProvider.Order => 1` (`AudioDb/AudioDbAlbumProvider.cs:54`)
    /// — both kinds this instance can be built for declare 1, which puts
    /// TheAudioDb after the MusicBrainz providers (0) and before an unranked
    /// one (50).
    fn default_order(&self) -> i32 {
        1
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        if self.supported != BaseItemKind::MusicArtist {
            // `AudioDbAlbumProvider`:
            // `Task.FromResult(Enumerable.Empty<RemoteSearchResult>())`.
            return Ok(Vec::new());
        }
        let musicbrainz_id = artist_mbid(request);
        let search = self.audiodb.search_artists(
            provider_id_of(request.search_info.provider_ids.as_ref(), "AudioDbArtist"),
            musicbrainz_id.as_deref(),
            request.search_info.name.as_deref(),
        );
        // `FetchArtists`' `EnsureSuccessStatusCode`: a failed request fails
        // the provider.
        match crate::rate_limit::count_request_failures(search).await {
            (artists, 0) => Ok(artists.into_iter().map(audiodb_artist_result).collect()),
            _ => Err(ServiceError::backend("TheAudioDB artist search failed")),
        }
    }
}

/// Maps one TheAudioDB artist into the "Identify" result shape — port of
/// `AudioDbArtistProvider.ToRemoteSearchResult`.
fn audiodb_artist_result(artist: crate::audiodb::AudioDbArtist) -> RemoteSearchResult {
    let provider_ids = [
        ("AudioDbArtist", artist.audiodb_id),
        ("MusicBrainzArtist", artist.musicbrainz_id),
    ]
    .into_iter()
    .filter_map(|(key, id)| Some((key.to_owned(), id?)))
    .collect();
    RemoteSearchResult {
        // `(strBiographyEN ?? string.Empty).StripHtml()`: the `…EN` text only,
        // not the unsuffixed one the metadata fetch falls back to.
        overview: Some(
            artist
                .biographies
                .get("EN")
                .map_or_default(|text| ferrofin_common::extensions::strip_html(text)),
        ),
        name: artist.name,
        image_url: artist.thumb,
        production_year: artist.formed_year,
        search_provider_name: Some(AUDIODB_PROVIDER_NAME.to_owned()),
        provider_ids: Some(provider_ids),
        ..RemoteSearchResult::default()
    }
}

/// A [`RemoteSearchProvider`] over TMDB's people — the "Identify" flow for a
/// `Person`. Port of `TmdbPersonProvider.GetSearchResults`: a `Tmdb` id on
/// the item resolves it exactly (name/biography/profile/IMDb id), else a
/// `/search/person` by name.
pub struct TmdbPersonSearchProvider {
    tmdb: Arc<TmdbClient>,
}

impl TmdbPersonSearchProvider {
    /// A TMDB person search provider.
    #[must_use]
    pub fn new(tmdb: Arc<TmdbClient>) -> Self {
        Self { tmdb }
    }
}

#[async_trait]
impl RemoteSearchProvider for TmdbPersonSearchProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        TMDB_PROVIDER_NAME
    }

    fn supports(&self, item_kind: BaseItemKind) -> bool {
        item_kind == BaseItemKind::Person
    }

    /// `TmdbPersonProvider` implements `IRemoteMetadataProvider<Person,…>` and
    /// **not** `IHasOrder` (`People/TmdbPersonProvider.cs:18`) — upstream's 50.
    fn default_order(&self) -> i32 {
        50
    }

    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        let search_info = &request.search_info;
        // `TmdbPersonProvider` passes `searchInfo.MetadataLanguage`/
        // `MetadataCountryCode` into `GetPersonAsync`, which is what localizes
        // the biography this branch returns. The NAME search takes no language
        // upstream (`SearchPersonAsync(name, ct)`), so neither does ours.
        let language = crate::tmdb::normalize_language(
            search_info.metadata_language.as_deref(),
            search_info.metadata_country_code.as_deref(),
        );
        if let Some(tmdb_id) = provider_id_of(search_info.provider_ids.as_ref(), "Tmdb")
            .and_then(parse_numeric_provider_id)
            && let Some(person) = self.tmdb.person_lookup(tmdb_id, language.as_deref()).await
        {
            let mut provider_ids =
                indexmap::IndexMap::from([("Tmdb".to_owned(), person.tmdb_id.to_string())]);
            // `TrySetProviderId(Imdb, …)` — only when TMDB knows it.
            if let Some(imdb) = person.imdb_id {
                provider_ids.insert("Imdb".to_owned(), imdb);
            }
            return Ok(vec![RemoteSearchResult {
                name: person.name,
                overview: person.biography,
                image_url: person.profile_url,
                provider_ids: Some(provider_ids),
                search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
                ..RemoteSearchResult::default()
            }]);
        }
        let Some(name) = search_info.name.as_deref().filter(|n| !n.trim().is_empty()) else {
            return Ok(Vec::new());
        };
        Ok(self
            .tmdb
            .search_person(name)
            .await
            .into_iter()
            .map(|person| RemoteSearchResult {
                name: person.name,
                image_url: person.profile_url,
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    person.tmdb_id.to_string(),
                )])),
                search_provider_name: Some(TMDB_PROVIDER_NAME.to_owned()),
                ..RemoteSearchResult::default()
            })
            .collect())
    }
}

/// A single remote metadata-search fetcher (e.g. a TMDb or MusicBrainz plugin).
///
/// Port of `MediaBrowser.Controller.Providers.IRemoteSearchProvider<T>` reduced
/// to the object-safe surface the manager needs: a display name, the item kinds
/// it serves, and the search itself. The concrete network fetchers (TMDB, TVDB,
/// OMDb, MusicBrainz) implement it in this crate and are registered by the
/// server's composition root; the dedup/merge port in
/// [`LocalProviderManager::remote_search`] drives them all.
#[async_trait]
pub trait RemoteSearchProvider: Send + Sync {
    /// The provider's display name, stamped onto every result it returns.
    fn name(&self) -> &str;

    /// Whether this provider can search for `item_kind`.
    fn supports(&self, item_kind: BaseItemKind) -> bool;

    /// The provider's own precedence — `IHasOrder.Order` in the C#.
    ///
    /// `GetMetadataProvidersInternal` sorts remote providers by the library's
    /// configured `MetadataFetcherOrder` and then `.ThenBy(GetDefaultOrder)`
    /// (in `GetOrCreateOrderedProviders`, v12.4 `ProviderManager.cs:539` /
    /// `:630`), where `GetDefaultOrder` is the provider's `IHasOrder.Order`
    /// if it declares one and **50** if it does not — "after items that want
    /// to be first (~0) but before items that want to be last (~100)", in
    /// upstream's own words. The default here is that same 50, so a provider
    /// that declares nothing sorts exactly where a non-`IHasOrder` C# provider
    /// sorts. Ties keep registration order, since `slice::sort_by_key` is
    /// stable and so is LINQ's `OrderBy`/`ThenBy`.
    fn default_order(&self) -> i32 {
        50
    }

    /// Whether it is asked only when an administrator searches
    /// ([`RemoteSearchRequest::by_administrator`]).
    fn administrators_only(&self) -> bool {
        false
    }

    /// Runs the search, returning raw candidate results (name/provider-ids set).
    /// `request` carries the shared
    /// [`ItemLookupInfo`](ferrofin_model::providers::ItemLookupInfo)
    /// (`search_info`) plus the
    /// type-specific fields (album artists, song infos, …) a kind's C#
    /// `GetSearchResults` overload reads. It runs alongside the search's other
    /// providers, in no particular order.
    ///
    /// # Errors
    ///
    /// Whatever the concrete fetcher surfaces; the manager logs and continues on
    /// a per-provider error rather than failing the whole search.
    async fn get_search_results(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError>;
}

/// The [`ProviderManager`]: remote search ("Identify"), remote images ("Choose
/// Image"), item refresh (TMDB-backed — a season's also TVDB's — honouring
/// stored/chosen provider ids),
/// image save/delete, and the external-id descriptor set.
///
/// Construct via [`LocalProviderManager::new`] and attach the clients/stores
/// with the `with_*` builders; anything not attached simply contributes
/// nothing (search providers, image providers) or reports itself unwired
/// (image writes). The external-id descriptors it advertises can be supplied
/// at construction so downstream NFO parsing sees the same provider set the
/// manager would.
#[derive(Default, Clone)]
pub struct LocalProviderManager {
    /// Refreshes waiting for the serial worker (`ProviderManager._refreshQueue`).
    refresh_queue: Arc<std::sync::Mutex<RefreshQueue>>,
    /// Per-item locks on a row's read-modify-write, shared by every clone
    /// ([`ProviderManager::lock_item_metadata`]).
    item_metadata_locks: Arc<ferrofin_util::keyed_locks::KeyedLocks>,
    /// Per-item locks a single-item refresh holds throughout, so two
    /// refreshes of one item (the queue's and an Identify's) never read and
    /// save its images over each other, and a delete waits for a running one
    /// ([`ProviderManager::lock_item_refresh`]); an edit never takes them.
    item_refresh_locks: Arc<ferrofin_util::keyed_locks::KeyedLocks>,
    nfo_saver: Option<Arc<crate::nfo_save::NfoSaver>>,
    /// A box set's `collection.xml` and a playlist folder's `playlist.xml`
    /// saver (`BoxSetXmlSaver`, `PlaylistXmlSaver`); with it their refresh
    /// reads the file too (`BoxSetXmlProvider`, `PlaylistXmlProvider`).
    container_xml: Option<Arc<crate::container_xml::ContainerXmlSaver>>,
    image_saver: Option<Arc<crate::image_save::ImageFileSaver>>,
    /// Measures a saved image's size and blurhash
    /// ([`update_images`](Self::update_images)). Absent → saved images keep
    /// what they were stored with.
    image_processor: Option<Arc<dyn ferrofin_traits::drawing::ImageProcessor>>,
    external_id_infos: Vec<ExternalIdInfo>,
    /// Runtime-registered named metadata providers (WASM plugins), surfaced
    /// in library options.
    dynamic_fetchers: Vec<crate::library_options::PluginFetcher>,
    /// The plugins' (Tier-1b WASM) metadata and artwork sources, which the
    /// refresh of an item without a file asks as the scan asks them of one
    /// with a file.
    dynamic_providers: Vec<Arc<dyn ferrofin_traits::providers::DynamicMetadataProvider>>,
    remote_search_providers: Vec<Arc<dyn RemoteSearchProvider>>,
    /// The item-image store (rows) + the item-art root (`{metadata}/library`)
    /// uploaded images are written to. Present enables the
    /// `save_image`/`delete_image` write paths.
    image_store: Option<Arc<dyn ItemPersistenceService>>,
    metadata_dir: Option<DirectoryPath>,
    /// Where [`ProviderManager::cached_remote_image`] keeps remote images:
    /// one folder per URL, named by its MD5, under the cache directory, so
    /// the "Clean Cache Directory" task expires them.
    remote_image_cache: Option<DirectoryPath>,
    /// What those requests share, across clones of this manager.
    remote_image_requests: Arc<RemoteImageRequests>,
    /// Which Schedules Direct images may be asked for. Absent, all of them.
    schedules_direct: Option<Arc<dyn SchedulesDirectImages>>,
    /// The TMDB client + item store used by the remote-image ("Choose Image")
    /// methods to resolve an item and list/download its TMDB artwork.
    tmdb: Option<Arc<TmdbClient>>,
    items: Option<Arc<dyn ItemRepository>>,
    /// The chapter rows a Chapter image's delete finds its file in
    /// (`BaseItem.GetImageInfo`). Absent → that delete reports itself unwired.
    chapters: Option<Arc<dyn ChapterRepository>>,
    /// The Studio Images client, used to supply a `Studio` item's thumb from the
    /// artwork repository. Absent → studios contribute no remote images.
    studios: Option<Arc<crate::studios::StudiosClient>>,
    /// fanart.tv — artwork of the kinds the Fanart plugin supports, keyed by
    /// the item's stored Tmdb/Imdb/Tvdb/MusicBrainz ids. Absent → not a remote
    /// image provider.
    fanart: Option<Arc<crate::fanart::FanartClient>>,
    /// TheAudioDb — artist/album artwork keyed by MusicBrainz ids.
    audiodb: Option<Arc<crate::audiodb::AudioDbClient>>,
    /// OMDb — the poster (Primary) for a movie/trailer/episode with an IMDb id.
    omdb: Option<Arc<crate::omdb::OmdbClient>>,
    /// TheTVDB — the second season metadata provider a path-less season's
    /// refresh runs (`TvdbSeasonProvider`), beside TheMovieDb's.
    tvdb: Option<Arc<crate::tvdb::TvdbClient>>,
    /// The people store a refresh writes a provider's credits to (a
    /// season's TMDB cast). Absent → credits are not written.
    people: Option<Arc<dyn ferrofin_traits::persistence::PeopleRepository>>,
    /// A box set's or playlist's members, which its refresh takes its
    /// rating from. Absent → the rating is left as stored.
    linked_children: Option<Arc<dyn ferrofin_traits::persistence::LinkedChildrenService>>,
    /// What a refresh stores as the item's parental score (C#
    /// `BaseItem.OnMetadataChanged`), by the rule the scan and a metadata edit
    /// use. Absent → the stored score is left as it is.
    rating_scorer: Option<Arc<dyn ferrofin_traits::providers::ParentalRatingScorer>>,
    /// The providers that draw a genre's, music genre's or playlist's Primary
    /// from other items' artwork, run by the refresh as upstream's custom
    /// providers. Absent → a refresh draws no such image.
    generated_images: Option<Arc<dyn GeneratedImageProvider>>,
    /// The culture table TheTVDB's translations are matched against
    /// (`ThreeLetterISOLanguageNames`, `TvdbCultureInfo`). Absent → no
    /// translation matches but TVDB's own `zhtw`/`pt`/`por` codes.
    localization: Option<Arc<dyn ferrofin_traits::localization::LocalizationManager>>,
    /// Stored `BaseItems.Type` name → [`BaseItemKind`], inverted once from the
    /// [`ItemTypeLookup`] table. Present enables the kind-filtered built-in
    /// external-id descriptors.
    kind_by_type_name: HashMap<String, BaseItemKind>,
    /// The virtual-folder manager: the seam that resolves an item's owning
    /// library and its saved `LibraryOptions`. Two callers need it — the
    /// `LibraryOptions.PreferredMetadataLanguage` tier of
    /// `BaseItem.GetPreferredMetadataLanguage()`, and the metadata/image
    /// fetcher checkboxes a refresh or a remote search must honour (C#
    /// `ProviderManager.CanRefreshMetadata` / `CanRefreshImages` ->
    /// `BaseItemManager`). Absent → no library is resolvable, that language
    /// tier is skipped and the built-in fetcher defaults stand.
    virtual_folders: Option<Arc<dyn VirtualFolderManager>>,
    /// `ServerConfiguration.PreferredMetadataLanguage`, the last tier of the
    /// same chain. Read through a closure so a live config change is picked up
    /// rather than frozen at startup. `None` → the C# default, `"en"`.
    server_metadata_language: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// `ServerConfiguration.MetadataCountryCode`, the value a remote SEARCH
    /// falls back to for a blank `SearchInfo.MetadataCountryCode`
    /// (`ProviderManager.GetRemoteSearchResults`). Read through a closure for
    /// the same reason. `None` → the C# default, `"US"`.
    server_metadata_country: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// Reads the server configuration's `MetadataOptions` array — the
    /// SERVER-WIDE per-item-type provider options, which are a different thing
    /// from a library's `TypeOptions`. `GetMetadataProvidersInternal` falls
    /// back to `globalMetadataOptions.MetadataFetcherOrder` whenever the
    /// library saved no `TypeOptions` entry for the kind
    /// (`GetOrCreateOrderedProviders`, v12.4 `ProviderManager.cs:525`), so
    /// without this an admin's server-wide fetcher order is silently ignored.
    /// Read live, like the language and country readers above, so a
    /// `POST /System/Configuration` applies without a restart. Absent → an
    /// empty global array, i.e. no server-wide ranking.
    metadata_options: Option<Arc<dyn Fn() -> Vec<MetadataOptions> + Send + Sync>>,
    /// `ServerConfiguration.DisplaySpecialsWithinSeasons`, which decides the
    /// episodes a season's refresh reads (`Season.GetEpisodes`). Read live,
    /// as the scan reads it. `None` → the C# default, on.
    display_specials_within_seasons: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// `GetRebasedPath` of a by-name Genre, MusicGenre, Person, Studio or
    /// Year at a path (`None` for any other kind). Absent → no by-name item
    /// is ever rebased by a refresh.
    by_name_rebase: Option<ByNameRebase>,
    /// The reads of an item's parents that failed the last time
    /// ([`Self::parents_read`]).
    failing_reads: Arc<std::sync::Mutex<std::collections::BTreeSet<&'static str>>>,
}

/// [`LocalProviderManager::with_by_name_rebase`]'s reader, stored.
type ByNameRebase = Arc<dyn Fn(BaseItemKind, &str) -> Option<String> + Send + Sync>;

/// What every [`ProviderManager::cached_remote_image`] shares, so that one
/// image URL costs one download however many ask, and one that gave no image
/// costs one per lifetime of its negative-cache entry.
#[derive(Debug)]
struct RemoteImageRequests {
    /// One download per URL at a time (`ProviderManager._imageSaveLock`).
    downloads: ferrofin_util::keyed_locks::KeyedLocks,
    /// The URLs that answered with no image.
    negative: crate::image_download::NegativeImageCache,
    /// When a URL last failed with no answer. Those requests that were waiting
    /// on that download share its failure, or each would take its turn at the
    /// whole timeout of a source that has stopped responding; a later request
    /// tries again, so nothing here hides an image. Its entries have no time
    /// to live, so they stay until it is full, then all go together.
    failed: crate::image_download::NegativeImageCache,
    /// The turn to ask Schedules Direct for an image: one at a time, so that
    /// those waiting learn of a limit the one before them ran into.
    schedules_direct: Arc<tokio::sync::Mutex<()>>,
}

impl RemoteImageRequests {
    fn new(negative_ttl: std::time::Duration) -> Self {
        Self {
            downloads: ferrofin_util::keyed_locks::KeyedLocks::new(),
            negative: crate::image_download::NegativeImageCache::new(negative_ttl),
            failed: crate::image_download::NegativeImageCache::new(std::time::Duration::ZERO),
            schedules_direct: Arc::default(),
        }
    }
}

impl Default for RemoteImageRequests {
    fn default() -> Self {
        Self::new(std::time::Duration::from_secs(
            crate::DEFAULT_IMAGE_NEGATIVE_CACHE_TTL_SECS,
        ))
    }
}

/// The answer for an image Schedules Direct must not be asked for (again).
fn withdrawn_image() -> ServiceError {
    ServiceError::not_found("Schedules Direct must not be asked for the image")
}

/// A temporary file gone when this is dropped, however the work on it ended: a
/// client that disconnects cancels the download with its request, and its
/// bytes must not stay behind in the cache. Its folder goes too when that
/// leaves it empty, as a URL with no image gets none.
struct PartialFile(std::path::PathBuf);

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(folder) = self.0.parent() {
            let _ = std::fs::remove_dir(folder);
        }
    }
}

/// The file a remote image's cache folder holds, when it holds one.
async fn cached_file(folder: &std::path::Path) -> Option<String> {
    let mut entries = tokio::fs::read_dir(folder).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("image.") {
            return Some(entry.path().to_string_lossy().into_owned());
        }
    }
    None
}

impl std::fmt::Debug for LocalProviderManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalProviderManager")
            .field(
                "queued_refreshes",
                &self
                    .refresh_queue
                    .lock()
                    .map_or(0, |queue| queue.items.len()),
            )
            .field("locked_items", &self.item_metadata_locks.len())
            .field("refreshing_items", &self.item_refresh_locks.len())
            .field("external_id_infos", &self.external_id_infos)
            .field("has_virtual_folders", &self.virtual_folders.is_some())
            .field(
                "has_server_metadata_language",
                &self.server_metadata_language.is_some(),
            )
            .field(
                "has_server_metadata_country",
                &self.server_metadata_country.is_some(),
            )
            .field(
                "remote_search_providers",
                &self.remote_search_providers.len(),
            )
            .field("has_nfo_saver", &self.nfo_saver.is_some())
            .field("has_container_xml", &self.container_xml.is_some())
            .field("has_image_saver", &self.image_saver.is_some())
            .field("has_image_processor", &self.image_processor.is_some())
            .field("has_image_store", &self.image_store.is_some())
            .field("metadata_dir", &self.metadata_dir)
            .field("has_by_name_rebase", &self.by_name_rebase.is_some())
            .field("remote_image_cache", &self.remote_image_cache)
            .field("remote_image_requests", &self.remote_image_requests)
            .field("schedules_direct", &self.schedules_direct.is_some())
            .field("has_tmdb", &self.tmdb.is_some())
            .field("has_items", &self.items.is_some())
            .field("has_chapters", &self.chapters.is_some())
            .field("has_studios", &self.studios.is_some())
            .field("has_fanart", &self.fanart.is_some())
            .field("has_audiodb", &self.audiodb.is_some())
            .field("has_omdb", &self.omdb.is_some())
            .field("has_tvdb", &self.tvdb.is_some())
            .field("has_people", &self.people.is_some())
            .field("has_linked_children", &self.linked_children.is_some())
            .field("has_rating_scorer", &self.rating_scorer.is_some())
            .field("has_generated_images", &self.generated_images.is_some())
            .field("has_localization", &self.localization.is_some())
            .field("dynamic_fetchers", &self.dynamic_fetchers.len())
            .field("dynamic_providers", &self.dynamic_providers.len())
            .field("kind_by_type_name", &self.kind_by_type_name.len())
            .field("has_metadata_options", &self.metadata_options.is_some())
            .field(
                "has_display_specials_within_seasons",
                &self.display_specials_within_seasons.is_some(),
            )
            .field("failing_reads", &self.failing_reads)
            .finish()
    }
}

impl LocalProviderManager {
    /// Attaches the shared writer for configured media-adjacent artwork.
    #[must_use]
    pub fn with_image_saver(mut self, saver: Arc<crate::image_save::ImageFileSaver>) -> Self {
        self.image_saver = Some(saver);
        self
    }

    /// Attaches the image processor every save measures the item's images
    /// with ([`update_images`](Self::update_images)).
    #[must_use]
    pub fn with_image_processor(
        mut self,
        processor: Arc<dyn ferrofin_traits::drawing::ImageProcessor>,
    ) -> Self {
        self.image_processor = Some(processor);
        self
    }

    /// Attaches the registered automatic NFO saver.
    #[must_use]
    pub fn with_nfo_saver(mut self, saver: Arc<crate::nfo_save::NfoSaver>) -> Self {
        self.nfo_saver = Some(saver);
        self
    }

    /// Attaches the `collection.xml` and `playlist.xml` saver, which also
    /// makes a box set's and a playlist's refresh read the file
    /// ([`crate::container_xml`]).
    #[must_use]
    pub fn with_container_xml(
        mut self,
        saver: Arc<crate::container_xml::ContainerXmlSaver>,
    ) -> Self {
        self.container_xml = Some(saver);
        self
    }

    /// Attaches the providers that draw an item's Primary from other items'
    /// artwork (upstream's `BaseDynamicImageProvider` family), so a refresh of
    /// a genre, music genre or playlist redraws its collage.
    #[must_use]
    pub fn with_generated_images(mut self, provider: Arc<dyn GeneratedImageProvider>) -> Self {
        self.generated_images = Some(provider);
        self
    }

    /// Attaches the plugins' metadata and artwork sources to the refresh of an
    /// item without a file. They do not appear in the remote-image chooser.
    #[must_use]
    pub fn with_dynamic_providers(
        mut self,
        providers: Vec<Arc<dyn ferrofin_traits::providers::DynamicMetadataProvider>>,
    ) -> Self {
        self.dynamic_providers = providers;
        self
    }

    /// Creates a manager advertising `external_id_infos` for every item.
    ///
    /// No remote-search providers are registered yet, so
    /// [`remote_search`](Self::remote_search) returns `[]` until
    /// [`with_remote_search_providers`](Self::with_remote_search_providers)
    /// supplies the fetchers.
    #[must_use]
    pub fn new(external_id_infos: Vec<ExternalIdInfo>) -> Self {
        Self {
            refresh_queue: Arc::default(),
            item_metadata_locks: Arc::default(),
            item_refresh_locks: Arc::default(),
            nfo_saver: None,
            container_xml: None,
            image_saver: None,
            image_processor: None,
            external_id_infos,
            dynamic_fetchers: Vec::new(),
            dynamic_providers: Vec::new(),
            remote_search_providers: Vec::new(),
            image_store: None,
            metadata_dir: None,
            remote_image_cache: None,
            remote_image_requests: Arc::default(),
            schedules_direct: None,
            tmdb: None,
            items: None,
            chapters: None,
            studios: None,
            fanart: None,
            audiodb: None,
            omdb: None,
            tvdb: None,
            people: None,
            linked_children: None,
            rating_scorer: None,
            generated_images: None,
            localization: None,
            kind_by_type_name: HashMap::new(),
            virtual_folders: None,
            server_metadata_language: None,
            server_metadata_country: None,
            metadata_options: None,
            display_specials_within_seasons: None,
            by_name_rebase: None,
            failing_reads: Arc::default(),
        }
    }

    /// Attaches the library configuration and the server's
    /// `PreferredMetadataLanguage`, the two tiers of
    /// `BaseItem.GetPreferredMetadataLanguage()` that do not live on the item's
    /// own row. Without them the remote-image language filter falls back to the
    /// C# default of `"en"`.
    #[must_use]
    pub fn with_metadata_language(
        mut self,
        virtual_folders: Arc<dyn VirtualFolderManager>,
        server_language: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        self.virtual_folders = Some(virtual_folders);
        self.server_metadata_language = Some(server_language);
        self
    }

    /// Attaches `ServerConfiguration.MetadataCountryCode`, the fallback a
    /// remote search applies to a blank `SearchInfo.MetadataCountryCode`
    /// (C# `ProviderManager.GetRemoteSearchResults`, v12.4
    /// `MediaBrowser.Providers/Manager/ProviderManager.cs:974-977`). Read live
    /// so changing the setting takes effect without a restart.
    #[must_use]
    pub fn with_metadata_country(
        mut self,
        server_country: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        self.server_metadata_country = Some(server_country);
        self
    }

    /// Wires the by-name `GetRebasedPath` the single-item refresh asks
    /// (`Genre`/`MusicGenre`/`Person`/`Studio`/`Year` `RequiresRefresh` and
    /// `BeforeMetadataRefresh`): a by-name item whose `Path` is not the
    /// rebased one is refreshed and saved there.
    #[must_use]
    pub fn with_by_name_rebase(
        mut self,
        rebase: impl Fn(BaseItemKind, &str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.by_name_rebase = Some(Arc::new(rebase));
        self
    }

    /// The path a by-name `stored` item moves to (`GetRebasedPath`) when it
    /// differs from its `Path` (ordinal); [`None`] while it is in place, for
    /// a row with no path, a kind with no such arm, or with no reader wired.
    fn rebased_by_name_path(&self, stored: &BaseItemEntity) -> Option<String> {
        let path = stored.path.as_deref()?;
        let kind = BaseItemKind::from_stored_type_name(&stored.type_)?;
        (self.by_name_rebase.as_ref()?)(kind, path).filter(|rebased| rebased != path)
    }

    /// `ServerConfiguration.PreferredMetadataLanguage`, or the C# default
    /// `"en"` when nothing is wired or the setting is blank.
    fn server_language(&self) -> String {
        Self::configured(self.server_metadata_language.as_ref(), "en")
    }

    /// `ServerConfiguration.MetadataCountryCode`, or the C# default `"US"`.
    fn server_country(&self) -> String {
        Self::configured(self.server_metadata_country.as_ref(), "US")
    }

    /// A live-read server setting, trimmed, falling back to `default` when the
    /// source is unwired or the value is blank.
    fn configured(source: Option<&Arc<dyn Fn() -> String + Send + Sync>>, default: &str) -> String {
        source
            .map(|f| f().trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_owned())
    }

    /// Attaches a reader for the server configuration's `MetadataOptions`
    /// array, so the remote-search provider ordering can fall back to the
    /// SERVER-WIDE `MetadataFetcherOrder` for a kind the library did not
    /// customise (`GetOrCreateOrderedProviders`, v12.4 `ProviderManager.cs:525`).
    ///
    /// The closure is called once per search and read live, so a
    /// `POST /System/Configuration` applies without a restart. Without it the
    /// global array reads as empty and only a library's own order ranks
    /// anything.
    #[must_use]
    pub fn with_metadata_options(
        mut self,
        options: impl Fn() -> Vec<MetadataOptions> + Send + Sync + 'static,
    ) -> Self {
        self.metadata_options = Some(Arc::new(options));
        self
    }

    /// Attaches a reader for the server configuration's
    /// `DisplaySpecialsWithinSeasons`: with it on, a season's episodes
    /// (`Season.GetEpisodes`) include the specials that air within it.
    #[must_use]
    pub fn with_display_specials_within_seasons(
        mut self,
        read: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.display_specials_within_seasons = Some(Arc::new(read));
        self
    }

    /// The server-wide [`MetadataOptions`] for item type `kind`, or `None`
    /// when the configuration names no entry for it (or no reader is wired) —
    /// `_configurationManager.GetMetadataOptionsForType(item.GetType().Name)`.
    fn global_metadata_options_for(&self, kind: &str) -> Option<MetadataOptions> {
        let all = self.metadata_options.as_ref()?();
        crate::library_options::global_metadata_options(&all, kind).cloned()
    }

    /// Attaches the fanart.tv client as a remote image provider for movies,
    /// box sets, music videos, series, seasons, artists and albums (keyed by
    /// their stored external ids).
    #[must_use]
    pub fn with_fanart(mut self, fanart: Arc<crate::fanart::FanartClient>) -> Self {
        self.fanart = Some(fanart);
        self
    }

    /// Attaches the TheAudioDb client as a remote image provider for artists
    /// and albums (keyed by their stored MusicBrainz ids).
    #[must_use]
    pub fn with_audiodb(mut self, audiodb: Arc<crate::audiodb::AudioDbClient>) -> Self {
        self.audiodb = Some(audiodb);
        self
    }

    /// Attaches the OMDb client as a remote image provider (the poster of a
    /// movie/trailer/episode with an IMDb id), using the shared key by default.
    #[must_use]
    pub fn with_omdb(mut self, omdb: Arc<crate::omdb::OmdbClient>) -> Self {
        self.omdb = Some(omdb);
        self
    }

    /// Attaches TheTVDB: a path-less season's refresh then runs the TVDB
    /// plugin's `TvdbSeasonProvider` beside TheMovieDb's, in the library's
    /// fetcher order, as the scan does.
    #[must_use]
    pub fn with_tvdb(mut self, tvdb: Arc<crate::tvdb::TvdbClient>) -> Self {
        self.tvdb = Some(tvdb);
        self
    }

    /// Attaches the people store, so a refresh saves the credits its
    /// providers answer with (`SaveItemAsync` → `UpdatePeopleAsync` when the
    /// result's `People` is not null, `MetadataService.cs:320-324`).
    #[must_use]
    pub fn with_people(
        mut self,
        people: Arc<dyn ferrofin_traits::persistence::PeopleRepository>,
    ) -> Self {
        self.people = Some(people);
        self
    }

    /// Attaches the linked-children store, so a box set's or playlist's
    /// refresh takes its members' rating
    /// (`EnableUpdatingOfficialRatingFromChildren`).
    #[must_use]
    pub fn with_linked_children(
        mut self,
        linked_children: Arc<dyn ferrofin_traits::persistence::LinkedChildrenService>,
    ) -> Self {
        self.linked_children = Some(linked_children);
        self
    }

    /// Attaches the rule a refresh stores the item's parental score by
    /// (`BaseItem.OnMetadataChanged`), the one the scan and a metadata edit
    /// use: its custom, else official, rating along its display chain, scored
    /// against its metadata country.
    #[must_use]
    pub fn with_rating_scorer(
        mut self,
        scorer: Arc<dyn ferrofin_traits::providers::ParentalRatingScorer>,
    ) -> Self {
        self.rating_scorer = Some(scorer);
        self
    }

    /// Attaches the culture table TheTVDB's season translations are matched
    /// against (the plugin's `TvdbCultureInfo`, fed from
    /// `ILocalizationManager.GetCultures`).
    #[must_use]
    pub fn with_localization(
        mut self,
        localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    ) -> Self {
        self.localization = Some(localization);
        self
    }

    /// Enables the kind-filtered built-in external-id descriptors by supplying
    /// the item-type table (inverted once here) — a port of the C#
    /// `IExternalId.Supports(item)` filter, which needs the item's type.
    ///
    /// Without it (and without an item store) only the descriptors handed to
    /// [`new`](Self::new) are advertised.
    #[must_use]
    pub fn with_item_types(mut self, types: &dyn ItemTypeLookup) -> Self {
        self.kind_by_type_name = types
            .base_item_kind_names()
            .into_iter()
            .map(|(kind, name)| (name, kind))
            .collect();
        self
    }

    /// Attaches the Studio Images client, so a `Studio` item's remote images
    /// include the artwork-repository thumb. Absent, studios contribute nothing.
    #[must_use]
    pub fn with_studios(mut self, studios: Arc<crate::studios::StudiosClient>) -> Self {
        self.studios = Some(studios);
        self
    }

    /// Attaches the TMDB client + item store used by the remote-image methods
    /// (`get_available_remote_images` / `save_image_from_url`) and the item
    /// refresh. Absent, those return empty / report themselves unwired.
    #[must_use]
    pub fn with_remote_images(
        mut self,
        tmdb: Arc<TmdbClient>,
        items: Arc<dyn ItemRepository>,
    ) -> Self {
        self.tmdb = Some(tmdb);
        self.items = Some(items);
        self
    }

    /// Attaches the chapter rows, so deleting a Chapter image deletes the
    /// file its chapter names (`BaseItem.GetImageInfo(ImageType.Chapter, …)`).
    #[must_use]
    pub fn with_chapters(mut self, chapters: Arc<dyn ChapterRepository>) -> Self {
        self.chapters = Some(chapters);
        self
    }

    /// Registers runtime-loaded named metadata providers (WASM plugins)
    /// so the dashboard's library-options fetcher lists include them.
    #[must_use]
    pub fn with_dynamic_fetchers(
        mut self,
        fetchers: Vec<crate::library_options::PluginFetcher>,
    ) -> Self {
        self.dynamic_fetchers = fetchers;
        self
    }

    /// Registers the remote-search fetchers this manager queries.
    ///
    /// The default set is empty; the server's composition root supplies the
    /// TMDB/TVDB/OMDb/MusicBrainz/TheAudioDb fetchers here.
    #[must_use]
    pub fn with_remote_search_providers(
        mut self,
        providers: Vec<Arc<dyn RemoteSearchProvider>>,
    ) -> Self {
        self.remote_search_providers = providers;
        self
    }

    /// Attaches the item-image store + the directory uploaded images are written
    /// to, enabling [`save_image`](ProviderManager::save_image) /
    /// [`delete_image`](ProviderManager::delete_image) and the refresh's
    /// persistence. Absent, the image writes report themselves unwired (unit
    /// tests / hosts without an image store).
    #[must_use]
    pub fn with_image_store(
        mut self,
        image_store: Arc<dyn ItemPersistenceService>,
        metadata_dir: impl Into<DirectoryPath>,
    ) -> Self {
        self.image_store = Some(image_store);
        self.metadata_dir = Some(metadata_dir.into());
        self
    }

    /// Attaches the directory remote image rows are cached in, enabling
    /// [`ProviderManager::cached_remote_image`], and how long a URL that gave
    /// no image is left alone (`image_negative_cache_ttl_secs`).
    #[must_use]
    pub fn with_remote_image_cache(
        mut self,
        dir: impl Into<DirectoryPath>,
        negative_ttl: std::time::Duration,
    ) -> Self {
        self.remote_image_cache = Some(dir.into());
        self.remote_image_requests = Arc::new(RemoteImageRequests::new(negative_ttl));
        self
    }

    /// Has [`ProviderManager::cached_remote_image`] ask `images` before it
    /// downloads a Schedules Direct image, and report what came of it.
    #[must_use]
    pub fn with_schedules_direct(mut self, images: Arc<dyn SchedulesDirectImages>) -> Self {
        self.schedules_direct = Some(images);
        self
    }

    /// Attaches the virtual-folder manager so an on-demand refresh can read the
    /// owning library's `LibraryOptions` and honour its fetcher checkboxes.
    ///
    /// Without it a `POST /Items/{id}/Refresh` downloads remote metadata and
    /// artwork into a library whose "Metadata downloaders" / "Image fetchers"
    /// boxes are all cleared — the scan honours them, so the two paths would
    /// disagree about the same library.
    #[must_use]
    pub fn with_virtual_folders(
        mut self,
        virtual_folders: Arc<dyn ferrofin_traits::library::VirtualFolderManager>,
    ) -> Self {
        self.virtual_folders = Some(virtual_folders);
        self
    }

    /// The saved `LibraryOptions` of the library that owns `entity` —
    /// `LibraryManager.GetLibraryOptions(item)`, through the item's location
    /// ([`owning_library`](ferrofin_model::entities_media::owning_library)):
    /// its own path, or for a path-less item (a virtual season) its nearest
    /// ancestor's. `None` when no library manager is wired, no library holds
    /// the item, or the library saved no options — all of which mean "no
    /// customisation", i.e. the built-in defaults.
    async fn library_options_for(
        &self,
        entity: &BaseItemEntity,
    ) -> Option<ferrofin_model::configuration::LibraryOptions> {
        /// How far up a path-less item's parents the path is looked for.
        const MAX_PARENT_HOPS: usize = 8;
        let folders = self.virtual_folders.as_ref()?;
        let folders = folders.library_folders().await.ok()?;
        let mut path = entity.path.clone().filter(|p| !p.is_empty());
        let mut parent = entity.parent_id.clone();
        for _ in 0..MAX_PARENT_HOPS {
            if path.is_some() {
                break;
            }
            let (Some(items), Some(id)) = (
                self.items.as_ref(),
                parent.as_deref().and_then(|raw| Uuid::parse_str(raw).ok()),
            ) else {
                break;
            };
            let Some(row) = self.parents_read("row", id, items.retrieve_item(id).await) else {
                break;
            };
            path = row.path.filter(|p| !p.is_empty());
            parent = row.parent_id;
        }
        ferrofin_model::entities_media::owning_library(
            &folders,
            entity.top_parent_id.as_deref(),
            path.as_deref(),
        )?
        .library_options
        .clone()
    }

    /// The `answer` of `read`, which looks up `item_id`'s parents, or `None` when it
    /// failed: the refresh goes on without the language, country and library they
    /// give. A library refresh meets the same failure once per item, so only the
    /// first one after that read last worked warns.
    fn parents_read<T>(
        &self,
        read: &'static str,
        item_id: Uuid,
        answer: Result<Option<T>, ServiceError>,
    ) -> Option<T> {
        let mut failing = self
            .failing_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match answer {
            Ok(found) => {
                failing.remove(read);
                found
            }
            Err(err) if !failing.insert(read) => {
                tracing::debug!(read, %item_id, %err, "could not read an item's parents");
                None
            }
            Err(err) => {
                tracing::warn!(
                    read,
                    %item_id,
                    %err,
                    "could not read an item's parents; metadata is refreshed without the \
                     language, country and library they give (more of these are logged at debug)"
                );
                None
            }
        }
    }

    /// `options` with the refresh modes forced to `None` wherever the C# gate
    /// would refuse the provider.
    ///
    /// - metadata: `CanRefreshMetadata` — "If locked only allow local
    ///   providers", then `IsMetadataFetcherEnabled`.
    /// - images: `CanRefreshImages` — refused when the item is locked and the
    ///   mode is not `FullRefresh`, then `IsImageFetcherEnabled`.
    ///
    /// The metadata half runs when any of the item's remote metadata
    /// providers is enabled ([`metadata_sources`]), and then runs the enabled
    /// ones. Images likewise run when any registered image provider is enabled.
    ///
    /// [`metadata_sources`]: Self::metadata_sources
    async fn gated_options(
        &self,
        entity: &BaseItemEntity,
        options: &MetadataRefreshOptions,
    ) -> MetadataRefreshOptions {
        let library = self.library_options_for(entity).await;
        let kind = short_kind(entity);
        let global = self.global_metadata_options_for(kind);
        let channel = channel_gate(entity);
        let metadata_allowed = !entity.is_locked
            && !self
                .metadata_sources(entity, library.as_ref(), None)
                .is_empty();
        let image_enabled = |name: &str| {
            channel.unwrap_or_else(|| {
                image_fetcher_enabled(library.as_ref(), global.as_ref(), kind, name)
            })
        };
        // An extra is never asked a remote image provider, a plugin's
        // included (`CanRefreshImages`' `ExtraType` check).
        let images_allowed = (!entity.is_locked
            || options.image_refresh_mode == MetadataRefreshMode::FullRefresh)
            && entity.extra_type.is_none()
            && (self
                .image_sources_for(entity)
                .iter()
                .any(|source| image_enabled(source.name()))
                || self.dynamic_providers.iter().any(|provider| {
                    provider.library_gated()
                        && !provider.image_types(kind).is_empty()
                        && image_enabled(provider.name())
                }));
        MetadataRefreshOptions {
            metadata_refresh_mode: if metadata_allowed {
                options.metadata_refresh_mode
            } else {
                MetadataRefreshMode::None
            },
            image_refresh_mode: if images_allowed {
                options.image_refresh_mode
            } else {
                MetadataRefreshMode::None
            },
            replace_all_metadata: options.replace_all_metadata,
            replace_all_images: options.replace_all_images,
            search_result: options.search_result.clone(),
            remove_old_metadata: options.remove_old_metadata,
            force_save: options.force_save,
            regenerate_trickplay: options.regenerate_trickplay,
            enable_remote_content_probe: options.enable_remote_content_probe,
            is_automated: options.is_automated,
        }
    }

    /// The remote metadata providers `row`'s refresh runs, in the order
    /// upstream runs them (`GetMetadataProvidersInternal`): the enabled ones, by
    /// the rule the library scan orders its providers by ([`provider_order`]),
    /// `prefer` — an Identify result's provider — first. None for an extra
    /// (`CanRefreshMetadata`) or a channel's item ([`channel_gate`]).
    ///
    /// The plugins' (Tier-1b WASM) metadata sources are among them as in the
    /// scan ([`dynamic_sources`]), and a named one only for a kind it declares:
    /// Jellyfin's providers are typed by the kind they serve
    /// (`IRemoteMetadataProvider<TItemType, TIdType>`). A library's saved
    /// checkboxes say so by themselves, as the dashboard lists a plugin only
    /// under its kinds; an item in no library, or in one that saved nothing for
    /// its kind, has no checkbox to go by. One without a name has no kinds and no
    /// checkbox anywhere: it is asked about the kinds the built-in providers
    /// answer for, not about a user's playlists and views.
    fn metadata_sources(
        &self,
        row: &BaseItemEntity,
        library: Option<&ferrofin_model::configuration::LibraryOptions>,
        prefer: Option<&str>,
    ) -> Vec<MetadataSource> {
        use crate::library_options::{default_metadata_order, metadata_fetcher_rank};
        let channel = channel_gate(row);
        if row.extra_type.is_some() || channel == Some(false) {
            return Vec::new();
        }
        let kind = short_kind(row);
        let global = self.global_metadata_options_for(kind);
        let enabled = |name: &str| {
            channel
                .unwrap_or_else(|| metadata_fetcher_enabled(library, global.as_ref(), kind, name))
        };
        let declared = |name: &str| {
            self.dynamic_fetchers
                .iter()
                .any(|plugin| plugin.name == name && plugin.serves(kind))
        };
        let mut candidates: Vec<(MetadataSource, Option<&str>, i32)> =
            dynamic_sources(&self.dynamic_providers, |name| {
                declared(name) && enabled(name)
            })
            .into_iter()
            .filter(|(_, name, _)| {
                name.is_some() || matches!(kind, "BoxSet" | "Person" | "Season" | "Episode")
            })
            .map(|(index, name, order)| (MetadataSource::Dynamic(index), name, order))
            .collect();
        candidates.extend(
            self.metadata_fetchers(kind)
                .into_iter()
                .filter(|name| enabled(name))
                .map(|name| {
                    let order = default_metadata_order(name, kind);
                    (MetadataSource::BuiltIn(name), Some(name), order)
                }),
        );
        provider_order(&candidates, prefer, |name| {
            metadata_fetcher_rank(library, global.as_ref(), kind, name)
        })
    }

    /// The built-in remote metadata providers this manager's refresh runs for
    /// `kind`, in registration order ([`BUILT_IN_METADATA_FETCHERS`]): TheMovieDb's,
    /// and for a season or an episode the TVDB plugin's providers too when
    /// its client is wired — first, as a plugin registers before the server's
    /// providers in Jellyfin — and for an episode OMDb's `OmdbEpisodeProvider`
    /// when it has a key.
    ///
    /// [`BUILT_IN_METADATA_FETCHERS`]: crate::library_options::BUILT_IN_METADATA_FETCHERS
    fn metadata_fetchers(&self, kind: &str) -> Vec<&'static str> {
        crate::library_options::BUILT_IN_METADATA_FETCHERS
            .iter()
            .copied()
            .filter(|&name| {
                name == fetcher_names::TMDB
                    || (name == fetcher_names::TVDB
                        && matches!(kind, "Season" | "Episode")
                        && self.tvdb.is_some())
                    || (name == fetcher_names::OMDB
                        && kind == "Episode"
                        && self.omdb.as_ref().is_some_and(|omdb| omdb.is_enabled()))
            })
            .collect()
    }

    /// Resolves what a refresh should fetch for `entity`: a box set or a
    /// person searches TMDB by its own name; seasons/episodes hop to their
    /// parent series, whose stored ids name it, and their numbers select
    /// within it. Every other kind has no built-in provider here — `None`.
    async fn resolve_refresh_target(
        &self,
        items: &Arc<dyn ItemRepository>,
        entity: &BaseItemEntity,
    ) -> Result<Option<RefreshTarget>, ServiceError> {
        // Only the season/episode arms need the parent-series row; fetch it here
        // so the classification itself stays pure (unit-testable without a repo).
        let series = if matches!(short_kind(entity), "Season" | "Episode") {
            match entity
                .series_id
                .as_deref()
                .and_then(|s| Uuid::parse_str(s).ok())
            {
                Some(series_uuid) => items.retrieve_item(series_uuid).await?,
                None => None,
            }
        } else {
            None
        };
        Ok(refresh_target_of(entity, series.as_ref()))
    }

    /// The `Series` row a `Season`/`Episode` hangs off — C# `season.Series` /
    /// `episode.Series`. `None` without an item repository, or when the row
    /// carries no resolvable `SeriesId`.
    async fn parent_series_of(&self, entity: &BaseItemEntity) -> Option<BaseItemEntity> {
        let items = self.items.as_ref()?;
        let series_uuid = entity
            .series_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok())?;
        items.retrieve_item(series_uuid).await.ok().flatten()
    }

    /// `SeasonInfo.SeriesDisplayOrder`: the parent series' raw stored
    /// `DisplayOrder`, empty when it has none.
    async fn series_display_order_of(&self, entity: &BaseItemEntity) -> String {
        crate::tvdb::display_order_of(
            self.parent_series_of(entity)
                .await
                .and_then(|series| series.data)
                .as_deref(),
        )
    }

    /// The item's stored external ids (`BaseItemProviders`) as
    /// `(key, value)` pairs; empty without a store or when none are stored.
    async fn stored_provider_ids(&self, item_id: Uuid) -> Vec<(String, String)> {
        let Some(store) = &self.image_store else {
            return Vec::new();
        };
        match store.provider_ids_for_items(&[item_id]).await {
            Ok(mut map) => map.remove(&item_id).unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%item_id, %err, "could not read the item's provider ids");
                Vec::new()
            }
        }
    }

    /// A box set's or playlist's members, one per link in link order
    /// (`Folder.GetLinkedChildren`). `None` without a linked-children store:
    /// the members are unknown, which is not the same as having none.
    async fn members(
        &self,
        items: &dyn ItemRepository,
        item_id: Uuid,
    ) -> Result<Option<Vec<crate::metadata_merge::Member>>, ServiceError> {
        let Some(linked) = &self.linked_children else {
            return Ok(None);
        };
        let ids = linked.get_linked_children_ids(item_id, None).await?;
        // Only what the derivation reads is kept, so a long playlist is never
        // held as rows.
        let mut members = HashMap::new();
        for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            for row in items.retrieve_items(chunk).await? {
                if let Ok(id) = Uuid::parse_str(&row.id) {
                    members.insert(id, crate::metadata_merge::Member::from(row));
                }
            }
        }
        Ok(Some(
            ids.iter()
                .filter_map(|id| members.get(id).cloned())
                .collect(),
        ))
    }

    /// `BoxSet.GetLibraryFolderIds()` (`BoxSet.cs:250-288`, v12.2): the
    /// libraries a box set's members live in (`GetCollectionFolders`, so a
    /// location two libraries share counts for both), a member box set
    /// expanded to its own members once — the box set itself counts as
    /// expanded, so a cycle ends — in member order, distinct. `None` without
    /// a linked-children store or the library list.
    async fn library_folder_ids(
        &self,
        items: &dyn ItemRepository,
        item_id: Uuid,
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        /// What the walk keeps of a member, so no member row is held.
        enum Found {
            /// A box set, flattened into its own members.
            BoxSet,
            /// The libraries the member lives in.
            In(Vec<Uuid>),
        }
        let (Some(linked), Some(folders)) = (&self.linked_children, &self.virtual_folders) else {
            return Ok(None);
        };
        let folders = folders.library_folders().await?;
        let locate = |row: &BaseItemEntity| {
            if BaseItemKind::from_stored_type_name(&row.type_) == Some(BaseItemKind::BoxSet) {
                return Found::BoxSet;
            }
            let libraries = match row.path.as_deref().filter(|p| !p.is_empty()) {
                Some(path) => ferrofin_model::entities_media::libraries_holding(&folders, path),
                None => ferrofin_model::entities_media::owning_library(
                    &folders,
                    row.top_parent_id.as_deref(),
                    None,
                )
                .into_iter()
                .collect(),
            };
            Found::In(
                libraries
                    .into_iter()
                    .filter_map(|f| f.item_id.as_deref())
                    .filter_map(|raw| Uuid::parse_str(raw).ok())
                    .collect(),
            )
        };
        let mut rows = HashMap::new();
        let mut expanded = HashSet::from([item_id]);
        let mut stack = Vec::new();
        let mut ids = Vec::new();
        let mut next = Some(item_id);
        loop {
            // A box set's members go on top of the stack, first member last,
            // so they are flattened in place of the box set (`FlattenItems`).
            if let Some(container) = next.take() {
                let members = linked.get_linked_children_ids(container, None).await?;
                let missing: Vec<Uuid> = members
                    .iter()
                    .filter(|id| !rows.contains_key(*id))
                    .copied()
                    .collect();
                for chunk in missing.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
                    for row in items.retrieve_items(chunk).await? {
                        if let Ok(id) = Uuid::parse_str(&row.id) {
                            rows.insert(id, locate(&row));
                        }
                    }
                }
                stack.extend(members.into_iter().rev());
            }
            let Some(id) = stack.pop() else {
                break;
            };
            match rows.get(&id) {
                Some(Found::BoxSet) => {
                    if expanded.insert(id) {
                        next = Some(id);
                    }
                }
                Some(Found::In(libraries)) => {
                    for library in libraries {
                        if !ids.contains(library) {
                            ids.push(*library);
                        }
                    }
                }
                None => {}
            }
        }
        Ok(Some(ids))
    }

    /// `RefreshWithProviders`' local metadata provider for a box set or a
    /// playlist folder, `BoxSetXmlProvider` or `PlaylistXmlProvider`: its
    /// `collection.xml` or `playlist.xml` ([`crate::container_xml`]), read
    /// when the plan runs the local readers — never when identifying, nor
    /// under "Replace all metadata" while a metadata saver is enabled for the
    /// item (`isSavingMetadata`, `MetadataService.cs:803`). Its provider id
    /// elements are the item's external ids (`GetExternalIdInfos(item)`).
    async fn read_local_xml(
        &self,
        stored: &BaseItemEntity,
        file: Option<&crate::container_xml::LocalXmlFile>,
        plan: &ItemRefreshPlan,
        options: &MetadataRefreshOptions,
    ) -> Option<crate::local_xml::LocalContainerXml> {
        let (saver, file) = (self.container_xml.as_ref()?, file?);
        // A locked item returns before its local providers run
        // (`MetadataService.cs:785-788`).
        if !plan.local_metadata || options.search_result.is_some() || stored.is_locked {
            return None;
        }
        if options.replace_all_metadata {
            // `IsSaverEnabledForItem` logs a failure and counts the saver
            // as disabled.
            match saver
                .is_enabled_for(stored, ItemUpdateType::MetadataEdit)
                .await
            {
                Ok(true) => return None,
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(item_id = %stored.id, %err, "could not tell whether the item's local XML metadata is saved");
                }
            }
        }
        let kind = BaseItemKind::from_stored_type_name(&stored.type_)?;
        let keys: Vec<String> = crate::external_ids::external_id_infos(kind)
            .into_iter()
            .chain(self.external_id_infos.iter().cloned())
            .filter_map(|info| info.key)
            .collect();
        crate::container_xml::read(&file.path, kind, &keys).await
    }

    /// `ProviderManager.SaveMetadataAsync` with the NFO saver. A failure is
    /// logged, never returned: the metadata is already committed.
    async fn save_nfo(&self, item_id: Uuid, update: ItemUpdateType) {
        if let Some(saver) = &self.nfo_saver
            && let Err(error) = saver.save(item_id, update).await
        {
            tracing::warn!(%item_id, %error, "NFO metadata saver failed");
        }
    }

    /// `ProviderManager.SaveMetadataAsync`: the NFO saver, then the
    /// `collection.xml`/`playlist.xml` saver, over one read of the item's row
    /// (each saver reads it again under its file's lock before it writes).
    /// Returns whether the latter wrote its file. Failures are logged, never
    /// returned: the metadata is already committed.
    async fn run_savers(&self, item_id: Uuid, update: ItemUpdateType) -> bool {
        if self.nfo_saver.is_none() && self.container_xml.is_none() {
            return false;
        }
        // A manager built without an item store (no remote images wired):
        // each saver reads for itself.
        let Some(items) = &self.items else {
            self.save_nfo(item_id, update).await;
            return self.save_container_xml(item_id, update).await;
        };
        let row = match items.retrieve_item(item_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%item_id, %error, "the metadata savers could not read the item");
                return false;
            }
        };
        if let Some(saver) = &self.nfo_saver
            && let Err(error) = saver.save_read(item_id, &row, update).await
        {
            tracing::warn!(%item_id, %error, "NFO metadata saver failed");
        }
        let Some(saver) = &self.container_xml else {
            return false;
        };
        saver
            .save_read(item_id, &row, update)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%item_id, %error, "local XML metadata saver failed");
                false
            })
    }

    /// `ProviderManager.SaveMetadataAsync` with the `collection.xml` and
    /// `playlist.xml` saver: whether it wrote the file. A failure is logged, never returned: the
    /// metadata is already committed.
    async fn save_container_xml(&self, item_id: Uuid, update: ItemUpdateType) -> bool {
        let Some(saver) = &self.container_xml else {
            return false;
        };
        saver.save(item_id, update).await.unwrap_or_else(|error| {
            tracing::warn!(%item_id, %error, "local XML metadata saver failed");
            false
        })
    }

    /// The item's locked metadata fields. Without a store nothing is
    /// persisted, so nothing is locked; a failed read locks every field
    /// rather than let a refresh overwrite one the user locked.
    async fn stored_locked_fields(&self, item_id: Uuid) -> Vec<MetadataField> {
        let Some(store) = &self.image_store else {
            return Vec::new();
        };
        match store.locked_fields_for_items(&[item_id]).await {
            Ok(mut map) => map.remove(&item_id).unwrap_or_default(),
            Err(err) => {
                tracing::warn!(%item_id, %err, "could not read the item's locked fields");
                crate::metadata_merge::ALL_LOCKABLE_FIELDS.to_vec()
            }
        }
    }

    /// `TmdbBoxSetProvider`'s answer: the collection `collection_id` names (the
    /// lookup's `Tmdb` id), else the top hit of a collection search by the box
    /// set's name, parsed and cleaned as `GetMetadata` does
    /// (`TmdbBoxSetProvider.cs:105-108`): its name and overview, and its id. Its
    /// artwork is `refresh_ordered_images`' (`TmdbBoxSetImageProvider`).
    async fn tmdb_box_set(
        tmdb: &TmdbClient,
        name: &str,
        collection_id: Option<i64>,
        language: Option<&str>,
    ) -> Option<MetadataResult> {
        let collection_id = if let Some(id) = collection_id {
            id
        } else {
            let parsed = ferrofin_naming::video::video_resolver::parse_name(name, naming_options());
            tmdb.search_collection(&crate::tmdb::clean_name(&parsed.name), language)
                .await
                .into_iter()
                .next()?
                .tmdb_id
        };
        let collection = tmdb.collection(collection_id, language).await?;
        Some(MetadataResult {
            provider_ids: vec![("Tmdb".to_owned(), collection_id.to_string())],
            ..MetadataResult::of(BaseItemEntity {
                name: Some(collection.name),
                overview: collection.overview,
                ..BaseItemEntity::default()
            })
        })
    }

    /// `TmdbPersonProvider`'s answer: the person's TMDB id (the lookup's, else
    /// the first name-search hit), and its biography, birth and death dates and
    /// birthplace under the looked-up `name`. Its profile image is
    /// `refresh_ordered_images`' (`TmdbPersonImageProvider`), which reads the
    /// same `/person` response ([`TmdbClient::person_images`]).
    async fn tmdb_person(
        tmdb: &TmdbClient,
        name: &str,
        tmdb_id: Option<i64>,
        language: Option<&str>,
    ) -> Option<MetadataResult> {
        let tmdb_id = if let Some(id) = tmdb_id {
            id
        } else {
            tmdb.search_person(name).await.into_iter().next()?.tmdb_id
        };
        let details = tmdb.person_details_for_language(tmdb_id, language).await?;
        Some(MetadataResult {
            provider_ids: vec![("Tmdb".to_owned(), tmdb_id.to_string())],
            ..MetadataResult::of(BaseItemEntity {
                // `Name = info.Name`: the name it was looked up by.
                name: Some(name.to_owned()),
                overview: details.biography,
                production_locations: details.place_of_birth,
                premiere_date: details.birthday.as_deref().and_then(parse_ymd),
                end_date: details.deathday.as_deref().and_then(parse_ymd),
                ..BaseItemEntity::default()
            })
        })
    }

    /// Every enabled remote metadata provider of an item with no file of its
    /// own, one after the other in the library's order
    /// ([`metadata_sources`](Self::metadata_sources)), each answer folded into
    /// `temp` as the library scan folds it ([`RemoteFold`], the port of
    /// `ExecuteRemoteProviders`): the first answer wins a field, a later one
    /// fills what is still empty, and the ids an answer brings join the lookup
    /// the next provider resolves by.
    ///
    /// A plugin's metadata source is told what the scan tells it of an item with
    /// a file: its id, kind, name, year and path, and the ids known at its turn.
    async fn fetch_remote_metadata(&self, item_id: Uuid, lookup: MetadataLookup<'_>) -> Fetched {
        let row = lookup.row;
        let mut sources = self.metadata_sources(row, lookup.library, lookup.prefer);
        if lookup.target.is_none() {
            sources.retain(|source| matches!(source, MetadataSource::Dynamic(_)));
        }
        if sources.is_empty() {
            return Fetched::default();
        }
        let language = self.preferred_metadata_language(row).await;
        let country = self.preferred_metadata_country_code(row).await;
        let mut fold = RemoteFold::new(lookup.own_ids, &language);
        let mut temp = RemoteAnswer::for_row(row, None).item;
        for source in sources {
            let answer = match source {
                MetadataSource::BuiltIn(name) => {
                    self.built_in_answer(name, &lookup, &fold.lookup, (&language, &country))
                        .await
                }
                MetadataSource::Dynamic(index) => {
                    let request = ferrofin_traits::providers::DynamicMetadataLookup {
                        item_id,
                        kind: short_kind(row).to_owned(),
                        name: lookup
                            .chosen_name
                            .or(row.name.as_deref())
                            .unwrap_or_default()
                            .to_owned(),
                        production_year: lookup.year,
                        index_number: row.index_number.and_then(|n| i32::try_from(n).ok()),
                        index_number_end: crate::episode::lookup_range_end(row),
                        parent_index_number: row
                            .parent_index_number
                            .and_then(|n| i32::try_from(n).ok()),
                        path: row.path.clone(),
                        provider_ids: fold.lookup.clone(),
                        series_provider_ids: lookup.series_ids.to_vec(),
                        language: language.clone(),
                        country: country.clone(),
                    };
                    ask_dynamic(self.dynamic_providers[index].as_ref(), &request, row).await
                }
            };
            if let Some(answer) = answer {
                fold.take(&mut temp, answer);
            }
        }
        Fetched {
            item: fold.result.answered.then_some(temp),
            provider_ids: fold.result.provider_ids,
            credits: fold.result.credits,
        }
    }

    /// Built-in provider `name`'s answer for the item `lookup` names, by `ids`,
    /// the lookup's own ids and those the answers before it brought.
    ///
    /// - A box set or a person: TheMovieDb, by its `Tmdb` id, else its name.
    /// - A season or an episode resolves by ids, never by a name: TheMovieDb by
    ///   the series' `Tmdb` id (`TmdbSeasonProvider.cs:49-56`,
    ///   `TmdbEpisodeProvider.cs:92-97`), OMDb by the series' `Imdb` id and the
    ///   episode's own, TheTVDB by the item's own `Tvdb` id when `ids` has one
    ///   (plugin `v24`), else by the series' `Tvdb` id in the series' display
    ///   order. A missing episode (no path) gets no answer from TheMovieDb or
    ///   OMDb ([`answers_for_episode`]).
    ///
    /// Only OMDb claims an answer language: the others were asked in the item's.
    async fn built_in_answer(
        &self,
        name: &str,
        lookup: &MetadataLookup<'_>,
        ids: &[(String, String)],
        (language, country): (&str, &str),
    ) -> Option<RemoteAnswer> {
        let row = lookup.row;
        let tmdb_language = crate::tmdb::normalize_language(Some(language), Some(country));
        let tmdb_language = tmdb_language.as_deref();
        let own_tmdb = provider_id_of_pairs(ids, "Tmdb").and_then(parse_numeric_provider_id);
        let series_id = |key: &str| {
            provider_id_of_pairs(lookup.series_ids, key)
                .and_then(parse_numeric_provider_id)
                .filter(|id| *id > 0)
        };
        let result = match lookup.target.as_ref()? {
            RefreshTarget::BoxSet { name } => {
                let name = lookup.chosen_name.unwrap_or(name);
                Self::tmdb_box_set(self.tmdb.as_ref()?, name, own_tmdb, tmdb_language).await?
            }
            RefreshTarget::Person { name } => {
                let name = lookup.chosen_name.unwrap_or(name);
                Self::tmdb_person(self.tmdb.as_ref()?, name, own_tmdb, tmdb_language).await?
            }
            &RefreshTarget::Season { season_number, .. } if name == fetcher_names::TMDB => {
                let (client, series) = self.tmdb.as_ref().zip(series_id("Tmdb"))?;
                let details = client
                    .season_details_for_language(series, season_number, tmdb_language)
                    .await?;
                crate::season::tmdb_answer(
                    &details,
                    season_number,
                    client.import_season_name().await,
                )
            }
            &RefreshTarget::Season { season_number, .. } => {
                self.tvdb_season(row, (ids, series_id("Tvdb")), season_number)
                    .await?
            }
            &RefreshTarget::Episode {
                season_number,
                episode_number,
                ..
            } => {
                if !answers_for_episode(row, name) {
                    return None;
                }
                let numbers = (season_number, episode_number);
                let answer = if name == fetcher_names::TMDB {
                    self.tmdb_episode(
                        (row, series_id("Tmdb")),
                        season_number,
                        (episode_number, crate::episode::lookup_range_end(row)),
                        tmdb_language,
                    )
                    .await
                } else if name == fetcher_names::OMDB {
                    self.omdb_episode(
                        provider_id_of_pairs(lookup.series_ids, "Imdb"),
                        provider_id_of_pairs(ids, "Imdb"),
                        numbers,
                        (language, country),
                    )
                    .await
                } else {
                    self.tvdb_episode(row, (ids, series_id("Tvdb")), numbers, language)
                        .await
                }?;
                return Some(RemoteAnswer::of_result(row, answer.result, answer.language));
            }
        };
        Some(RemoteAnswer::of_result(row, result, None))
    }

    /// `TvdbSeasonProvider`'s answer for a path-less season (plugin `v24`):
    /// by its own `Tvdb` id among the lookup's `ids` when it is not 0
    /// (`228f7b3`), else season `season_number` of the series known as
    /// `series_tvdb_id`, in the series' display order.
    async fn tvdb_season(
        &self,
        row: &BaseItemEntity,
        (ids, series_tvdb_id): (&[(String, String)], Option<i64>),
        season_number: i32,
    ) -> Option<MetadataResult> {
        let client = self.tvdb.as_ref()?;
        let own_id = crate::tvdb::own_tvdb_id(ids)?;
        if own_id == 0 && series_tvdb_id.is_none() {
            return None;
        }
        let language = self.preferred_metadata_language(row).await;
        let three_letter = self.three_letter_language_names(&language);
        // The order only picks the season the series lists.
        let display_order = if own_id == 0 {
            self.series_display_order_of(row).await
        } else {
            String::new()
        };
        crate::season::tvdb_season(
            client,
            own_id,
            series_tvdb_id.map(|series| (series, crate::tvdb::season_lookup_order(&display_order))),
            Some(season_number),
            &language,
            &three_letter,
        )
        .await
    }

    /// The ISO 639-2 codes the culture table lists for `language`, which a
    /// TheTVDB translation's language is matched against.
    fn three_letter_language_names(&self, language: &str) -> Vec<String> {
        self.localization.as_ref().map_or_else(Vec::new, |l| {
            crate::tvdb::three_letter_language_names(&l.get_cultures(), language)
        })
    }

    /// `OmdbEpisodeProvider`'s answer: the episode's entry in its series' season
    /// listing, by the series' `Imdb` id and the episode's own (found first).
    async fn omdb_episode(
        &self,
        series_imdb: Option<&str>,
        own_imdb: Option<&str>,
        (season_number, episode_number): (i32, i32),
        (language, country): (&str, &str),
    ) -> Option<crate::episode::EpisodeAnswer> {
        let (omdb, series) = self.omdb.as_ref().zip(series_imdb)?;
        let record = omdb
            .episode(series, season_number, episode_number, own_imdb)
            .await?;
        let mut answer = crate::episode::omdb_answer(
            &record,
            crate::episode::OmdbGates {
                english: crate::metadata_merge::language_subtag(language) == "en",
                us: country.eq_ignore_ascii_case("US"),
                cast_and_crew: omdb.cast_and_crew().await,
            },
            season_number,
            episode_number,
        );
        self.normalize_original_language(&mut answer.result.item);
        Some(answer)
    }

    /// `item.OriginalLanguage = …` (`OmdbProvider.cs:428`) assigns through the
    /// `BaseItem.OriginalLanguage` setter, so the provider's `"English"` is
    /// stored as `"en"`; without a localization manager the value is kept, as
    /// C#'s `LocalizationManager?.` does.
    fn normalize_original_language(&self, item: &mut BaseItemEntity) {
        if let Some(value) = item.original_language.as_deref() {
            item.original_language =
                Some(ferrofin_traits::localization::normalize_original_language(
                    self.localization.as_deref(),
                    value,
                ));
        }
    }

    /// `TvdbEpisodeProvider`'s answer (plugin `v24`): TheTVDB's record for the
    /// episode by its own `Tvdb` id among the lookup's `ids` when it is not 0
    /// (`228f7b3`), else for the episode of the series known as
    /// `series_tvdb_id`, numbered in the series' display order; localized
    /// into `language`.
    async fn tvdb_episode(
        &self,
        row: &BaseItemEntity,
        (ids, series_tvdb_id): (&[(String, String)], Option<i64>),
        (season_number, episode_number): (i32, i32),
        language: &str,
    ) -> Option<crate::episode::EpisodeAnswer> {
        let client = self.tvdb.as_ref()?;
        let own_id = crate::tvdb::own_tvdb_id(ids)?;
        if own_id == 0 && series_tvdb_id.is_none() {
            return None;
        }
        let three_letter = self.three_letter_language_names(language);
        let display_order = self.series_display_order_of(row).await;
        let mut record = if own_id == 0 {
            let (season_type, season, number) =
                crate::tvdb::episode_lookup(&display_order, Some(season_number), episode_number);
            client
                .episode_by_number(series_tvdb_id?, season_type, season, number)
                .await?
        } else {
            client.episode_details(own_id).await?
        };
        record.localize(language, &three_letter);
        Some(crate::episode::tvdb_answer(
            &record,
            display_order.is_empty(),
            season_number,
            episode_number,
        ))
    }

    /// `TmdbEpisodeProvider`'s answer: the episode's entry in the series'
    /// season response — for a multi-episode one (`episode_end`), every entry
    /// up to its end, joined ([`crate::episode::TmdbEpisodeLookup`]) — and
    /// the first one's own request, by the series' `Tmdb` id only, in the
    /// display order of `row`'s series (`info.SeriesDisplayOrder`): under an order
    /// TMDb keeps an episode group for, the aired numbers the group maps the
    /// episode to ([`TmdbClient::episode_group`]). No answer when a request
    /// for the group or one of its seasons failed, which TMDbLib throws out
    /// of `GetEpisodeAsync`.
    async fn tmdb_episode(
        &self,
        (row, series_tmdb_id): (&BaseItemEntity, Option<i64>),
        season_number: i32,
        (episode_number, episode_end): (i32, Option<i32>),
        language: Option<&str>,
    ) -> Option<crate::episode::EpisodeAnswer> {
        let (client, series) = self.tmdb.as_ref().zip(series_tmdb_id)?;
        let display_order = self.series_display_order_of(row).await;
        let group = client
            .episode_group(series, &display_order, language)
            .await
            .ok()?;
        let lookup = crate::episode::TmdbEpisodeLookup::new(
            group.as_ref(),
            season_number,
            (episode_number, episode_end),
        );
        let (listings, failures) = crate::rate_limit::count_request_failures(async {
            let mut listings = HashMap::new();
            for aired in lookup.seasons() {
                if let Some(details) = client
                    .season_details_for_language(series, aired, language)
                    .await
                {
                    listings.insert(aired, details);
                }
            }
            listings
        })
        .await;
        if failures > 0 {
            // The scope above hides it from the caller's.
            crate::rate_limit::note_request_failure();
            return None;
        }
        let (aired_season, entry) = lookup.episode(|aired| listings.get(&aired))?;
        let extras = client
            .episode_extras_for_language(series, aired_season, entry.episode_number, language)
            .await;
        Some(crate::episode::tmdb_answer(
            &entry,
            extras.as_ref(),
            season_number,
            episode_number,
        ))
    }

    /// The image types `item_id` already has — what a refresh that fills only
    /// the missing ones ([`ImageFetch::MissingOnly`]) leaves alone. Unknown
    /// (no store, or a failed read) counts every type as present, so nothing
    /// is overwritten on a guess.
    async fn stored_images(&self, item_id: Uuid) -> Option<Vec<ItemImageInfo>> {
        let store = self.image_store.as_ref()?;
        match store.scan_stored_links(&[item_id]).await {
            Ok(Some(mut links)) => Some(links.remove(&item_id).map_or_default(|l| l.images)),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(%item_id, %err, "could not read the item's images");
                None
            }
        }
    }

    /// Makes `edit`'s change to the item's stored images. An image list saved
    /// between the read and the write is not overwritten: `edit` runs again on
    /// the rows as they are then. Returns whether the rows were saved.
    async fn edit_stored_images(
        &self,
        item_id: Uuid,
        mut edit: impl FnMut(&mut Vec<ItemImageInfo>) + Send,
    ) -> Result<bool, ServiceError> {
        let Some(store) = &self.image_store else {
            return Ok(false);
        };
        loop {
            let Some(stored) = self.stored_images(item_id).await else {
                return Ok(false);
            };
            let mut images = stored.clone();
            edit(&mut images);
            if images == stored {
                return Ok(false);
            }
            if store
                .save_item_images_if_unchanged(item_id, &stored, &images)
                .await?
            {
                return Ok(true);
            }
            tracing::debug!(%item_id, "the item's images changed before the save; starting over");
        }
    }

    /// The refresh behind [`refresh_full_item`](ProviderManager::refresh_full_item)
    /// / [`refresh_single_item`](ProviderManager::refresh_single_item), for the
    /// items the library scan does not refresh: the ones with no file of their
    /// own — a box set, a person, a season or episode with no path (a virtual
    /// season) and the by-name items. Everything with a path refreshes through
    /// the library scan (`LibraryManager::queue_refresh_scan`), which runs the
    /// probe, the NFO and every metadata provider.
    ///
    /// The port of `MetadataService.RefreshMetadata` for those kinds: the
    /// providers of the item's kind, built-in and plugin, in the library's
    /// order ([`fetch_remote_metadata`]), are
    /// resolved by the item's own or the chosen ids, their result merged
    /// onto the stored row by `RefreshWithProviders`' rule
    /// ([`merge_refresh`](crate::metadata_merge::merge_refresh), shared with
    /// the scan: Default replaces with the stored values as fallback,
    /// "Search for missing metadata" fills, "Replace all metadata" replaces
    /// and — with `RemoveOldMetadata` — clears what the provider did not
    /// return, never a locked field), the sort key settled as the scan
    /// settles it, and the row saved under `SaveInternal`'s rule with
    /// `DateLastRefreshed` stamped only when no provider failed. The credits
    /// the providers answered with are saved with the row (`pass_credits`'
    /// rule; a `Cast` lock keeps the stored ones). Before the merge, a box
    /// set or playlist takes its members' values and a season its virtual
    /// flag from its episodes (`UpdateMetadataFromChildren`).
    ///
    /// `identified` says the item is the one an Identify's result in
    /// `options` was chosen for, which takes the result's ids as its own (the
    /// controller's `SetProviderIds`). A child of it, a series' season or
    /// episode its `RefreshAllMetadata` refreshes with the same options, takes
    /// the result only as `ApplySearchResult` hands it on: a season's or an
    /// episode's series ids, its own left as stored.
    ///
    /// [`fetch_remote_metadata`]: Self::fetch_remote_metadata
    // One gate-fetch-merge-save sequence, read top to bottom.
    #[allow(clippy::too_many_lines)]
    async fn refresh_item(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
        identified: bool,
        replay: Option<RefreshReplay>,
    ) -> Result<ItemUpdateType, ServiceError> {
        use crate::metadata_merge::{RefreshAnswers, RefreshMerge, supports_people};
        // The item's metadata lock. A first pass takes it only after its
        // fetches, to read the row again before it saves, so an edit never
        // waits for a provider; a pass merging onto a changed row fetches
        // nothing and holds it throughout. The first pass holds the item's
        // refresh lock throughout, for itself and its replay.
        let (_refresh, replay_lock) = if replay.is_some() {
            (None, Some(self.lock_item_metadata(item_id).await))
        } else {
            (Some(self.lock_item_refresh(item_id).await), None)
        };
        // "Identify → Apply": the chosen result's ids become the item's, and
        // they are persisted BEFORE anything else — including every gate and
        // early return below. C# does this in the CONTROLLER, outside the
        // refresh, and comments why: "Since the refresh process won't erase
        // provider Ids, we need to set this explicitly now"
        // (`ItemLookupController.ApplySearchCriteria`). Its `SaveInternal`
        // then always writes, because `ReplaceAllMetadata` is set. So Apply on
        // a LOCKED item, or in a library with every metadata downloader
        // unticked, still records the ids the user chose. A pass merging onto
        // a changed row writes them no second time: an edit may have changed
        // them since.
        let chosen_ids = crate::metadata_merge::set_provider_ids(
            options
                .search_result
                .as_ref()
                .and_then(|result| result.provider_ids.as_ref())
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let identified = identified && options.search_result.is_some() && replay.is_none();
        if identified && let Some(store) = &self.image_store {
            store.replace_provider_ids(item_id, &chosen_ids).await?;
        }
        // The item store comes with the TMDB client (`with_remote_images`):
        // without it there is no row to refresh.
        let Some(items) = &self.items else {
            return Ok(ItemUpdateType::None);
        };
        let Some(stored) = items.retrieve_item(item_id).await? else {
            return Err(ServiceError::not_found(format!("item {item_id}")));
        };
        // The images this refresh may replace: one stored from here on is an
        // upload, which it keeps ([`replaceable`]).
        let mut images_at_start = if replay.is_none() {
            self.stored_images(item_id).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        // `if (refreshOptions.RemoveOldMetadata &&
        // refreshOptions.ReplaceAllImages) ImageProvider.RemoveImages(item)`
        // (`MetadataService.cs:112-118`): before every provider, whatever the
        // lock or the modes.
        let removed_images = match &replay {
            Some(replay) => replay.removed_images,
            None => {
                options.remove_old_metadata
                    && options.replace_all_images
                    && self
                        .remove_own_images(item_id, &stored, &images_at_start)
                        .await?
            }
        };
        // The item's `LockedFields`: the merge leaves them as stored.
        let locked_fields = self.stored_locked_fields(item_id).await;
        let stored_ids = if identified {
            chosen_ids.clone()
        } else {
            self.stored_provider_ids(item_id).await
        };
        // ── Which providers run: `MetadataService.RefreshMetadata`'s own
        // decision (`GetProviders` / `GetNonLocalImageProviders`,
        // `MetadataService.cs:94-99,647-749`), the one the library scan
        // decides by. A remote provider runs on a first refresh, an elapsed
        // `AutomaticRefreshIntervalDays`, a full refresh or a replace — never
        // on a plain Default refresh of an item already refreshed — and the
        // remote images only on an image full refresh or a first refresh
        // (then filling only the missing types unless replacing them). An
        // item with no file has no file change, probe or local reader to
        // monitor.
        let library = self.library_options_for(&stored).await;
        // `ValidateImages` (`MetadataService.cs:121-143`) runs first, whatever
        // the lock or the fetcher checkboxes: the local image providers. With
        // "Save artwork into media folders" and "Replace existing images"
        // upstream registers no new local file
        // (`IsSaveLocalMetadataEnabled() && ReplaceAllImages`).
        let saves_local_and_replaces = options.replace_all_images
            && library
                .as_ref()
                .is_some_and(|library| library.save_local_metadata);
        // A failed validation is logged and the refresh goes on without the
        // remote image providers, unstamped (`localImagesFailed`,
        // `MetadataService.cs:127-143,195-198`).
        let (local_images, local_images_failed) = if let Some(replay) = &replay {
            replay.local_images
        } else if saves_local_and_replaces {
            (false, false)
        } else {
            match self
                .validate_virtual_season_images(item_id, &stored, &mut images_at_start)
                .await
            {
                Ok(saved) => (saved, false),
                Err(err) => {
                    tracing::warn!(%item_id, %err, "could not validate the item's local images");
                    (false, true)
                }
            }
        };
        let request = RefreshRequest {
            options,
            force_save: options.force_save,
        };
        // A by-name item off its rebased path is required to refresh
        // (`Genre.RequiresRefresh` and its kin, `MetadataService.cs:99-110`).
        let rebased = self.rebased_by_name_path(&stored);
        // A box set's or playlist's local metadata provider,
        // `BoxSetXmlProvider` or `PlaylistXmlProvider`: its file, which its
        // change monitor watches.
        // One the server still has to write is not read: it is written below.
        let xml_file = if self.container_xml.is_none() || self.container_file_stale(&stored).await?
        {
            None
        } else {
            crate::container_xml::local_file(&stored).await
        };
        let file = FileFacts {
            local_metadata: xml_file.as_ref().map(|file| LocalMetadataFile {
                mtime: file.mtime,
                format: LocalMetadataFormat::Xml,
            }),
            path_rebased: rebased.is_some(),
            ..NO_FILE
        };
        let plan = plan_item_refresh(
            Some(&StoredState {
                date_last_refreshed: stored.date_last_refreshed,
                date_last_saved: stored.date_last_saved,
                date_modified: stored.date_modified,
                run_time_ticks: stored.run_time_ticks,
                total_bitrate: stored.total_bitrate,
                is_virtual_item: stored.is_virtual_item,
                is_locked: stored.is_locked,
            }),
            &file,
            &request,
            library.as_ref(),
            Utc::now(),
            false,
        );
        // ── The gate (C# `ProviderManager.CanRefreshMetadata` /
        // `CanRefreshImages`): the owning library's fetcher checkboxes and the
        // item's `IsLocked` flag.
        let gated = self.gated_options(&stored, options).await;
        let local = self
            .read_local_xml(&stored, xml_file.as_ref(), &plan, options)
            .await;
        // `isLocalLocked`: a file that locks the item runs no remote provider.
        let local_locked = local
            .as_ref()
            .is_some_and(|local| local.item.item.is_locked);
        let fetch = Fetch {
            metadata: plan.remote_metadata
                && wants_fetch(gated.metadata_refresh_mode)
                && !local_locked,
            images: !local_images_failed
                && plan.remote_images != ImageFetch::None
                && wants_fetch(gated.image_refresh_mode),
        };
        // The result whose name and year the item is looked up by. A season or
        // an episode is looked up by its own, as the result is its series'
        // (`ApplySearchResult`), and so is any other child of an identified
        // item (a divergence of the `metadata-refresh` row).
        let series_child = matches!(short_kind(&stored), "Season" | "Episode");
        let chosen = options
            .search_result
            .as_ref()
            .filter(|_| identified && !series_child);
        let chosen_name = chosen
            .and_then(|r| r.name.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty());
        // `ApplySearchResult` (`MetadataService.cs:272-293`) clears an
        // identified season's or episode's own ids whenever the item has a
        // provider (`providers.Count > 0`): the lookup's `ProviderIds` are the
        // item's (`GetItemLookupInfo`), so it keeps only the ids they return.
        // An episode always has one, its forced `ProbeProvider` and
        // `TrickplayProvider`, whatever the lock and the checkboxes; a
        // path-less season has only remote ones, and with none of them
        // nothing clears the chosen ids stored above.
        let own_ids_cleared = options.search_result.is_some()
            && match BaseItemKind::from_stored_type_name(&stored.type_) {
                Some(BaseItemKind::Episode) => true,
                Some(BaseItemKind::Season) => fetch.metadata,
                _ => false,
            };
        // The fetch, with its provider failures counted: a provider that
        // failed keeps the refresh from being stamped, one that found nothing
        // does not (owner decision D1, `RefreshResult.Failures`).
        let (fetched, failures) = if fetch.metadata && replay.is_none() {
            let target = self.resolve_refresh_target(items, &stored).await?;
            // `ApplySearchResult`: an identified season or episode looks up by
            // the chosen result's ids as its SERIES' ids and has none of its own.
            let (series_ids, own_ids) = if !series_child {
                (Vec::new(), stored_ids.clone())
            } else if options.search_result.is_some() {
                (chosen_ids.clone(), Vec::new())
            } else {
                let series_ids = match target.as_ref().and_then(RefreshTarget::series_id) {
                    Some(series) => self.stored_provider_ids(series).await,
                    None => Vec::new(),
                };
                (series_ids, stored_ids.clone())
            };
            let lookup = MetadataLookup {
                row: &stored,
                target,
                chosen_name,
                year: match chosen {
                    Some(result) => result.production_year,
                    None => stored
                        .production_year
                        .and_then(|year| i32::try_from(year).ok()),
                },
                series_ids: &series_ids,
                own_ids: &own_ids,
                library: library.as_ref(),
                prefer: options
                    .search_result
                    .as_ref()
                    .and_then(|result| result.search_provider_name.as_deref()),
            };
            // Boxed: the fold's future carries every provider's state
            // (`clippy::large_futures`).
            crate::rate_limit::count_request_failures(Box::pin(
                self.fetch_remote_metadata(item_id, lookup),
            ))
            .await
        } else {
            (Fetched::default(), 0)
        };
        // A pass merging onto a changed row takes the first pass's answers.
        let (fetched, fetch_failures) = match &replay {
            Some(replay) => (replay.fetched.clone(), replay.fetch_failures),
            None => (fetched, failures),
        };
        let answers = replay.is_none().then(|| fetched.clone());
        let mut failures = fetch_failures + u32::from(local_images_failed);
        // A box set or playlist (`EnableUpdatingOfficialRatingFromChildren`)
        // scores its members' ratings (`UpdateOfficialRating`) against its
        // `GetPreferredMetadataCountryCode()`.
        let member_rating_scale = match (
            BaseItemKind::from_stored_type_name(&stored.type_),
            &self.localization,
        ) {
            (Some(BaseItemKind::BoxSet | BaseItemKind::Playlist), Some(localization)) => Some((
                localization,
                self.preferred_metadata_country_code(&stored).await,
            )),
            _ => None,
        };
        let mut base = stored.clone();
        // Whether the children changed a value `UpdateMetadataFromChildren`
        // reports as `MetadataEdit`: a box set's or playlist's date, year,
        // genres, studios or rating, a season's virtual flag.
        let mut children_edited = false;
        // `BeforeSave` → `UpdateMetadataFromChildren` (`MetadataService.cs:
        // 404-483`): past the `isFullRefresh` gate a box set or playlist takes
        // its runtime, genres, studios, date and rating from its members
        // before the providers merge, honouring `IsLocked` and the field locks.
        let container = BaseItemKind::from_stored_type_name(&stored.type_)
            .filter(|kind| matches!(kind, BaseItemKind::BoxSet | BaseItemKind::Playlist));
        if let Some(kind) = container
            && crate::refresh_plan::full_refresh(&plan, &request)
            && let Some(members) = self.members(items.as_ref(), item_id).await?
        {
            crate::metadata_merge::update_from_members(&mut base, kind, &members, &locked_fields);
            // `UpdateOfficialRating` (`:623-635`).
            if let Some((localization, country)) = &member_rating_scale
                && !stored.is_locked
                && !locked_fields.contains(&MetadataField::OfficialRating)
            {
                base.official_rating = crate::metadata_merge::rating_to_items(
                    base.official_rating.as_deref(),
                    members.iter().map(|m| m.official_rating.as_deref()),
                    |rating| localization.get_rating_score(rating, Some(country)),
                )
                .map(str::to_owned);
            }
            children_edited = crate::metadata_merge::members_edited(&stored, &base);
        }
        // `SeasonMetadataService.UpdateMetadataFromChildren` (`SeasonMetadataService.cs:
        // 94-103`): past `isFullRefresh || updateType > None` (the images this
        // refresh removed or validated before `BeforeSave`), whatever the lock,
        // a season is virtual only while it and all its episodes are path-less
        // (`SaveIsVirtualItem`).
        if BaseItemKind::from_stored_type_name(&stored.type_) == Some(BaseItemKind::Season)
            && (crate::refresh_plan::full_refresh(&plan, &request)
                || removed_images
                || local_images)
        {
            let episodes = crate::season_episodes::season_episode_rows(
                items.as_ref(),
                item_id,
                stored.clone(),
                &ferrofin_traits::options::InternalItemsQuery::default(),
                self.display_specials_within_seasons
                    .as_ref()
                    .is_none_or(|read| read()),
            )
            .await?;
            children_edited |= crate::season::save_is_virtual_item(&mut base, &episodes);
        }
        // `BoxSetMetadataService.BeforeSaveInternal`: on every refresh, past
        // any gate or lock, a box set's `LibraryFolderIds` — the libraries
        // `BoxSet.IsVisible` checks the user against — follow its members.
        if container == Some(BaseItemKind::BoxSet)
            && let Some(ids) = self.library_folder_ids(items.as_ref(), item_id).await?
            && let Some(data) =
                crate::metadata_merge::data_with_library_folder_ids(base.data.as_deref(), &ids)
        {
            base.data = Some(data);
        }
        // `RefreshWithProviders`: a locked item merges nothing; otherwise the
        // provider result — starting from what upstream's `temp` starts with,
        // the item's `ParentIndexNumber` and preferred metadata language and
        // country (`MetadataService.cs:790-795`) — merges onto the stored row
        // when a provider answered (`UpdateType > None`).
        let current = MetadataResult {
            provider_ids: if own_ids_cleared {
                Vec::new()
            } else {
                stored_ids.clone()
            },
            locked_fields: locked_fields.clone(),
            ..MetadataResult::of(base)
        };
        let downloaded = fetched.item.is_some();
        // `hasRemoteMetadata`: with only the local file answering and a
        // remote provider failing, "Replace all metadata" keeps the stored
        // values (`MetadataService.cs:898-902`).
        let merge = RefreshMerge::of(
            options,
            RefreshAnswers {
                any: true,
                failed: failures > 0,
                remote: downloaded,
                local_locked,
            },
        );
        // The file's links, kept for after the save: they count only for a
        // container outside the data directory (`BoxSetMetadataService` and
        // `PlaylistMetadataService.MergeData`). A playlist's file also
        // carries its shares and media type, which that merge takes too.
        let mut local = local;
        let local_members = local
            .as_mut()
            .map(|local| std::mem::take(&mut local.children));
        let local_playlist = local
            .as_mut()
            .filter(|_| container == Some(BaseItemKind::Playlist))
            .map(|local| {
                (
                    std::mem::take(&mut local.shares),
                    crate::local_xml::playlist_media_type(local.playlist_media_type.as_deref()),
                )
            });
        let local_people = local.as_mut().and_then(|local| local.item.people.take());
        // The credits the answers carried, as the scan folds them
        // ([`pass_credits`](crate::metadata_merge::pass_credits)): `None`
        // keeps the stored ones. A locked item and a `Cast` lock keep them
        // too (`MetadataService.cs:1235`), and a kind without people never
        // saves any (`SaveItemAsync`, `:320`): a `playlist.xml`'s are dropped.
        let mut credits = if stored.is_locked
            || locked_fields.contains(&MetadataField::Cast)
            || !supports_people(BaseItemKind::from_stored_type_name(&stored.type_))
        {
            None
        } else {
            crate::metadata_merge::pass_credits(local_people, &fetched.credits, merge.keep_existing)
        };
        let mut merged = match (local, fetched.item) {
            // `RefreshWithProviders` with a local result: `temp` starts with
            // the item's path, ids, `ParentIndexNumber` and preferred
            // language and country (`MetadataService.cs:790-795`), takes the
            // file's values (`MergeData(localItem, temp, [], false, true)`,
            // `:850`), then the remote answer fills what the file left empty
            // (`MergeData(result, temp, [], false, false)`, `:1003`).
            (Some(local), remote) if !stored.is_locked => {
                let mut temp = MetadataResult::of(BaseItemEntity {
                    id: stored.id.clone(),
                    type_: stored.type_.clone(),
                    path: stored.path.clone(),
                    parent_index_number: stored.parent_index_number,
                    preferred_metadata_language: stored.preferred_metadata_language.clone(),
                    preferred_metadata_country_code: stored.preferred_metadata_country_code.clone(),
                    ..BaseItemEntity::default()
                });
                let mut local = local.item;
                local.item.type_.clone_from(&stored.type_);
                crate::metadata_merge::merge_data(&local, &mut temp, &[], false, true);
                if let Some(mut item) = remote {
                    item.type_.clone_from(&stored.type_);
                    let answer = MetadataResult {
                        provider_ids: fetched.provider_ids,
                        ..MetadataResult::of(item)
                    };
                    crate::metadata_merge::merge_data(&answer, &mut temp, &[], false, false);
                }
                crate::metadata_merge::merge_refresh(&current, temp, &locked_fields, merge)
            }
            (_, Some(mut item)) if !stored.is_locked => {
                item.id.clone_from(&stored.id);
                item.type_.clone_from(&stored.type_);
                item.path.clone_from(&stored.path);
                if item.parent_index_number.is_none() {
                    item.parent_index_number = stored.parent_index_number;
                }
                item.preferred_metadata_language
                    .clone_from(&stored.preferred_metadata_language);
                item.preferred_metadata_country_code
                    .clone_from(&stored.preferred_metadata_country_code);
                let temp = MetadataResult {
                    provider_ids: fetched.provider_ids,
                    ..MetadataResult::of(item)
                };
                crate::metadata_merge::merge_refresh(&current, temp, &locked_fields, merge)
            }
            _ => current,
        };
        let mut row = merged.item;
        // `targetItem.PlaylistMediaType = sourceItem.PlaylistMediaType`: the
        // file's, `Unknown` when it names none, in the column and in `Data`.
        if let Some((_, media_type)) = &local_playlist {
            row.media_type = Some((*media_type).to_owned());
            let mut data = ferrofin_db::item_data::parse_data(row.data.as_deref());
            data.insert(
                "PlaylistMediaType".to_owned(),
                serde_json::Value::String((*media_type).to_owned()),
            );
            if let Ok(text) = serde_json::to_string(&data) {
                row.data = Some(text);
            }
        }
        // `BeforeMetadataRefresh` (`MetadataService.cs:162-169`): the moved
        // by-name item takes its rebased path in every mode but `None` (a moved
        // path makes the refresh required), whatever the lock, before the
        // images and the save use the path.
        if options.metadata_refresh_mode != MetadataRefreshMode::None
            && let Some(rebased) = rebased
        {
            tracing::debug!(%item_id, path = %rebased, "the item's path has changed; moving it");
            row.path = Some(rebased);
        }
        // `OnMetadataChanged` (`BaseItem.cs:2968-3000`): every refresh, of any
        // kind and whatever the lock, re-derives the stored parental score
        // (and the `UnratedType` its kind blocks under) from the row it saves,
        // as `LibraryManager.UpdateItemsAsync` does before every save
        // (`LibraryManager.cs:2665`); a changed score is a change to save, as
        // `BeforeSave`'s does (`MetadataService.cs:341-345`).
        if let Some(scorer) = &self.rating_scorer {
            scorer
                .update_rating_scores(std::slice::from_mut(&mut row))
                .await?;
        }
        crate::season::apply_zero_display_name(&mut row, &locked_fields, library.as_ref());
        crate::metadata_merge::settle_sort_name(&mut row);
        let mut left_out = Vec::new();
        let store = self.image_store.as_ref();
        if let Some(limit) = store.and_then(|store| store.indexed_text_limit()) {
            let file = FileNames {
                title: stored.name.as_deref(),
                album: stored.album.as_deref(),
            };
            left_out = long_text::leave_out(limit, &mut row, credits.as_mut(), file);
            if long_text::leave_out_ids(limit, &mut merged.provider_ids) {
                left_out.push("ProviderIds");
            }
        }
        // `RefreshWithProviders`' custom providers, after the merge
        // (`MetadataService.cs:922-925`): a genre's, music genre's or
        // playlist's generated Primary (`BaseDynamicImageProvider`). As an
        // `IForcedProvider` it ignores the fetcher checkboxes, but a locked
        // item returns before it (`:785-788`); it runs with every provider
        // (`runAllProviders`) or when its `HasChanged` gate opens.
        let generated = match &self.generated_images {
            Some(provider)
                if replay.is_none()
                    && !stored.is_locked
                    && options.metadata_refresh_mode != MetadataRefreshMode::None =>
            {
                match provider
                    .refresh_generated_image(&row, plan.run_all_providers)
                    .await
                {
                    Ok(update) => update == ItemUpdateType::ImageUpdate,
                    Err(err) => {
                        // `RunCustomProvider`: a failure, and the refresh goes on.
                        failures += 1;
                        tracing::warn!(%item_id, %err, "generated image failed");
                        false
                    }
                }
            }
            _ => false,
        };
        // The Primary just drawn is this refresh's own, no upload.
        if generated {
            images_at_start.extend(
                self.stored_images(item_id)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|image| image.image_type == ImageType::Primary),
            );
        }
        let image_saved = if replay.is_none() && fetch.images && self.image_store.is_some() {
            let (saved, image_failures) = Box::pin(crate::rate_limit::count_request_failures(
                self.refresh_ordered_images(
                    item_id,
                    &row,
                    &merged.provider_ids,
                    plan.remote_images,
                    options
                        .search_result
                        .as_ref()
                        .and_then(|r| r.search_provider_name.as_deref()),
                    &images_at_start,
                ),
            ))
            .await;
            failures += image_failures;
            saved?
        } else {
            false
        };
        // Upstream merges onto the cached item, which an edit made during the
        // fetches above has already changed, and saves that. Here the row is
        // read again under the lock, which is then held to the last save: if
        // an edit (or the cascade of one, or any other writer) changed the
        // row, its `LockedFields` or its ids since it was read, the pass runs
        // again from that row with these answers, fetching nothing. A row
        // deleted meanwhile is not saved back.
        let _metadata = if let Some(held) = replay_lock {
            held
        } else {
            let held = self.lock_item_metadata(item_id).await;
            let Some(current) = items.retrieve_item(item_id).await? else {
                return Err(ServiceError::not_found(format!("item {item_id}")));
            };
            if current != stored
                || self.stored_locked_fields(item_id).await != locked_fields
                || !same_pairs(&self.stored_provider_ids(item_id).await, &stored_ids)
            {
                drop(held);
                tracing::debug!(%item_id, "item changed during its refresh: merging onto the changed row");
                let replay = RefreshReplay {
                    fetched: answers.unwrap_or_default(),
                    fetch_failures,
                    removed_images,
                    local_images: (local_images, local_images_failed),
                    generated,
                    image_saved,
                    failures,
                };
                return Box::pin(self.refresh_item(item_id, options, identified, Some(replay)))
                    .await;
            }
            held
        };
        let (generated, image_saved) = match &replay {
            Some(replay) => {
                failures = replay.failures;
                (replay.generated, replay.image_saved)
            }
            None => (generated, image_saved),
        };
        // `EpisodeMetadataService.BeforeSaveInternal`'s range guard, on the
        // path-less episodes this refresh saves (an adopted row can carry an
        // inverted range that Jellyfin 12 clears on its next refresh).
        crate::episode::discard_invalid_episode_range(&mut row);
        // `RefreshMetadata`'s tail — the stamp and `SaveInternal`'s save
        // rule, decided as the library scan decides them.
        let metadata_changed = row != stored;
        let ids_changed = merged.provider_ids != stored_ids;
        // A local file unions its `LockedFields` into the item's
        // (`MergeBaseItemData`, `:1372-1379`).
        let locks_changed = merged.locked_fields != locked_fields;
        // A local reader that answered is `MetadataImport`, which upstream
        // saves whatever it changed (`updateType > None`): the save's stamp
        // settles the file's change monitor.
        let read_local = local_members.is_some();
        let decision = decide_save(
            plan,
            &request,
            PassOutcome {
                changed: metadata_changed
                    || ids_changed
                    || locks_changed
                    || read_local
                    || image_saved
                    || generated
                    || local_images
                    || removed_images,
                failed: failures > 0,
            },
        );
        if decision.save
            && let Some(store) = &self.image_store
        {
            if decision.stamp_refreshed {
                row.date_last_refreshed = Some(Utc::now());
            }
            restat_directory(&mut row).await;
            if !left_out.is_empty() {
                let (path, fields) = (row.path.as_deref(), left_out.join(", "));
                tracing::warn!(%item_id, path, fields, "texts too long for PostgreSQL were left out");
            }
            store.save_items(std::slice::from_ref(&row)).await?;
            // Re-derive the by-name index from the row that was just written:
            // C# `BaseItemRepository.SaveItems` saves the row and then
            // rewrites `ItemValues`/`ItemValuesMap` for it, so a refresh that
            // changed `Studios`/`Genres`/`Tags` must not leave the by-name
            // browses describing the old values.
            store
                .save_item_values(item_id, &item_values_of(&row))
                .await?;
            if ids_changed {
                store
                    .replace_provider_ids(item_id, &merged.provider_ids)
                    .await?;
            }
            if locks_changed {
                let added: Vec<i32> = merged
                    .locked_fields
                    .iter()
                    .filter(|field| !locked_fields.contains(field))
                    .map(|field| field.json_value())
                    .collect();
                store.add_locked_fields(item_id, &added).await?;
            }
            // `BoxSetMetadataService` and `PlaylistMetadataService.MergeData`:
            // the file's members join the links of a container outside the
            // data directory; in it, the `LinkedChildren` table is the source
            // of truth (v12.4).
            let members = match (&local_members, &self.container_xml) {
                (Some(members), Some(saver))
                    if row.path.as_deref().is_some_and(|path| {
                        crate::container_xml::takes_members_from_file(
                            &saver.data_path(),
                            std::path::Path::new(path),
                        )
                    }) =>
                {
                    Some(
                        members
                            .iter()
                            .map(|child| PlaylistMember {
                                item_id: child
                                    .item_id
                                    .as_deref()
                                    .and_then(|id| Uuid::parse_str(id).ok()),
                                path: child.path.clone(),
                                not_found: false,
                            })
                            .collect::<Vec<_>>(),
                    )
                }
                _ => None,
            };
            match (local_playlist, members) {
                // A playlist's members and shares, by the merge's
                // `replaceData` (`shouldReplace`, or a file with `<LockData>`).
                (Some((shares, _)), members) => {
                    store
                        .sync_scanned_playlists(&[ScannedPlaylist {
                            id: item_id,
                            members,
                            from_file: false,
                            replace: merge.replace,
                            shares: Some(shares),
                        }])
                        .await?;
                }
                (None, Some(members)) => {
                    store.merge_box_set_members(item_id, &members).await?;
                }
                (None, None) => {}
            }
            // The refresh of a video copies its title metadata to its parts
            // (`BaseItem.RefreshMetadataForOwnedItem`) and its save gives its
            // local versions its metadata (`Video.UpdateToRepositoryAsync`).
            if owns_videos(row.data.as_deref()) {
                store
                    .copy_metadata_to_owned_videos(&[item_id], true, true)
                    .await?;
            }
            store.reattach_user_data(&row).await?;
            // `SaveItemAsync` writes the people when the result carries a
            // list (`MetadataService.cs:320-324`). A failed write is logged,
            // as the scan logs it: the row is saved.
            if let (Some(people), Some(repo)) = (credits, &self.people)
                && let Err(err) = repo.update_people(item_id, &people).await
            {
                tracing::warn!(%item_id, %err, "failed to persist cast/crew");
            }
        }
        // `BaseItem.RefreshExtras`, which every refresh of an owner runs: a
        // refresh in full gives its extras its title metadata, any other its
        // dates. This refresh does not look for them (`found: None`). Best
        // effort, as the scan's copy is: the row is already saved.
        let parent = match row
            .parent_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            Some(parent) if searches_folder_for_extras(&row) => {
                items.retrieve_item(parent).await.ok().flatten()
            }
            _ => None,
        };
        if let Some(store) = &self.image_store
            && searches_folder_for_extras(&row)
            && !parent.is_some_and(|parent| leaves_extras_to(&row, &parent))
            && let Err(err) = store
                .copy_owner_metadata_to_extras(&[OwnerExtrasRefresh {
                    owner: item_id,
                    found: None,
                    changed: request.options.replace_all_metadata
                        || request.options.metadata_refresh_mode
                            == MetadataRefreshMode::FullRefresh,
                    titled: Vec::new(),
                }])
                .await
        {
            tracing::warn!(%item_id, %err, "could not copy the item's metadata to its extras");
        }
        // What changed, as the closest single value to the C#
        // `ItemUpdateType` flags the savers are gated on: `MetadataEdit` when
        // the members changed the date, genres, studios or rating
        // (`UpdatePremiereDate` and its siblings, `MetadataService.cs:543-635`)
        // or the episodes a season's virtual flag (`SaveIsVirtualItem`),
        // `MetadataDownload` when a remote provider answered, changed or not
        // (`ExecuteRemoteProviders`), or the options force it (`ForceSave`,
        // `ReplaceAllMetadata`, `:258-262`), else an image save, else
        // `MetadataImport` for what the local file or the rest of
        // `BeforeSave` (the runtime, the library folders, the rating score,
        // the sort name) changed. The savers write nothing back from an
        // import, so a file the user edited stays as they wrote it.
        let forced = request.force_save || request.options.replace_all_metadata;
        let metadata = metadata_changed || ids_changed || locks_changed;
        let update = if children_edited {
            ItemUpdateType::MetadataEdit
        } else if forced || downloaded {
            ItemUpdateType::MetadataDownload
        } else if image_saved || generated || local_images || removed_images {
            ItemUpdateType::ImageUpdate
        } else if metadata || read_local {
            ItemUpdateType::MetadataImport
        } else {
            ItemUpdateType::None
        };
        // Asked again: a change may have been stored since the first time.
        let stale = self.container_file_stale(&row).await?;
        if decision.save || stale {
            let written_for = if stale {
                ItemUpdateType::MetadataEdit
            } else {
                update
            };
            self.save_metadata(item_id, written_for).await?;
        }
        if decision.save {
            self.update_images(item_id, update).await?;
        }
        Ok(update)
    }

    /// `LibraryManager.UpdateImagesAsync`, which upstream runs on every save of
    /// an item (`RunMetadataSavers`), here on `update_to_repository` (the
    /// metadata editor's save among them), a refresh's save and, not forced,
    /// before the image list answers (`update_outdated_images`): each local
    /// image whose size or blurhash is missing or whose file changed or is gone
    /// (`ImageNeedsRefresh`), or every one for a save from `ImageUpdate` up (an
    /// image, download or edit save, in upstream's order), is measured and
    /// dated by its file; a local image whose file is gone is dropped
    /// (`ValidateImages`), and the rows are saved when anything changed. A
    /// guide programme's are left alone (`isLiveTvShow`), and a Live TV
    /// channel's file is read only in the metadata directory, as everywhere
    /// else. A remote image is not downloaded here: it stays a URL, unmeasured.
    ///
    /// The measuring reads files, so the rows are read again before they are
    /// written, and only the measured and dropped ones still as they were read
    /// change: an image saved meanwhile stays. Returns whether the rows were
    /// saved.
    async fn update_images(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<bool, ServiceError> {
        use crate::image_metadata::{fill_image_metadata, image_needs_refresh};
        let Some(processor) = &self.image_processor else {
            return Ok(false);
        };
        let force = matches!(
            update_type,
            ItemUpdateType::ImageUpdate
                | ItemUpdateType::MetadataDownload
                | ItemUpdateType::MetadataEdit
        );
        let Some(images) = self.stored_images(item_id).await else {
            return Ok(false);
        };
        // A stat per image, on the blocking pool: the image list runs this on
        // every read, and a cold stat on network-backed media can take seconds.
        let outdated: Vec<ItemImageInfo> = tokio::task::spawn_blocking(move || {
            images
                .into_iter()
                .filter(|image| image.is_local_file() && (force || image_needs_refresh(image)))
                .collect()
        })
        .await
        .map_err(|error| ServiceError::backend(error.to_string()))?;
        if outdated.is_empty() {
            return Ok(false);
        }
        let kind = match &self.items {
            Some(items) => items
                .retrieve_item(item_id)
                .await?
                .and_then(|row| BaseItemKind::from_stored_type_name(&row.type_)),
            None => None,
        };
        if kind == Some(BaseItemKind::LiveTvProgram) {
            return Ok(false);
        }
        // Each row as read, with what it becomes: measured, or none when its
        // file is gone.
        let mut changes: Vec<(ItemImageInfo, Option<ItemImageInfo>)> = Vec::new();
        for original in outdated {
            let path = original.path.clone();
            if kind == Some(BaseItemKind::LiveTvChannel) && !self.in_metadata_directory(&path).await
            {
                continue;
            }
            if !std::path::Path::new(&path).is_file() {
                tracing::warn!(item_id = %item_id, image_type = ?original.image_type, path = %path, "image not found");
                changes.push((original, None));
                continue;
            }
            let mut image = original.clone();
            fill_image_metadata(processor.as_ref(), item_id, &path, &mut image).await;
            image.date_modified = file_date_modified(std::path::Path::new(&path));
            changes.push((original, Some(image)));
        }
        if changes.is_empty() {
            return Ok(false);
        }
        // A row saved meanwhile, or changed since it was read, is not one
        // measured here: it stays as it is now.
        self.edit_stored_images(item_id, |images| {
            images.retain_mut(
                |row| match changes.iter().find(|(original, _)| original == row) {
                    Some((_, Some(measured))) => {
                        row.clone_from(measured);
                        true
                    }
                    Some((_, None)) => false,
                    None => true,
                },
            );
        })
        .await
    }

    /// [`remove_images`](crate::local_images::remove_images) over the item's
    /// stored images in its own metadata folders, and beside it when its art
    /// is saved there, the rows it removed saved at once so the providers
    /// after it see them gone. An image uploaded since the refresh started
    /// (not in `at_start`) stays. Returns whether any image was removed.
    async fn remove_own_images(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        at_start: &[ItemImageInfo],
    ) -> Result<bool, ServiceError> {
        let Some(root) = &self.metadata_dir else {
            return Ok(false);
        };
        if at_start.is_empty() {
            return Ok(false);
        }
        let folders = crate::local_images::internal_metadata_dirs(&root.resolve(), item_id);
        let beside = match &self.image_saver {
            Some(saver) => saver.beside_art(row).await?,
            None => None,
        };
        // An upload may be writing over one of these files.
        let _metadata = self.lock_item_metadata(item_id).await;
        // Kept across a second run: the image list may have dropped the rows
        // of the files the first one deleted.
        let mut removed = false;
        self.edit_stored_images(item_id, |images| {
            let uploaded: Vec<_> = images
                .extract_if(.., |image| !replaceable(image, at_start))
                .collect();
            removed |= crate::local_images::remove_images(
                images,
                &folders,
                &item_id.to_string(),
                beside.as_ref(),
            );
            images.extend(uploaded);
        })
        .await?;
        Ok(removed)
    }

    /// `ImageProvider.ValidateImages` for a season with no folder of its own:
    /// `LocalImageProvider` reads its images from its series' folder (the
    /// `LocationType.Virtual` branch of `Supports`,
    /// `PopulateSeasonImagesFromSeriesFolder`). What it finds merges onto the
    /// stored images by `MergeImages`' rule, as the library scan merges a
    /// season's. `CanRefreshImages` enables every `ILocalImageProvider` before
    /// the lock and the fetcher checkboxes, so neither gates it. What it adds
    /// or changes joins the images the item had `at_start`: it is no upload.
    /// Returns whether the images were saved.
    async fn validate_virtual_season_images(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        at_start: &mut Vec<ItemImageInfo>,
    ) -> Result<bool, ServiceError> {
        use crate::local_images::{
            FsDirectoryService, ImageItem, LocalImageProvider, local_image_infos,
            merge_local_images,
        };
        if BaseItemKind::from_stored_type_name(&row.type_) != Some(BaseItemKind::Season)
            || row.path.as_deref().is_some_and(|path| !path.is_empty())
        {
            return Ok(false);
        }
        let Some(items) = &self.items else {
            return Ok(false);
        };
        let Some(series_id) = row
            .series_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Ok(false);
        };
        let series_folder = items
            .retrieve_item(series_id)
            .await?
            .and_then(|series| series.path)
            .filter(|path| !path.is_empty());
        let season = ImageItem {
            name: row.name.clone().unwrap_or_default(),
            ..ImageItem::default()
        }
        .with_season(row.index_number, series_folder);
        if !LocalImageProvider::supports(&season) {
            return Ok(false);
        }
        let found = local_image_infos(LocalImageProvider::get_images(
            &season,
            &FsDirectoryService::new(),
        ));
        if found.is_empty() {
            return Ok(false);
        }
        self.edit_stored_images(item_id, |images| {
            let before = images.clone();
            merge_local_images(images, &found);
            let merged = images.iter().filter(|image| !before.contains(image));
            at_start.extend(merged.cloned());
        })
        .await
    }

    /// What a plugin's image source is asked by for `row`, whose own ids are
    /// `ids`: what its metadata source is told of the item.
    async fn image_lookup(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        ids: &[(String, String)],
    ) -> ferrofin_traits::providers::DynamicMetadataLookup {
        let number = |n: Option<i64>| n.and_then(|n| i32::try_from(n).ok());
        let kind = short_kind(row);
        let series = row
            .series_id
            .as_deref()
            .filter(|_| matches!(kind, "Season" | "Episode"))
            .and_then(|id| Uuid::parse_str(id).ok());
        ferrofin_traits::providers::DynamicMetadataLookup {
            item_id,
            kind: kind.to_owned(),
            name: row.name.clone().unwrap_or_default(),
            production_year: number(row.production_year),
            index_number: number(row.index_number),
            index_number_end: crate::episode::lookup_range_end(row),
            parent_index_number: number(row.parent_index_number),
            path: row.path.clone(),
            provider_ids: ids.to_vec(),
            series_provider_ids: match series {
                Some(series) => self.stored_provider_ids(series).await,
                None => Vec::new(),
            },
            language: self.preferred_metadata_language(row).await,
            country: self.preferred_metadata_country_code(row).await,
        }
    }

    /// Remote and dynamic image providers share one ordered acquisition pass,
    /// an Identify's chosen provider (`identified_by`) first. `at_start` is
    /// what the item had when its refresh started, the images "Replace all
    /// images" replaces ([`replaceable`]). Returns whether the item's images
    /// changed.
    async fn refresh_ordered_images(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        ids: &[(String, String)],
        fetch: ImageFetch,
        identified_by: Option<&str>,
        at_start: &[ItemImageInfo],
    ) -> Result<bool, ServiceError> {
        let kind = short_kind(row);
        let library = self.library_options_for(row).await;
        let global = self.global_metadata_options_for(kind);
        let Some(stored) = self.stored_images(item_id).await else {
            return Ok(false);
        };
        let preferences = crate::image_policy::ImageAcquisitionPolicy::new(library.as_ref(), kind);
        // What fills a type's slots already.
        let kept: Vec<_> = stored
            .into_iter()
            .filter(|image| fetch != ImageFetch::All || !replaceable(image, at_start))
            .collect();
        let remote_sources = self.image_sources_for(row);
        let mut sources: Vec<(
            &str,
            Option<&dyn ferrofin_traits::providers::DynamicMetadataProvider>,
        )> = self
            .dynamic_providers
            .iter()
            .filter(|p| p.library_gated())
            .map(|p| (p.name(), Some(p.as_ref())))
            .collect();
        sources.extend(remote_sources.iter().map(|source| (source.name(), None)));
        let channel = channel_gate(row);
        sources.retain(|(name, _)| {
            channel.unwrap_or_else(|| {
                image_fetcher_enabled(library.as_ref(), global.as_ref(), kind, name)
            })
        });
        sources.sort_by_key(|(name, _)| {
            crate::library_options::image_provider_order(
                library.as_ref(),
                global.as_ref(),
                kind,
                name,
                identified_by,
            )
        });
        let mut lookup = None;
        let mut acquired = Vec::new();
        // One provider at a time, as `ItemImageProvider.RefreshImages`: each
        // reads `acquired` as the earlier ones left it, to skip a provider
        // whose slots are filled and to stop downloading at each type's limit.
        for (name, dynamic) in sources {
            let filled = |kind| filled_slots(kind, &kept, &acquired);
            let candidates = if let Some(provider) = dynamic {
                if !preferences.has_room(provider.image_types(kind), filled) {
                    continue;
                }
                let lookup = match &mut lookup {
                    Some(lookup) => lookup,
                    None => lookup.insert(self.image_lookup(item_id, row, ids).await),
                };
                match provider.images(lookup).await {
                    Ok(candidates) => candidates,
                    Err(err) => {
                        crate::rate_limit::note_request_failure();
                        tracing::warn!(%err, provider = name, %item_id, "plugin image provider failed");
                        continue;
                    }
                }
            } else {
                if fetch != ImageFetch::All
                    && remote_sources
                        .iter()
                        .find(|source| source.name() == name)
                        .is_none_or(|source| {
                            !preferences.has_room(source.supported_images(), filled)
                        })
                {
                    continue;
                }
                let query = RemoteImageQuery {
                    provider_name: name.to_owned(),
                    include_all_languages: true,
                    include_disabled_providers: false,
                    ..Default::default()
                };
                self.available_images_for(row, ids, &query).await?
            };
            download_candidate_images(
                candidates,
                dynamic,
                preferences,
                &kept,
                &mut acquired,
                fetch == ImageFetch::All,
            )
            .await;
        }
        if acquired.is_empty() {
            return Ok(false);
        }
        self.persist_acquired_images(item_id, row, acquired, at_start, preferences, fetch)
            .await
    }

    /// Saves what a refresh acquired onto the item's images as they are now,
    /// not as the refresh read them before its downloads. An image uploaded
    /// meanwhile stays: it fills its type's slot, so the acquired one it meets
    /// is dropped, and only the images the item had `at_start` are replaced
    /// ([`ImageFetch::All`]). Returns whether the item's images changed.
    async fn persist_acquired_images(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        acquired: Vec<AcquiredImage>,
        at_start: &[ItemImageInfo],
        policy: crate::image_policy::ImageAcquisitionPolicy<'_>,
        fetch: ImageFetch,
    ) -> Result<bool, ServiceError> {
        // An upload holds it from its read of the images to its save, so no
        // file is written or deleted under one.
        let _metadata = self.lock_item_metadata(item_id).await;
        let Some(stored) = self.stored_images(item_id).await else {
            return Ok(false);
        };
        let outdated = |image: &ItemImageInfo, types: &[ImageType]| {
            fetch == ImageFetch::All
                && types.contains(&image.image_type)
                && replaceable(image, at_start)
        };
        let wanted: Vec<_> = acquired.iter().map(|image| image.image_type).collect();
        // The types this refresh settled, by an image of its own or an upload.
        let mut types = Vec::new();
        let mut new: Vec<ItemImageInfo> = Vec::new();
        for image in acquired {
            let kind = image.image_type;
            let filled = stored
                .iter()
                .filter(|image| !outdated(image, &wanted))
                .chain(&new)
                .filter(|image| image.image_type == kind)
                .count();
            if filled < policy.limit(kind) {
                match self
                    .write_acquired_image(item_id, short_kind(row), image)
                    .await
                {
                    Ok(image) => new.push(image),
                    Err(err) => {
                        tracing::warn!(%err, %item_id, "failed to save acquired artwork");
                        continue;
                    }
                }
            }
            types.push(kind);
        }
        let (replaced, kept): (Vec<_>, Vec<_>) = stored
            .into_iter()
            .partition(|image| outdated(image, &types));
        let kept_count = kept.len();
        let mut images = kept.clone();
        images.extend(new);
        let published = if let (Some(saver), Some(items)) = (&self.image_saver, &self.items)
            && let Some(mut owner) = items.retrieve_item(item_id).await?
        {
            // At the path this refresh gives the item: `BeforeMetadataRefresh`
            // may have moved a by-name item, and its art goes beside it there.
            owner.path.clone_from(&row.path);
            // The saver deletes the previous image at a new one's index of its
            // type. With the kept images first in both lists, that is always a
            // replaced one.
            let mut previous = kept;
            let named = previous.len();
            for old in &replaced {
                if !previous[..named].iter().any(|image| image.path == old.path) {
                    previous.push(old.clone());
                }
            }
            saver.save_all(&owner, &mut images, &previous).await
        } else {
            Ok(())
        };
        let new = images.split_off(kept_count);
        // Not every writer holds the lock, so the change is made again on the
        // rows as they are when another save comes first.
        let mut replaced = Vec::new();
        let mut current = Vec::new();
        let mut unchanged = false;
        let changed = self
            .edit_stored_images(item_id, |images| {
                let before = images.clone();
                (replaced, *images) = std::mem::take(images)
                    .into_iter()
                    .partition(|image| outdated(image, &types));
                for image in &new {
                    if image.image_type == ImageType::Backdrop
                        || !images
                            .iter()
                            .any(|kept| kept.image_type == image.image_type)
                    {
                        images.push(image.clone());
                    }
                }
                unchanged = *images == before;
                current.clone_from(images);
            })
            .await?;
        published?;
        // Neither when the rows could not be read: they may name any file.
        if changed || unchanged {
            // One dropped for an image stored since it was written goes too.
            replaced.extend(new);
            replaced.retain(|old| !current.iter().any(|kept| kept.path == old.path));
            self.delete_replaced_files(item_id, row, &replaced).await;
        }
        Ok(changed)
    }

    /// `ImageSaver.SaveImage` deletes each image a save replaces when the
    /// server keeps it: every type acquired, in any of the item's own folders
    /// (an earlier build's `{ID}` one too). An old Backdrop beside the item
    /// goes as well when its art is saved there (`PruneImages`): the saver
    /// deleted only those it wrote a new one for. No row names any of
    /// `replaced` any more.
    async fn delete_replaced_files(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        replaced: &[ItemImageInfo],
    ) {
        let Some(root) = &self.metadata_dir else {
            return;
        };
        if replaced.is_empty() {
            return;
        }
        let folders = crate::local_images::internal_metadata_dirs(&root.resolve(), item_id);
        let beside = match &self.image_saver {
            Some(saver) => saver.beside_art(row).await.unwrap_or_else(|err| {
                tracing::warn!(%err, %item_id, "could not tell whether the item's art is saved beside it");
                None
            }),
            None => None,
        };
        for old in replaced.iter().filter(|image| {
            image.is_local_file()
                && (folders
                    .iter()
                    .any(|folder| std::path::Path::new(&image.path).starts_with(folder))
                    || beside.as_ref().is_some_and(|beside| beside.removes(image)))
        }) {
            let _ = std::fs::remove_file(&old.path);
        }
    }

    /// Writes an acquired image into the item's own folder, a Backdrop beside
    /// those already there.
    async fn write_acquired_image(
        &self,
        item_id: Uuid,
        item_kind: &str,
        image: AcquiredImage,
    ) -> Result<ItemImageInfo, ServiceError> {
        let index = if image.image_type == ImageType::Backdrop {
            let root = self
                .metadata_dir
                .as_ref()
                .ok_or_else(|| Self::unwired("write_acquired_image"))?;
            let dir = crate::local_images::own_art_dir(&root.resolve(), item_id);
            (0..i32::MAX).find(|index| {
                let stem = backdrop_stem(Some(*index));
                !["jpg", "jpeg", "png", "webp", "gif"]
                    .iter()
                    .any(|ext| dir.join(format!("{stem}.{ext}")).exists())
            })
        } else {
            None
        };
        self.write_image_file(
            item_id,
            item_kind,
            image.bytes,
            &image.mime,
            image.image_type,
            index,
        )
        .await
    }

    async fn write_image_file(
        &self,
        item_id: Uuid,
        item_kind: &str,
        content: impl Into<Vec<u8>>,
        mime_type: &str,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<ItemImageInfo, ServiceError> {
        let Some(meta_root) = &self.metadata_dir else {
            return Err(Self::unwired("save_image"));
        };
        let ext = mime_types::to_extension(&mime_type.to_ascii_lowercase())
            .unwrap_or(".jpg")
            .trim_start_matches('.');
        // `GetStandardSavePath` in the item's own folder, as the scan names
        // its art: the scan finds the file there again on every rescan, so an
        // uploaded image replaces the downloaded artwork durably instead of
        // being wiped by the next scan's image rewrite.
        let item_dir = crate::local_images::own_art_dir(&meta_root.resolve(), item_id);
        let stem = if image_type == ImageType::Backdrop {
            backdrop_stem(image_index)
        } else {
            crate::local_images::internal_image_stem(item_kind, image_type)
        };
        let dest = item_dir.join(format!("{stem}.{ext}"));
        let content: Vec<u8> = content.into();
        // `atomic_write` fsyncs: keep the disk work off the async workers.
        let (dest, date_modified) = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&item_dir).map_err(|e| {
                ProvidersError::io(format!("create image dir {}", item_dir.display()), e)
            })?;
            ferrofin_util::file_helper::atomic_write(&dest, &content)
                .map_err(|e| ProvidersError::io(format!("write image {}", dest.display()), e))?;
            for other in ["jpg", "jpeg", "png", "webp", "gif"] {
                if other != ext {
                    let _ = std::fs::remove_file(item_dir.join(format!("{stem}.{other}")));
                }
            }
            // `SetImagePath(…, FileInfo)`: the file's own modification time, so
            // the dynamic image providers' date gate sees an upload as current.
            let modified = file_date_modified(&dest);
            Ok::<_, ServiceError>((dest, modified))
        })
        .await
        .map_err(|error| ServiceError::backend(error.to_string()))??;
        Ok(ItemImageInfo {
            path: dest.to_string_lossy().into_owned(),
            image_type,
            date_modified,
            width: 0,
            height: 0,
            blur_hash: None,
        })
    }

    /// `ImageSaver.SaveImage`'s "Delete the current path" for a file kept in the
    /// internal metadata tree. Narrower than upstream's `Contains` test: only a
    /// file inside one of this item's own folders
    /// ([`internal_metadata_dirs`](crate::local_images::internal_metadata_dirs)),
    /// referenced once, and not the shared album artwork is removed, so a path
    /// an unrelated record points at is never deleted. Only a missing file is
    /// forgiven; other failures return.
    fn remove_replaced_internal_file(
        &self,
        item_id: Uuid,
        current: &[ItemImageInfo],
        slot: usize,
        image: &ItemImageInfo,
    ) -> Result<(), ServiceError> {
        let Some(previous) = current
            .iter()
            .filter(|old| old.image_type == image.image_type)
            .nth(slot)
        else {
            return Ok(());
        };
        let Some(root) = &self.metadata_dir else {
            return Ok(());
        };
        let old = std::path::Path::new(&previous.path);
        let folders = crate::local_images::internal_metadata_dirs(&root.resolve(), item_id);
        if ferrofin_util::string_extensions::equals_ordinal_ignore_case(&previous.path, &image.path)
            || !folders.iter().any(|folder| old.starts_with(folder))
            || old
                .components()
                .any(|part| part.as_os_str() == SHARED_ALBUM_ARTWORK_DIR)
            || current
                .iter()
                .filter(|entry| {
                    ferrofin_util::string_extensions::equals_ordinal_ignore_case(
                        &entry.path,
                        &previous.path,
                    )
                })
                .count()
                > 1
        {
            return Ok(());
        }
        let Some(parent) = old.parent().and_then(|parent| parent.canonicalize().ok()) else {
            return Ok(());
        };
        if !folders
            .iter()
            .filter_map(|folder| folder.canonicalize().ok())
            .any(|folder| parent.starts_with(folder))
        {
            return Ok(());
        }
        match std::fs::remove_file(old) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(
                ServiceError::backend(format!("remove replaced image {}: {error}", old.display())),
            ),
            _ => Ok(()),
        }
    }

    /// [`live_tv_image_is_internal`](ferrofin_traits::options::live_tv_image_is_internal)
    /// over the internal metadata directory, the parent of the item-art root.
    async fn in_metadata_directory(&self, path: &str) -> bool {
        let Some(art_root) = self.metadata_dir.as_ref().map(DirectoryPath::resolve) else {
            return false;
        };
        let Some(metadata_root) = art_root.parent() else {
            return false;
        };
        ferrofin_traits::options::live_tv_image_is_internal(path, metadata_root).await
    }

    /// The error for an image operation on a manager built without the
    /// item-image store / TMDB client it needs (unit tests, hosts that never
    /// wired them) — a configuration error naming the op.
    fn unwired(op: &str) -> ServiceError {
        ServiceError::backend(format!(
            "{op} needs the item-image store and TMDB client, which this provider manager was built without"
        ))
    }

    /// Merges `incoming` into `result_list`, deduplicating by shared provider id.
    ///
    /// Port of the inner merge in C# `GetRemoteSearchResults`: a result matches an
    /// existing one when they agree on the value of any provider-id key. On a
    /// match the existing entry absorbs any provider ids it is missing and adopts
    /// the incoming image url when it had none; otherwise the incoming result is
    /// appended.
    fn merge_search_result(
        result_list: &mut Vec<RemoteSearchResult>,
        incoming: RemoteSearchResult,
    ) {
        let incoming_ids = incoming.provider_ids.clone().unwrap_or_default();

        let existing = result_list.iter_mut().find(|existing| {
            let existing_ids = existing.provider_ids.as_ref();
            incoming_ids.iter().any(|(key, value)| {
                existing_ids
                    .and_then(|ids| ids.get(key))
                    .is_some_and(|existing_value| existing_value.eq_ignore_ascii_case(value))
            })
        });

        match existing {
            Some(existing) => {
                let ids = existing.provider_ids.get_or_insert_with(Default::default);
                for (key, value) in incoming_ids {
                    ids.entry(key).or_insert(value);
                }
                if existing
                    .image_url
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    existing.image_url = incoming.image_url;
                }
            }
            None => result_list.push(incoming),
        }
    }
}

/// Which halves of a refresh run: the provider arm's metadata, and the
/// artwork `refresh_ordered_images` acquires.
#[derive(Debug, Clone, Copy)]
struct Fetch {
    /// The remote metadata provider runs.
    metadata: bool,
    /// The remote image provider runs.
    images: bool,
}

/// What the refresh decision knows of the file of an item that has none of
/// its own: no mtime, no probe, no sidecar, no local reader.
const NO_FILE: FileFacts = FileFacts {
    mtime: None,
    probe: ProbeKind::None,
    sidecars_changed: false,
    lyrics_changed: false,
    timestamp_unprobed: false,
    local_metadata: None,
    supports_cumulative_run_time: false,
    is_shortcut: false,
    is_file_protocol: false,
    is_placeholder: false,
    is_photo: false,
    path_rebased: false,
    locations_changed: false,
};

/// What a provider arm of the single-item refresh returned: upstream's
/// `MetadataResult` of a remote provider (the item fields it sets and its ids,
/// `None` when metadata was not asked for or it had nothing).
#[derive(Debug, Default, Clone)]
struct Fetched {
    /// The provider result's row: only the fields the provider sets.
    item: Option<BaseItemEntity>,
    /// The ids the provider sets on its result.
    provider_ids: Vec<(String, String)>,
    /// Each answering provider's `People`, in the order they ran (`None` a
    /// null list), which [`pass_credits`](crate::metadata_merge::pass_credits)
    /// folds.
    credits: Vec<Option<Vec<ferrofin_db::entities::base_items::PeopleEntity>>>,
}

/// An image a refresh downloaded or a plugin gave it, not on disk before the
/// refresh saves its images: an upload may take its place until then.
// shortcut: an item's images are held in memory together, at most its types'
// limits of them; stage them on disk if a refresh of many Backdrops grows.
struct AcquiredImage {
    image_type: ImageType,
    bytes: Vec<u8>,
    mime: String,
}

/// Whether "Replace all images" replaces `image`: the item had it `at_start`,
/// when the refresh started. One stored since, or an earlier one's path with
/// new content (its date), was uploaded meanwhile and stays. ACCEPTED
/// DIVERGENCE (owner decision 2026-12-24, gl-2277): upstream's
/// `RefreshImages` replaces an upload that lands before its type's download.
fn replaceable(image: &ItemImageInfo, at_start: &[ItemImageInfo]) -> bool {
    at_start
        .iter()
        .any(|old| crate::local_images::same_image(old, image))
}

/// How many images of `kind` an item has, with those a refresh acquired.
fn filled_slots(kind: ImageType, kept: &[ItemImageInfo], acquired: &[AcquiredImage]) -> usize {
    kept.iter().filter(|image| image.image_type == kind).count()
        + acquired
            .iter()
            .filter(|image| image.image_type == kind)
            .count()
}

/// Downloads one provider's `candidates` into the slots still open; a
/// `plugin`'s as the plugin may reach them.
async fn download_candidate_images(
    mut candidates: Vec<RemoteImageInfo>,
    plugin: Option<&dyn ferrofin_traits::providers::DynamicMetadataProvider>,
    policy: crate::image_policy::ImageAcquisitionPolicy<'_>,
    kept: &[ItemImageInfo],
    acquired: &mut Vec<AcquiredImage>,
    replacing: bool,
) {
    let mut stopped = std::collections::HashSet::new();
    candidates.sort_by_key(|image| {
        image.type_ == ImageType::Backdrop
            && image
                .language
                .as_deref()
                .is_some_and(|language| !language.is_empty())
    });
    for candidate in candidates {
        let kind = candidate.type_;
        if stopped.contains(&kind)
            || !policy.accepts(kind, candidate.width)
            || filled_slots(kind, kept, acquired) >= policy.limit(kind)
        {
            continue;
        }
        let Some(url) = candidate.url else {
            continue;
        };
        let download = match plugin {
            Some(plugin) => crate::image_download::download_plugin_artwork(plugin, &url).await,
            None => crate::image_download::download_artwork(&url).await,
        };
        let download = match download {
            Ok(download) => download,
            Err(crate::ArtworkDownloadFailure::Skip) => continue,
            Err(crate::ArtworkDownloadFailure::Stop) => {
                stopped.insert(kind);
                continue;
            }
        };
        if kind == ImageType::Backdrop
            && !replacing
            && download.content_length.is_some_and(|length| {
                kept.iter()
                    .filter(|image| image.image_type == kind)
                    .any(|image| {
                        std::fs::metadata(&image.path)
                            .is_ok_and(|metadata| metadata.len() == length)
                    })
                    || acquired.iter().any(|image| {
                        image.image_type == kind
                            && u64::try_from(image.bytes.len()).is_ok_and(|size| size == length)
                    })
            })
        {
            continue;
        }
        acquired.push(AcquiredImage {
            image_type: kind,
            bytes: download.bytes,
            mime: download.content_type,
        });
    }
}

/// What a single-item refresh did before it read its row again and found it
/// changed ([`LocalProviderManager::refresh_item`]). The pass that merges onto
/// the changed row reuses it, so no provider runs twice and no image is
/// removed, validated or written twice.
struct RefreshReplay {
    /// The metadata providers' answers.
    fetched: Fetched,
    /// Their failures.
    fetch_failures: u32,
    /// Whether `RemoveOldMetadata` removed the item's images.
    removed_images: bool,
    /// The local image validation: saved, failed.
    local_images: (bool, bool),
    /// Whether the generated image was saved.
    generated: bool,
    /// Whether the image providers saved an image.
    image_saved: bool,
    /// Every failure the pass counted, the image providers' included.
    failures: u32,
}

/// Whether two id sets hold the same pairs, in any order.
fn same_pairs(a: &[(String, String)], b: &[(String, String)]) -> bool {
    let mut a = a.to_vec();
    let mut b = b.to_vec();
    a.sort();
    b.sort();
    a == b
}

/// A remote metadata provider an item's refresh runs.
#[derive(Debug, Clone, Copy)]
enum MetadataSource {
    /// A built-in provider, by its fetcher name.
    BuiltIn(&'static str),
    /// A plugin's (Tier-1b WASM) metadata source: its index in the manager's
    /// registration order.
    Dynamic(usize),
}

/// What an item's remote metadata providers look it up by (`ItemLookupInfo`),
/// and the options that pick and order them.
struct MetadataLookup<'a> {
    /// The item's stored row (its kind, name, path and preferred metadata
    /// language).
    row: &'a BaseItemEntity,
    /// What the kind's built-in providers fetch; `None` when there is none, or
    /// the row lacks what they look up by.
    target: Option<RefreshTarget>,
    /// The name of the result the item was identified as.
    chosen_name: Option<&'a str>,
    /// The year looked up: the item's, or that of the result it was identified
    /// as.
    year: Option<i32>,
    /// The ids a season's or an episode's series resolves by
    /// (`SeriesProviderIds`).
    series_ids: &'a [(String, String)],
    /// The item's own ids (`ProviderIds`).
    own_ids: &'a [(String, String)],
    /// The owning library's options (its fetcher checkboxes and order).
    library: Option<&'a ferrofin_model::configuration::LibraryOptions>,
    /// Identify's chosen provider, which runs first.
    prefer: Option<&'a str>,
}

/// What a metadata refresh should fetch for one item with no file of its own
/// — resolved from the item's kind and (for seasons/episodes) its
/// parent-series linkage. Movies and series always have a path, so they
/// refresh through the library scan instead.
enum RefreshTarget {
    /// A season: every season provider, by the parent series' stored ids
    /// and the season number.
    Season {
        /// The parent series row id (its stored provider ids are what the
        /// season providers resolve by).
        series_id: Option<Uuid>,
        /// The season number within the series.
        season_number: i32,
    },
    /// A box set: search TMDB's *collections* by name, then fetch
    /// `/collection/{id}` (C# `TmdbBoxSetProvider`).
    BoxSet {
        /// The collection title to search for.
        name: String,
    },
    /// A person: TMDB's `/search/person` by name, then `/person/{id}`
    /// (C# `TmdbPersonProvider`), whose id `TmdbPersonImageProvider` then reads.
    Person {
        /// The person's name to search for.
        name: String,
    },
    /// An episode: every episode provider, by the parent series' stored ids
    /// and the season and episode numbers.
    Episode {
        /// The parent series row id (its stored provider ids are what the
        /// episode providers resolve by).
        series_id: Option<Uuid>,
        /// The season number within the series.
        season_number: i32,
        /// The episode number within the season.
        episode_number: i32,
    },
}

impl RefreshTarget {
    /// The series a season or an episode resolves by.
    fn series_id(&self) -> Option<Uuid> {
        match self {
            Self::Season { series_id, .. } | Self::Episode { series_id, .. } => *series_id,
            Self::BoxSet { .. } | Self::Person { .. } => None,
        }
    }
}

/// A remote image provider of an item: one built in, or a plugin's.
#[derive(Clone, Copy)]
enum ImageSource<'a> {
    BuiltIn(RemoteImageSource),
    Plugin(&'a dyn ferrofin_traits::providers::DynamicMetadataProvider),
}

impl<'a> ImageSource<'a> {
    /// `IRemoteImageProvider.Name`.
    fn name(self) -> &'a str {
        match self {
            Self::BuiltIn(source) => source.name(),
            Self::Plugin(plugin) => plugin.name(),
        }
    }

    /// `GetSupportedImages` for an item of `kind`.
    fn supported_images(self, kind: &str) -> &'a [ImageType] {
        match self {
            Self::BuiltIn(source) => source.supported_images(),
            Self::Plugin(plugin) => plugin.image_types(kind),
        }
    }
}

/// One built-in remote image provider as the "Choose Image" flow sees it: the
/// `IRemoteImageProvider` implementations Jellyfin registers, keyed by the
/// client Ferrofin wires for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteImageSource {
    /// `TmdbMovieImageProvider` / `TmdbSeriesImageProvider`: posters,
    /// backdrops (languaged → thumbs) and logos for a title.
    TmdbTitle(TmdbKind),
    /// `TmdbBoxSetImageProvider`: a collection's poster + backdrop.
    TmdbBoxSet,
    /// `TmdbPersonImageProvider`: a person's profile image.
    TmdbPerson,
    /// `TmdbSeasonImageProvider`: a season's posters, keyed off the parent
    /// series' TMDB id plus the season number.
    TmdbSeason,
    /// `TmdbEpisodeImageProvider`: an episode's stills, keyed off the parent
    /// series' TMDB id plus the season and episode numbers.
    TmdbEpisode,
    /// The TVDB plugin's series, season and episode artwork.
    TvdbSeries,
    TvdbSeason,
    TvdbEpisode,
    /// The fanart.tv plugin's `MovieProvider`: a movie, a box set or a music
    /// video.
    FanartMovie,
    /// The fanart.tv plugin's `SeriesProvider`.
    FanartSeries,
    /// The fanart.tv plugin's `SeasonProvider`.
    FanartSeason,
    /// The fanart.tv plugin's `ArtistProvider`.
    FanartArtist,
    /// The fanart.tv plugin's `AlbumProvider`.
    FanartAlbum,
    /// `AudioDbArtistImageProvider`.
    AudioDbArtist,
    /// `AudioDbAlbumImageProvider`.
    AudioDbAlbum,
    /// `OmdbImageProvider`: the poster of a movie/trailer/episode.
    Omdb,
    /// The Studio Images artwork repository: a studio's thumb.
    Studios,
}

impl RemoteImageSource {
    /// The provider's display name (`IRemoteImageProvider.Name`).
    fn name(self) -> &'static str {
        match self {
            Self::TmdbTitle(_)
            | Self::TmdbBoxSet
            | Self::TmdbPerson
            | Self::TmdbSeason
            | Self::TmdbEpisode => TMDB_PROVIDER_NAME,
            Self::FanartMovie
            | Self::FanartSeries
            | Self::FanartSeason
            | Self::FanartArtist
            | Self::FanartAlbum => FANART_PROVIDER_NAME,
            Self::TvdbSeries | Self::TvdbSeason | Self::TvdbEpisode => fetcher_names::TVDB,
            Self::AudioDbArtist | Self::AudioDbAlbum => AUDIODB_PROVIDER_NAME,
            Self::Omdb => OMDB_PROVIDER_NAME,
            Self::Studios => crate::studios::PROVIDER_NAME,
        }
    }

    /// The image types the provider can return (`GetSupportedImages`) — each
    /// list verbatim from the C# provider.
    fn supported_images(self) -> &'static [ImageType] {
        use ImageType::{Art, Backdrop, Banner, Disc, Logo, Primary, Thumb};
        match self {
            Self::TvdbSeries => &[Primary, Banner, Backdrop, Logo, Art],
            Self::TvdbSeason => &[Primary, Banner, Backdrop],
            Self::TmdbTitle(_) => &[Primary, Backdrop, Logo, Thumb],
            Self::TmdbBoxSet => &[Primary, Backdrop, Thumb],
            Self::TvdbEpisode
            | Self::TmdbPerson
            | Self::TmdbSeason
            | Self::TmdbEpisode
            | Self::Omdb => &[Primary],
            Self::FanartMovie => &[Primary, Thumb, Art, Logo, Disc, Banner, Backdrop],
            Self::FanartSeries => &[Primary, Thumb, Art, Logo, Backdrop, Banner],
            Self::FanartSeason => &[Backdrop, Thumb, Banner, Primary],
            Self::FanartArtist => &[Primary, Logo, Art, Banner, Backdrop],
            Self::FanartAlbum | Self::AudioDbAlbum => &[Primary, Disc],
            Self::AudioDbArtist => &[Primary, Logo, Banner, Backdrop],
            Self::Studios => &[Thumb],
        }
    }

    /// `RemoteImageInfo.RatingType`: the fanart.tv plugin rates its
    /// candidates by likes; every other provider leaves the default score.
    fn rating_type(self) -> ferrofin_model::dto::RatingType {
        match self {
            Self::FanartMovie
            | Self::FanartSeries
            | Self::FanartSeason
            | Self::FanartArtist
            | Self::FanartAlbum => ferrofin_model::dto::RatingType::Likes,
            Self::TmdbTitle(_)
            | Self::TmdbBoxSet
            | Self::TmdbPerson
            | Self::TmdbSeason
            | Self::TmdbEpisode
            | Self::TvdbSeries
            | Self::TvdbSeason
            | Self::TvdbEpisode
            | Self::AudioDbArtist
            | Self::AudioDbAlbum
            | Self::Omdb
            | Self::Studios => ferrofin_model::dto::RatingType::Score,
        }
    }
}

impl LocalProviderManager {
    /// Ports `BaseItem.GetPreferredMetadataLanguage()`: the item's own
    /// `PreferredMetadataLanguage`, else the first non-empty one on an
    /// ancestor (C# walks `GetParents()` then `GetCollectionFolders()` — both
    /// read the same column off rows this chain already covers), else the
    /// containing library's `LibraryOptions.PreferredMetadataLanguage`, else
    /// `ServerConfiguration.PreferredMetadataLanguage`, whose own default is
    /// `"en"`.
    ///
    /// The containing library is the one whose location holds the item's
    /// path, else — no location holds the path (an item with no path of its
    /// own, such as a virtual season or a box set, or a path outside every
    /// location), or that library names no language — the one its
    /// `TopParentId` names ([`library_options_for`](Self::library_options_for)),
    /// as upstream's `LibraryManager.GetLibraryOptions` reaches the library
    /// through the item's parents.
    async fn preferred_metadata_language(&self, entity: &BaseItemEntity) -> String {
        let usable = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
        };
        if let Some(lang) = usable(entity.preferred_metadata_language.as_deref()) {
            return lang;
        }
        if let Some(items) = &self.items
            && let Ok(id) = Uuid::parse_str(&entity.id)
            && let Some(chain) =
                self.parents_read("ancestors", id, items.get_ancestor_chain(id).await)
            && let Some(lang) = chain
                .iter()
                .find_map(|a| usable(a.preferred_metadata_language.as_deref()))
        {
            return lang;
        }
        if let Some(folders) = &self.virtual_folders
            && let Some(path) = entity.path.as_deref()
            && let Ok(list) = folders.library_folders().await
            // The library owning the path (innermost location, then first by
            // sort name), not whichever the listing names first: the listing
            // comes in the file system's order.
            && let Some(lang) = ferrofin_model::entities_media::owning_library(&list, None, Some(path))
                .and_then(|f| f.library_options.as_ref())
                .and_then(|o| usable(o.preferred_metadata_language.as_deref()))
        {
            return lang;
        }
        if let Some(lang) = self
            .library_options_for(entity)
            .await
            .and_then(|o| usable(o.preferred_metadata_language.as_deref()))
        {
            return lang;
        }
        self.server_language()
    }

    async fn preferred_metadata_country_code(&self, entity: &BaseItemEntity) -> String {
        let usable = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
        };
        if let Some(lang) = usable(entity.preferred_metadata_country_code.as_deref()) {
            return lang;
        }
        if let Some(items) = &self.items
            && let Ok(id) = Uuid::parse_str(&entity.id)
            && let Some(chain) =
                self.parents_read("ancestors", id, items.get_ancestor_chain(id).await)
            && let Some(lang) = chain
                .iter()
                .find_map(|a| usable(a.preferred_metadata_country_code.as_deref()))
        {
            return lang;
        }
        if let Some(folders) = &self.virtual_folders
            && let Some(path) = entity.path.as_deref()
            && let Ok(list) = folders.library_folders().await
            // The library owning the path (innermost location, then first by
            // sort name), not whichever the listing names first: the listing
            // comes in the file system's order.
            && let Some(lang) = ferrofin_model::entities_media::owning_library(&list, None, Some(path))
                .and_then(|f| f.library_options.as_ref())
                .and_then(|o| usable(o.metadata_country_code.as_deref()))
        {
            return lang;
        }
        if let Some(lang) = self
            .library_options_for(entity)
            .await
            .and_then(|o| usable(o.metadata_country_code.as_deref()))
        {
            return lang;
        }
        self.server_country()
    }

    /// The remote image providers that `Supports(item)` for `entity`'s kind,
    /// in registration order, restricted to the clients actually wired.
    fn image_sources_for(&self, entity: &BaseItemEntity) -> Vec<RemoteImageSource> {
        let mut sources = Vec::new();
        let has = |flag: bool, source: RemoteImageSource| flag.then_some(source);
        match short_kind(entity) {
            kind @ ("Movie" | "Trailer") => {
                sources.extend(has(
                    self.tmdb.is_some(),
                    RemoteImageSource::TmdbTitle(TmdbKind::Movie),
                ));
                // The plugin's `item is Movie`, which a `Trailer` is not.
                sources.extend(has(
                    kind == "Movie" && self.fanart.is_some(),
                    RemoteImageSource::FanartMovie,
                ));
                sources.extend(has(self.omdb.is_some(), RemoteImageSource::Omdb));
            }
            "MusicVideo" => {
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartMovie));
            }
            "Series" => {
                sources.extend(has(self.tvdb.is_some(), RemoteImageSource::TvdbSeries));
                sources.extend(has(
                    self.tmdb.is_some(),
                    RemoteImageSource::TmdbTitle(TmdbKind::Series),
                ));
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartSeries));
            }
            // `TmdbSeasonImageProvider` has no arm here at all before this —
            // the "Choose Image" dialog on a season offered NOTHING.
            "Season" => {
                sources.extend(has(self.tvdb.is_some(), RemoteImageSource::TvdbSeason));
                sources.extend(has(self.tmdb.is_some(), RemoteImageSource::TmdbSeason));
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartSeason));
            }
            "Episode" => {
                sources.extend(has(self.tvdb.is_some(), RemoteImageSource::TvdbEpisode));
                // TMDB first: C# orders by `IHasOrder.Order`, and
                // `TmdbEpisodeImageProvider` is 1 against `OmdbImageProvider`'s 90.
                sources.extend(has(self.tmdb.is_some(), RemoteImageSource::TmdbEpisode));
                sources.extend(has(self.omdb.is_some(), RemoteImageSource::Omdb));
            }
            "BoxSet" => {
                sources.extend(has(self.tmdb.is_some(), RemoteImageSource::TmdbBoxSet));
                // By its TMDb collection id, as the plugin asks: fanart.tv's
                // `/movies/{id}` answers one with the collection's artwork.
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartMovie));
            }
            "Person" => sources.extend(has(self.tmdb.is_some(), RemoteImageSource::TmdbPerson)),
            "MusicArtist" => {
                sources.extend(has(
                    self.audiodb.is_some(),
                    RemoteImageSource::AudioDbArtist,
                ));
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartArtist));
            }
            "MusicAlbum" => {
                sources.extend(has(self.audiodb.is_some(), RemoteImageSource::AudioDbAlbum));
                sources.extend(has(self.fanart.is_some(), RemoteImageSource::FanartAlbum));
            }
            "Studio" => sources.extend(has(self.studios.is_some(), RemoteImageSource::Studios)),
            _ => {}
        }
        sources.sort_by_key(|source| {
            crate::library_options::default_image_order(short_kind(entity), source.name())
        });
        sources
    }

    /// The item's remote image providers, enabled plugins' included when
    /// `with_plugins`. The library's image order overrides the built-in
    /// default ordering.
    async fn ordered_image_sources(
        &self,
        entity: &BaseItemEntity,
        with_plugins: bool,
    ) -> Vec<ImageSource<'_>> {
        let library = self.library_options_for(entity).await;
        let kind = short_kind(entity);
        let global = self.global_metadata_options_for(kind);
        let mut sources = Vec::new();
        for plugin in &self.dynamic_providers {
            if with_plugins
                && plugin.library_gated()
                && !plugin.image_types(kind).is_empty()
                && plugin.is_enabled().await
            {
                sources.push(ImageSource::Plugin(plugin.as_ref()));
            }
        }
        let built_in = self.image_sources_for(entity).into_iter();
        sources.extend(built_in.map(ImageSource::BuiltIn));
        sources.sort_by_key(|source| {
            crate::library_options::image_provider_order(
                library.as_ref(),
                global.as_ref(),
                kind,
                source.name(),
                None,
            )
        });
        sources
    }

    /// Shared provider ordering/gating for manual lookup and automatic refresh.
    /// Refresh passes the newly merged ids before saving the item.
    async fn available_images_for(
        &self,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
        query: &RemoteImageQuery,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
        // `ProviderManager.GetAvailableRemoteImages`: every remote image
        // provider for the item, narrowed to `ProviderName` when given
        // (`OrdinalIgnoreCase`) and to those whose `GetSupportedImages` lists
        // the requested `ImageType`, before any is asked for its images.
        let name_filter = Some(query.provider_name.as_str()).filter(|n| !n.is_empty());
        let kind = short_kind(entity);
        let sources: Vec<ImageSource<'_>> = self
            .ordered_image_sources(entity, query.by_administrator)
            .await
            .into_iter()
            .filter(|source| name_filter.is_none_or(|n| source.name().eq_ignore_ascii_case(n)))
            .filter(|source| {
                query
                    .image_type
                    .is_none_or(|t| source.supported_images(kind).contains(&t))
            })
            .collect();
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        if !query.include_disabled_providers && entity.is_locked {
            // GetAvailableRemoteImages enumerates providers with Default image
            // mode, even when called from an outer FullRefresh.
            return Ok(Vec::new());
        }
        let library = self.library_options_for(entity).await;
        let global = self.global_metadata_options_for(kind);
        let preferred = self.preferred_metadata_language(entity).await;
        let channel = channel_gate(entity);
        let sources: Vec<ImageSource<'_>> = sources
            .into_iter()
            .filter(|source| {
                query.include_disabled_providers
                    || (entity.extra_type.is_none()
                        && channel.unwrap_or_else(|| {
                            image_fetcher_enabled(
                                library.as_ref(),
                                global.as_ref(),
                                kind,
                                source.name(),
                            )
                        }))
            })
            .collect();
        // `Task.WhenAll` over the providers' `GetImages`: they are asked
        // together, and their blocks are joined in provider order below.
        let fetched = futures_util::future::join_all(
            sources
                .iter()
                .map(|&source| self.listed_images(source, entity, ids, &preferred)),
        )
        .await;
        let mut results = Vec::new();
        for (source, mut block) in sources.into_iter().zip(fetched) {
            // `GetImages` runs PER PROVIDER, and so must the language filter and
            // the sort: C# concatenates each provider's already-ordered block
            // (`results.SelectMany`), it does not sort the union. Sorting the
            // union instead would interleave providers and reorder the whole
            // response.
            block.retain(|image| query.image_type.is_none_or(|t| t == image.type_));
            for image in &mut block {
                image.provider_name = Some(source.name().to_owned());
            }
            // `if (!includeAllLanguages && hasPreferredLanguage)`: keep images
            // with no language, the preferred language, or English. Note the
            // asymmetry with the sort below — the FILTER tests
            // `IsNullOrWhiteSpace`, the sort's no-language rank tests
            // `IsNullOrEmpty`, so a whitespace-only tag survives the filter and
            // then sorts as "other". That is upstream's behaviour, quirk and all.
            if !query.include_all_languages && !preferred.trim().is_empty() {
                block.retain(|img| {
                    img.language.as_deref().is_none_or(|l| {
                        l.trim().is_empty()
                            || l.eq_ignore_ascii_case(&preferred)
                            || l.eq_ignore_ascii_case("en")
                    })
                });
            }
            order_by_language_descending(&mut block, &preferred, ranking_fields);
            results.extend(block);
        }
        Ok(results)
    }

    /// What one provider lists for `entity`. A plugin that fails lists nothing
    /// (upstream's `GetImages` catches and logs any provider's failure).
    async fn listed_images(
        &self,
        source: ImageSource<'_>,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
        preferred: &str,
    ) -> Vec<RemoteImageInfo> {
        let source = match source {
            ImageSource::BuiltIn(source) => source,
            ImageSource::Plugin(plugin) => {
                let Ok(item_id) = Uuid::parse_str(&entity.id) else {
                    return Vec::new();
                };
                let lookup = self.image_lookup(item_id, entity, ids).await;
                let limit = plugin.answer_limit();
                let answer = tokio::time::timeout(limit, plugin.images(&lookup)).await;
                let error = match answer {
                    Ok(Ok(mut images)) => {
                        for image in &mut images {
                            image.url = image
                                .url
                                .as_deref()
                                .and_then(ferrofin_util::source_url::page_address);
                        }
                        images.retain(|image| image.url.is_some());
                        return images;
                    }
                    Ok(Err(error)) => error.to_string(),
                    Err(_) => format!("no answer within {} s", limit.as_secs()),
                };
                tracing::error!(
                    provider = plugin.name(),
                    %item_id,
                    error,
                    "a plugin failed to list an item's images"
                );
                return Vec::new();
            }
        };
        let is_tmdb = matches!(
            source,
            RemoteImageSource::TmdbTitle(_)
                | RemoteImageSource::TmdbBoxSet
                | RemoteImageSource::TmdbPerson
                | RemoteImageSource::TmdbSeason
                | RemoteImageSource::TmdbEpisode
        );
        let images = self.images_from(source, entity, ids).await;
        let listed = images.into_iter().map(|image| {
            let mut listed = RemoteImageInfo {
                provider_name: None,
                url: Some(image.url),
                thumbnail_url: image.thumbnail_url,
                width: image.width,
                height: image.height,
                community_rating: image.community_rating,
                vote_count: image.vote_count,
                language: image.language,
                type_: image.image_type,
                rating_type: source.rating_type(),
            };
            if is_tmdb {
                listed.language = adjust_tmdb_image_language(listed.language.take(), preferred);
                if matches!(listed.type_, ImageType::Backdrop | ImageType::Thumb) {
                    listed.type_ = if listed.language.as_deref().is_some_and(|l| !l.is_empty()) {
                        ImageType::Thumb
                    } else {
                        ImageType::Backdrop
                    };
                }
            }
            listed
        });
        listed.collect()
    }

    /// Asks one provider for `entity`'s images (`IRemoteImageProvider.GetImages`),
    /// keyed by the item's stored external ids `ids`. Empty when the id the
    /// provider needs is absent or the remote has nothing.
    async fn images_from(
        &self,
        source: RemoteImageSource,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
    ) -> Vec<TmdbImage> {
        match source {
            RemoteImageSource::TvdbSeries
            | RemoteImageSource::TvdbSeason
            | RemoteImageSource::TvdbEpisode => self.tvdb_images(source, entity, ids).await,
            RemoteImageSource::TmdbTitle(_)
            | RemoteImageSource::TmdbBoxSet
            | RemoteImageSource::TmdbPerson
            | RemoteImageSource::TmdbSeason
            | RemoteImageSource::TmdbEpisode => self.tmdb_images(source, entity, ids).await,
            RemoteImageSource::FanartSeason => self.fanart_season_images(entity).await,
            RemoteImageSource::FanartMovie
            | RemoteImageSource::FanartSeries
            | RemoteImageSource::FanartArtist
            | RemoteImageSource::FanartAlbum => self.fanart_images(source, ids).await,
            RemoteImageSource::AudioDbArtist
            | RemoteImageSource::AudioDbAlbum
            | RemoteImageSource::Omdb
            | RemoteImageSource::Studios => self.keyed_images(source, entity, ids).await,
        }
    }

    /// The TVDB plugin's image sources, including the parent's display order.
    async fn tvdb_images(
        &self,
        source: RemoteImageSource,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
    ) -> Vec<TmdbImage> {
        let Some(client) = &self.tvdb else {
            return Vec::new();
        };
        let id_of = |ids: &[(String, String)]| {
            provider_id_of_pairs(ids, "Tvdb")
                .and_then(parse_numeric_provider_id)
                .filter(|id| *id > 0)
        };
        let mut images = if source == RemoteImageSource::TvdbSeries {
            match id_of(ids) {
                Some(id) => match client.series_details(id, "usa").await {
                    Some(details) => client.series_images(&details).await,
                    None => Vec::new(),
                },
                None => Vec::new(),
            }
        } else {
            // `TvdbSeasonImageProvider` and `TvdbEpisodeImageProvider` (plugin
            // `v24`, `228f7b3`): the item's own `Tvdb` id first, the series'
            // id and the item's numbers only without one.
            let Some(own_id) = crate::tvdb::own_tvdb_id(ids) else {
                return Vec::new();
            };
            let series = self.parent_series_of(entity).await;
            let series_id = match series.as_ref().map(|series| Uuid::parse_str(&series.id)) {
                Some(Ok(id)) => id_of(&self.stored_provider_ids(id).await),
                _ => None,
            };
            let number = entity.index_number.and_then(|n| i32::try_from(n).ok());
            if own_id == 0 && (series_id.is_none() || number.is_none()) {
                return Vec::new();
            }
            let order =
                crate::tvdb::display_order_of(series.as_ref().and_then(|s| s.data.as_deref()));
            let order = if order.is_empty() {
                crate::tvdb::DEFAULT_SEASON_TYPE
            } else {
                order.as_str()
            };
            if source == RemoteImageSource::TvdbSeason {
                // `IndexNumber ?? 0` for a season looked up by its own id.
                client
                    .season_images(own_id, series_id, order, number.unwrap_or(0))
                    .await
            } else {
                let details = match (own_id, series_id, number) {
                    (0, Some(series_id), Some(number)) => {
                        let season = entity
                            .parent_index_number
                            .and_then(|n| i32::try_from(n).ok())
                            .unwrap_or(1);
                        let (order, season) = crate::tvdb::episode_image_order(order, season);
                        client
                            .episode_by_number(series_id, order, season, number)
                            .await
                    }
                    (0, ..) => None,
                    (own, ..) => client.episode_details(own).await,
                };
                details
                    .and_then(|details| details.image_url)
                    .filter(|url| !url.is_empty())
                    .map_or_default(|url| vec![plain_image(ImageType::Primary, url)])
            }
        };
        for image in &mut images {
            image.language = image
                .language
                .as_deref()
                .and_then(|language| self.tvdb_image_language(language));
        }
        images
    }

    /// TvdbSdkExtensions.NormalizeToJellyfin uses its culture table, with three
    /// TVDB-specific overrides, before the shared preferred-language ordering.
    fn tvdb_image_language(&self, language: &str) -> Option<String> {
        match language.to_ascii_lowercase().as_str() {
            "zhtw" => return Some("zh-tw".to_owned()),
            "pt" => return Some("pt-br".to_owned()),
            "por" => return Some("pt-pt".to_owned()),
            _ => {}
        }
        self.localization
            .as_ref()?
            .get_cultures()
            .into_iter()
            .find(|culture| {
                culture.name.eq_ignore_ascii_case(language)
                    || culture.display_name.eq_ignore_ascii_case(language)
                    || culture
                        .two_letter_iso_language_name
                        .eq_ignore_ascii_case(language)
                    || culture
                        .three_letter_iso_language_names
                        .iter()
                        .any(|code| code.eq_ignore_ascii_case(language))
                    || culture
                        .three_letter_iso_language_name
                        .as_deref()
                        .is_some_and(|code| code.eq_ignore_ascii_case(language))
            })
            .map(|culture| culture.two_letter_iso_language_name.to_ascii_lowercase())
    }

    /// The TMDB image providers: a title's poster/backdrop/logo set, a box
    /// set's collection artwork, a season's posters, an episode's stills, a
    /// person's profile. None of them searches: without the id it reads, a
    /// provider has no images.
    async fn tmdb_images(
        &self,
        source: RemoteImageSource,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
    ) -> Vec<TmdbImage> {
        let Some(tmdb) = &self.tmdb else {
            return Vec::new();
        };
        let request_language = self.preferred_metadata_language(entity).await;
        let tmdb_id_in = |ids: &[(String, String)]| {
            provider_id_of_pairs(ids, "Tmdb").and_then(parse_numeric_provider_id)
        };
        let stored_tmdb_id = tmdb_id_in(ids);
        match source {
            RemoteImageSource::TmdbTitle(kind) => {
                // `TmdbMovieImageProvider` falls back to the Imdb id through
                // `/find`; `TmdbSeriesImageProvider` reads the Tmdb id alone.
                let tmdb_id = match (stored_tmdb_id, provider_id_of_pairs(ids, "Imdb")) {
                    (None, Some(imdb)) if kind == TmdbKind::Movie => {
                        tmdb.find_id_by_external_id(kind, "imdb_id", imdb).await
                    }
                    (stored, _) => stored,
                };
                match tmdb_id {
                    Some(id) => tmdb.all_images(kind, id, Some(&request_language)).await,
                    None => Vec::new(),
                }
            }
            RemoteImageSource::TmdbBoxSet => {
                // `TmdbBoxSetImageProvider`: the collection's artwork.
                let Some(collection_id) = stored_tmdb_id else {
                    return Vec::new();
                };
                tmdb.collection_images(collection_id, Some(&request_language))
                    .await
            }
            RemoteImageSource::TmdbSeason | RemoteImageSource::TmdbEpisode => {
                // `TmdbSeason/EpisodeImageProvider`: both hop to the PARENT
                // SERIES for the TMDB id (`season.Series`/`episode.Series` in
                // C#) and select within it by number — `season.IndexNumber`,
                // and for an episode `ParentIndexNumber` ?? 1 plus
                // `IndexNumber`. C# returns empty when the episode has no
                // number, and so does this.
                let Some(series) = self.parent_series_of(entity).await else {
                    return Vec::new();
                };
                let stored = match Uuid::parse_str(&series.id) {
                    Ok(id) => self.stored_provider_ids(id).await,
                    Err(_) => Vec::new(),
                };
                let Some(series_tmdb_id) = tmdb_id_in(&stored) else {
                    return Vec::new();
                };
                let number = |v: Option<i64>| v.and_then(|n| i32::try_from(n).ok());
                if source == RemoteImageSource::TmdbSeason {
                    let Some(season_number) = number(entity.index_number) else {
                        return Vec::new();
                    };
                    tmdb.season_images(series_tmdb_id, season_number, Some(&request_language))
                        .await
                } else {
                    let season_number = number(entity.parent_index_number).unwrap_or(1);
                    let Some(episode_number) = number(entity.index_number) else {
                        return Vec::new();
                    };
                    // `GetEpisodeAsync` in the series' display order, with no
                    // language (`TmdbEpisodeImageProvider.cs:76`); a failed
                    // group request offers nothing.
                    let order = crate::tvdb::display_order_of(series.data.as_deref());
                    let Ok(group) = tmdb.episode_group(series_tmdb_id, &order, None).await else {
                        return Vec::new();
                    };
                    let (season_number, episode_number) = group
                        .and_then(|group| group.aired_numbers(season_number, episode_number))
                        .unwrap_or((season_number, episode_number));
                    tmdb.episode_images(
                        series_tmdb_id,
                        season_number,
                        episode_number,
                        Some(&request_language),
                    )
                    .await
                }
            }
            _ => {
                // `TmdbPersonImageProvider`: the person's profile.
                let Some(id) = stored_tmdb_id else {
                    return Vec::new();
                };
                let language = crate::tmdb::normalize_language(
                    Some(&request_language),
                    Some(&self.preferred_metadata_country_code(entity).await),
                );
                tmdb.person_images(id, language.as_deref(), Some(&request_language))
                    .await
            }
        }
    }

    /// The fanart.tv `SeasonProvider`: the parent series' fanart document
    /// filtered to the season's number. The series is keyed by its stored
    /// `Tvdb` id (upstream reads the season's own id, which is not a fanart.tv
    /// show — see [`FanartClient::season_images`]).
    async fn fanart_season_images(&self, season: &BaseItemEntity) -> Vec<TmdbImage> {
        let (Some(fanart), Some(number)) = (
            &self.fanart,
            season
                .index_number
                .and_then(|number| i32::try_from(number).ok()),
        ) else {
            return Vec::new();
        };
        let Some(series) = self.parent_series_of(season).await else {
            return Vec::new();
        };
        let Ok(series_id) = Uuid::parse_str(&series.id) else {
            return Vec::new();
        };
        let ids = self.stored_provider_ids(series_id).await;
        match provider_id_of_pairs(&ids, "Tvdb") {
            Some(tvdb) => fanart.season_images(tvdb, number).await,
            None => Vec::new(),
        }
    }

    /// The fanart.tv image providers, each keyed by the id the plugin reads:
    /// movies, box sets and music videos by Tmdb (else Imdb), series by Tvdb,
    /// artists by MusicBrainz artist, albums by album artist, then release or
    /// release group.
    async fn fanart_images(
        &self,
        source: RemoteImageSource,
        ids: &[(String, String)],
    ) -> Vec<TmdbImage> {
        let Some(fanart) = &self.fanart else {
            return Vec::new();
        };
        let id = |key: &str| provider_id_of_pairs(ids, key);
        match source {
            RemoteImageSource::FanartMovie => match id("Tmdb").or_else(|| id("Imdb")) {
                Some(movie) => fanart.movie_images(movie).await,
                None => Vec::new(),
            },
            RemoteImageSource::FanartSeries => match id("Tvdb") {
                Some(tvdb) => fanart.series_images(tvdb).await,
                None => Vec::new(),
            },
            RemoteImageSource::FanartArtist => match id("MusicBrainzArtist") {
                Some(artist) => fanart.artist_images(artist).await,
                None => Vec::new(),
            },
            _ => match id("MusicBrainzAlbumArtist") {
                Some(artist) => {
                    let (release, group) = (id("MusicBrainzAlbum"), id("MusicBrainzReleaseGroup"));
                    fanart.album_images(artist, release, group).await
                }
                None => Vec::new(),
            },
        }
    }

    /// The single-key image providers: TheAudioDb (an artist by MusicBrainz
    /// id, else by its own id; an album by MusicBrainz id), OMDb's poster (by
    /// IMDb id), the studio artwork repository (by name).
    async fn keyed_images(
        &self,
        source: RemoteImageSource,
        entity: &BaseItemEntity,
        ids: &[(String, String)],
    ) -> Vec<TmdbImage> {
        let id = |key: &str| provider_id_of_pairs(ids, key);
        match source {
            // `AudioDbArtistImageProvider.GetImages`: `GetArtist(musicBrainzId,
            // audioDbId)`.
            RemoteImageSource::AudioDbArtist => match &self.audiodb {
                Some(audiodb) => audiodb
                    .artist(id("MusicBrainzArtist"), id("AudioDbArtist"))
                    .await
                    .map_or_default(|a| a.images),
                None => Vec::new(),
            },
            RemoteImageSource::AudioDbAlbum => {
                match (&self.audiodb, id("MusicBrainzReleaseGroup")) {
                    (Some(audiodb), Some(group)) => {
                        audiodb.album(group).await.map_or_default(|a| a.images)
                    }
                    _ => Vec::new(),
                }
            }
            RemoteImageSource::Omdb => match (&self.omdb, id("Imdb")) {
                (Some(omdb), Some(imdb)) => omdb
                    .item(imdb)
                    .await
                    .and_then(|item| item.poster)
                    .map_or_default(|url| vec![plain_image(ImageType::Primary, url)]),
                _ => Vec::new(),
            },
            _ => match (&self.studios, entity_name(entity)) {
                (Some(studios), Some(name)) => studios
                    .thumb_url(name)
                    .await
                    .map_or_default(|url| vec![plain_image(ImageType::Thumb, url)]),
                _ => Vec::new(),
            },
        }
    }
}

/// The row's trimmed, non-empty name.
fn entity_name(entity: &BaseItemEntity) -> Option<&str> {
    entity
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
}

/// A type + URL image with no size/rating/language metadata.
fn plain_image(image_type: ImageType, url: String) -> TmdbImage {
    TmdbImage {
        thumbnail_url: None,
        image_type,
        url,
        width: None,
        height: None,
        community_rating: None,
        vote_count: None,
        language: None,
    }
}

/// A case-insensitive, non-empty lookup in a `(key, value)` id list (the
/// stored `BaseItemProviders` shape).
fn provider_id_of_pairs<'a>(ids: &'a [(String, String)], key: &str) -> Option<&'a str> {
    ids.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// What `OrderByLanguageDescending` ranks a remote image by: its language,
/// community rating and vote count.
fn ranking_fields(image: &RemoteImageInfo) -> (Option<&str>, Option<f64>, Option<i32>) {
    (
        image.language.as_deref(),
        image.community_rating,
        image.vote_count,
    )
}

/// `TmdbUtils.AdjustImageLanguage`: expose regional requested tags when the
/// provider reports only their language prefix, and treat TMDB's xx as untagged.
/// An untagged image keeps `GetImageLanguage`'s `""`.
fn adjust_tmdb_image_language(language: Option<String>, requested: &str) -> Option<String> {
    let language = language?;
    if language.is_empty() {
        return Some(language);
    }
    if requested.len() > 2
        && language.len() == 2
        && requested
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(&language))
    {
        return Some(requested.to_owned());
    }
    if language.eq_ignore_ascii_case("xx") {
        None
    } else {
        Some(language)
    }
}

/// The short (C#-unqualified) kind name of a row, e.g. the stored
/// `MediaBrowser.Controller.Entities.TV.Episode` → `Episode`.
fn short_kind(entity: &BaseItemEntity) -> &str {
    entity.type_.rsplit('.').next().unwrap_or(&entity.type_)
}

/// The fetcher answer `BaseItemManager`'s channel arms give for `entity`
/// before any option is read ([`channel_fetcher_override`]).
fn channel_gate(entity: &BaseItemEntity) -> Option<bool> {
    channel_fetcher_override(short_kind(entity), entity.channel_id.as_deref())
}

/// Whether episode provider `name` answers for the episode `row`: TheMovieDb's
/// and OMDb's return an empty result for a missing episode (`IsMissingEpisode`,
/// `LocationType.Virtual`: no path; `TmdbEpisodeProvider.cs:86-90`,
/// `OmdbEpisodeProvider.cs:52-56`), TheTVDB's answers every episode. A
/// channel's path-less item is `Remote`, but [`channel_gate`] has already
/// turned every fetcher off for one (Ferrofin has no channel plugins, gl-298).
fn answers_for_episode(row: &BaseItemEntity, name: &str) -> bool {
    row.path.as_deref().is_some_and(|path| !path.is_empty())
        || ![fetcher_names::TMDB, fetcher_names::OMDB].contains(&name)
}

/// Classifies what a refresh should fetch for `entity` — the pure half of
/// [`LocalProviderManager::resolve_refresh_target`]. `series` is the item's
/// parent-series row when one was resolvable (seasons/episodes only). `None`
/// for kinds with no built-in provider here (music etc.), for movies and series (which
/// refresh through the library scan), broken series links, or missing
/// season/episode numbers.
fn refresh_target_of(
    entity: &BaseItemEntity,
    series: Option<&BaseItemEntity>,
) -> Option<RefreshTarget> {
    let kind = short_kind(entity);
    if kind == "BoxSet" {
        return entity
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .map(|name| RefreshTarget::BoxSet { name });
    }
    if kind == "Person" {
        return entity
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .map(|name| RefreshTarget::Person { name });
    }
    if !matches!(kind, "Season" | "Episode") {
        return None;
    }
    let series = series?;
    let series_id = Uuid::parse_str(&series.id).ok();
    let number = |v: Option<i64>| v.and_then(|n| i32::try_from(n).ok());
    if kind == "Season" {
        // The season providers resolve by ids, never by the series' name
        // (`TmdbSeasonProvider.cs:49-56`, `TvdbSeasonProvider.cs:55-62`):
        // the series', and TheTVDB's by the season's own `Tvdb` id first.
        return Some(RefreshTarget::Season {
            series_id,
            season_number: number(entity.index_number)?,
        });
    }
    // Episode: `parent_index_number` is the season, `index_number` the
    // episode within it. The episode providers resolve by ids, never by the
    // series' name: the series', and TheTVDB's by the episode's own `Tvdb`
    // id first.
    Some(RefreshTarget::Episode {
        series_id,
        season_number: number(entity.parent_index_number)?,
        episode_number: number(entity.index_number)?,
    })
}

/// Whether a [`MetadataRefreshMode`] should fetch remote data (`Default` /
/// `FullRefresh`); `None` / `ValidationOnly` skip the network.
fn wants_fetch(mode: MetadataRefreshMode) -> bool {
    matches!(
        mode,
        MetadataRefreshMode::Default | MetadataRefreshMode::FullRefresh
    )
}

/// Parses a TMDB `YYYY-MM-DD` date into a UTC midnight timestamp — the one
/// parse both refresh engines store a provider's date-only value with.
#[must_use]
pub fn parse_ymd(s: &str) -> Option<chrono::DateTime<Utc>> {
    let date = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(chrono::DateTime::from_naive_utc_and_offset(
        date.and_hms_opt(0, 0, 0)?,
        Utc,
    ))
}

/// Whether a refresh of `row` searches its folder for extras
/// (`BaseItem.SearchesContainingFolderForExtras`): a file item with a parent
/// (`SupportsOwnedItems`), not in a mixed folder, and neither a library root
/// (`ICollectionFolder`: a library, the playlists folder) nor a plain
/// folder; an episode only when it owns videos (`Episode.SupportsOwnedItems`),
/// never a song or an audiobook (`Audio.SupportsOwnedItems`), and never a
/// version of another video (`Video.RefreshedOwnedItems` returns for one).
fn searches_folder_for_extras(row: &BaseItemEntity) -> bool {
    let kind = short_kind(row);
    row.path
        .as_deref()
        .is_some_and(|path| !path.contains("://"))
        && row.parent_id.is_some()
        && row.primary_version_id.is_none()
        && !row.is_in_mixed_folder
        && !matches!(
            kind,
            "CollectionFolder"
                | "UserRootFolder"
                | "AggregateFolder"
                | "PlaylistsFolder"
                | "Folder"
                | "Audio"
                | "AudioBook"
        )
        && (kind != "Episode" || owns_videos(row.data.as_deref()))
}

/// The container half of `BaseItem.RefreshedOwnedItems`: an item that sits
/// in the very folder of a parent folder searching it for extras leaves them
/// to that parent (an episode in its season's folder).
fn leaves_extras_to(row: &BaseItemEntity, parent: &BaseItemEntity) -> bool {
    let containing = if row.is_folder {
        row.path.as_deref()
    } else {
        row.path
            .as_deref()
            .and_then(|path| std::path::Path::new(path).parent())
            .and_then(std::path::Path::to_str)
    };
    parent.is_folder
        && searches_folder_for_extras(parent)
        && parent
            .path
            .as_deref()
            .zip(containing)
            .is_some_and(|(parent, containing)| parent.eq_ignore_ascii_case(containing))
}

/// Whether a video's `Data` lists other parts (`AdditionalParts`) or local
/// alternate versions (`LocalAlternateVersions`) — the owned videos a save
/// of it copies metadata to. Anything else owns none, and costs no query.
fn owns_videos(data: Option<&str>) -> bool {
    let Some(serde_json::Value::Object(map)) =
        data.and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
    else {
        return false;
    };
    ["AdditionalParts", "LocalAlternateVersions"]
        .iter()
        .any(|key| {
            map.get(*key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|list| !list.is_empty())
        })
}

/// The file name, without its extension, of the backdrop saved at file
/// `index` (`GetBackdropSaveFilename`): `backdrop`, then `backdrop1`, ….
fn backdrop_stem(index: Option<i32>) -> String {
    match index.filter(|&i| i > 0) {
        Some(i) => format!("backdrop{i}"),
        None => "backdrop".to_owned(),
    }
}

/// The image slot and its filename suffix are independent: the source's
/// GetBackdropSaveFilename avoids every currently referenced backdrop stem.
fn image_upload_file_index(
    kind: ImageType,
    slot: usize,
    current: &[ItemImageInfo],
) -> Result<Option<i32>, ServiceError> {
    if kind != ImageType::Backdrop || slot == 0 {
        return Ok(
            matches!(kind, ImageType::Backdrop).then(|| i32::try_from(slot).unwrap_or(i32::MAX))
        );
    }
    (1..=i32::MAX)
        .find(|index| {
            let stem = backdrop_stem(Some(*index));
            !current.iter().any(|image| {
                image.image_type == ImageType::Backdrop
                    && std::path::Path::new(&image.path)
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            ferrofin_util::string_extensions::equals_ordinal_ignore_case(
                                name, &stem,
                            )
                        })
            })
        })
        .map(Some)
        .ok_or_else(|| ServiceError::backend("no unused backdrop filename suffix"))
}

/// The pending refreshes, ordered by priority (`High` first) and, within a
/// priority, by arrival, plus whether a worker is draining them.
///
/// `ProviderManager._refreshQueue` is a .NET `PriorityQueue`, whose order among
/// equal priorities is unspecified; arrival order is one valid choice.
#[derive(Default)]
struct RefreshQueue {
    /// `(priority rank, arrival)` keys, smallest first.
    pending: std::collections::BinaryHeap<std::cmp::Reverse<(u8, u64)>>,
    items: HashMap<u64, (Uuid, MetadataRefreshOptions)>,
    arrivals: u64,
    /// A worker is running (`_isProcessingRefreshQueue`).
    processing: bool,
}

impl RefreshQueue {
    fn push(&mut self, item_id: Uuid, options: MetadataRefreshOptions, priority: RefreshPriority) {
        let rank = match priority {
            RefreshPriority::High => 0,
            RefreshPriority::Normal => 1,
            RefreshPriority::Low => 2,
        };
        let arrival = self.arrivals;
        self.arrivals += 1;
        self.pending.push(std::cmp::Reverse((rank, arrival)));
        self.items.insert(arrival, (item_id, options));
    }

    /// The next refresh, or `None` once the queue ran dry — which also stands
    /// the worker down under the same lock, so a request queued right after
    /// cannot meet a worker that has already stopped.
    fn pop_or_stand_down(&mut self) -> Option<(Uuid, MetadataRefreshOptions)> {
        let next = self
            .pending
            .pop()
            .and_then(|std::cmp::Reverse((_, arrival))| self.items.remove(&arrival));
        if next.is_none() {
            self.processing = false;
        }
        next
    }
}

/// A worker's claim on the queue. Dropping it while the worker still holds the
/// claim (a panicking refresh, an aborted task) stands the worker down, so the
/// queue is never left claimed forever. Once [`Self::next_refresh`] has stood
/// the worker down the guard holds nothing, so dropping it cannot clear the
/// claim of a worker a later request started.
struct WorkerGuard(Option<Arc<std::sync::Mutex<RefreshQueue>>>);

impl WorkerGuard {
    /// The next refresh, or `None` once the queue ran dry and the worker stood
    /// down ([`RefreshQueue::pop_or_stand_down`]).
    fn next_refresh(&mut self) -> Option<(Uuid, MetadataRefreshOptions)> {
        let next = self
            .0
            .as_ref()?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_or_stand_down();
        if next.is_none() {
            self.0 = None;
        }
        next
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(queue) = self.0.take() {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .processing = false;
        }
    }
}

impl LocalProviderManager {
    /// `StartProcessingRefreshQueue`: refreshes one item at a time, highest
    /// priority first, until the queue is empty. A failed refresh is logged and
    /// the queue keeps draining; an item deleted since it was queued is passed
    /// over, as upstream's `if (item is null) continue;`.
    async fn drain_refresh_queue(&self) {
        let mut worker = WorkerGuard(Some(Arc::clone(&self.refresh_queue)));
        while let Some((item_id, options)) = worker.next_refresh() {
            match self.refresh_full_item(item_id, &options).await {
                Ok(()) => {}
                // `refresh_item`'s only `NotFound` is the item's own row.
                Err(ServiceError::NotFound(_)) => {
                    tracing::debug!(%item_id, "queued metadata refresh skipped: the item is gone");
                }
                Err(err) => tracing::warn!(%item_id, %err, "queued metadata refresh failed"),
            }
        }
    }
}

impl LocalProviderManager {
    /// `url`'s file in the cache under `root`, downloaded unless it is there
    /// already. `None` when the URL gave no image, now or within its
    /// negative-cache entry; [`ServiceError::NotFound`] when Schedules Direct
    /// must not be asked for it (again).
    async fn remote_image_file(
        &self,
        root: &std::path::Path,
        url: &str,
    ) -> Result<Option<String>, ServiceError> {
        let requests = &self.remote_image_requests;
        let key = ferrofin_common::extensions::get_md5(url);
        let name = key.simple().to_string();
        let folder = root.join(&name);
        if let Some(file) = cached_file(&folder).await {
            return Ok(Some(file));
        }
        let schedules_direct = self
            .schedules_direct
            .as_ref()
            .filter(|_| is_schedules_direct_url(url));
        let withdrawn = || schedules_direct.is_some_and(|images| !images.can_download_image(url));
        if withdrawn() {
            return Err(withdrawn_image());
        }
        if requests.negative.contains(key) {
            return Ok(None);
        }
        let arrived = std::time::Instant::now();
        let download = requests.downloads.get(&name).lock_owned().await;
        // The download this one waited for has usually settled it.
        if let Some(file) = cached_file(&folder).await {
            return Ok(Some(file));
        }
        if withdrawn() {
            return Err(withdrawn_image());
        }
        if requests.negative.contains(key) || requests.failed.inserted_since(key, arrived) {
            return Ok(None);
        }
        let Some(images) = schedules_direct else {
            let opened = crate::image_download::open_image(url).await;
            return Self::settle_remote_image(requests, key, url, &folder, opened).await;
        };
        let turn = Arc::clone(&requests.schedules_direct).lock_owned().await;
        if withdrawn() {
            return Err(withdrawn_image());
        }
        let (requests, images) = (Arc::clone(requests), Arc::clone(images));
        let url = url.to_owned();
        // On a task of its own, as upstream takes no cancellation token here:
        // Schedules Direct counts the request even when the client that caused
        // it has gone, so its answer must not go with that client.
        let settled = tokio::spawn(tracing::Instrument::in_current_span(async move {
            let _download = download;
            let opened = Self::open_schedules_direct_image(&*images, &requests, key, &url).await;
            drop(turn);
            Self::settle_remote_image(&requests, key, &url, &folder, opened).await
        }));
        settled
            .await
            .unwrap_or_else(|error| Err(ServiceError::backend(error.to_string())))
    }

    /// Stores what a download of `url` opened in `folder`, or remembers why
    /// there is nothing to store. Returns as
    /// [`remote_image_file`](Self::remote_image_file) does.
    async fn settle_remote_image(
        requests: &RemoteImageRequests,
        key: Uuid,
        url: &str,
        folder: &std::path::Path,
        opened: Result<crate::image_download::RemoteImage, ImageFetchError>,
    ) -> Result<Option<String>, ServiceError> {
        let stored = match opened {
            Ok(image) => Self::store_remote_image(image, folder).await,
            Err(err) => Err(err),
        };
        let err = match stored {
            Ok(file) => return Ok(Some(file)),
            Err(err) => err,
        };
        if err.is_answer() {
            requests.negative.insert(key);
        } else {
            requests.failed.insert(key);
        }
        match err {
            ImageFetchError::Withdrawn => Err(withdrawn_image()),
            ImageFetchError::Storage(err) => Err(ServiceError::backend(format!(
                "could not cache a remote image in {}: {err}",
                folder.display()
            ))),
            ImageFetchError::TooLarge => {
                tracing::warn!(
                    source = %ferrofin_util::source_url::redact_url(url),
                    "remote image is over image_download_max_mb; not cached"
                );
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Opens the Schedules Direct image at `url` and tells `images` how that
    /// went, as `SchedulesDirect.ConvertImageToLocal` and
    /// `GuideManager.PreCacheImages` do (jellyfin/jellyfin#18048, merged after
    /// v12.4).
    async fn open_schedules_direct_image(
        images: &dyn SchedulesDirectImages,
        requests: &RemoteImageRequests,
        key: Uuid,
        url: &str,
    ) -> Result<crate::image_download::RemoteImage, ImageFetchError> {
        let (error, refusal) = match crate::image_download::open_image_once(url).await {
            Ok(image) => {
                images.report_image_download_success(url);
                return Ok(image);
            }
            Err(failure) => failure,
        };
        let Some(refusal) = refusal else {
            return Err(error);
        };
        // Whatever the status: ten refusals in a row stop the day's images.
        if refusal.status.is_some() {
            requests.negative.insert(key);
        }
        match images.report_image_download_failure(url, refusal.status, &refusal.body) {
            ImageDownloadFailureAction::RemoveImage => Err(ImageFetchError::Withdrawn),
            ImageDownloadFailureAction::None => Err(error),
        }
    }

    /// Streams `image` into `folder` and returns the file's path. Nothing is
    /// created until the response has shown it is an image, and the file gets
    /// its name only when it is whole, so a reader never sees half of one and
    /// [`cached_file`] never finds a refused one.
    async fn store_remote_image(
        image: crate::image_download::RemoteImage,
        folder: &std::path::Path,
    ) -> Result<String, ImageFetchError> {
        let ext = mime_types::to_extension(image.content_type()).unwrap_or(".jpg");
        let file = folder.join(format!("image{ext}"));
        let partial = PartialFile(folder.join(format!(".{}.partial", Uuid::new_v4().simple())));
        tokio::fs::create_dir_all(folder)
            .await
            .map_err(ImageFetchError::Storage)?;
        let mut output = tokio::fs::File::create(&partial.0)
            .await
            .map_err(ImageFetchError::Storage)?;
        image.write_to(&mut output).await?;
        drop(output);
        tokio::fs::rename(&partial.0, &file)
            .await
            .map_err(ImageFetchError::Storage)?;
        Ok(file.to_string_lossy().into_owned())
    }
}

#[async_trait]
impl ProviderManager for LocalProviderManager {
    async fn queue_refresh(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
        priority: RefreshPriority,
    ) -> Result<(), ServiceError> {
        // `ProviderManager.QueueRefresh`: an empty id is rejected; otherwise the
        // request joins a priority queue drained by one worker, started by
        // whichever request finds none running. That first requester's culture
        // is the one the worker (and so every queued refresh) runs under.
        if item_id.is_nil() {
            return Err(ServiceError::invalid_input("Guid can't be empty"));
        }
        let start_worker = {
            let mut queue = self
                .refresh_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.push(item_id, options.clone(), priority);
            !std::mem::replace(&mut queue.processing, true)
        };
        if start_worker {
            let mgr = self.clone();
            let handle = tokio::spawn(ferrofin_util::current_culture::scope(
                ferrofin_util::current_culture::capture(),
                async move { mgr.drain_refresh_queue().await },
            ));
            drop(handle);
        }
        Ok(())
    }

    async fn refresh_full_item(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
    ) -> Result<(), ServiceError> {
        // Boxed: the refresh future holds the whole fetch-merge-save state
        // (`clippy::large_futures`). Its provider failures name the item. The
        // Identify's and the queue's entry: the item is the one an Identify's
        // result was chosen for.
        Box::pin(crate::rate_limit::for_item(
            item_id,
            self.refresh_item(item_id, options, true, None),
        ))
        .await
        .map(|_| ())
    }

    async fn refresh_single_item(
        &self,
        item_id: Uuid,
        options: &MetadataRefreshOptions,
    ) -> Result<ItemUpdateType, ServiceError> {
        // `ProviderManager.RefreshSingleItem`: the item's own metadata service
        // runs and reports what changed. Ferrofin's refresh never recurses
        // into children, so this is the full refresh with its verdict kept,
        // as a child's (`RefreshAllMetadata`'s `item.RefreshMetadata`): an
        // Identify's result in `options` is its series'.
        Box::pin(crate::rate_limit::for_item(
            item_id,
            self.refresh_item(item_id, options, false, None),
        ))
        .await
    }

    async fn lock_item_metadata(&self, item_id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        self.item_metadata_locks
            .get(&item_id.to_string())
            .lock_owned()
            .await
    }

    async fn lock_item_refresh(&self, item_id: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
        self.item_refresh_locks
            .get(&item_id.to_string())
            .lock_owned()
            .await
    }

    async fn is_processing_refresh_queue(&self) -> bool {
        self.refresh_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .processing
    }

    async fn save_image_from_url(
        &self,
        item_id: Uuid,
        url: &str,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        // Nothing to write into: fail before spending a request, and name the
        // op the way every other unwired write does.
        if self.image_store.is_none() {
            return Err(Self::unwired("save_image_from_url"));
        }
        // `_imageSaveLock`, shared with the requests that cache a remote image.
        let download = self.remote_image_requests.downloads.get(
            &ferrofin_common::extensions::get_md5(url)
                .simple()
                .to_string(),
        );
        let _download = download.lock().await;
        // `if (!contentType.StartsWith("image/")) throw` — C#
        // `ProviderManager.SaveImage`. Without this ANY URL becomes artwork:
        // pointing the endpoint at a JSON endpoint stored the document as the
        // item's image and served it back as `image/jpeg`.
        let (bytes, mime) = crate::image_download::download_image(url)
            .await
            .map_err(|err| match err {
                ImageFetchError::NotAnImage(reason) => ServiceError::backend(reason),
                ImageFetchError::TooLarge => {
                    ServiceError::backend("remote image is over the image_download_max_mb limit")
                }
                ImageFetchError::Refused => ServiceError::backend(format!(
                    "remote image {} is at a private address, which image downloads may not \
                     reach unless image_private_http_allow lists it",
                    ferrofin_util::source_url::redact_url(url)
                )),
                _ => ServiceError::backend(format!(
                    "could not download remote image {}",
                    ferrofin_util::source_url::redact_url(url)
                )),
            })?;
        // Reuse the local write+persist path. The mime is the RESOLVED one, so
        // `save_image` picks the right extension and the image handler serves
        // the right `Content-Type` — the URL suffix is not consulted.
        self.save_image(item_id, &bytes, &mime, image_type, image_index)
            .await
    }

    async fn cached_remote_image(&self, path: &str) -> Result<String, ServiceError> {
        let Some(root) = &self.remote_image_cache else {
            return Err(Self::unwired("cached_remote_image"));
        };
        let root = root.resolve();
        for url in path.split('|') {
            // Upstream moves on to the next URL only on a 404 or 403 and
            // throws on anything else; any failed URL moves on here.
            if let Some(file) = self.remote_image_file(&root, url).await? {
                return Ok(file);
            }
        }
        Err(ServiceError::backend(
            "no URL of the remote image could be downloaded as an image",
        ))
    }

    async fn save_image(
        &self,
        item_id: Uuid,
        content: &[u8],
        mime_type: &str,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        // `ImageSaver.SaveImage` counts `GetImages(Chapter)` for a save without
        // an index, which throws before anything is written: a chapter's image
        // is its chapter's, never one of the item's.
        if image_type == ImageType::Chapter && image_index.is_none() {
            return Err(ServiceError::invalid_input(
                "No image info for chapter images",
            ));
        }
        let store = self
            .image_store
            .as_ref()
            .ok_or_else(|| Self::unwired("save_image"))?;
        // Held to the save, so a refresh of the item saves its own images
        // before this one or keeps it (`persist_acquired_images`).
        let metadata = self.lock_item_metadata(item_id).await;
        let current = if let Some(items) = &self.items {
            items.get_image_infos(item_id).await?
        } else {
            Vec::new()
        };
        let multiple = image_type == ImageType::Backdrop;
        let index = if multiple {
            image_index
                .and_then(|index| usize::try_from(index).ok())
                .unwrap_or_else(|| {
                    current
                        .iter()
                        .filter(|old| old.image_type == image_type)
                        .count()
                })
        } else {
            0
        };
        let write_index = image_upload_file_index(image_type, index, &current)?;
        // The item names its file (`poster` or `folder`) and the saver reads it.
        let row = match &self.items {
            Some(items) => items.retrieve_item(item_id).await?,
            None => None,
        };
        let kind = row.as_ref().map_or("", short_kind);
        let mut image = self
            .write_image_file(item_id, kind, content, mime_type, image_type, write_index)
            .await?;
        let mut cleanup = None;
        if let (Some(saver), Some(row)) = (&self.image_saver, &row) {
            let saved = saver.save(row, image, index, &current).await?;
            image = saved.image;
            cleanup = saved.cleanup;
        }
        if multiple && self.items.is_some() {
            store
                .set_item_image_at_index(item_id, &image, index)
                .await?;
        } else {
            store.set_item_image(item_id, &image).await?;
        }
        // `ImageSaver.SaveImage` has already set the new path when it deletes
        // the previous file, and a deletion failure escapes before the
        // controller's repository save: the new image stays persisted, the
        // caller sees the error, and the item is not re-saved.
        let backdrop = self.remove_replaced_internal_file(item_id, &current, index, &image);
        if let Some(error) = cleanup {
            return Err(error);
        }
        backdrop?;
        drop(metadata);
        self.update_to_repository(item_id, ItemUpdateType::ImageUpdate)
            .await
    }

    async fn delete_image(
        &self,
        item_id: Uuid,
        image_type: ImageType,
        image_index: Option<i32>,
    ) -> Result<(), ServiceError> {
        let (Some(store), Some(items)) = (&self.image_store, &self.items) else {
            return Err(Self::unwired("delete_image"));
        };
        let index = image_index.unwrap_or(0);
        // `BaseItem.DeleteImageAsync` over `GetImageInfo(type, index)`: a missing
        // slot is "nothing to do" (no saver, no repository save, no update
        // notification), and the file goes before the image, so one that
        // cannot be deleted fails the delete with the image kept.
        if image_type == ImageType::Chapter {
            // A chapter's image is the file its chapter names. `RemoveImage`
            // then matches nothing, so the chapter keeps naming the file until
            // `RefreshChapterImages` extracts it again or clears it.
            let Some(chapters) = &self.chapters else {
                return Err(Self::unwired("delete_image"));
            };
            let Some(path) = chapters
                .get_chapter(item_id, index)
                .await?
                .and_then(|chapter| chapter.image_path)
                .filter(|path| !path.is_empty())
            else {
                return Ok(());
            };
            if ItemImageInfo::is_local_path(&path) && !path.trim().is_empty() {
                delete_image_file(&path)?;
            }
        } else {
            let served = items.get_image_infos_to_serve(item_id).await?;
            let Some(image) = usize::try_from(index).ok().and_then(|slot| {
                served
                    .images
                    .iter()
                    .filter(|image| image.image_type == image_type)
                    .nth(slot)
            }) else {
                return Ok(());
            };
            let path = image.path.as_str();
            // `info.IsLocalFile`: a remote row has no file.
            let has_file = ItemImageInfo::is_local_path(path)
                && !path.trim().is_empty()
                && !is_shared_album_artwork(path);
            if has_file && served.live_tv && !self.in_metadata_directory(path).await {
                tracing::warn!(
                    item_id = %item_id,
                    // A source's value: a URL other than http keeps only its
                    // scheme and host (LOGGING.md §5).
                    path = %ferrofin_util::source_url::redact_url(path),
                    "left the file of a Live TV image row outside the metadata directory"
                );
            } else if has_file {
                delete_image_file(path)?;
            }
            // `RemoveImage(info)`: the image read above, wherever it sits now.
            store.delete_item_image(item_id, image_type, path).await?;
        }
        self.update_to_repository(item_id, ItemUpdateType::ImageUpdate)
            .await
    }

    async fn get_available_remote_images(
        &self,
        item_id: Uuid,
        query: &RemoteImageQuery,
    ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
        let Some(items) = &self.items else {
            return Ok(Vec::new());
        };
        let Some(entity) = items.retrieve_item(item_id).await? else {
            return Ok(Vec::new());
        };
        let ids = self.stored_provider_ids(item_id).await;
        self.available_images_for(&entity, &ids, query).await
    }

    async fn get_remote_image_provider_info(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ImageProviderInfo>, ServiceError> {
        let Some(items) = &self.items else {
            return Ok(Vec::new());
        };
        let Some(entity) = items.retrieve_item(item_id).await? else {
            return Ok(Vec::new());
        };
        // `GetRemoteImageProviderInfo`: each provider's name + the image types
        // its `GetSupportedImages(item)` reports.
        Ok(self
            .ordered_image_sources(&entity, true)
            .await
            .into_iter()
            .map(|source| ImageProviderInfo {
                name: Some(source.name().to_owned()),
                supported_images: source.supported_images(short_kind(&entity)).to_vec(),
            })
            .collect())
    }

    async fn save_metadata(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        // ProviderManager.SaveMetadataAsync logs saver failures; metadata has
        // already been committed and an unwritable sidecar must not undo it.
        // "Modify again, so saved value is after write time of externally
        // saved metadata" (`LibraryManager.UpdateItemsAsync`): the XML
        // reader's change monitor has no tolerance, so the server's own write
        // must not read as a change.
        if self.run_savers(item_id, update_type).await
            && let Some(store) = &self.image_store
            && let Err(error) = store.touch_item_updated(item_id).await
        {
            tracing::warn!(%item_id, %error, "could not stamp the item's save time after writing its local XML metadata");
        }
        Ok(())
    }

    async fn container_file_stale(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        match &self.container_xml {
            Some(saver) => saver.is_stale(item).await,
            None => Ok(false),
        }
    }

    async fn update_to_repository(
        &self,
        item_id: Uuid,
        update_type: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        // `LibraryManager.UpdateItemsAsync` runs the savers, then the save
        // re-stamps `DateLastSaved` "after write time of externally saved
        // metadata" and `ItemUpdated` fires, once.
        self.run_savers(item_id, update_type).await;
        if let Some(store) = &self.image_store {
            store.touch_item_updated(item_id).await?;
            self.update_images(item_id, update_type).await?;
            // A video's save gives its local versions its images and
            // metadata (`Video.UpdateToRepositoryAsync`, `Video.cs:704-726`).
            store
                .copy_metadata_to_owned_videos(&[item_id], true, false)
                .await?;
        }
        Ok(())
    }

    async fn update_outdated_images(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        self.update_images(item_id, ItemUpdateType::None).await
    }

    async fn get_external_id_infos(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<ExternalIdInfo>, ServiceError> {
        // C# filters every registered `IExternalId` by `Supports(item)`, so the
        // Identify dialog offers only the id fields that apply to the item's
        // type. That needs the item; without a store (or the type table) fall
        // back to the descriptors supplied at construction.
        let mut infos = Vec::new();
        if let (Some(items), false) = (self.items.as_ref(), self.kind_by_type_name.is_empty())
            && let Some(item) = items.retrieve_item(item_id).await?
            && let Some(kind) = self.kind_by_type_name.get(item.type_.as_str())
        {
            infos = crate::external_ids::external_id_infos(*kind);
        }
        // Supplied descriptors are *extra* providers (a host registering its
        // own), so skip any that the kind-filtered set already advertises.
        let extras: Vec<ExternalIdInfo> = self
            .external_id_infos
            .iter()
            .filter(|extra| {
                !infos
                    .iter()
                    .any(|known| known.key == extra.key && known.type_ == extra.type_)
            })
            .cloned()
            .collect();
        infos.extend(extras);
        Ok(infos)
    }

    async fn remote_search(
        &self,
        request: &RemoteSearchRequest,
    ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
        // Port of `ProviderManager.GetRemoteSearchResults` (v12.4
        // `MediaBrowser.Providers/Manager/ProviderManager.cs:920-1020`).
        //
        // The reference item decides the gate: `ItemId` set → the real row and
        // ITS library's `LibraryOptions` (its "Metadata downloaders"
        // checkboxes decide which fetchers may run, and its `IsLocked` flag or
        // its `ExtraType` can shut them all out); `ItemId` empty → the C#
        // builds a dummy `new TItemType()` under a fresh `new
        // LibraryOptions()`, where every type entry is absent and therefore
        // every fetcher enabled, so an unattached search stays unfiltered.
        // `typeOptions` is keyed on `item.GetType().Name`, i.e. the REFERENCE
        // item's type — which for the dummy is the searched-for kind, whose
        // `BaseItemKind` name is the same PascalCase string the checkbox list
        // stores.
        let reference = match (&self.items, request.item_id) {
            (Some(items), id) if !id.is_nil() => items.retrieve_item(id).await?,
            _ => None,
        };
        let library = match &reference {
            Some(entity) => self.library_options_for(entity).await,
            None => None,
        };
        let kind = match &reference {
            Some(entity) => short_kind(entity).to_owned(),
            None => format!("{:?}", request.item_kind),
        };
        // `CanRefreshMetadata` (`ProviderManager.cs:571`): `includeDisabled`
        // short-circuits to true before the locked, extra and fetcher tests; a
        // LOCKED reference item drops every non-local provider outright, and
        // so does an extra (`ExtraType` set, `:602-605`), which has no identity
        // of its own online — every search provider is a remote one.
        let locked = reference.as_ref().is_some_and(|e| e.is_locked);
        let extra = reference.as_ref().is_some_and(|e| e.extra_type.is_some());
        let global = self.global_metadata_options_for(&kind);
        let channel = reference.as_ref().and_then(channel_gate);
        let can_refresh = |name: &str| {
            request.include_disabled_providers
                || (!locked
                    && !extra
                    && channel.unwrap_or_else(|| {
                        metadata_fetcher_enabled(library.as_ref(), global.as_ref(), &kind, name)
                    }))
        };

        // Select the providers that serve this item kind, drop the ones the
        // library's "Metadata downloaders" list unticked, then (if a provider
        // name was supplied) narrow to that provider — the C#
        // `GetMetadataProvidersInternal(...).OfType<IRemoteSearchProvider>()`
        // filter chain. With no fetcher registered this set is empty and the
        // loop below yields `[]`, exactly as Jellyfin returns when nothing
        // matches.
        let name_filter = request.search_provider_name.as_deref();
        let mut providers: Vec<_> = self
            .remote_search_providers
            .iter()
            .filter(|p| {
                p.supports(request.item_kind)
                    && (request.by_administrator || !p.administrators_only())
                    && name_filter.is_none_or(|n| p.name().eq_ignore_ascii_case(n))
                    && can_refresh(p.name())
            })
            .collect();
        // `.OrderBy(GetConfiguredOrder(metadataFetcherOrder, i.Name))` then
        // `.ThenBy(GetDefaultOrder)` (`GetOrCreateOrderedProviders`,
        // `ProviderManager.cs:529-539`), where
        //   metadataFetcherOrder = typeOptions?.MetadataFetcherOrder
        //                          ?? globalMetadataOptions.MetadataFetcherOrder  (:525)
        // Both halves matter and both used to be missing here. The `??` fires
        // on a MISSING library `TypeOptions` entry only, which is why
        // `metadata_fetcher_order` returns an Option: a saved-but-empty order
        // list means "this library ranks nothing" and must not re-inherit the
        // server-wide one. `GetConfiguredOrder` gives an unranked provider
        // `int.MaxValue` (:627), so it sorts after every ranked one, and the
        // `GetDefaultOrder` tie-break is the provider's own `IHasOrder.Order`
        // (50 when it declares none, :638) — NOT registration order, which is
        // what the bare stable sort used to substitute for it. Ties on both
        // keys still keep registration order: `sort_by_key` is stable, as
        // LINQ's `OrderBy`/`ThenBy` are.
        let order = crate::library_options::metadata_fetcher_order(library.as_ref(), &kind)
            .unwrap_or_else(|| {
                global
                    .as_ref()
                    .map_or_default(|o| o.metadata_fetcher_order.clone())
            });
        providers.sort_by_key(|p| {
            let ranked = crate::library_options::configured_order(&order, p.name());
            (ranked, p.default_order())
        });

        // `searchInfo.SearchInfo.MetadataLanguage`/`MetadataCountryCode` default
        // from the SERVER configuration when blank (`ProviderManager.cs:969-977`)
        // — the library's own preference is deliberately not consulted here.
        let mut request = request.clone();
        if request
            .search_info
            .metadata_language
            .as_deref()
            .is_none_or(|l| l.trim().is_empty())
        {
            request.search_info.metadata_language = Some(self.server_language());
        }
        if request
            .search_info
            .metadata_country_code
            .as_deref()
            .is_none_or(|c| c.trim().is_empty())
        {
            request.search_info.metadata_country_code = Some(self.server_country());
        }

        // Upstream awaits each provider in turn (v12.4 `ProviderManager.cs:981`),
        // but no search reads another's results: they run together here and
        // merge in provider order, which gives the same list.
        let fetched = futures_util::future::join_all(
            providers
                .iter()
                .map(|provider| provider.get_search_results(&request)),
        )
        .await;
        let mut result_list: Vec<RemoteSearchResult> = Vec::new();

        for (provider, results) in providers.into_iter().zip(fetched) {
            let results = match results {
                Ok(results) => results,
                Err(error) => {
                    // C#: `_logger.LogError(ex, "Provider {ProviderName} failed
                    // to retrieve search results", provider.Name)` — the search
                    // still returns what the other providers found, but a
                    // rate-limited or broken fetcher must not look like "no such
                    // album" in the Identify dialog.
                    tracing::error!(
                        provider = provider.name(),
                        %error,
                        "provider failed to retrieve search results"
                    );
                    continue;
                }
            };

            for mut result in results {
                result.search_provider_name = Some(provider.name().to_owned());
                Self::merge_search_result(&mut result_list, result);
            }
        }

        Ok(result_list)
    }

    async fn get_all_metadata_plugins(&self) -> Result<Vec<MetadataPluginSummary>, ServiceError> {
        Ok(crate::library_options::all_metadata_plugins())
    }

    async fn get_library_options_info(
        &self,
        item_types: &[String],
        is_new_library: bool,
    ) -> Result<ferrofin_model::configuration::LibraryOptionsResultDto, ServiceError> {
        // The server-wide `MetadataOptions` order the fetchers a new library
        // is shown (`GetPluginSummary` reads them, v12.4 `ProviderManager.cs:672`).
        let global = self
            .metadata_options
            .as_ref()
            .map_or_default(|options| options());
        // A disabled plugin's fetcher is none a library can pick.
        let mut dynamic_fetchers = self.dynamic_fetchers.clone();
        for provider in &self.dynamic_providers {
            if provider.library_gated() && !provider.is_enabled().await {
                dynamic_fetchers.retain(|plugin| plugin.name != provider.name());
            }
        }
        Ok(crate::library_options::library_options_info(
            item_types,
            is_new_library,
            &dynamic_fetchers,
            &global,
        ))
    }

    async fn get_metadata_options(&self, item_id: Uuid) -> Result<MetadataOptions, ServiceError> {
        // `ProviderManager.GetMetadataOptions(BaseItem item)` (v12.4 `:785-786`):
        // `GetMetadataOptionsForType(item.GetType().Name) ?? new MetadataOptions()`
        // — the server-wide entry for the item's own type, and a default
        // (all-empty) one when the configuration names none. An unresolvable
        // id has no type, so it takes the same default.
        let kind = match (&self.items, item_id) {
            (Some(items), id) if !id.is_nil() => items
                .retrieve_item(id)
                .await?
                .map(|e| short_kind(&e).to_owned()),
            _ => None,
        };
        Ok(kind
            .and_then(|k| self.global_metadata_options_for(&k))
            .unwrap_or_default())
    }

    async fn get_refresh_queue(&self) -> Result<Vec<Uuid>, ServiceError> {
        // `GetRefreshQueue`: the ids waiting, not the one being refreshed.
        let queue = self
            .refresh_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(queue
            .items
            .values()
            .map(|(id, _)| *id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect())
    }

    async fn tmdb_image_configuration(
        &self,
    ) -> Result<Option<ferrofin_model::dto::ConfigImageTypes>, ServiceError> {
        match &self.tmdb {
            Some(tmdb) => tmdb.client_image_configuration().await,
            None => Err(ServiceError::backend(
                "this provider manager has no TheMovieDb client",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use super::{LocalProviderManager, RemoteSearchProvider, parse_ymd, wants_fetch};

    // An earlier build's shared album cover, told by its layout under any
    // metadata root: `…/album-covers/{album}/{file}`, nothing shallower or
    // deeper.
    #[rstest::rstest]
    #[case("/data/metadata/library/album-covers/0A1B/0123abcd.jpg", true)]
    #[case("/moved/elsewhere/album-covers/0A1B/0123abcd.jpg", true)]
    #[case("/data/metadata/library/album-covers/0123abcd.jpg", false)]
    #[case("/data/metadata/library/album-covers/0A1B/x/0123abcd.jpg", false)]
    #[case("/data/metadata/library/0A1B/primary.jpg", false)]
    #[case("/media/Album/folder.jpg", false)]
    fn a_shared_album_cover_is_told_by_its_layout(#[case] path: &str, #[case] shared: bool) {
        assert_eq!(super::is_shared_album_artwork(path), shared);
    }
    use ferrofin_model::entities::MetadataField;
    use ferrofin_traits::persistence::OwnerExtrasRefresh;
    use ferrofin_traits::providers::{MetadataRefreshMode as Mode, MetadataRefreshOptions as Opts};

    use async_trait::async_trait;
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_model::configuration::MetadataOptions;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::ImageType;
    use ferrofin_model::providers::{
        ExternalIdInfo, ImageProviderInfo, ItemLookupInfo, RemoteImageInfo, RemoteImageQuery,
        RemoteSearchResult,
    };
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::options::ItemImageInfo;
    use ferrofin_traits::providers::{
        GeneratedImageProvider, ItemUpdateType, MetadataRefreshMode, MetadataRefreshOptions,
        ProviderManager, RefreshPriority, RemoteSearchRequest,
    };
    use uuid::Uuid;

    use crate::test_localization::EnglishAndFrench;

    /// A synthetic remote-search provider for exercising the merge/dedup port.
    struct FakeProvider {
        name: String,
        kind: BaseItemKind,
        results: Vec<RemoteSearchResult>,
        fail: bool,
    }

    #[async_trait]
    impl RemoteSearchProvider for FakeProvider {
        fn name(&self) -> &str {
            &self.name
        }

        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == self.kind
        }

        async fn get_search_results(
            &self,
            _request: &RemoteSearchRequest,
        ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
            if self.fail {
                return Err(ServiceError::backend("boom"));
            }
            Ok(self.results.clone())
        }
    }

    /// A provider whose only job is to be sortable: it declares an
    /// `IHasOrder`-style order and returns one uniquely-identified result, so
    /// the merged list's order IS the provider order.
    struct OrderedProvider {
        name: String,
        order: i32,
    }

    #[async_trait]
    impl RemoteSearchProvider for OrderedProvider {
        fn name(&self) -> &str {
            &self.name
        }

        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == BaseItemKind::MusicArtist
        }

        fn default_order(&self) -> i32 {
            self.order
        }

        async fn get_search_results(
            &self,
            _request: &RemoteSearchRequest,
        ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
            Ok(vec![result_with(
                &self.name,
                &[("MusicBrainzArtist", &self.name)],
                None,
            )])
        }
    }

    fn result_with(name: &str, ids: &[(&str, &str)], image: Option<&str>) -> RemoteSearchResult {
        let mut map = indexmap::IndexMap::new();
        for (k, v) in ids {
            map.insert((*k).to_owned(), (*v).to_owned());
        }
        RemoteSearchResult {
            name: Some(name.to_owned()),
            provider_ids: Some(map),
            image_url: image.map(str::to_owned),
            ..RemoteSearchResult::default()
        }
    }

    fn request(kind: BaseItemKind) -> RemoteSearchRequest {
        RemoteSearchRequest {
            item_kind: kind,
            ..RemoteSearchRequest::default()
        }
    }

    /// A request for `kind` searching by `name`.
    fn named_request(kind: BaseItemKind, name: &str) -> RemoteSearchRequest {
        RemoteSearchRequest {
            item_kind: kind,
            search_info: ItemLookupInfo {
                name: Some(name.to_owned()),
                ..ItemLookupInfo::default()
            },
            ..RemoteSearchRequest::default()
        }
    }

    /// A request for `kind` carrying `ids` on the item itself.
    fn id_request(kind: BaseItemKind, ids: &[(&str, &str)]) -> RemoteSearchRequest {
        RemoteSearchRequest {
            item_kind: kind,
            search_info: ItemLookupInfo {
                provider_ids: Some(
                    ids.iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                ),
                ..ItemLookupInfo::default()
            },
            ..RemoteSearchRequest::default()
        }
    }

    /// Spawns a mock MusicBrainz server + client over `routes`.
    async fn musicbrainz_over(
        routes: Vec<(&'static str, String)>,
    ) -> (
        crate::mock_http::MockServer,
        Arc<crate::musicbrainz::MusicBrainzClient>,
    ) {
        let server = crate::mock_http::MockServer::start(routes).await;
        let client = Arc::new(crate::musicbrainz::MusicBrainzClient::new(
            &server.base_url,
            "test",
        ));
        (server, client)
    }

    const MB_RELEASE_HIT: &str = r#"{"releases":[{"id":"rel-1","title":"Kind of Blue","date":"1959-08-17","release-group":{"id":"rg-1"},"artist-credit":[{"name":"Miles Davis","artist":{"id":"artist-mbid","name":"Miles Davis"}}]}]}"#;

    #[tokio::test]
    async fn musicbrainz_album_identify_searches_by_title_and_artist_name() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) =
            musicbrainz_over(vec![("/ws/2/release?", MB_RELEASE_HIT.to_owned())]).await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        assert_eq!(provider.name(), "MusicBrainz");
        assert!(provider.supports(BaseItemKind::MusicAlbum));
        assert!(!provider.supports(BaseItemKind::MusicArtist));

        // The album artist comes from the contained songs first
        // (`AlbumInfoExtensions.GetAlbumArtist`).
        let mut request = named_request(BaseItemKind::MusicAlbum, "Kind \"of\" Blue");
        request.album_artists = vec!["Wrong Artist".to_owned()];
        request.song_infos = vec![ferrofin_model::providers::SongInfo {
            album_artists: vec![String::new(), "Miles Davis".to_owned()],
            ..ferrofin_model::providers::SongInfo::default()
        }];
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        let hit = &results[0];
        assert_eq!(hit.name.as_deref(), Some("Kind of Blue"));
        assert_eq!(hit.production_year, Some(1959));
        assert_eq!(
            hit.premiere_date.map(|d| d.to_rfc3339()),
            Some("1959-08-17T00:00:00+00:00".to_owned())
        );
        assert_eq!(hit.search_provider_name.as_deref(), Some("MusicBrainz"));
        let ids = hit.provider_ids.as_ref().expect("ids");
        assert_eq!(ids["MusicBrainzAlbum"], "rel-1");
        assert_eq!(ids["MusicBrainzReleaseGroup"], "rg-1");
        // Artist credits: first is the album artist, each carries its MBID.
        assert_eq!(hit.artists.len(), 1);
        assert_eq!(hit.artists[0].name.as_deref(), Some("Miles Davis"));
        assert_eq!(
            hit.artists[0].provider_ids.as_ref().expect("artist ids")["MusicBrainzArtist"],
            "artist-mbid"
        );
        assert_eq!(
            hit.album_artist.as_deref().and_then(|a| a.name.as_deref()),
            Some("Miles Davis")
        );
    }

    #[tokio::test]
    async fn musicbrainz_album_identify_resolves_a_known_release_id_exactly() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) = musicbrainz_over(vec![(
            "/ws/2/release/c0000000-0000-4000-8000-000000000009",
            r#"{"id":"c0000000-0000-4000-8000-000000000009","title":"Exact","date":"2001","artist-credit":[]}"#.to_owned(),
        )])
        .await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        // The song's `MusicBrainzAlbum` is the fallback for the album's own.
        let mut request = named_request(BaseItemKind::MusicAlbum, "ignored");
        request.song_infos = vec![ferrofin_model::providers::SongInfo {
            base: ItemLookupInfo {
                provider_ids: Some(HashMap::from([(
                    "musicbrainzalbum".to_owned(),
                    "c0000000-0000-4000-8000-000000000009".to_owned(),
                )])),
                ..ItemLookupInfo::default()
            },
            ..ferrofin_model::providers::SongInfo::default()
        }];
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Exact"));
        assert_eq!(results[0].production_year, Some(2001));
        assert!(results[0].artists.is_empty(), "{:?}", results[0].artists);
        assert!(results[0].album_artist.is_none());
        assert_eq!(
            results[0].provider_ids.as_ref().expect("ids")["MusicBrainzAlbum"],
            "c0000000-0000-4000-8000-000000000009"
        );
    }

    #[tokio::test]
    async fn musicbrainz_album_identify_expands_a_release_group() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) = musicbrainz_over(vec![
            (
                "/ws/2/release-group/c0000000-0000-4000-8000-000000000007",
                r#"{"releases":[{"id":"c0000000-0000-4000-8000-00000000000a"},{"id":"c0000000-0000-4000-8000-00000000000b"}]}"#.to_owned(),
            ),
            (
                "/ws/2/release/c0000000-0000-4000-8000-00000000000a",
                r#"{"id":"c0000000-0000-4000-8000-00000000000a","title":"A"}"#.to_owned(),
            ),
            (
                "/ws/2/release/c0000000-0000-4000-8000-00000000000b",
                r#"{"id":"c0000000-0000-4000-8000-00000000000b","title":"B"}"#.to_owned(),
            ),
        ])
        .await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        let results = provider
            .get_search_results(&id_request(
                BaseItemKind::MusicAlbum,
                &[(
                    "MusicBrainzReleaseGroup",
                    "c0000000-0000-4000-8000-000000000007",
                )],
            ))
            .await
            .expect("results");
        assert_eq!(
            results
                .iter()
                .filter_map(|r| r.name.as_deref())
                .collect::<Vec<_>>(),
            ["A", "B"]
        );
    }

    /// `AlbumInfoExtensionsTests.ExampleMbid` / `SongMbid`.
    const EXAMPLE_MBID: &str = "59b5a40b-e2fd-3f18-a218-e8c9aae12ab5";
    const SONG_MBID: &str = "6c301dbd-6ccb-3403-a6c4-6a22240a0297";

    /// A song lookup carrying `ids`.
    fn song_with(ids: &[(&str, &str)]) -> ferrofin_model::providers::SongInfo {
        ferrofin_model::providers::SongInfo {
            base: ItemLookupInfo {
                provider_ids: Some(
                    ids.iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                ),
                ..ItemLookupInfo::default()
            },
            ..ferrofin_model::providers::SongInfo::default()
        }
    }

    #[test]
    fn album_artist_mbid_follows_the_c_sharp_precedence() {
        use super::album_artist_mbid;
        const ARTIST: &str = "c0000000-0000-4000-8000-0000000000a1";
        // Own `MusicBrainzAlbumArtist` wins.
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[("MusicBrainzAlbumArtist", EXAMPLE_MBID)],
        );
        request.artist_provider_ids = Some(HashMap::from([(
            "MusicBrainzArtist".to_owned(),
            ARTIST.to_owned(),
        )]));
        assert_eq!(album_artist_mbid(&request).as_deref(), Some(EXAMPLE_MBID));
        // Then the artist's own id.
        request.search_info.provider_ids = None;
        assert_eq!(album_artist_mbid(&request).as_deref(), Some(ARTIST));
        // Then the first song's album-artist id; blanks are absent.
        request.artist_provider_ids = Some(HashMap::from([(
            "MusicBrainzArtist".to_owned(),
            "  ".to_owned(),
        )]));
        request.song_infos = vec![song_with(&[("MusicBrainzAlbumArtist", SONG_MBID)])];
        assert_eq!(album_artist_mbid(&request).as_deref(), Some(SONG_MBID));
        request.song_infos.clear();
        assert!(album_artist_mbid(&request).is_none());
    }

    /// `AlbumInfoExtensionsTests.GetReleaseId_OnlyReturnsMbids`: another
    /// provider's id under a MusicBrainz key reads as no id.
    #[rstest::rstest]
    #[case(EXAMPLE_MBID, Some(EXAMPLE_MBID))]
    #[case("111239", None)]
    #[case("", None)]
    fn the_release_id_is_only_an_mbid(#[case] id: &str, #[case] expected: Option<&str>) {
        let request = id_request(BaseItemKind::MusicAlbum, &[("MusicBrainzAlbum", id)]);
        assert_eq!(
            super::album_id_or_song_id(&request, "MusicBrainzAlbum").as_deref(),
            expected
        );
    }

    /// `AlbumInfoExtensionsTests.GetReleaseId_ForeignId_FallsBackToSongs`.
    #[test]
    fn a_foreign_release_id_falls_back_to_the_songs() {
        let mut request = id_request(BaseItemKind::MusicAlbum, &[("MusicBrainzAlbum", "111239")]);
        request.song_infos = vec![song_with(&[("MusicBrainzAlbum", SONG_MBID)])];
        assert_eq!(
            super::album_id_or_song_id(&request, "MusicBrainzAlbum").as_deref(),
            Some(SONG_MBID)
        );
    }

    /// `AlbumInfoExtensionsTests.GetMusicBrainzArtistId_ForeignId_FallsBackToArtistIds`.
    #[test]
    fn a_foreign_album_artist_id_falls_back_to_the_artist_ids() {
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[("MusicBrainzAlbumArtist", "111239")],
        );
        request.artist_provider_ids = Some(HashMap::from([(
            "MusicBrainzArtist".to_owned(),
            EXAMPLE_MBID.to_owned(),
        )]));
        assert_eq!(
            super::album_artist_mbid(&request).as_deref(),
            Some(EXAMPLE_MBID)
        );
    }

    /// `AlbumInfoExtensionsTests.GetMusicBrainzArtistId_ArtistInfo_OnlyReturnsMbids`.
    #[rstest::rstest]
    #[case(EXAMPLE_MBID, Some(EXAMPLE_MBID))]
    #[case("111239", None)]
    fn the_artist_id_is_only_an_mbid(#[case] id: &str, #[case] expected: Option<&str>) {
        let request = id_request(BaseItemKind::MusicArtist, &[("MusicBrainzArtist", id)]);
        assert_eq!(super::artist_mbid(&request).as_deref(), expected);
    }

    /// `GetMusicBrainzArtistId(ArtistInfo)`: a foreign artist id falls back
    /// to the first song's `MusicBrainzAlbumArtist`.
    #[test]
    fn a_foreign_artist_id_falls_back_to_the_songs() {
        let mut request = id_request(
            BaseItemKind::MusicArtist,
            &[("MusicBrainzArtist", "111239")],
        );
        request.song_infos = vec![song_with(&[("MusicBrainzAlbumArtist", SONG_MBID)])];
        assert_eq!(super::artist_mbid(&request).as_deref(), Some(SONG_MBID));
    }

    /// A mock MusicBrainz that answers `routes` and 404 to anything else, the
    /// way it answers an id it merged away or deleted.
    async fn musicbrainz_404_over(
        routes: Vec<(&'static str, &'static str)>,
    ) -> (
        crate::mock_http::MockServer,
        Arc<crate::musicbrainz::MusicBrainzClient>,
    ) {
        let server = crate::mock_http::MockServer::start_typed(
            routes
                .into_iter()
                .map(|(path, body)| (path, "application/json", body.as_bytes().to_vec()))
                .collect(),
        )
        .await;
        let client = Arc::new(crate::musicbrainz::MusicBrainzClient::new(
            &server.base_url,
            "test",
        ));
        (server, client)
    }

    /// The names of `results`, in order.
    fn result_names(results: &[RemoteSearchResult]) -> Vec<&str> {
        results.iter().filter_map(|r| r.name.as_deref()).collect()
    }

    /// `LookupReleaseOrNullAsync` (gl-499): a release id MusicBrainz no
    /// longer knows falls through to the release group.
    #[tokio::test]
    async fn musicbrainz_album_identify_falls_through_an_unknown_release_to_its_group() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) = musicbrainz_404_over(vec![
            (
                "/ws/2/release-group/c0000000-0000-4000-8000-000000000007",
                r#"{"releases":[{"id":"c0000000-0000-4000-8000-00000000000a"}]}"#,
            ),
            (
                "/ws/2/release/c0000000-0000-4000-8000-00000000000a",
                r#"{"id":"c0000000-0000-4000-8000-00000000000a","title":"From the group"}"#,
            ),
        ])
        .await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        let results = provider
            .get_search_results(&id_request(
                BaseItemKind::MusicAlbum,
                &[
                    ("MusicBrainzAlbum", "c0000000-0000-4000-8000-000000000404"),
                    (
                        "MusicBrainzReleaseGroup",
                        "c0000000-0000-4000-8000-000000000007",
                    ),
                ],
            ))
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["From the group"]);
    }

    /// `LookupReleaseGroupOrNullAsync` (gl-499): with neither id known to
    /// MusicBrainz, the name/artist search still runs.
    #[tokio::test]
    async fn musicbrainz_album_identify_falls_through_unknown_ids_to_the_name_search() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) = musicbrainz_404_over(vec![("/ws/2/release?", MB_RELEASE_HIT)]).await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[
                ("MusicBrainzAlbum", "c0000000-0000-4000-8000-000000000404"),
                (
                    "MusicBrainzReleaseGroup",
                    "c0000000-0000-4000-8000-000000000405",
                ),
            ],
        );
        request.search_info.name = Some("Kind of Blue".to_owned());
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["Kind of Blue"]);
    }

    /// `AlbumInfoExtensions.MusicBrainzId` + `ParseMusicBrainzId` (gl-499): a
    /// malformed release id is no id, and a malformed album-artist id is no
    /// `arid:` term — the search goes by the artist's name instead.
    #[tokio::test]
    async fn musicbrainz_album_identify_ignores_malformed_ids() {
        use super::MusicBrainzAlbumSearchProvider;
        let (server, mb) =
            musicbrainz_over(vec![("/ws/2/release?", MB_RELEASE_HIT.to_owned())]).await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[
                ("MusicBrainzAlbum", "111239"),
                ("MusicBrainzAlbumArtist", "111239"),
            ],
        );
        request.search_info.name = Some("Kind of Blue".to_owned());
        request.album_artists = vec!["Miles Davis".to_owned()];
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["Kind of Blue"]);
        assert_eq!(
            server.query_values("/ws/2/release", "query"),
            [r#""Kind of Blue" AND artist:"Miles Davis""#]
        );
    }

    /// `GetSearchResults`: a valid album-artist MBID narrows the name search
    /// by `arid:`.
    #[tokio::test]
    async fn musicbrainz_album_identify_narrows_by_a_valid_album_artist_mbid() {
        use super::MusicBrainzAlbumSearchProvider;
        let (server, mb) =
            musicbrainz_over(vec![("/ws/2/release?", MB_RELEASE_HIT.to_owned())]).await;
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[("MusicBrainzAlbumArtist", EXAMPLE_MBID)],
        );
        request.search_info.name = Some("Kind of Blue".to_owned());
        let results = MusicBrainzAlbumSearchProvider::new(mb)
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["Kind of Blue"]);
        assert_eq!(
            server.query_values("/ws/2/release", "query"),
            [format!(r#""Kind of Blue" AND arid:{EXAMPLE_MBID}"#)]
        );
    }

    /// `GetSearchResults` returns a release group's releases whenever the
    /// group exists, so a group with none ends the search empty.
    #[tokio::test]
    async fn musicbrainz_album_identify_stops_at_an_existing_empty_group() {
        use super::MusicBrainzAlbumSearchProvider;
        let (server, mb) = musicbrainz_over(vec![
            ("/ws/2/release-group/", r#"{"releases":[]}"#.to_owned()),
            ("/ws/2/release?", MB_RELEASE_HIT.to_owned()),
        ])
        .await;
        let provider = MusicBrainzAlbumSearchProvider::new(mb);
        let mut request = id_request(
            BaseItemKind::MusicAlbum,
            &[(
                "MusicBrainzReleaseGroup",
                "c0000000-0000-4000-8000-000000000007",
            )],
        );
        request.search_info.name = Some("Kind of Blue".to_owned());
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert!(results.is_empty(), "{results:?}");
        let searches = server.query_values("/ws/2/release", "query");
        assert!(searches.is_empty(), "{searches:?}");
    }

    /// `GetReleaseGroupResultAsync`: a release in the group that answers 404
    /// is skipped and the walk goes on.
    #[tokio::test]
    async fn musicbrainz_album_identify_skips_a_group_release_that_is_gone() {
        use super::MusicBrainzAlbumSearchProvider;
        let (_server, mb) = musicbrainz_404_over(vec![
            (
                "/ws/2/release-group/c0000000-0000-4000-8000-000000000007",
                r#"{"releases":[{"id":"c0000000-0000-4000-8000-00000000000a"},{"id":"c0000000-0000-4000-8000-000000000404"},{"id":"c0000000-0000-4000-8000-00000000000b"}]}"#,
            ),
            (
                "/ws/2/release/c0000000-0000-4000-8000-00000000000a",
                r#"{"id":"c0000000-0000-4000-8000-00000000000a","title":"A"}"#,
            ),
            (
                "/ws/2/release/c0000000-0000-4000-8000-00000000000b",
                r#"{"id":"c0000000-0000-4000-8000-00000000000b","title":"B"}"#,
            ),
        ])
        .await;
        let results = MusicBrainzAlbumSearchProvider::new(mb)
            .get_search_results(&id_request(
                BaseItemKind::MusicAlbum,
                &[(
                    "MusicBrainzReleaseGroup",
                    "c0000000-0000-4000-8000-000000000007",
                )],
            ))
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["A", "B"]);
    }

    /// A group release whose lookup fails other than with a 404 ends the
    /// walk with the releases before it: upstream's exception stops the
    /// enumeration, and `GetRemoteSearchResults` keeps what it added.
    #[tokio::test]
    async fn musicbrainz_album_identify_keeps_the_group_releases_before_a_failed_one() {
        use super::MusicBrainzAlbumSearchProvider;
        use crate::mock_http::MockServer;
        let json = "Content-Type: application/json\r\n";
        let server = MockServer::start_raw(vec![
            MockServer::raw_ok(
                json,
                br#"{"releases":[{"id":"c0000000-0000-4000-8000-00000000000a"},{"id":"c0000000-0000-4000-8000-00000000000b"},{"id":"c0000000-0000-4000-8000-00000000000c"}]}"#,
            ),
            MockServer::raw_ok(
                json,
                br#"{"id":"c0000000-0000-4000-8000-00000000000a","title":"A"}"#,
            ),
            MockServer::raw_status("400 Bad Request"),
        ])
        .await;
        let mb = Arc::new(crate::musicbrainz::MusicBrainzClient::new(
            &server.base_url,
            "test",
        ));
        let results = MusicBrainzAlbumSearchProvider::new(mb)
            .get_search_results(&id_request(
                BaseItemKind::MusicAlbum,
                &[(
                    "MusicBrainzReleaseGroup",
                    "c0000000-0000-4000-8000-000000000007",
                )],
            ))
            .await
            .expect("results");
        assert_eq!(result_names(&results), ["A"]);
        assert_eq!(server.requests(), 3);
    }

    /// `LookupArtistOrNullAsync` (gl-499): an artist id MusicBrainz no
    /// longer knows falls through to the name search.
    #[tokio::test]
    async fn musicbrainz_artist_identify_falls_through_an_unknown_id_to_the_name_search() {
        use super::MusicBrainzArtistSearchProvider;
        let (_server, mb) = musicbrainz_404_over(vec![(
            "/ws/2/artist?",
            r#"{"artists":[{"id":"c0000000-0000-4000-8000-00000000000c","name":"Miles Davis"}]}"#,
        )])
        .await;
        let provider = MusicBrainzArtistSearchProvider::new(mb);
        for id in ["c0000000-0000-4000-8000-000000000406", "not-an-mbid"] {
            let mut request = id_request(BaseItemKind::MusicArtist, &[("MusicBrainzArtist", id)]);
            request.search_info.name = Some("Miles Davis".to_owned());
            let results = provider
                .get_search_results(&request)
                .await
                .expect("results");
            assert_eq!(result_names(&results), ["Miles Davis"], "id {id}");
        }
    }

    /// `NotFoundAsNullAsync` maps only a lookup's 404 to null: any other
    /// failed lookup, and a failed name search (`Find*WithRetryAsync`), fails
    /// the provider (its `HttpError`) and asks nothing more, not even the
    /// `artistaccent:` retry. A `Tmdb` key leaves no MBID, so the name
    /// search is the first request.
    #[rstest::rstest]
    #[case(BaseItemKind::MusicAlbum, "MusicBrainzAlbum")]
    #[case(BaseItemKind::MusicAlbum, "MusicBrainzReleaseGroup")]
    #[case(BaseItemKind::MusicAlbum, "Tmdb")]
    #[case(BaseItemKind::MusicArtist, "MusicBrainzArtist")]
    #[case(BaseItemKind::MusicArtist, "Tmdb")]
    #[tokio::test]
    async fn musicbrainz_identify_fails_on_a_request_error_other_than_a_lookup_404(
        #[case] kind: BaseItemKind,
        #[case] key: &str,
    ) {
        use super::{MusicBrainzAlbumSearchProvider, MusicBrainzArtistSearchProvider};
        let server = crate::mock_http::MockServer::start_raw(vec![
            crate::mock_http::MockServer::raw_status("400 Bad Request"),
        ])
        .await;
        let mb = Arc::new(crate::musicbrainz::MusicBrainzClient::new(
            &server.base_url,
            "test",
        ));
        let mut request = id_request(kind, &[(key, EXAMPLE_MBID)]);
        request.search_info.name = Some("Björk".to_owned());
        let result = if kind == BaseItemKind::MusicAlbum {
            MusicBrainzAlbumSearchProvider::new(mb)
                .get_search_results(&request)
                .await
        } else {
            MusicBrainzArtistSearchProvider::new(mb)
                .get_search_results(&request)
                .await
        };
        assert!(result.is_err(), "{result:?}");
        assert_eq!(server.requests(), 1);
    }

    /// `if (string.IsNullOrWhiteSpace(searchInfo.Name)) return [];`.
    #[tokio::test]
    async fn musicbrainz_artist_identify_does_not_search_a_blank_name() {
        use super::MusicBrainzArtistSearchProvider;
        let (server, mb) = musicbrainz_over(vec![(
            "/ws/2/artist?",
            r#"{"artists":[{"id":"c0000000-0000-4000-8000-00000000000c","name":"Anyone"}]}"#
                .to_owned(),
        )])
        .await;
        let provider = MusicBrainzArtistSearchProvider::new(mb);
        let results = provider
            .get_search_results(&named_request(BaseItemKind::MusicArtist, "  "))
            .await
            .expect("results");
        assert!(results.is_empty(), "{results:?}");
        let searches = server.query_values("/ws/2/artist", "query");
        assert!(searches.is_empty(), "{searches:?}");
    }

    #[tokio::test]
    async fn musicbrainz_artist_identify_searches_by_name_then_accent() {
        use super::MusicBrainzArtistSearchProvider;
        // The plain phrase search is empty; the `artistaccent:` retry hits.
        let (_server, mb) = musicbrainz_over(vec![
            (
                "query=artistaccent",
                r#"{"artists":[{"id":"bjork-mbid","name":"Björk","life-span":{"begin":"1965-11-21"}}]}"#.to_owned(),
            ),
            ("/ws/2/artist?", r#"{"artists":[]}"#.to_owned()),
        ])
        .await;
        let provider = MusicBrainzArtistSearchProvider::new(mb);
        assert_eq!(provider.name(), "MusicBrainz");
        assert!(provider.supports(BaseItemKind::MusicArtist));
        assert!(!provider.supports(BaseItemKind::MusicAlbum));

        let results = provider
            .get_search_results(&named_request(BaseItemKind::MusicArtist, "Björk"))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Björk"));
        assert_eq!(results[0].production_year, Some(1965));
        assert_eq!(
            results[0].premiere_date.map(|d| d.to_rfc3339()),
            Some("1965-11-21T00:00:00+00:00".to_owned())
        );
        assert_eq!(
            results[0].search_provider_name.as_deref(),
            Some("MusicBrainz")
        );
        assert_eq!(
            results[0].provider_ids.as_ref().expect("ids")["MusicBrainzArtist"],
            "bjork-mbid"
        );

        // An ASCII name with no hit does not retry: one empty result.
        let results = provider
            .get_search_results(&named_request(BaseItemKind::MusicArtist, "Nobody"))
            .await
            .expect("results");
        assert!(results.is_empty(), "{results:?}");
    }

    #[tokio::test]
    async fn musicbrainz_artist_identify_resolves_a_known_id_exactly() {
        use super::MusicBrainzArtistSearchProvider;
        let (_server, mb) = musicbrainz_over(vec![(
            "/ws/2/artist/c0000000-0000-4000-8000-00000000000c",
            r#"{"id":"c0000000-0000-4000-8000-00000000000c","name":"Miles Davis","life-span":{"begin":"1926"}}"#.to_owned(),
        )])
        .await;
        let provider = MusicBrainzArtistSearchProvider::new(mb);
        // The song's `MusicBrainzAlbumArtist` is the fallback for the artist's own.
        let mut request = named_request(BaseItemKind::MusicArtist, "ignored");
        request.song_infos = vec![ferrofin_model::providers::SongInfo {
            base: ItemLookupInfo {
                provider_ids: Some(HashMap::from([(
                    "MusicBrainzAlbumArtist".to_owned(),
                    "c0000000-0000-4000-8000-00000000000c".to_owned(),
                )])),
                ..ItemLookupInfo::default()
            },
            ..ferrofin_model::providers::SongInfo::default()
        }];
        let results = provider
            .get_search_results(&request)
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Miles Davis"));
        assert_eq!(results[0].production_year, Some(1926));
    }

    /// `AudioDbAlbumProvider.GetSearchResults` finds nothing;
    /// `AudioDbArtistProvider.GetSearchResults` (v12.4) asks by the artist's
    /// TheAudioDB id, else its MusicBrainz id, else its name, maps each
    /// artist by `ToRemoteSearchResult`, and fails on a failed request.
    #[tokio::test]
    async fn audiodb_identify_finds_artists_and_no_albums() {
        use super::AudioDbSearchProvider;
        let server = crate::mock_http::MockServer::start(vec![(
            "/search.php",
            r#"{"artists":[{"idArtist":"113159","strArtist":"Miles Davis","intFormedYear":" 1944",
                "strBiographyEN":"<p>A trumpeter.</p>","strArtistThumb":"https://a/thumb.jpg",
                "strMusicBrainzID":"561d854a-6a28-4aa7-8c99-323e6ce46c2a"},
                {"strArtist":"Miles Davis Quintet","strBiography":"A group."}]}"#
                .to_owned(),
        )])
        .await;
        let client = Arc::new(crate::audiodb::AudioDbClient::with_base_url(
            &server.base_url,
        ));
        let album = AudioDbSearchProvider::new(BaseItemKind::MusicAlbum, Arc::clone(&client));
        let artist = AudioDbSearchProvider::new(BaseItemKind::MusicArtist, client);
        assert_eq!(album.name(), "TheAudioDB");
        assert!(album.supports(BaseItemKind::MusicAlbum));
        assert!(!album.supports(BaseItemKind::MusicArtist));
        assert!(artist.supports(BaseItemKind::MusicArtist));
        let search_results = album
            .get_search_results(&named_request(BaseItemKind::MusicAlbum, "Kind of Blue"))
            .await
            .expect("ok");
        assert!(search_results.is_empty(), "{search_results:?}");

        let found = artist
            .get_search_results(&named_request(BaseItemKind::MusicArtist, "Miles Davis"))
            .await
            .expect("ok");
        assert_eq!(
            found,
            [
                RemoteSearchResult {
                    name: Some("Miles Davis".to_owned()),
                    provider_ids: Some(indexmap::IndexMap::from([
                        ("AudioDbArtist".to_owned(), "113159".to_owned()),
                        (
                            "MusicBrainzArtist".to_owned(),
                            "561d854a-6a28-4aa7-8c99-323e6ce46c2a".to_owned()
                        ),
                    ])),
                    production_year: Some(1944),
                    image_url: Some("https://a/thumb.jpg".to_owned()),
                    search_provider_name: Some("TheAudioDB".to_owned()),
                    overview: Some("A trumpeter.".to_owned()),
                    ..RemoteSearchResult::default()
                },
                RemoteSearchResult {
                    name: Some("Miles Davis Quintet".to_owned()),
                    provider_ids: Some(indexmap::IndexMap::new()),
                    search_provider_name: Some("TheAudioDB".to_owned()),
                    overview: Some(String::new()),
                    ..RemoteSearchResult::default()
                },
            ]
        );
        // The artist's own id first, then its MusicBrainz id (the song's
        // album artist when it has none), neither falling through to the name.
        let mut by_id = id_request(
            BaseItemKind::MusicArtist,
            &[
                ("AudioDbArtist", "113159"),
                ("MusicBrainzArtist", "561d854a-6a28-4aa7-8c99-323e6ce46c2a"),
            ],
        );
        by_id.search_info.name = Some("ignored".to_owned());
        artist.get_search_results(&by_id).await.expect("ok");
        let mut by_song = named_request(BaseItemKind::MusicArtist, "ignored");
        by_song.song_infos = vec![ferrofin_model::providers::SongInfo {
            base: ItemLookupInfo {
                provider_ids: Some(HashMap::from([(
                    "MusicBrainzAlbumArtist".to_owned(),
                    "c0000000-0000-4000-8000-00000000000c".to_owned(),
                )])),
                ..ItemLookupInfo::default()
            },
            ..ferrofin_model::providers::SongInfo::default()
        }];
        artist.get_search_results(&by_song).await.expect("ok");
        assert_eq!(server.query_values("/artist.php", "i"), ["113159"]);
        assert_eq!(
            server.query_values("/artist-mb.php", "i"),
            ["c0000000-0000-4000-8000-00000000000c"]
        );
        assert_eq!(server.query_values("/search.php", "s"), ["Miles Davis"]);

        // `EnsureSuccessStatusCode`: a refused request fails the provider.
        let refusing = crate::mock_http::MockServer::start_raw(vec![
            crate::mock_http::MockServer::raw_status("400 Bad Request"),
        ])
        .await;
        let refused = AudioDbSearchProvider::new(
            BaseItemKind::MusicArtist,
            Arc::new(crate::audiodb::AudioDbClient::with_base_url(
                &refusing.base_url,
            )),
        );
        assert!(
            refused
                .get_search_results(&named_request(BaseItemKind::MusicArtist, "Miles Davis"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn tmdb_person_identify_searches_by_name_or_resolves_a_tmdb_id() {
        use super::TmdbPersonSearchProvider;
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/search/person",
                r#"{"results":[{"id":287,"name":"Brad Pitt","profile_path":"/bp.jpg"}]}"#.to_owned(),
            ),
            (
                "/person/287",
                r#"{"id":287,"name":"Brad Pitt","biography":"An actor.","images":{"profiles":[{"file_path":"/first.jpg"}]},"external_ids":{"imdb_id":"nm0000093"}}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let provider = TmdbPersonSearchProvider::new(tmdb);
        assert_eq!(provider.name(), "TheMovieDb");
        assert!(provider.supports(BaseItemKind::Person));
        assert!(!provider.supports(BaseItemKind::Movie));

        // By name: name + profile image + Tmdb id, no overview.
        let results = provider
            .get_search_results(&named_request(BaseItemKind::Person, "Brad Pitt"))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Brad Pitt"));
        assert_eq!(
            results[0].image_url.as_deref(),
            Some("https://image.tmdb.org/t/p/original/bp.jpg")
        );
        assert_eq!(
            results[0].search_provider_name.as_deref(),
            Some("TheMovieDb")
        );
        let ids = results[0].provider_ids.as_ref().expect("ids");
        assert_eq!(ids["Tmdb"], "287");
        assert!(!ids.contains_key("Imdb"));
        assert!(results[0].overview.is_none());

        // By id: the lookup branch adds the biography + IMDb id.
        let results = provider
            .get_search_results(&id_request(BaseItemKind::Person, &[("tmdb", "287")]))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].overview.as_deref(), Some("An actor."));
        assert_eq!(
            results[0].image_url.as_deref(),
            Some("https://image.tmdb.org/t/p/original/first.jpg")
        );
        let ids = results[0].provider_ids.as_ref().expect("ids");
        assert_eq!(ids["Tmdb"], "287");
        assert_eq!(ids["Imdb"], "nm0000093");

        // No name and no id → nothing to search.
        let search_results = provider
            .get_search_results(&request(BaseItemKind::Person))
            .await
            .expect("ok");
        assert!(search_results.is_empty(), "{search_results:?}");
    }

    #[tokio::test]
    async fn tmdb_movie_identify_maps_release_date_and_honours_provider_ids() {
        use super::{TmdbKind, TmdbSearchProvider};
        // The mock matches by path SUBSTRING, first route wins: `year=1999`
        // sits ahead of `/search/movie` so a movie search that forgot to
        // forward `SearchInfo.Year` would fall through to the empty payload.
        let server = crate::mock_http::MockServer::start(vec![
            (
                "year=1999",
                r#"{"results":[{"id":603,"title":"The Matrix","release_date":"1999-03-31",
                    "poster_path":"/m.jpg","overview":"Neo."}]}"#
                    .to_owned(),
            ),
            ("/search/movie", r#"{"results":[]}"#.to_owned()),
            (
                "/movie/603",
                r#"{"id":603,"title":"The Matrix","release_date":"1999-03-31",
                    "poster_path":"/m.jpg","overview":"Neo.","imdb_id":"tt0133093"}"#
                    .to_owned(),
            ),
            (
                "/find/tt0133093",
                r#"{"movie_results":[{"id":603,"title":"The Matrix","release_date":"1999-03-31",
                    "poster_path":"/m.jpg"}],"tv_results":[]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let provider = TmdbSearchProvider::new(tmdb, TmdbKind::Movie);

        // Name search: `PremiereDate` AND `ProductionYear`, both from the
        // release date (`TmdbMovieProvider.GetSearchResults`'s name branch).
        let mut req = named_request(BaseItemKind::Movie, "The Matrix");
        req.search_info.year = Some(1999);
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].premiere_date.map(|d| d.to_rfc3339()).as_deref(),
            Some("1999-03-31T00:00:00+00:00")
        );
        assert_eq!(results[0].production_year, Some(1999));
        assert_eq!(
            results[0].provider_ids.as_ref().expect("ids")["Tmdb"],
            "603"
        );

        // A `Tmdb` id pins the title: exactly one result, with the IMDb id
        // merged in, and the name is ignored entirely.
        let mut req = named_request(BaseItemKind::Movie, "Something Else");
        req.search_info.provider_ids = Some(HashMap::from([("Tmdb".to_owned(), "603".to_owned())]));
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("The Matrix"));
        let ids = results[0].provider_ids.as_ref().expect("ids");
        assert_eq!(ids["Tmdb"], "603");
        assert_eq!(ids["Imdb"], "tt0133093");
        assert_eq!(
            results[0].image_url.as_deref(),
            Some("https://image.tmdb.org/t/p/original/m.jpg")
        );
        assert_eq!(results[0].production_year, Some(1999));

        // An `Imdb` id resolves through `/find`. The movie provider does NOT
        // stamp the id it searched by back onto the row.
        let results = provider
            .get_search_results(&id_request(BaseItemKind::Movie, &[("Imdb", "tt0133093")]))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        let ids = results[0].provider_ids.as_ref().expect("ids");
        assert_eq!(ids["Tmdb"], "603");
        assert!(!ids.contains_key("Imdb"));
        assert!(results[0].premiere_date.is_some());
    }

    /// TMDb's empty overview or biography is kept, so the result answers
    /// `"Overview": ""` as upstream's does (`Overview = movie.Overview`,
    /// `movieResult.Overview`, `series.Overview`, `personResult.Biography`).
    #[tokio::test]
    async fn tmdb_identify_keeps_an_empty_overview() {
        use super::{TmdbKind, TmdbPersonSearchProvider, TmdbSearchProvider};
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/search/movie",
                r#"{"results":[{"id":603,"title":"The Matrix","overview":""}]}"#.to_owned(),
            ),
            (
                "/search/tv",
                r#"{"results":[{"id":1396,"name":"Breaking Bad","overview":""}]}"#.to_owned(),
            ),
            (
                "/find/tt0133093",
                r#"{"movie_results":[{"id":603,"title":"The Matrix","overview":""}],
                    "tv_results":[{"id":1396,"name":"Breaking Bad","overview":""}]}"#
                    .to_owned(),
            ),
            (
                "/movie/603",
                r#"{"id":603,"title":"The Matrix","overview":""}"#.to_owned(),
            ),
            (
                "/tv/1396",
                r#"{"id":1396,"name":"Breaking Bad","overview":""}"#.to_owned(),
            ),
            (
                "/person/31",
                r#"{"id":31,"name":"Tom Hanks","biography":""}"#.to_owned(),
            ),
            ("/movie/604", r#"{"id":604,"title":"No Plot"}"#.to_owned()),
            ("/person/32", r#"{"id":32,"name":"No Bio"}"#.to_owned()),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let movie = TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Movie);
        let series = TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Series);
        let person = TmdbPersonSearchProvider::new(tmdb);
        let cases: [(&dyn super::RemoteSearchProvider, RemoteSearchRequest); 7] = [
            (&movie, named_request(BaseItemKind::Movie, "The Matrix")),
            (&movie, id_request(BaseItemKind::Movie, &[("Tmdb", "603")])),
            (
                &movie,
                id_request(BaseItemKind::Movie, &[("Imdb", "tt0133093")]),
            ),
            (&series, named_request(BaseItemKind::Series, "Breaking Bad")),
            (
                &series,
                id_request(BaseItemKind::Series, &[("Tmdb", "1396")]),
            ),
            (
                &series,
                id_request(BaseItemKind::Series, &[("Imdb", "tt0133093")]),
            ),
            (&person, id_request(BaseItemKind::Person, &[("Tmdb", "31")])),
        ];
        for (provider, req) in cases {
            let results = provider.get_search_results(&req).await.expect("results");
            let label = (req.item_kind, &req.search_info.provider_ids);
            assert_eq!(results.len(), 1, "{label:?}");
            assert_eq!(results[0].overview.as_deref(), Some(""), "{label:?}");
            let json = serde_json::to_value(&results[0]).expect("json");
            assert_eq!(json["Overview"], "", "{label:?}");
        }

        // No overview at all stays out of the result.
        let none: [(&dyn super::RemoteSearchProvider, RemoteSearchRequest); 2] = [
            (&movie, id_request(BaseItemKind::Movie, &[("Tmdb", "604")])),
            (&person, id_request(BaseItemKind::Person, &[("Tmdb", "32")])),
        ];
        for (provider, req) in none {
            let results = provider.get_search_results(&req).await.expect("results");
            assert_eq!(results.len(), 1, "{:?}", req.item_kind);
            assert_eq!(results[0].overview, None, "{:?}", req.item_kind);
            let json = serde_json::to_value(&results[0]).expect("json");
            assert!(json.get("Overview").is_none(), "{json}");
        }
    }

    /// A provider id with surrounding whitespace must still pin the title.
    ///
    /// `int.Parse(id, CultureInfo.InvariantCulture)` and
    /// `Convert.ToInt32(id, CultureInfo.InvariantCulture)` both default to
    /// `NumberStyles.Integer`, which is `AllowLeadingWhite | AllowTrailingWhite |
    /// AllowLeadingSign` — so upstream pins on `" 603 "`. Rust's `str::parse` does not,
    /// and without the trim the id branch is skipped and Identify silently answers with
    /// the NAME search: the exact defect (wrong title, or nothing at all) that the id
    /// branch exists to prevent. Every route below is keyed on the id, so a provider
    /// that dropped the trim would fall through to the `*_search` route and fail here.
    #[tokio::test]
    async fn a_padded_provider_id_still_pins_the_title() {
        use super::{
            TmdbBoxSetSearchProvider, TmdbKind, TmdbPersonSearchProvider, TmdbSearchProvider,
        };
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/movie/603",
                r#"{"id":603,"title":"The Matrix","release_date":"1999-03-31"}"#.to_owned(),
            ),
            (
                "/tv/1396",
                r#"{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20"}"#.to_owned(),
            ),
            (
                "/collection/119",
                r#"{"id":119,"name":"The Lord of the Rings Collection"}"#.to_owned(),
            ),
            ("/person/31", r#"{"id":31,"name":"Tom Hanks"}"#.to_owned()),
            // The name-search fallbacks answer with the WRONG title, so a dropped
            // trim shows up as a wrong name rather than as an empty list.
            (
                "/search/movie",
                r#"{"results":[{"id":1,"title":"Wrong Movie"}]}"#.to_owned(),
            ),
            (
                "/search/tv",
                r#"{"results":[{"id":2,"name":"Wrong Series"}]}"#.to_owned(),
            ),
            (
                "/search/collection",
                r#"{"results":[{"id":3,"name":"Wrong Collection"}]}"#.to_owned(),
            ),
            (
                "/search/person",
                r#"{"results":[{"id":4,"name":"Wrong Person"}]}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));

        for (kind, padded, expected) in [
            (BaseItemKind::Movie, " 603 ", "The Matrix"),
            (BaseItemKind::Series, "\t1396\n", "Breaking Bad"),
            (
                BaseItemKind::BoxSet,
                " 119",
                "The Lord of the Rings Collection",
            ),
            (BaseItemKind::Person, "31 ", "Tom Hanks"),
        ] {
            let provider: Box<dyn super::RemoteSearchProvider> = match kind {
                BaseItemKind::Movie => {
                    Box::new(TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Movie))
                }
                BaseItemKind::Series => {
                    Box::new(TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Series))
                }
                BaseItemKind::BoxSet => Box::new(TmdbBoxSetSearchProvider::new(tmdb.clone())),
                _ => Box::new(TmdbPersonSearchProvider::new(tmdb.clone())),
            };
            // A conflicting name is present precisely so the name search is a
            // reachable, and visibly wrong, alternative.
            let mut req = named_request(kind, "Something Else Entirely");
            req.search_info.provider_ids =
                Some(HashMap::from([("Tmdb".to_owned(), padded.to_owned())]));
            let results = provider.get_search_results(&req).await.expect("results");
            assert_eq!(results.len(), 1, "{kind:?} padded id {padded:?}");
            assert_eq!(
                results[0].name.as_deref(),
                Some(expected),
                "{kind:?} padded id {padded:?} fell through to the name search"
            );
        }
    }

    /// The two providers hand `/find` DIFFERENT `language` values — the movie provider the
    /// image-languages list (`TmdbMovieProvider.cs:96-101`), the series provider the bare
    /// metadata language (`TmdbSeriesProvider.cs:73`). The mock matches by path SUBSTRING
    /// and first route wins, so routing on the encoded query string makes the outgoing
    /// request itself the assertion: send the wrong one and the row never comes back.
    #[tokio::test]
    async fn the_find_branch_sends_the_language_each_c_sharp_provider_sends() {
        use super::{TmdbKind, TmdbSearchProvider};
        let server = crate::mock_http::MockServer::start(vec![
            (
                // `fr,null,en`, url-encoded — the movie arm only.
                "language=fr%2Cnull%2Cen",
                r#"{"movie_results":[{"id":603,"title":"The Matrix"}],"tv_results":[]}"#.to_owned(),
            ),
            (
                // The bare `fr` — the series arm only.
                "language=fr",
                r#"{"movie_results":[],"tv_results":[{"id":1396,"name":"Breaking Bad",
                    "first_air_date":"2008-01-20"}]}"#
                    .to_owned(),
            ),
            (
                "/find/",
                r#"{"movie_results":[],"tv_results":[]}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));

        let mut req = id_request(BaseItemKind::Movie, &[("Imdb", "tt0133093")]);
        req.search_info.metadata_language = Some("fr".to_owned());
        req.search_info.metadata_country_code = Some("FR".to_owned());
        let results = TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Movie)
            .get_search_results(&req)
            .await
            .expect("results");
        assert_eq!(
            results.len(),
            1,
            "movie /find must send the image-languages list"
        );
        assert_eq!(results[0].name.as_deref(), Some("The Matrix"));

        let mut req = id_request(BaseItemKind::Series, &[("Imdb", "tt0903747")]);
        req.search_info.metadata_language = Some("fr".to_owned());
        req.search_info.metadata_country_code = Some("FR".to_owned());
        let results = TmdbSearchProvider::new(tmdb, TmdbKind::Series)
            .get_search_results(&req)
            .await
            .expect("results");
        assert_eq!(results.len(), 1, "series /find must send the bare language");
        assert_eq!(results[0].name.as_deref(), Some("Breaking Bad"));
        // `MapSearchTvToRemoteSearchResult`: the year of the first air date.
        assert_eq!(results[0].production_year, Some(2008));
    }

    #[tokio::test]
    async fn movie_find_sends_the_pinned_regional_and_null_language_lists() {
        use super::{TmdbKind, TmdbSearchProvider};

        let body = r#"{"movie_results":[{"id":603,"title":"Resolved movie"}]}"#;
        // `FindByExternalIdAsync` runs `NormalizeLanguage` over the whole
        // list, which upper-cases everything after a region's hyphen.
        let server = crate::mock_http::MockServer::start(vec![
            ("language=pt-BR%2CNULL%2CEN", body.to_owned()),
            ("language=es-AR%2CNULL%2CEN", body.to_owned()),
            ("language=null%2Cen", body.to_owned()),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        for (language, country) in [
            (Some("pt-br"), Some("BR")),
            (Some("es-419"), Some("AR")),
            (None, None),
        ] {
            let mut request = id_request(BaseItemKind::Movie, &[("Imdb", "tt0133093")]);
            request.search_info.metadata_language = language.map(str::to_owned);
            request.search_info.metadata_country_code = country.map(str::to_owned);
            let results = TmdbSearchProvider::new(tmdb.clone(), TmdbKind::Movie)
                .get_search_results(&request)
                .await
                .unwrap();
            assert_eq!(results.len(), 1, "{language:?}/{country:?}: {results:?}");
            assert_eq!(results[0].name.as_deref(), Some("Resolved movie"));
        }
    }

    /// `TmdbUtils.GetImageLanguagesParam` — the value `TmdbMovieProvider` hands to
    /// `FindByExternalIdAsync`, which is NOT the bare language the series provider sends.
    #[test]
    fn image_languages_param_matches_tmdb_utils() {
        use crate::tmdb::image_languages_param;
        assert_eq!(image_languages_param(Some("en"), Some("US")), "en,null");
        assert_eq!(image_languages_param(Some("fr"), Some("FR")), "fr,null,en");
        // The pinned helper preserves the normalized regional code without an extra bare prefix.
        assert_eq!(
            image_languages_param(Some("pt-br"), Some("BR")),
            "pt-BR,null,en"
        );
        // `NormalizeLanguage` runs first: de-CH degrades to de.
        assert_eq!(
            image_languages_param(Some("de-CH"), Some("CH")),
            "de,null,en"
        );
        // Blank preference is not "en", so English is still appended.
        assert_eq!(image_languages_param(None, Some("US")), "null,en");
        assert_eq!(image_languages_param(Some(""), None), "null,en");
        assert_eq!(
            image_languages_param(Some("es-419"), Some("AR")),
            "es-AR,null,en"
        );
        assert_eq!(
            image_languages_param(Some("es-419"), Some("FR")),
            "es-MX,null,en"
        );
        assert_eq!(image_languages_param(Some("EN"), None), "EN,null");
        assert_eq!(image_languages_param(Some("fr-ca"), None), "fr-CA,null,en");
    }

    #[tokio::test]
    async fn tmdb_series_identify_sets_first_air_year_and_drops_the_year_filter() {
        use super::{TmdbKind, TmdbSearchProvider};
        // `first_air_date_year` first: `TmdbSeriesProvider` leaves
        // `SearchSeriesAsync`'s year at 0, so forwarding one is the bug this
        // ordering catches. `language=de` likewise proves the language rides
        // along.
        let server = crate::mock_http::MockServer::start(vec![
            ("first_air_date_year", r#"{"results":[]}"#.to_owned()),
            (
                "language=de",
                r#"{"results":[{"id":1396,"name":"Breaking Bad (de)",
                    "first_air_date":"2008-01-20"}]}"#
                    .to_owned(),
            ),
            (
                "/search/tv",
                r#"{"results":[{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20",
                    "poster_path":"/bb.jpg","overview":"Chemistry."}]}"#
                    .to_owned(),
            ),
            (
                "/tv/1396",
                r#"{"id":1396,"name":"Breaking Bad","first_air_date":"2008-01-20",
                    "poster_path":"/bb.jpg","overview":"Chemistry.",
                    "external_ids":{"imdb_id":"tt0903747","tvdb_id":81189}}"#
                    .to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let provider = TmdbSearchProvider::new(tmdb, TmdbKind::Series);

        // A wrong `Year` must not narrow the search, and the series mapper
        // emits `PremiereDate` and `ProductionYear` from the first air date
        // (jellyfin/jellyfin#16144).
        let mut req = named_request(BaseItemKind::Series, "Breaking Bad");
        req.search_info.year = Some(2019);
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(
            results.len(),
            1,
            "series search must ignore SearchInfo.Year"
        );
        assert_eq!(
            results[0].premiere_date.map(|d| d.to_rfc3339()).as_deref(),
            Some("2008-01-20T00:00:00+00:00")
        );
        assert_eq!(results[0].production_year, Some(2008));

        // The metadata language reaches TMDB.
        let mut req = named_request(BaseItemKind::Series, "Breaking Bad");
        req.search_info.metadata_language = Some("de".to_owned());
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(results[0].name.as_deref(), Some("Breaking Bad (de)"));

        // A `Tmdb` id pins the series and carries all three ids.
        let results = provider
            .get_search_results(&id_request(BaseItemKind::Series, &[("Tmdb", "1396")]))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        let ids = results[0].provider_ids.as_ref().expect("ids");
        assert_eq!(ids["Tmdb"], "1396");
        assert_eq!(ids["Imdb"], "tt0903747");
        assert_eq!(ids["Tvdb"], "81189");
        assert_eq!(results[0].production_year, Some(2008));
        assert!(results[0].premiere_date.is_some());
    }

    #[tokio::test]
    async fn omdb_trailer_identify_supports_trailers_as_movies() {
        use super::OmdbSearchProvider;
        let server = crate::mock_http::MockServer::start(vec![(
            "type=movie",
            r#"{"Search":[{"Title":"Inception Trailer","Year":"2010","imdbID":"tt1375666","Type":"movie","Poster":"https://x/p.jpg"}],"Response":"True"}"#.to_owned(),
        )])
        .await;
        let omdb = Arc::new(crate::omdb::OmdbClient::new("key").with_base_url(&server.base_url));
        let provider = OmdbSearchProvider::for_trailers(omdb);
        assert_eq!(provider.name(), "The Open Movie Database");
        assert!(provider.supports(BaseItemKind::Trailer));
        assert!(!provider.supports(BaseItemKind::Movie));
        let results = provider
            .get_search_results(&named_request(BaseItemKind::Trailer, "Inception"))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Inception Trailer"));
        assert_eq!(results[0].production_year, Some(2010));
        assert_eq!(
            results[0].provider_ids.as_ref().expect("ids")["Imdb"],
            "tt1375666"
        );
    }

    #[tokio::test]
    async fn omdb_identify_parses_the_name_and_echoes_the_index_numbers() {
        use super::OmdbSearchProvider;
        // The only route is the query OMDb must be asked: the year lifted out
        // of `Inception (2010)` and the cleaned title. Anything else falls to
        // the mock's `{}` → no results.
        let server = crate::mock_http::MockServer::start(vec![(
            "s=Inception&type=movie&y=2010",
            r#"{"Search":[{"Title":"Inception","Year":"2010","imdbID":"tt1375666",
                "Type":"movie"}],"Response":"True"}"#
                .to_owned(),
        )])
        .await;
        let omdb = Arc::new(crate::omdb::OmdbClient::new("key").with_base_url(&server.base_url));
        let provider = OmdbSearchProvider::for_trailers(omdb);

        let mut req = named_request(BaseItemKind::Trailer, "Inception (2010)");
        req.search_info.index_number = Some(3);
        req.search_info.parent_index_number = Some(7);
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(
            results.len(),
            1,
            "ParseName must lift the year out of the title before querying OMDb"
        );
        assert_eq!(results[0].name.as_deref(), Some("Inception"));
        // `ResultToMetadataResult` echoes the caller's index numbers.
        assert_eq!(results[0].index_number, Some(3));
        assert_eq!(results[0].parent_index_number, Some(7));

        // jellyfin-web sends every id field it shows, a blank one as "": a
        // blank id is no id (`string.IsNullOrWhiteSpace(imdbId)`), so the
        // name is still parsed.
        let mut req = named_request(BaseItemKind::Trailer, "Inception (2010)");
        req.search_info.provider_ids = Some(HashMap::from([("Imdb".to_owned(), " ".to_owned())]));
        assert_eq!(
            provider.get_search_results(&req).await.expect("ok").len(),
            1,
            "a blank Imdb id must not skip ParseName"
        );

        // An explicit `Year` wins over the one in the title (C# `year ??=`).
        let mut req = named_request(BaseItemKind::Trailer, "Inception (2010)");
        req.search_info.year = Some(1999);
        assert!(
            provider
                .get_search_results(&req)
                .await
                .expect("ok")
                .is_empty(),
            "an explicit Year must not be overwritten by the in-title year"
        );
    }

    #[tokio::test]
    async fn remote_search_seeds_a_blank_metadata_language_from_the_config() {
        /// Echoes the language/country it was handed back as the result name.
        struct EchoLanguage;
        #[async_trait]
        impl RemoteSearchProvider for EchoLanguage {
            #[allow(clippy::unnecessary_literal_bound)]
            fn name(&self) -> &str {
                "Echo"
            }
            fn supports(&self, kind: BaseItemKind) -> bool {
                kind == BaseItemKind::Movie
            }
            async fn get_search_results(
                &self,
                request: &RemoteSearchRequest,
            ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
                Ok(vec![RemoteSearchResult {
                    name: Some(format!(
                        "{}/{}",
                        request
                            .search_info
                            .metadata_language
                            .as_deref()
                            .unwrap_or("-"),
                        request
                            .search_info
                            .metadata_country_code
                            .as_deref()
                            .unwrap_or("-")
                    )),
                    ..RemoteSearchResult::default()
                }])
            }
        }

        // The same two readers `apps/ferrofin-server` wires: `PreferredMetadataLanguage`
        // and `MetadataCountryCode`, both read live off the server configuration.
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![Arc::new(EchoLanguage)])
            // No `ItemId` on this request, so no library is ever resolved — the
            // folder seam is here only because it shares the builder.
            .with_metadata_language(
                Arc::new(OneLibrary(
                    ferrofin_model::entities_media::VirtualFolderInfo::default(),
                )),
                Arc::new(|| "fr".to_owned()),
            )
            .with_metadata_country(Arc::new(|| "FR".to_owned()));

        // Blank → filled from the server configuration.
        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .expect("search");
        assert_eq!(out[0].name.as_deref(), Some("fr/FR"));

        // Supplied by the caller → left exactly as sent.
        let mut req = request(BaseItemKind::Movie);
        req.search_info.metadata_language = Some("de".to_owned());
        req.search_info.metadata_country_code = Some("DE".to_owned());
        let out = mgr.remote_search(&req).await.expect("search");
        assert_eq!(out[0].name.as_deref(), Some("de/DE"));

        // With no configuration reader wired, the C# ServerConfiguration DEFAULTS
        // stand — `PreferredMetadataLanguage = "en"` and `MetadataCountryCode =
        // "US"` (v10.11.8 MediaBrowser.Model/Configuration/ServerConfiguration.cs
        // :103, :109). Upstream has no "unset" state to model: the configuration
        // object always carries those two strings, so `IsNullOrWhiteSpace` never
        // leaves the request blank. Leaving them blank here instead would make an
        // unwired manager the ONE shape a real Jellyfin cannot produce.
        let bare = LocalProviderManager::default()
            .with_remote_search_providers(vec![Arc::new(EchoLanguage)]);
        let out = bare
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .expect("search");
        assert_eq!(out[0].name.as_deref(), Some("en/US"));
    }

    /// One library whose `TypeOptions` the gate reads. Only the snapshot
    /// (`library_folders`) is exercised; every mutation is unreachable here.
    struct OneLibrary(ferrofin_model::entities_media::VirtualFolderInfo);

    #[async_trait]
    impl ferrofin_traits::library::VirtualFolderManager for OneLibrary {
        async fn get_virtual_folders(
            &self,
        ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
            unreachable!("a per-item lookup reads library_folders (gl-1180)")
        }
        async fn library_folders(
            &self,
        ) -> Result<Arc<[ferrofin_model::entities_media::VirtualFolderInfo]>, ServiceError>
        {
            Ok(Arc::new([self.0.clone()]))
        }
        async fn get_physical_paths(&self) -> Result<Vec<String>, ServiceError> {
            Ok(Vec::new())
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
        async fn rename_virtual_folder(&self, _n: &str, _new: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn add_media_path(
            &self,
            _n: &str,
            _p: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_media_path(
            &self,
            _n: &str,
            _p: &ferrofin_model::configuration::MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn remove_media_path(&self, _n: &str, _p: &str) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn update_library_options(
            &self,
            _n: &str,
            _o: &ferrofin_model::configuration::LibraryOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    /// An item with no language of its own and no ancestor chain takes the
    /// language and country of the library whose location holds its path,
    /// read from the libraries' snapshot (gl-1180): `OneLibrary` answers only
    /// `library_folders`.
    #[tokio::test]
    async fn an_item_takes_the_language_and_country_of_the_library_holding_its_path() {
        let manager = LocalProviderManager::default().with_virtual_folders(Arc::new(OneLibrary(
            ferrofin_model::entities_media::VirtualFolderInfo {
                name: Some("Films".to_owned()),
                item_id: Some(Uuid::new_v4().to_string()),
                locations: vec!["/media/films".to_owned()],
                library_options: Some(ferrofin_model::configuration::LibraryOptions {
                    preferred_metadata_language: Some("fr".to_owned()),
                    metadata_country_code: Some("FR".to_owned()),
                    ..ferrofin_model::configuration::LibraryOptions::default()
                }),
                ..Default::default()
            },
        )));
        let entity = BaseItemEntity {
            id: Uuid::new_v4().to_string(),
            path: Some("/media/films/Film (2001)/Film (2001).mkv".to_owned()),
            ..BaseItemEntity::default()
        };
        assert_eq!(manager.preferred_metadata_language(&entity).await, "fr");
        assert_eq!(manager.preferred_metadata_country_code(&entity).await, "FR");
    }

    /// Parents that cannot be read cost an item the language they give, not its
    /// refresh, and the log says so: once at `warn`, however many items follow,
    /// until a read works again.
    #[tokio::test]
    async fn parents_that_cannot_be_read_are_logged_once() {
        crate::log_capture::init_log_capture();
        let logs = crate::log_capture::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let (seen, _) = tokio::sync::mpsc::unbounded_channel();
        let manager = LocalProviderManager::default().with_remote_images(
            Arc::new(crate::tmdb::TmdbClient::new()),
            Arc::new(FakeItems {
                rows: HashMap::new(),
                seen,
            }),
        );
        let entity = || BaseItemEntity {
            id: Uuid::new_v4().to_string(),
            ..BaseItemEntity::default()
        };
        let (first, second, readable) = (entity(), entity(), entity());
        UNREADABLE_PARENTS
            .lock()
            .unwrap()
            .extend([&first, &second].map(|item| Uuid::parse_str(&item.id).unwrap()));
        let levels = || {
            let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            let lines = text.lines().filter(|line| line.contains("no answer"));
            lines
                .map(|line| line.contains(" WARN "))
                .collect::<Vec<_>>()
        };

        assert_eq!(manager.preferred_metadata_language(&first).await, "en");
        assert_eq!(manager.preferred_metadata_country_code(&second).await, "US");
        assert_eq!(levels(), [true, false]);

        manager.preferred_metadata_language(&readable).await;
        manager.preferred_metadata_language(&first).await;
        assert_eq!(levels(), [true, false, true]);
    }

    /// Port check for `ProviderManager.GetRemoteSearchResults`
    /// (v12.4 `ProviderManager.cs:920`) → `GetMetadataProvidersInternal` →
    /// `CanRefreshMetadata` (`:571`) → `BaseItemManager.IsMetadataFetcherEnabled`.
    ///
    /// An Identify search SCOPED to an item resolves that item's library and
    /// drops every remote fetcher the library's "Metadata downloaders" list
    /// leaves unticked. An UNSCOPED search builds a dummy with default
    /// `LibraryOptions`, where nothing is unticked, so it keeps the provider —
    /// which is why the two only diverge once `ItemId` is sent.
    /// `GetMetadataProvidersInternal`'s ordering, both halves
    /// (`GetOrCreateOrderedProviders`, v12.4 `ProviderManager.cs:525-539`):
    ///   metadataFetcherOrder = typeOptions?.MetadataFetcherOrder
    ///                          ?? globalMetadataOptions.MetadataFetcherOrder
    ///   .OrderBy(GetConfiguredOrder(...)).ThenBy(GetDefaultOrder)
    ///
    /// Registration order is DELIBERATELY the reverse of every expected answer
    /// here, so a test that merely echoed the registration list would fail
    /// case (a) immediately.
    #[tokio::test]
    async fn remote_search_orders_by_configured_then_default_order() {
        let names = |out: &[RemoteSearchResult]| -> Vec<String> {
            out.iter().filter_map(|r| r.name.clone()).collect()
        };
        let providers = || {
            vec![
                Arc::new(OrderedProvider {
                    name: "Unranked".to_owned(),
                    order: 50,
                }) as Arc<dyn RemoteSearchProvider>,
                Arc::new(OrderedProvider {
                    name: "Second".to_owned(),
                    order: 2,
                }),
                Arc::new(OrderedProvider {
                    name: "First".to_owned(),
                    order: 0,
                }),
            ]
        };
        let req = request(BaseItemKind::MusicArtist);

        // (a) Nothing configured anywhere: `GetDefaultOrder` alone decides, and
        //     it is the provider's own order — NOT the registration order.
        let bare = LocalProviderManager::default().with_remote_search_providers(providers());
        assert_eq!(
            names(&bare.remote_search(&req).await.unwrap()),
            ["First", "Second", "Unranked"],
        );

        // (b) The SERVER-WIDE MetadataOptions rank a provider the library did
        //     not: `typeOptions?.… ?? globalMetadataOptions.…` fires because no
        //     library resolves here. An unranked provider keeps `int.MaxValue`
        //     and sorts after, still tie-broken by GetDefaultOrder.
        let global = LocalProviderManager::default()
            .with_remote_search_providers(providers())
            .with_metadata_options(|| {
                vec![MetadataOptions {
                    item_type: Some("MusicArtist".to_owned()),
                    metadata_fetcher_order: vec!["Unranked".to_owned()],
                    ..MetadataOptions::default()
                }]
            });
        assert_eq!(
            names(&global.remote_search(&req).await.unwrap()),
            ["Unranked", "First", "Second"],
        );

        // (c) The global entry is keyed on the item TYPE: an entry for another
        //     type must not rank anything here.
        let other_type = LocalProviderManager::default()
            .with_remote_search_providers(providers())
            .with_metadata_options(|| {
                vec![MetadataOptions {
                    item_type: Some("Movie".to_owned()),
                    metadata_fetcher_order: vec!["Unranked".to_owned()],
                    ..MetadataOptions::default()
                }]
            });
        assert_eq!(
            names(&other_type.remote_search(&req).await.unwrap()),
            ["First", "Second", "Unranked"],
        );
    }

    /// The library half of the same citation: a library that SAVED a
    /// `TypeOptions` entry answers for itself, even when its order list is
    /// EMPTY. `typeOptions?.MetadataFetcherOrder ?? global` fires on a MISSING
    /// entry only, so an emptied order list must not re-inherit the
    /// server-wide one — the leg the old `if !order.is_empty()` could not
    /// express, since it could not tell "absent" from "empty".
    #[tokio::test]
    async fn a_saved_but_empty_library_order_does_not_inherit_the_global_one() {
        let names = |out: &[RemoteSearchResult]| -> Vec<String> {
            out.iter().filter_map(|r| r.name.clone()).collect()
        };
        let providers = || {
            vec![
                Arc::new(OrderedProvider {
                    name: "Unranked".to_owned(),
                    order: 50,
                }) as Arc<dyn RemoteSearchProvider>,
                Arc::new(OrderedProvider {
                    name: "Second".to_owned(),
                    order: 2,
                }),
                Arc::new(OrderedProvider {
                    name: "First".to_owned(),
                    order: 0,
                }),
            ]
        };
        let library_id = Uuid::from_u128(0x6001);
        let artist_id = Uuid::from_u128(0x6002);
        let entity = BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(artist_id),
            type_: "MediaBrowser.Controller.Entities.Audio.MusicArtist".to_owned(),
            name: Some("Radiohead".to_owned()),
            top_parent_id: Some(ferrofin_db::store::guid_to_db(library_id)),
            ..BaseItemEntity::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rows = HashMap::new();
        rows.insert(artist_id, entity);
        let with_library = |order: Vec<String>| {
            LocalProviderManager::default()
                .with_remote_search_providers(providers())
                .with_metadata_options(|| {
                    vec![MetadataOptions {
                        item_type: Some("MusicArtist".to_owned()),
                        metadata_fetcher_order: vec!["Unranked".to_owned()],
                        ..MetadataOptions::default()
                    }]
                })
                .with_virtual_folders(Arc::new(OneLibrary(
                    ferrofin_model::entities_media::VirtualFolderInfo {
                        name: Some("Music".to_owned()),
                        item_id: Some(library_id.to_string()),
                        library_options: Some(ferrofin_model::configuration::LibraryOptions {
                            type_options: vec![ferrofin_model::configuration::TypeOptions {
                                type_: Some("MusicArtist".to_owned()),
                                metadata_fetchers: vec![
                                    "Unranked".to_owned(),
                                    "Second".to_owned(),
                                    "First".to_owned(),
                                ],
                                metadata_fetcher_order: order,
                                ..ferrofin_model::configuration::TypeOptions::default()
                            }],
                            ..ferrofin_model::configuration::LibraryOptions::default()
                        }),
                        ..ferrofin_model::entities_media::VirtualFolderInfo::default()
                    },
                ))
                    as Arc<dyn ferrofin_traits::library::VirtualFolderManager>)
                .with_remote_images(
                    Arc::new(crate::tmdb::TmdbClient::new()),
                    Arc::new(FakeItems {
                        rows: rows.clone(),
                        seen: tx.clone(),
                    }),
                )
        };
        let mut scoped = request(BaseItemKind::MusicArtist);
        scoped.item_id = artist_id;
        assert_eq!(
            names(
                &with_library(Vec::new())
                    .remote_search(&scoped)
                    .await
                    .unwrap()
            ),
            ["First", "Second", "Unranked"],
            "an emptied library order does not fall back to the global one"
        );
        // …and a library that DOES rank wins over the global ranking.
        assert_eq!(
            names(
                &with_library(vec!["Second".to_owned()])
                    .remote_search(&scoped)
                    .await
                    .unwrap()
            ),
            ["Second", "First", "Unranked"],
        );
    }

    #[tokio::test]
    async fn remote_search_honours_the_librarys_metadata_fetcher_checkboxes() {
        let library_id = Uuid::from_u128(0x5001);
        let artist_id = Uuid::from_u128(0x5002);

        let mut entity = BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(artist_id),
            type_: "MediaBrowser.Controller.Entities.Audio.MusicArtist".to_owned(),
            name: Some("Radiohead".to_owned()),
            // The resolved artist's TopParentId is what makes the library
            // lookup possible at all — an accessed-by-name artist has none and
            // the gate stays inert (`library_options_for` returns None).
            top_parent_id: Some(ferrofin_db::store::guid_to_db(library_id)),
            ..BaseItemEntity::default()
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rows = HashMap::new();
        rows.insert(artist_id, entity.clone());

        let folders = |fetchers: Vec<String>| {
            Arc::new(OneLibrary(
                ferrofin_model::entities_media::VirtualFolderInfo {
                    name: Some("Music".to_owned()),
                    item_id: Some(library_id.to_string()),
                    library_options: Some(ferrofin_model::configuration::LibraryOptions {
                        type_options: vec![ferrofin_model::configuration::TypeOptions {
                            type_: Some("MusicArtist".to_owned()),
                            metadata_fetchers: fetchers,
                            ..ferrofin_model::configuration::TypeOptions::default()
                        }],
                        ..ferrofin_model::configuration::LibraryOptions::default()
                    }),
                    ..ferrofin_model::entities_media::VirtualFolderInfo::default()
                },
            )) as Arc<dyn ferrofin_traits::library::VirtualFolderManager>
        };
        let provider = || {
            Arc::new(FakeProvider {
                name: "MusicBrainz".to_owned(),
                kind: BaseItemKind::MusicArtist,
                results: vec![result_with(
                    "Radiohead",
                    &[("MusicBrainzArtist", "a74b")],
                    None,
                )],
                fail: false,
            }) as Arc<dyn RemoteSearchProvider>
        };
        let manager = |fetchers: Vec<String>, rows: HashMap<Uuid, BaseItemEntity>| {
            LocalProviderManager::default()
                .with_remote_search_providers(vec![provider()])
                .with_virtual_folders(folders(fetchers))
                .with_remote_images(
                    Arc::new(crate::tmdb::TmdbClient::new()),
                    Arc::new(FakeItems {
                        rows,
                        seen: tx.clone(),
                    }),
                )
        };

        // Unticked: the library lists no MusicArtist metadata fetcher.
        let mgr = manager(Vec::new(), rows.clone());
        let mut scoped = request(BaseItemKind::MusicArtist);
        scoped.item_id = artist_id;
        assert!(
            mgr.remote_search(&scoped).await.unwrap().is_empty(),
            "an unticked fetcher is dropped from a scoped search"
        );

        // The same request UNSCOPED keeps it — no reference item, so the C#
        // dummy's default LibraryOptions enable everything.
        let unscoped = request(BaseItemKind::MusicArtist);
        assert_eq!(mgr.remote_search(&unscoped).await.unwrap().len(), 1);

        // `IncludeDisabledProviders` short-circuits `CanRefreshMetadata`
        // (`ProviderManager.cs:583`) before the fetcher list is consulted.
        let mut forced = scoped.clone();
        forced.include_disabled_providers = true;
        assert_eq!(mgr.remote_search(&forced).await.unwrap().len(), 1);

        // Ticked: the provider survives the scoped search.
        let ticked = manager(vec!["MusicBrainz".to_owned()], rows.clone());
        assert_eq!(ticked.remote_search(&scoped).await.unwrap().len(), 1);

        // …unless the reference item came from a channel: `BaseItemManager`'s
        // `SourceType.Channel` arm answers `!EnableMediaSourceDisplay` (false
        // with no channel plugin) before the library's list is read.
        let mut from_channel = entity.clone();
        from_channel.channel_id = Some("6f1e4c1a-2b3d-4e5f-6a7b-8c9d0e1f2a3b".to_owned());
        let mut channel_rows = HashMap::new();
        channel_rows.insert(artist_id, from_channel);
        let channel = manager(vec!["MusicBrainz".to_owned()], channel_rows);
        assert!(
            channel.remote_search(&scoped).await.unwrap().is_empty(),
            "a channel's item uses no metadata fetcher"
        );

        // A LOCKED reference item drops every remote provider outright
        // ("If locked only allow local providers", `ProviderManager.cs:588`).
        entity.is_locked = true;
        let mut locked_rows = HashMap::new();
        locked_rows.insert(artist_id, entity);
        let locked = manager(vec!["MusicBrainz".to_owned()], locked_rows);
        let results = locked.remote_search(&scoped).await.unwrap();
        assert!(results.is_empty(), "{results:?}");
    }

    #[tokio::test]
    async fn remote_search_is_empty_when_no_provider_registered() {
        let mgr = LocalProviderManager::default();
        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .expect("search succeeds");
        assert!(out.is_empty(), "no registered provider → []");
    }

    #[tokio::test]
    async fn remote_search_stamps_provider_name_and_returns_results() {
        let provider = Arc::new(FakeProvider {
            name: "TheMovieDb".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![result_with("Inception", &[("Tmdb", "27205")], None)],
            fail: false,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![provider as Arc<dyn RemoteSearchProvider>]);

        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].search_provider_name.as_deref(), Some("TheMovieDb"));
        assert_eq!(out[0].name.as_deref(), Some("Inception"));
    }

    #[tokio::test]
    async fn remote_search_skips_providers_of_other_kinds() {
        let provider = Arc::new(FakeProvider {
            name: "MusicBrainz".to_owned(),
            kind: BaseItemKind::MusicAlbum,
            results: vec![result_with(
                "Kind of Blue",
                &[("MusicBrainzAlbum", "x")],
                None,
            )],
            fail: false,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![provider as Arc<dyn RemoteSearchProvider>]);
        // A Movie search must not reach a MusicAlbum provider.
        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .unwrap();
        assert!(out.is_empty(), "{out:?}");
    }

    #[tokio::test]
    async fn remote_search_provider_name_filter_is_case_insensitive() {
        let provider = Arc::new(FakeProvider {
            name: "TheMovieDb".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![result_with("Inception", &[("Tmdb", "27205")], None)],
            fail: false,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![provider as Arc<dyn RemoteSearchProvider>]);

        let mut req = request(BaseItemKind::Movie);
        req.search_provider_name = Some("themoviedb".to_owned());
        assert_eq!(mgr.remote_search(&req).await.unwrap().len(), 1);

        req.search_provider_name = Some("NoSuchProvider".to_owned());
        let results = mgr.remote_search(&req).await.unwrap();
        assert!(results.is_empty(), "{results:?}");
    }

    #[tokio::test]
    async fn remote_search_merges_duplicates_by_shared_provider_id() {
        // Two providers return the same film under a shared Tmdb id; the second
        // adds an Imdb id and an image url the first lacked.
        let a = Arc::new(FakeProvider {
            name: "A".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![result_with("Inception", &[("Tmdb", "27205")], None)],
            fail: false,
        });
        let b = Arc::new(FakeProvider {
            name: "B".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![result_with(
                "Inception",
                &[("Tmdb", "27205"), ("Imdb", "tt1375666")],
                Some("http://img/incep.jpg"),
            )],
            fail: false,
        });
        let mgr = LocalProviderManager::default().with_remote_search_providers(vec![
            a as Arc<dyn RemoteSearchProvider>,
            b as Arc<dyn RemoteSearchProvider>,
        ]);

        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .unwrap();
        assert_eq!(out.len(), 1, "duplicates collapse to one entry");
        let ids = out[0].provider_ids.as_ref().unwrap();
        assert_eq!(ids["Tmdb"], "27205");
        assert_eq!(ids["Imdb"], "tt1375666", "missing id absorbed from B");
        assert_eq!(
            out[0].image_url.as_deref(),
            Some("http://img/incep.jpg"),
            "image url adopted from B"
        );
        // The first provider that produced the surviving entry wins its name.
        assert_eq!(out[0].search_provider_name.as_deref(), Some("A"));
    }

    /// A Movie provider that answers once every provider sharing its barrier
    /// has been asked, `delay` later.
    struct BarrierProvider {
        name: &'static str,
        barrier: Arc<tokio::sync::Barrier>,
        delay: Duration,
        results: Vec<RemoteSearchResult>,
    }

    #[async_trait]
    impl RemoteSearchProvider for BarrierProvider {
        fn name(&self) -> &str {
            self.name
        }

        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == BaseItemKind::Movie
        }

        async fn get_search_results(
            &self,
            _request: &RemoteSearchRequest,
        ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
            self.barrier.wait().await;
            tokio::time::sleep(self.delay).await;
            Ok(self.results.clone())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn remote_search_asks_the_providers_together_and_merges_in_provider_order() {
        // Neither provider answers until both were asked, so a search asking
        // them one after another never returns. A, first in order, answers
        // last: the merge still runs in provider order, so the shared film
        // keeps A's stamp and comes before B's own film.
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let a = Arc::new(BarrierProvider {
            name: "A",
            barrier: Arc::clone(&barrier),
            delay: Duration::from_secs(1),
            results: vec![result_with("Inception", &[("Tmdb", "27205")], None)],
        });
        let b = Arc::new(BarrierProvider {
            name: "B",
            barrier,
            delay: Duration::ZERO,
            results: vec![
                result_with("Tenet", &[("Tmdb", "577922")], None),
                result_with(
                    "Inception",
                    &[("Tmdb", "27205"), ("Imdb", "tt1375666")],
                    Some("http://img/incep.jpg"),
                ),
            ],
        });
        let mgr = LocalProviderManager::default().with_remote_search_providers(vec![
            a as Arc<dyn RemoteSearchProvider>,
            b as Arc<dyn RemoteSearchProvider>,
        ]);

        let out = tokio::time::timeout(
            Duration::from_secs(5),
            mgr.remote_search(&request(BaseItemKind::Movie)),
        )
        .await
        .expect("the providers were asked one after another")
        .unwrap();
        let shape: Vec<(&str, &str)> = out
            .iter()
            .map(|r| {
                (
                    r.name.as_deref().unwrap_or_default(),
                    r.search_provider_name.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(shape, [("Inception", "A"), ("Tenet", "B")]);
        assert_eq!(out[0].provider_ids.as_ref().unwrap()["Imdb"], "tt1375666");
    }

    #[tokio::test]
    async fn tvdb_identify_resolves_external_ids_without_a_title() {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"test"}}"#.into()),
            (
                "/search/remoteid/tt123",
                r#"{"data":[{"series":{"id":42}}]}"#.into(),
            ),
            (
                "/series/42/extended",
                r#"{"data":{"name":"Matched","remoteIds":[{"sourceName":"IMDB","id":"tt123"}]}}"#
                    .into(),
            ),
        ])
        .await;
        let provider = super::TvdbSearchProvider::new(Arc::new(
            crate::tvdb::TvdbClient::new().with_base_url(&server.base_url),
        ));
        let mut req = request(BaseItemKind::Series);
        req.search_info.provider_ids = Some(HashMap::from([("Imdb".into(), "tt123".into())]));
        let results = provider.get_search_results(&req).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("Matched"));
        assert_eq!(results[0].provider_ids.as_ref().unwrap()["Tvdb"], "42");
        req.search_info.provider_ids = Some(HashMap::from([("Tmdb".into(), "404".into())]));
        let search_results = provider.get_search_results(&req).await.unwrap();
        assert!(search_results.is_empty(), "{search_results:?}");
    }

    #[tokio::test]
    async fn tvdb_search_provider_supports_series_and_guards_empty_name() {
        use super::TvdbSearchProvider;
        let p = TvdbSearchProvider::new(Arc::new(crate::tvdb::TvdbClient::new()));
        assert_eq!(p.name(), "TheTVDB");
        assert!(p.supports(BaseItemKind::Series));
        assert!(!p.supports(BaseItemKind::Movie));
        // An empty search name short-circuits before any network call.
        let out = p
            .get_search_results(&request(BaseItemKind::Series))
            .await
            .expect("empty");
        assert!(out.is_empty(), "{out:?}");
    }

    #[tokio::test]
    async fn remote_search_distinct_ids_are_not_merged() {
        let a = Arc::new(FakeProvider {
            name: "A".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![
                result_with("Inception", &[("Tmdb", "27205")], None),
                result_with("Tenet", &[("Tmdb", "577922")], None),
            ],
            fail: false,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![a as Arc<dyn RemoteSearchProvider>]);
        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .unwrap();
        assert_eq!(out.len(), 2);
    }

    #[tokio::test]
    async fn remote_search_swallows_a_failing_provider() {
        let bad = Arc::new(FakeProvider {
            name: "Bad".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![],
            fail: true,
        });
        let good = Arc::new(FakeProvider {
            name: "Good".to_owned(),
            kind: BaseItemKind::Movie,
            results: vec![result_with("Dune", &[("Tmdb", "438631")], None)],
            fail: false,
        });
        let mgr = LocalProviderManager::default().with_remote_search_providers(vec![
            bad as Arc<dyn RemoteSearchProvider>,
            good as Arc<dyn RemoteSearchProvider>,
        ]);
        let out = mgr
            .remote_search(&request(BaseItemKind::Movie))
            .await
            .unwrap();
        assert_eq!(out.len(), 1, "the good provider's result still lands");
        assert_eq!(out[0].name.as_deref(), Some("Dune"));
    }

    #[tokio::test]
    async fn external_id_infos_are_advertised() {
        let mgr = LocalProviderManager::default();
        let infos = mgr
            .get_external_id_infos(Uuid::nil())
            .await
            .expect("descriptor query succeeds");
        assert!(infos.is_empty(), "{infos:?}");
    }

    /// An [`ItemTypeLookup`] over the two names the descriptor tests need.
    struct FakeTypes;

    impl ferrofin_traits::persistence::ItemTypeLookup for FakeTypes {
        fn music_genre_types(&self) -> Vec<String> {
            Vec::new()
        }
        fn base_item_kind_names(&self) -> HashMap<BaseItemKind, String> {
            HashMap::from([
                (
                    BaseItemKind::Movie,
                    "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
                ),
                (
                    BaseItemKind::Book,
                    "MediaBrowser.Controller.Entities.Book".to_owned(),
                ),
            ])
        }
    }

    /// Builds a manager over one row of `type_name`, wired for kind filtering.
    fn manager_over(item_id: Uuid, type_name: &str) -> LocalProviderManager {
        let mut item = row("Book", "irrelevant");
        item.id = item_id.to_string();
        item.type_ = type_name.to_owned();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, item)]),
            seen: tx,
        });
        LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_item_types(&FakeTypes)
    }

    #[tokio::test]
    async fn external_id_infos_are_filtered_to_the_items_kind() {
        let item_id = Uuid::new_v4();
        let mgr = manager_over(item_id, "MediaBrowser.Controller.Entities.Movies.Movie");
        let keys: Vec<_> = mgr
            .get_external_id_infos(item_id)
            .await
            .expect("descriptors")
            .into_iter()
            .filter_map(|i| i.key)
            .collect();
        assert!(keys.contains(&"Imdb".to_owned()));
        assert!(keys.contains(&"Tmdb".to_owned()));
        assert!(
            !keys.contains(&"ISBN".to_owned()),
            "a movie must not offer a book id field"
        );
    }

    #[tokio::test]
    async fn a_book_offers_only_the_book_id_fields() {
        let item_id = Uuid::new_v4();
        let mgr = manager_over(item_id, "MediaBrowser.Controller.Entities.Book");
        let keys: Vec<_> = mgr
            .get_external_id_infos(item_id)
            .await
            .expect("descriptors")
            .into_iter()
            .filter_map(|i| i.key)
            .collect();
        assert_eq!(keys, vec!["ComicVine", "GoogleBooks", "ISBN"]);
    }

    #[tokio::test]
    async fn an_unknown_item_falls_back_to_the_supplied_descriptors() {
        let seed = vec![ExternalIdInfo::new("Tmdb".into(), "tmdb".into(), None)];
        let mgr = LocalProviderManager::new(seed.clone())
            .with_item_types(&FakeTypes)
            .with_remote_search_providers(Vec::new());
        // No item store wired, so the kind is unknowable: only the seed shows.
        assert_eq!(
            mgr.get_external_id_infos(Uuid::new_v4()).await.unwrap(),
            seed
        );
    }

    #[tokio::test]
    async fn new_advertises_supplied_external_ids_for_every_item() {
        let seed = vec![ExternalIdInfo::new("Tmdb".into(), "tmdb".into(), None)];
        let mgr = LocalProviderManager::new(seed.clone());
        // The manager clones the same descriptor set for any item id.
        let a = mgr.get_external_id_infos(Uuid::nil()).await.unwrap();
        let b = mgr.get_external_id_infos(Uuid::new_v4()).await.unwrap();
        assert_eq!(a, seed);
        assert_eq!(b, seed);
    }

    #[tokio::test]
    async fn refresh_single_item_without_a_provider_changes_nothing() {
        let mgr = LocalProviderManager::default();
        let update = mgr
            .refresh_single_item(Uuid::nil(), &MetadataRefreshOptions::default())
            .await
            .expect("no provider → nothing to do");
        assert_eq!(update, ItemUpdateType::None);
    }

    /// Every image write on a manager built without the image store must
    /// return a backend error naming the op.
    #[tokio::test]
    async fn image_writes_without_a_store_name_the_op() {
        let mgr = LocalProviderManager::default();
        let id = Uuid::nil();
        let opts = MetadataRefreshOptions::default();

        // `queue_refresh` joins the refresh queue and returns Ok immediately
        // (an empty id is refused, as upstream's `ArgumentException`); with no
        // TMDB client wired the queued refresh no-ops.
        mgr.queue_refresh(Uuid::from_u128(1), &opts, RefreshPriority::Normal)
            .await
            .expect("queue_refresh accepts the enqueue");

        // `refresh_full_item` on a manager with no TMDB client / item store has
        // nothing to fetch and succeeds as a no-op (faithful: Jellyfin with no
        // metadata provider leaves the item unchanged). The field-merge helpers it
        // applies are unit-tested in `metadata_merge_helpers` below.
        mgr.refresh_full_item(id, &opts)
            .await
            .expect("refresh_full_item is a no-op without a provider");

        let save_url = mgr
            .save_image_from_url(id, "http://x/y.jpg", ImageType::Primary, Some(0))
            .await
            .expect_err("save_image_from_url unwired");
        assert!(save_url.to_string().contains("save_image_from_url"));

        let save_bytes = mgr
            .save_image(id, b"data", "image/jpeg", ImageType::Backdrop, None)
            .await
            .expect_err("save_image unwired");
        assert!(save_bytes.to_string().contains("save_image"));

        // This bare test manager has no registered saver. Production attaches
        // NfoSaver at the composition root.
        mgr.save_metadata(id, ItemUpdateType::MetadataDownload)
            .await
            .expect("no registered saver");
    }

    /// The helpers behind `refresh_full_item`: `wants_fetch` gates on the
    /// refresh mode, `parse_ymd` reads a TMDB date.
    #[test]
    fn refresh_helpers() {
        // wants_fetch: Default/FullRefresh fetch; None/ValidationOnly do not.
        assert!(wants_fetch(MetadataRefreshMode::FullRefresh));
        assert!(wants_fetch(MetadataRefreshMode::Default));
        assert!(!wants_fetch(MetadataRefreshMode::None));
        assert!(!wants_fetch(MetadataRefreshMode::ValidationOnly));

        // parse_ymd reads a valid date and rejects garbage.
        assert!(parse_ymd("1972-03-20").is_some());
        assert!(parse_ymd("not-a-date").is_none());
    }

    /// A named plugin's fetcher is listed for the kinds it declares while the
    /// plugin is enabled, and not once it is disabled.
    #[rstest::rstest]
    #[case::enabled(true, &["ArtworkPlugin"])]
    #[case::disabled(false, &[])]
    #[tokio::test]
    async fn a_disabled_plugins_fetcher_is_not_offered(
        #[case] enabled: bool,
        #[case] expected: &[&str],
    ) {
        let mgr = LocalProviderManager::default()
            .with_dynamic_fetchers(vec![crate::library_options::PluginFetcher {
                name: "ArtworkPlugin".to_owned(),
                kinds: vec!["Movie".to_owned()],
                image_types: vec![ferrofin_model::entities::ImageType::Primary],
                ..crate::library_options::PluginFetcher::default()
            }])
            .with_dynamic_providers(vec![Arc::new(OrderingArtwork { enabled })]);
        let options = mgr
            .get_library_options_info(&["Movie".to_owned()], false)
            .await
            .expect("options");
        for fetchers in [
            &options.type_options[0].metadata_fetchers,
            &options.type_options[0].image_fetchers,
        ] {
            let listed: Vec<&str> = fetchers
                .iter()
                .filter_map(|f| f.name.as_deref())
                .filter(|name| *name == "ArtworkPlugin")
                .collect();
            assert_eq!(listed, expected);
        }
    }

    /// The read-only descriptor queries return empty/default results when the
    /// manager has no store and no remote providers attached (its `Default`),
    /// except the compiled-in metadata-plugin registry — never an error.
    #[tokio::test]
    async fn read_only_queries_return_empty_defaults() {
        let mgr = LocalProviderManager::default();
        let id = Uuid::new_v4();
        let query = RemoteImageQuery::new("Tmdb".into());

        let available_remote_images = mgr.get_available_remote_images(id, &query).await.unwrap();
        assert!(
            available_remote_images.is_empty(),
            "{available_remote_images:?}"
        );
        let remote_image_provider_info = mgr.get_remote_image_provider_info(id).await.unwrap();
        assert!(
            remote_image_provider_info.is_empty(),
            "{remote_image_provider_info:?}"
        );
        // The metadata-plugin registry projects the compiled-in providers, so it
        // is non-empty (covered in detail by `library_options` tests).
        let all_metadata_plugins = mgr.get_all_metadata_plugins().await.unwrap();
        assert!(!all_metadata_plugins.is_empty(), "{all_metadata_plugins:?}");
        let refresh_queue = mgr.get_refresh_queue().await.unwrap();
        assert!(refresh_queue.is_empty(), "{refresh_queue:?}");

        // With no config reader and no item store, `GetMetadataOptions` has
        // nothing to look up and takes the `?? new MetadataOptions()` arm.
        let opts = mgr.get_metadata_options(id).await.unwrap();
        assert_eq!(opts, MetadataOptions::default());
    }

    /// `ProviderManager.GetMetadataOptions(item)` (v12.4 `ProviderManager.cs:785-786`) is
    /// `GetMetadataOptionsForType(item.GetType().Name) ?? new MetadataOptions()`
    /// — the SERVER-WIDE entry for the item's OWN type. It used to return the
    /// default unconditionally, which made the server-wide options invisible.
    #[tokio::test]
    async fn get_metadata_options_resolves_the_items_own_type() {
        let artist_id = Uuid::from_u128(0x7001);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut rows = HashMap::new();
        rows.insert(
            artist_id,
            BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(artist_id),
                type_: "MediaBrowser.Controller.Entities.Audio.MusicArtist".to_owned(),
                ..BaseItemEntity::default()
            },
        );
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems { rows, seen: tx }),
            )
            .with_metadata_options(|| {
                vec![
                    MetadataOptions {
                        item_type: Some("Movie".to_owned()),
                        metadata_fetcher_order: vec!["TheMovieDb".to_owned()],
                        ..MetadataOptions::default()
                    },
                    MetadataOptions {
                        item_type: Some("MusicArtist".to_owned()),
                        metadata_fetcher_order: vec!["MusicBrainz".to_owned()],
                        ..MetadataOptions::default()
                    },
                ]
            });

        let opts = mgr.get_metadata_options(artist_id).await.unwrap();
        assert_eq!(opts.metadata_fetcher_order, ["MusicBrainz"], "its OWN type");

        // An id no row answers for has no type, so it takes the default arm —
        // NOT the first entry in the array.
        let unknown = mgr
            .get_metadata_options(Uuid::from_u128(0x7002))
            .await
            .unwrap();
        assert_eq!(unknown, MetadataOptions::default());
    }

    /// The culture each `retrieve_item` ran under, in call order.
    static SEEN_CULTURES: std::sync::Mutex<Vec<(Uuid, String)>> = std::sync::Mutex::new(Vec::new());

    /// The image rows every [`FakeItems`] answers with, by item: tests use
    /// fresh item ids, so they share it safely.
    static FAKE_IMAGES: std::sync::Mutex<Vec<(Uuid, ItemImageInfo)>> =
        std::sync::Mutex::new(Vec::new());

    /// The items whose parents no [`FakeItems`] can read, shared as
    /// [`FAKE_IMAGES`] is.
    static UNREADABLE_PARENTS: std::sync::Mutex<Vec<Uuid>> = std::sync::Mutex::new(Vec::new());

    /// An [`ItemRepository`] over a fixed map, reporting each `retrieve_item`
    /// call on a channel so a test can observe a background refresh running.
    /// Every method the refresh path never touches is `unimplemented!`.
    struct FakeItems {
        rows: HashMap<Uuid, BaseItemEntity>,
        seen: tokio::sync::mpsc::UnboundedSender<Uuid>,
    }

    #[async_trait]
    impl ferrofin_traits::persistence::ItemRepository for FakeItems {
        async fn visible_library_ids(
            &self,
            _user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<Uuid>, ferrofin_traits::ServiceError> {
            // This fake exists for the provider tests; no test here asks what a
            // user may see, and answering "nothing" is the safe wrong answer.
            Ok(Vec::new())
        }

        async fn retrieve_item(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
            SEEN_CULTURES
                .lock()
                .unwrap()
                .push((id, ferrofin_util::current_culture::capture()));
            let _ = self.seen.send(id);
            Ok(self.rows.get(&id).cloned())
        }
        async fn retrieve_items(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(ids
                .iter()
                .filter_map(|id| self.rows.get(id).cloned())
                .collect())
        }
        async fn locked_item_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
            Ok(self
                .rows
                .iter()
                .filter(|(_, row)| row.is_locked)
                .map(|(id, _)| *id)
                .collect())
        }
        async fn get_ancestor_chain(
            &self,
            item_id: Uuid,
        ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
            if UNREADABLE_PARENTS.lock().unwrap().contains(&item_id) {
                return Err(ServiceError::Backend("no answer".to_owned()));
            }
            // These fixtures are flat: no ancestor carries a
            // `PreferredMetadataLanguage`, so the language chain falls through
            // to the library/server tiers.
            Ok(None)
        }
        async fn get_items(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            unimplemented!()
        }
        async fn get_item_ids(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn get_item_list(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            unimplemented!()
        }
        async fn get_episode_order_rows(
            &self,
            filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            // A season's `GetEpisodes` reads its series' rows by key.
            Ok(self
                .rows
                .values()
                .filter(|row| {
                    row.series_presentation_unique_key.is_some()
                        && row.series_presentation_unique_key
                            == filter.series_presentation_unique_key
                })
                .cloned()
                .collect())
        }
        async fn get_latest_item_list(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
            _collection_type: ferrofin_model::data::CollectionType,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            unimplemented!()
        }
        async fn item_exists(&self, _id: Uuid) -> Result<bool, ServiceError> {
            unimplemented!()
        }
        async fn get_items_by_primary_version(
            &self,
            _primary_id: Uuid,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            unimplemented!()
        }
        async fn get_items_with_provider_id(
            &self,
            _provider_key: &str,
        ) -> Result<Vec<(Uuid, String)>, ServiceError> {
            unimplemented!()
        }
        async fn get_image_infos(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            Ok(FAKE_IMAGES
                .lock()
                .unwrap()
                .iter()
                .filter(|(item, _)| *item == item_id)
                .map(|(_, image)| image.clone())
                .collect())
        }
        async fn swap_item_images(
            &self,
            _item_id: Uuid,
            _image_type: ImageType,
            _index1: i32,
            _index2: i32,
        ) -> Result<bool, ServiceError> {
            unimplemented!()
        }
        async fn get_genres(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_music_genres(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_studios(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_artists(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_album_artists(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_all_artists(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn get_music_genre_names(&self) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
        async fn get_studio_names(&self) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
        async fn get_genre_names(&self) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
        async fn get_all_artist_names(&self) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
        async fn get_media_stream_languages(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
            _stream_type: ferrofin_model::entities::MediaStreamType,
        ) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
        async fn get_query_filters_legacy(
            &self,
            _filter: &ferrofin_traits::options::InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
            unimplemented!()
        }
        async fn get_is_played(
            &self,
            _user: &ferrofin_db::entities::users::UserEntity,
            _id: Uuid,
            _recursive: bool,
        ) -> Result<bool, ServiceError> {
            unimplemented!()
        }
        async fn get_playlist_items_with_access(
            &self,
            _playlist_id: Uuid,
            _user_id: Uuid,
            _child_type: i32,
        ) -> Result<ferrofin_traits::persistence::PlaylistItemsWithAccess, ServiceError> {
            unimplemented!()
        }
    }

    /// A minimal row of the given stored C# type name.
    fn row(kind: &str, name: &str) -> BaseItemEntity {
        BaseItemEntity {
            id: Uuid::new_v4().to_string(),
            name: Some(name.to_owned()),
            type_: format!("MediaBrowser.Controller.Entities.{kind}"),
            ..BaseItemEntity::default()
        }
    }

    #[tokio::test]
    async fn studio_remote_images_return_the_repository_thumb() {
        // A Studio item resolves its Thumb from the artwork repository, matched by
        // normalized name; the studios client's manifest is seeded so no network
        // is touched.
        let item_id = Uuid::new_v4();
        let mut studio = row("Studio", "Walt Disney Pictures");
        studio.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, studio)]),
            seen: tx,
        });
        let studios = Arc::new(crate::studios::StudiosClient::new());
        studios.seed_manifest(vec!["Walt Disney Pictures".to_owned()]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_studios(studios);

        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .expect("images");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].type_, ImageType::Thumb);
        assert_eq!(
            images[0].provider_name.as_deref(),
            Some("Artwork Repository")
        );
        assert!(
            images[0]
                .url
                .as_deref()
                .is_some_and(|u| u.ends_with("/images/Walt Disney Pictures/thumb.jpg"))
        );

        // The provider-info advertiser reports the Thumb-only studios provider.
        let info = mgr
            .get_remote_image_provider_info(item_id)
            .await
            .expect("info");
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].supported_images, vec![ImageType::Thumb]);
    }

    #[tokio::test]
    async fn studio_without_a_manifest_match_yields_no_image() {
        let item_id = Uuid::new_v4();
        let mut studio = row("Studio", "An Unlisted Studio");
        studio.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, studio)]),
            seen: tx,
        });
        let studios = Arc::new(crate::studios::StudiosClient::new());
        studios.seed_manifest(vec!["Netflix".to_owned()]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_studios(studios);

        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .expect("images");
        assert!(images.is_empty(), "{images:?}");
    }

    /// A stored `(provider key, value)` id list.
    type IdPairs = Vec<(String, String)>;

    /// One recorded `save_item_values` call: the item and its rewritten
    /// `(ItemValueType discriminant, value)` index.
    type RecordedItemValues = Vec<(Uuid, Vec<(i32, String)>)>;

    /// Where [`RecordingStore::save_items`] parks a refresh: it signals
    /// `reached` and waits for a `release` permit, so a test can act while the
    /// refresh is between its load and its save.
    struct SaveHold {
        reached: tokio::sync::Notify,
        release: tokio::sync::Semaphore,
    }

    /// An [`ItemPersistenceService`] fake recording the writes a refresh makes
    /// (replaced id sets, upserted ids, saved rows) over a seeded id store.
    #[derive(Default)]
    struct RecordingStore {
        record_culture: bool,
        culture_reads: std::sync::Mutex<Vec<String>>,
        images: std::sync::Mutex<Vec<(Uuid, ItemImageInfo)>>,
        stored_ids: std::sync::Mutex<HashMap<Uuid, Vec<(String, String)>>>,
        replaced: std::sync::Mutex<Vec<(Uuid, IdPairs)>>,
        upserted: std::sync::Mutex<Vec<(Uuid, String, String)>>,
        saved: std::sync::Mutex<Vec<BaseItemEntity>>,
        item_values: std::sync::Mutex<RecordedItemValues>,
        recovered: std::sync::Mutex<Vec<(Uuid, IdPairs)>>,
        /// The `LockedFields` it answers with, per item.
        locked: HashMap<Uuid, Vec<MetadataField>>,
        /// Each image `delete_item_image` was asked to remove.
        deleted_images: std::sync::Mutex<Vec<(Uuid, ImageType, String)>>,
        /// The items whose save time it was asked to stamp.
        touched: std::sync::Mutex<Vec<Uuid>>,
        /// When set, `save_items` parks until the test releases it.
        hold_save: Option<Arc<SaveHold>>,
        /// Each `copy_metadata_to_owned_videos` call: owners, versions, parts.
        copied: std::sync::Mutex<Vec<(Vec<Uuid>, bool, bool)>>,
        /// Each refresh `copy_owner_metadata_to_extras` was asked for.
        extras_copied: std::sync::Mutex<Vec<OwnerExtrasRefresh>>,
        /// Refuses every image list save, as a store that cannot write.
        fail_image_saves: bool,
        /// The rows another save stores just before the next image list save
        /// that compares.
        saved_meanwhile: std::sync::Mutex<Option<Vec<(Uuid, ItemImageInfo)>>>,
    }

    impl RecordingStore {
        /// The images stored now.
        fn stored(&self) -> Vec<ItemImageInfo> {
            let images = self.images.lock().unwrap();
            images.iter().map(|(_, image)| image.clone()).collect()
        }
    }

    #[async_trait]
    impl ferrofin_traits::persistence::ItemPersistenceService for RecordingStore {
        async fn save_item_images(
            &self,
            item_id: Uuid,
            images: &[ItemImageInfo],
        ) -> Result<(), ServiceError> {
            if self.fail_image_saves {
                return Err(ServiceError::backend("the image store refuses writes"));
            }
            let mut stored = self.images.lock().unwrap();
            stored.retain(|(id, _)| *id != item_id);
            stored.extend(images.iter().cloned().map(|image| (item_id, image)));
            Ok(())
        }
        async fn save_item_images_if_unchanged(
            &self,
            item_id: Uuid,
            expected: &[ItemImageInfo],
            images: &[ItemImageInfo],
        ) -> Result<bool, ServiceError> {
            if let Some(rows) = self.saved_meanwhile.lock().unwrap().take() {
                *self.images.lock().unwrap() = rows;
            }
            let stored = self.scan_stored_links(&[item_id]).await?;
            if stored.is_none_or(|stored| stored[&item_id].images != expected) {
                return Ok(false);
            }
            self.save_item_images(item_id, images).await?;
            Ok(true)
        }
        async fn scan_stored_links(
            &self,
            item_ids: &[Uuid],
        ) -> Result<
            Option<HashMap<Uuid, ferrofin_traits::persistence::StoredItemLinks>>,
            ServiceError,
        > {
            let stored = self.images.lock().unwrap();
            Ok(Some(
                item_ids
                    .iter()
                    .map(|id| {
                        (
                            *id,
                            ferrofin_traits::persistence::StoredItemLinks {
                                images: stored
                                    .iter()
                                    .filter(|(item, _)| item == id)
                                    .map(|(_, image)| image.clone())
                                    .collect(),
                                ..Default::default()
                            },
                        )
                    })
                    .collect(),
            ))
        }
        async fn set_item_image(
            &self,
            item_id: Uuid,
            image: &ItemImageInfo,
        ) -> Result<(), ServiceError> {
            self.images.lock().unwrap().push((item_id, image.clone()));
            Ok(())
        }
        async fn delete_item_image(
            &self,
            item_id: Uuid,
            image_type: ImageType,
            path: &str,
        ) -> Result<(), ServiceError> {
            self.deleted_images
                .lock()
                .expect("lock")
                .push((item_id, image_type, path.to_owned()));
            Ok(())
        }
        async fn touch_item_updated(&self, item_id: Uuid) -> Result<bool, ServiceError> {
            self.touched.lock().expect("lock").push(item_id);
            Ok(true)
        }
        async fn delete_items(&self, _ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn deletion_closure(
            &self,
            _ids: &[Uuid],
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            unimplemented!()
        }
        async fn save_items(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError> {
            if let Some(hold) = &self.hold_save {
                hold.reached.notify_one();
                drop(
                    hold.release
                        .acquire()
                        .await
                        .expect("the semaphore stays open"),
                );
            }
            self.saved.lock().expect("lock").extend_from_slice(items);
            Ok(())
        }
        async fn set_primary_version_id(
            &self,
            _item_id: Uuid,
            _primary_version_id: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn save_item_values(
            &self,
            item_id: Uuid,
            values: &[(i32, String)],
        ) -> Result<(), ServiceError> {
            self.item_values
                .lock()
                .expect("lock")
                .push((item_id, values.to_vec()));
            Ok(())
        }
        async fn item_exists(&self, _id: Uuid) -> Result<bool, ServiceError> {
            unimplemented!()
        }
        async fn set_parent_id(
            &self,
            _item_id: Uuid,
            _parent_id: Uuid,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn set_collection_type(
            &self,
            _item_id: Uuid,
            _collection_type: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn set_ancestors(
            &self,
            _item_id: Uuid,
            _ancestor_ids: &[Uuid],
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn locked_fields_for_items(
            &self,
            item_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, Vec<MetadataField>>, ServiceError> {
            Ok(item_ids
                .iter()
                .filter_map(|id| self.locked.get(id).map(|f| (*id, f.clone())))
                .collect())
        }
        async fn provider_ids_for_items(
            &self,
            item_ids: &[Uuid],
        ) -> Result<HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
            if self.record_culture {
                self.culture_reads
                    .lock()
                    .unwrap()
                    .push(ferrofin_util::current_culture::capture());
                tokio::task::yield_now().await;
                self.culture_reads
                    .lock()
                    .unwrap()
                    .push(ferrofin_util::current_culture::capture());
            }
            let stored = self.stored_ids.lock().expect("lock");
            Ok(item_ids
                .iter()
                .filter_map(|id| stored.get(id).map(|ids| (*id, ids.clone())))
                .collect())
        }
        async fn save_provider_id(
            &self,
            item_id: Uuid,
            provider: &str,
            value: &str,
        ) -> Result<(), ServiceError> {
            self.upserted.lock().expect("lock").push((
                item_id,
                provider.to_owned(),
                value.to_owned(),
            ));
            Ok(())
        }
        async fn replace_provider_ids(
            &self,
            item_id: Uuid,
            ids: &[(String, String)],
        ) -> Result<(), ServiceError> {
            self.replaced
                .lock()
                .expect("lock")
                .push((item_id, ids.to_vec()));
            self.stored_ids
                .lock()
                .expect("lock")
                .insert(item_id, ids.to_vec());
            Ok(())
        }
        async fn copy_metadata_to_owned_videos(
            &self,
            owner_ids: &[Uuid],
            versions: bool,
            parts: bool,
        ) -> Result<usize, ServiceError> {
            self.copied
                .lock()
                .expect("lock")
                .push((owner_ids.to_vec(), versions, parts));
            Ok(0)
        }
        async fn copy_owner_metadata_to_extras(
            &self,
            refreshes: &[OwnerExtrasRefresh],
        ) -> Result<usize, ServiceError> {
            self.extras_copied
                .lock()
                .expect("lock")
                .extend_from_slice(refreshes);
            Ok(0)
        }
        async fn reattach_user_data(&self, item: &BaseItemEntity) -> Result<(), ServiceError> {
            assert!(
                self.saved
                    .lock()
                    .expect("lock")
                    .iter()
                    .any(|row| row.id == item.id),
                "save metadata before recovering history"
            );
            let id = Uuid::parse_str(&item.id).expect("id");
            let providers = self
                .stored_ids
                .lock()
                .expect("lock")
                .get(&id)
                .cloned()
                .unwrap_or_default();
            self.recovered.lock().expect("lock").push((id, providers));
            Ok(())
        }
        async fn update_inherited_values(&self) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    /// Every image write is a save of the item, so a primary's versions take
    /// its images (`Video.UpdateToRepositoryAsync`): an upload and a delete
    /// each ask the store to copy to the item's local versions.
    #[tokio::test]
    async fn an_image_save_or_delete_copies_to_the_items_versions() {
        let store = Arc::new(RecordingStore::default());
        let dir = tempfile::tempdir().expect("tmp");
        let mgr = LocalProviderManager::default()
            .with_image_store(Arc::clone(&store) as Arc<_>, dir.path().to_path_buf());
        let id = Uuid::new_v4();
        mgr.save_image(id, b"data", "image/jpeg", ImageType::Backdrop, None)
            .await
            .expect("save");
        // A delete that removed a slot (one that found none saves nothing).
        let mgr = deleting_manager(&store, FakeChapters::default());
        fake_image(
            id,
            ImageType::Backdrop,
            &dir.path().join("gone.jpg").to_string_lossy(),
        );
        mgr.delete_image(id, ImageType::Backdrop, None)
            .await
            .expect("delete");
        assert_eq!(
            *store.copied.lock().expect("lock"),
            [(vec![id], true, false), (vec![id], true, false)]
        );
    }

    /// A refresh that saves a video owning parts or versions copies its
    /// metadata to both (`RefreshedOwnedItems` + `UpdateToRepositoryAsync`);
    /// one owning none asks nothing.
    #[tokio::test]
    async fn a_refresh_save_of_an_owner_copies_to_its_owned_videos() {
        for (data, expected) in [
            (Some(r#"{"AdditionalParts":["/m/b.mkv"]}"#), true),
            (
                Some(r#"{"AdditionalParts":[],"LocalAlternateVersions":[]}"#),
                false,
            ),
        ] {
            let (_server, tmdb) = tmdb_with_decoy_search().await;
            let store = Arc::new(RecordingStore::default());
            let mut stored = row("Movies.BoxSet", "Matrix");
            stored.data = data.map(ToOwned::to_owned);
            let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
            store
                .stored_ids
                .lock()
                .expect("lock")
                .insert(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())]);
            mgr.refresh_full_item(item_id, &full_metadata_refresh())
                .await
                .expect("refresh");
            assert!(
                !store.saved.lock().expect("lock").is_empty(),
                "the refresh saved"
            );
            let copied = store.copied.lock().expect("lock").clone();
            if expected {
                assert_eq!(copied, [(vec![item_id], true, true)]);
            } else {
                assert!(copied.is_empty(), "{copied:?}");
            }
        }
    }

    /// A refresh's provider failures name the refreshed item (gl-1880): the
    /// refresh queue, the people task and a scan's box sets all come here.
    #[tokio::test]
    async fn a_refreshs_provider_failure_names_the_item() {
        use crate::log_capture::{LogBuffer, init_log_capture};
        use crate::mock_http::MockServer;
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let server = MockServer::start_raw(vec![MockServer::raw_status("401 Unauthorized")]).await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) = box_set_manager(row("Movies.BoxSet", "Matrix"), tmdb, store);
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(logs.clone())
            .finish();

        let refreshed = mgr
            .refresh_full_item(item_id, &full_metadata_refresh())
            .with_subscriber(subscriber)
            .await;

        assert!(refreshed.is_ok(), "{refreshed:?}");
        assert!(server.requests() > 0);
        let logs = String::from_utf8(logs.0.lock().expect("logs").clone()).expect("utf-8");
        assert!(
            logs.lines().any(|line| line.contains("request rejected")
                && line.contains(&format!("item_id={item_id}"))),
            "{logs}"
        );
    }

    /// Every refresh of an owner reaches its extras (`BaseItem.RefreshExtras`):
    /// a full one gives them its title metadata, any other only its dates.
    /// This refresh does not look for them, so it reports none found. An
    /// item that searches no folder for extras (here one with no path) asks
    /// nothing.
    #[tokio::test]
    async fn a_refresh_of_an_owner_reaches_its_extras() {
        let default = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::Default,
            ..MetadataRefreshOptions::default()
        };
        for (options, changed) in [(full_metadata_refresh(), true), (default, false)] {
            let (_server, tmdb) = tmdb_with_decoy_search().await;
            let store = Arc::new(RecordingStore::default());
            let mut stored = row("Movies.BoxSet", "Matrix");
            stored.path = Some("/data/collections/Matrix [boxset]".to_owned());
            stored.parent_id = Some(Uuid::new_v4().simple().to_string());
            let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
            mgr.refresh_full_item(item_id, &options)
                .await
                .expect("refresh");
            assert_eq!(
                *store.extras_copied.lock().expect("lock"),
                [OwnerExtrasRefresh {
                    owner: item_id,
                    found: None,
                    changed,
                    titled: Vec::new(),
                }]
            );
        }
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) =
            box_set_manager(row("Movies.BoxSet", "Matrix"), tmdb, Arc::clone(&store));
        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");
        assert!(store.extras_copied.lock().expect("lock").is_empty());
    }

    /// `SearchesContainingFolderForExtras` and the container rule of
    /// `RefreshedOwnedItems`, arm by arm.
    #[test]
    fn which_refreshes_search_their_folder_for_extras() {
        let item = |kind: &str, path: Option<&str>| {
            let mut row = row(&format!("MediaBrowser.Controller.Entities.{kind}"), "x");
            row.path = path.map(ToOwned::to_owned);
            row.parent_id = Some(Uuid::new_v4().simple().to_string());
            row
        };
        let parts = Some(r#"{"AdditionalParts":["/tv/S/S01E01-part2.mkv"]}"#.to_owned());
        assert!(super::searches_folder_for_extras(&item(
            "TV.Season",
            Some("/tv/S/Season 1")
        )));
        assert!(!super::searches_folder_for_extras(&item(
            "TV.Episode",
            Some("/tv/S/e.mkv")
        )));
        let mut stacked = item("TV.Episode", Some("/tv/S/Season 1/S01E01-part1.mkv"));
        stacked.data.clone_from(&parts);
        assert!(super::searches_folder_for_extras(&stacked));
        for kind in [
            "Audio.Audio",
            "AudioBook",
            "Folder",
            "CollectionFolder",
            "UserRootFolder",
            "AggregateFolder",
            "PlaylistsFolder",
        ] {
            assert!(
                !super::searches_folder_for_extras(&item(kind, Some("/m/x"))),
                "{kind}"
            );
        }
        assert!(!super::searches_folder_for_extras(&item("TV.Season", None)));
        assert!(!super::searches_folder_for_extras(&item(
            "TV.Season",
            Some("http://x/s")
        )));
        let mut mixed = item("TV.Season", Some("/tv/S/Season 1"));
        mixed.is_in_mixed_folder = true;
        assert!(!super::searches_folder_for_extras(&mixed));
        let mut orphan = item("TV.Season", Some("/tv/S/Season 1"));
        orphan.parent_id = None;
        assert!(!super::searches_folder_for_extras(&orphan));
        let mut version = item("Movie", Some("/m/F/F - 4K.mkv"));
        version.primary_version_id = Some(Uuid::new_v4().simple().to_string());
        assert!(!super::searches_folder_for_extras(&version));

        // An episode in its season's own folder leaves the extras there to it.
        let mut season = item("TV.Season", Some("/tv/S/Season 1"));
        season.is_folder = true;
        assert!(super::leaves_extras_to(&stacked, &season));
        let mut series = item("TV.Series", Some("/tv/S"));
        series.is_folder = true;
        assert!(!super::leaves_extras_to(&stacked, &series));
    }

    /// A mock TMDB where the collection search points at box set 999 ("Wrong
    /// Collection") while collection 2344 ("The Matrix Collection") is only
    /// reachable by its id.
    async fn tmdb_with_decoy_search() -> (crate::mock_http::MockServer, Arc<crate::tmdb::TmdbClient>)
    {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/search/collection",
                r#"{"results":[{"id":999,"name":"Wrong Collection"}]}"#.to_owned(),
            ),
            (
                "/collection/2344",
                r#"{"id":2344,"name":"The Matrix Collection","overview":"Neo."}"#.to_owned(),
            ),
            (
                "/collection/999",
                r#"{"id":999,"name":"Wrong Collection","overview":"Decoy."}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        (server, tmdb)
    }

    /// A box-set row `stored` under a manager wired with `tmdb` + `store`.
    fn box_set_manager(
        mut stored: BaseItemEntity,
        tmdb: Arc<crate::tmdb::TmdbClient>,
        store: Arc<RecordingStore>,
    ) -> (Uuid, LocalProviderManager) {
        let item_id = Uuid::new_v4();
        stored.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, stored)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(store, std::env::temp_dir());
        (item_id, mgr)
    }

    /// Chapter rows over a fixed list, as `ChapterRepository.GetChapter` reads
    /// them: by `ChapterIndex`.
    #[derive(Default)]
    struct FakeChapters(Vec<ferrofin_db::entities::base_items::ChapterEntity>);

    #[async_trait]
    impl ferrofin_traits::persistence::ChapterRepository for FakeChapters {
        async fn delete_chapters(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            _chapters: &[ferrofin_db::entities::base_items::ChapterEntity],
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn get_chapters(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_db::entities::base_items::ChapterEntity>, ServiceError> {
            unimplemented!()
        }
        async fn get_chapter(
            &self,
            item_id: Uuid,
            index: i32,
        ) -> Result<Option<ferrofin_db::entities::base_items::ChapterEntity>, ServiceError>
        {
            Ok(self
                .0
                .iter()
                .find(|chapter| {
                    chapter.item_id == item_id.to_string()
                        && chapter.chapter_index == i64::from(index)
                })
                .cloned())
        }
    }

    /// A manager deleting images through `store`, [`FakeItems`]' image rows
    /// ([`fake_image`]) and `chapters`.
    fn deleting_manager(
        store: &Arc<RecordingStore>,
        chapters: FakeChapters,
    ) -> LocalProviderManager {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::new(),
            seen: tx,
        });
        LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_image_store(Arc::clone(store) as Arc<_>, std::env::temp_dir())
            .with_chapters(Arc::new(chapters))
    }

    /// Adds an `image_type` row naming `path` to `item`'s images.
    fn fake_image(item: Uuid, image_type: ImageType, path: &str) {
        FAKE_IMAGES.lock().unwrap().push((
            item,
            ItemImageInfo {
                path: path.to_owned(),
                image_type,
                ..ItemImageInfo::default()
            },
        ));
    }

    /// `BaseItem.DeleteImageAsync`: a missing slot is "nothing to do", but a real
    /// deletion is followed by the `ImageUpdate` repository save, and a file
    /// already gone is no failure (`File.Delete`).
    #[tokio::test]
    async fn delete_image_saves_the_item_only_when_a_slot_was_removed() {
        let store = Arc::new(RecordingStore::default());
        let mgr = deleting_manager(&store, FakeChapters::default());
        let dir = tempfile::tempdir().expect("tmp");
        let gone = dir
            .path()
            .join("backdrop0.jpg")
            .to_string_lossy()
            .into_owned();
        let item = Uuid::new_v4();
        fake_image(item, ImageType::Backdrop, &gone);

        for missing in [Some(7), Some(-1)] {
            mgr.delete_image(item, ImageType::Backdrop, missing)
                .await
                .expect("missing slot");
        }
        assert!(store.touched.lock().expect("lock").is_empty());
        assert!(store.deleted_images.lock().expect("lock").is_empty());

        mgr.delete_image(item, ImageType::Backdrop, Some(0))
            .await
            .expect("real delete");
        assert_eq!(*store.touched.lock().expect("lock"), vec![item]);
        assert_eq!(
            *store.deleted_images.lock().expect("lock"),
            [(item, ImageType::Backdrop, gone)]
        );
    }

    /// `DeleteImageAsync` deletes the file before it removes the image, so a
    /// file that cannot be deleted fails the delete and the item keeps the
    /// image; one that can is gone before the row goes.
    #[tokio::test]
    async fn delete_image_removes_the_image_only_after_its_file() {
        let store = Arc::new(RecordingStore::default());
        let mgr = deleting_manager(&store, FakeChapters::default());
        let dir = tempfile::tempdir().expect("tmp");
        let item = Uuid::new_v4();
        // A directory where the file should be: unlink refuses it, as root too.
        let stuck = dir.path().join("poster.jpg");
        std::fs::create_dir(&stuck).expect("dir");
        fake_image(item, ImageType::Primary, &stuck.to_string_lossy());

        mgr.delete_image(item, ImageType::Primary, None)
            .await
            .expect_err("the file could not be deleted");
        assert!(stuck.is_dir());
        // A folder gone too is `DirectoryNotFoundException`: the image stays.
        let lost = Uuid::new_v4();
        fake_image(
            lost,
            ImageType::Primary,
            &dir.path().join("gone/poster.jpg").to_string_lossy(),
        );
        let error = mgr
            .delete_image(lost, ImageType::Primary, None)
            .await
            .expect_err("the folder is gone");
        assert!(matches!(error, ServiceError::NotFound(_)), "{error:?}");
        assert!(store.deleted_images.lock().expect("lock").is_empty());
        assert!(store.touched.lock().expect("lock").is_empty());

        let other = Uuid::new_v4();
        let file = dir.path().join("backdrop.jpg");
        std::fs::write(&file, b"art").expect("file");
        fake_image(other, ImageType::Backdrop, &file.to_string_lossy());
        mgr.delete_image(other, ImageType::Backdrop, Some(0))
            .await
            .expect("delete");
        assert!(!file.exists());
        assert_eq!(
            *store.deleted_images.lock().expect("lock"),
            [(
                other,
                ImageType::Backdrop,
                file.to_string_lossy().into_owned()
            )]
        );
    }

    /// The rows whose file the delete leaves alone still go: a URL has no
    /// file (`IsLocalFile`), a blank path is skipped (`IsNullOrWhiteSpace`),
    /// and an earlier build's shared album cover is kept.
    #[tokio::test]
    async fn delete_image_removes_a_row_whose_file_it_leaves_alone() {
        let store = Arc::new(RecordingStore::default());
        let mgr = deleting_manager(&store, FakeChapters::default());
        let dir = tempfile::tempdir().expect("tmp");
        let cover = dir
            .path()
            .join(super::SHARED_ALBUM_ARTWORK_DIR)
            .join("0A1B")
            .join("cover.jpg");
        std::fs::create_dir_all(cover.parent().expect("parent")).expect("dir");
        std::fs::write(&cover, b"cover").expect("cover");
        for path in [
            "http://art.invalid/poster.jpg".to_owned(),
            " ".to_owned(),
            cover.to_string_lossy().into_owned(),
        ] {
            let item = Uuid::new_v4();
            fake_image(item, ImageType::Primary, &path);
            mgr.delete_image(item, ImageType::Primary, None)
                .await
                .expect(&path);
            assert!(
                store.deleted_images.lock().expect("lock").contains(&(
                    item,
                    ImageType::Primary,
                    path.clone()
                )),
                "{path}"
            );
        }
        assert!(cover.is_file());
    }

    /// `File.Delete` on Linux, as `delete_image` settles its unlink: a file
    /// gone while its folder exists is no error; a missing folder, or a
    /// folder in the path that is a file, is `DirectoryNotFoundException`'s
    /// 404; on a read-only mount a file already gone is no error and anything
    /// at the path fails; any other failure fails.
    #[rstest::rstest]
    #[case::file_gone("poster.jpg", std::io::ErrorKind::NotFound, Ok(()))]
    #[case::folder_gone("gone/poster.jpg", std::io::ErrorKind::NotFound, Err("404"))]
    #[case::folder_is_a_file("plain/poster.jpg", std::io::ErrorKind::NotADirectory, Err("404"))]
    #[case::read_only_gone("poster.jpg", std::io::ErrorKind::ReadOnlyFilesystem, Ok(()))]
    #[case::read_only_present("plain", std::io::ErrorKind::ReadOnlyFilesystem, Err("500"))]
    #[case::denied("plain", std::io::ErrorKind::PermissionDenied, Err("500"))]
    fn an_image_unlink_settles_as_file_delete(
        #[case] name: &str,
        #[case] kind: std::io::ErrorKind,
        #[case] expected: Result<(), &str>,
    ) {
        let dir = tempfile::tempdir().expect("tmp");
        std::fs::write(dir.path().join("plain"), b"file").expect("file");
        let settled = super::settle_image_unlink(&dir.path().join(name), Err(kind.into()));
        match (settled, expected) {
            (Ok(()), Ok(()))
            | (Err(ServiceError::NotFound(_)), Err("404"))
            | (Err(ServiceError::Backend(_)), Err("500")) => {}
            (settled, expected) => panic!("{name} {kind:?}: {settled:?}, expected {expected:?}"),
        }
    }

    /// `GetImageInfo(ImageType.Chapter, index)` is the chapter's image: its
    /// delete removes the file the chapter names, removes no image row, and
    /// saves the item; a chapter without an image is nothing to do.
    #[tokio::test]
    async fn delete_image_of_a_chapter_deletes_the_file_its_chapter_names() {
        let store = Arc::new(RecordingStore::default());
        let dir = tempfile::tempdir().expect("tmp");
        let item = Uuid::new_v4();
        let file = dir.path().join("0.jpg");
        std::fs::write(&file, b"chapter").expect("file");
        let chapter = |index: i64, image_path: Option<String>| {
            ferrofin_db::entities::base_items::ChapterEntity {
                item_id: item.to_string(),
                chapter_index: index,
                image_date_modified: None,
                image_path,
                name: None,
                start_position_ticks: index,
            }
        };
        let mgr = deleting_manager(
            &store,
            FakeChapters(vec![
                chapter(0, Some(file.to_string_lossy().into_owned())),
                chapter(1, None),
            ]),
        );

        for missing in [1, 2] {
            mgr.delete_image(item, ImageType::Chapter, Some(missing))
                .await
                .expect("no chapter image");
        }
        assert!(store.touched.lock().expect("lock").is_empty());

        mgr.delete_image(item, ImageType::Chapter, Some(0))
            .await
            .expect("chapter delete");
        assert!(!file.exists());
        assert!(store.deleted_images.lock().expect("lock").is_empty());
        assert_eq!(*store.touched.lock().expect("lock"), vec![item]);
    }

    /// Artwork saves run the same repository save, and a manager with no
    /// store still runs its savers without failing.
    #[tokio::test]
    async fn update_to_repository_stamps_through_the_store_when_present() {
        let store = Arc::new(RecordingStore::default());
        let mgr =
            LocalProviderManager::default().with_image_store(store.clone(), std::env::temp_dir());
        let item = Uuid::new_v4();
        mgr.update_to_repository(item, ItemUpdateType::ImageUpdate)
            .await
            .expect("update");
        assert_eq!(*store.touched.lock().expect("lock"), vec![item]);
        LocalProviderManager::default()
            .update_to_repository(item, ItemUpdateType::ImageUpdate)
            .await
            .expect("no store");
    }

    /// "Replace all metadata" of the metadata only.
    fn full_metadata_refresh() -> MetadataRefreshOptions {
        MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::None,
            replace_all_metadata: true,
            replace_all_images: false,
            search_result: None,
            remove_old_metadata: false,
            ..MetadataRefreshOptions::default()
        }
    }

    /// "Identify → Apply" on a box set: the chosen result's ids replace the
    /// item's and the fetch goes straight to that collection — the decoy name
    /// search is never what gets applied.
    #[tokio::test]
    async fn apply_search_result_binds_the_refresh_to_the_chosen_id() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) =
            box_set_manager(row("Movies.BoxSet", "Matrix"), tmdb, Arc::clone(&store));

        let chosen = RemoteSearchResult {
            name: Some("The Matrix Collection".to_owned()),
            provider_ids: Some(indexmap::IndexMap::from([(
                "Tmdb".to_owned(),
                "2344".to_owned(),
            )])),
            ..RemoteSearchResult::default()
        };
        mgr.refresh_full_item(
            item_id,
            &MetadataRefreshOptions {
                search_result: Some(chosen),
                remove_old_metadata: true,
                ..full_metadata_refresh()
            },
        )
        .await
        .expect("refresh");

        // The id set was replaced wholesale with the result's, once: the fetch
        // re-supplied the same id.
        assert_eq!(
            *store.replaced.lock().expect("lock"),
            vec![(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())])]
        );
        // The row carries 2344's metadata, not the decoy's, under its name.
        let saved = store.saved.lock().expect("lock");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].overview.as_deref(), Some("Neo."));
        assert_eq!(saved[0].name.as_deref(), Some("The Matrix Collection"));
        // The sort key is settled the way the scan settles it.
        assert_eq!(saved[0].sort_name.as_deref(), Some("matrix collection"));
    }

    /// A plugin's metadata source, `MetadataPlugin`, that records what it is
    /// asked. It answers with an overview, a tagline and an id, or fails.
    struct MetadataPlugin {
        gated: bool,
        fails: bool,
        asked: std::sync::Mutex<Vec<ferrofin_traits::providers::DynamicMetadataLookup>>,
    }

    impl MetadataPlugin {
        const NAME: &'static str = "MetadataPlugin";

        /// The source under `mgr`, declaring `kinds`.
        fn attach(
            mgr: LocalProviderManager,
            kinds: &[&str],
            gated: bool,
            fails: bool,
        ) -> (Arc<Self>, LocalProviderManager) {
            let plugin = Arc::new(Self {
                gated,
                fails,
                asked: std::sync::Mutex::default(),
            });
            let kinds = kinds.iter().map(|kind| (*kind).to_owned()).collect();
            let mgr = mgr
                .with_dynamic_fetchers(vec![crate::library_options::PluginFetcher {
                    name: Self::NAME.to_owned(),
                    kinds,
                    ..crate::library_options::PluginFetcher::default()
                }])
                .with_dynamic_providers(vec![Arc::clone(&plugin) as Arc<_>]);
            (plugin, mgr)
        }

        fn asked(&self) -> Vec<ferrofin_traits::providers::DynamicMetadataLookup> {
            self.asked.lock().expect("lock").clone()
        }
    }

    #[async_trait]
    impl ferrofin_traits::providers::DynamicMetadataProvider for MetadataPlugin {
        fn name(&self) -> &str {
            Self::NAME
        }
        fn library_gated(&self) -> bool {
            self.gated
        }
        async fn lookup(
            &self,
            item: &ferrofin_traits::providers::DynamicMetadataLookup,
        ) -> Result<Option<ferrofin_traits::providers::DynamicMetadataResult>, ServiceError>
        {
            self.asked.lock().expect("lock").push(item.clone());
            if self.fails {
                return Err(ServiceError::backend("down"));
            }
            Ok(Some(ferrofin_traits::providers::DynamicMetadataResult {
                overview: Some("Plugin.".to_owned()),
                tagline: Some("Plugin tagline.".to_owned()),
                provider_ids: vec![("PluginDb".to_owned(), "p1".to_owned())],
                ..Default::default()
            }))
        }
    }

    /// The options of a library that ticks `enabled` for `kind`, in `order`.
    fn fetchers_of(
        kind: &str,
        enabled: &[&str],
        order: &[&str],
    ) -> ferrofin_model::configuration::LibraryOptions {
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect();
        ferrofin_model::configuration::LibraryOptions {
            type_options: vec![ferrofin_model::configuration::TypeOptions {
                type_: Some(kind.to_owned()),
                metadata_fetchers: names(enabled),
                metadata_fetcher_order: names(order),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// gl-1773: a box set asks a plugin's metadata source with TheMovieDb, where
    /// its library ticks it and at its rank there (`ExecuteRemoteProviders`): the
    /// first answer wins the overview, a later one fills what is empty (only the
    /// plugin has a tagline, only TheMovieDb a name), and an Identify's provider
    /// leads. Neither declares an `IHasOrder` for a box set, so with no saved
    /// order the plugin, registered first, leads. It is told what the scan tells
    /// it: the name, year and path, and the ids known at its turn.
    #[rstest::rstest]
    #[case::ranked_first(Some((&["MetadataPlugin", "TheMovieDb"][..], &["MetadataPlugin", "TheMovieDb"][..])), None, "Plugin.", Some(&[][..]))]
    #[case::ranked_last(Some((&["MetadataPlugin", "TheMovieDb"][..], &["TheMovieDb", "MetadataPlugin"][..])), None, "Decoy.", Some(&["Tmdb"][..]))]
    #[case::nothing_saved(None, None, "Plugin.", Some(&[][..]))]
    #[case::identified(Some((&["MetadataPlugin", "TheMovieDb"][..], &["TheMovieDb", "MetadataPlugin"][..])), Some("metadataplugin"), "Plugin.", Some(&["Imdb"][..]))]
    #[case::tmdb_unticked(Some((&["MetadataPlugin"][..], &[][..])), None, "Plugin.", Some(&[][..]))]
    #[case::unticked(Some((&["TheMovieDb"][..], &["MetadataPlugin", "TheMovieDb"][..])), None, "Decoy.", None)]
    #[case::nothing_ticked(Some((&[][..], &[][..])), None, "Stored.", None)]
    #[tokio::test]
    async fn a_box_set_asks_the_plugins_its_library_ticks_at_their_rank(
        #[case] saved: Option<(&[&str], &[&str])>,
        #[case] identified_by: Option<&str>,
        #[case] overview: &str,
        #[case] ids_at_its_turn: Option<&[&str]>,
    ) {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let library_id = Uuid::new_v4();
        let mut stored = row("Movies.BoxSet", "Matrix");
        stored.top_parent_id = Some(library_id.to_string());
        stored.path = Some("/data/collections/Matrix [boxset]".to_owned());
        stored.production_year = Some(1999);
        stored.overview = Some("Stored.".to_owned());
        let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
        let options =
            saved.map_or_default(|(enabled, order)| fetchers_of("BoxSet", enabled, order));
        let mgr = mgr.with_virtual_folders(Arc::new(FakeLibraries {
            item_id: library_id,
            options,
        }));
        let (plugin, mgr) = MetadataPlugin::attach(mgr, &["BoxSet"], true, false);
        let chosen = identified_by.map(|provider| RemoteSearchResult {
            name: Some("The Matrix Collection".to_owned()),
            production_year: Some(2021),
            search_provider_name: Some(provider.to_owned()),
            provider_ids: Some(indexmap::IndexMap::from([(
                "Imdb".to_owned(),
                "tt0133093".to_owned(),
            )])),
            ..RemoteSearchResult::default()
        });
        mgr.refresh_full_item(
            item_id,
            &MetadataRefreshOptions {
                search_result: chosen,
                ..full_metadata_refresh()
            },
        )
        .await
        .expect("refresh");

        let row = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("saved");
        assert_eq!(row.overview.as_deref(), Some(overview));
        assert_eq!(
            row.tagline.as_deref(),
            ids_at_its_turn.map(|_| "Plugin tagline.")
        );
        assert!(row.date_last_refreshed.is_some(), "no provider failed");
        let asked = plugin.asked();
        let Some(ids) = ids_at_its_turn else {
            assert!(asked.is_empty(), "{asked:?}");
            return;
        };
        let [request] = asked.as_slice() else {
            panic!("asked once: {asked:?}");
        };
        let (name, year) = if identified_by.is_some() {
            ("The Matrix Collection", Some(2021))
        } else {
            ("Matrix", Some(1999))
        };
        assert_eq!(request.item_id, item_id);
        assert_eq!(request.kind, "BoxSet");
        assert_eq!(request.name, name);
        assert_eq!(request.production_year, year);
        assert_eq!(
            request.path.as_deref(),
            Some("/data/collections/Matrix [boxset]")
        );
        let known: Vec<&str> = request
            .provider_ids
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(known, ids);
    }

    /// gl-1773: an item in no library (a person, a genre) takes upstream's `new
    /// LibraryOptions()` (`LibraryManager.GetLibraryOptions`), so the server-wide
    /// options decide: a source runs unless they disable it. A named source is
    /// asked only about a kind it declares, as a provider in Jellyfin is typed
    /// by the kind it serves; one without `provider-info` declares none and is
    /// asked about a person but not a playlist. A locked item, an extra and a
    /// channel's item ask nobody.
    #[rstest::rstest]
    #[case::person("Person", &["Person"], true, &[], "nothing", true)]
    #[case::genre("Genre", &["Genre"], true, &[], "nothing", true)]
    #[case::disabled_server_wide("Person", &["Person"], true, &["MetadataPlugin"], "nothing", false)]
    #[case::kind_not_declared("Person", &["Movie"], true, &[], "nothing", false)]
    #[case::unnamed("Person", &[], false, &["MetadataPlugin"], "nothing", true)]
    #[case::unnamed_box_set("BoxSet", &[], false, &[], "nothing", true)]
    #[case::unnamed_playlist("Playlist", &[], false, &[], "nothing", false)]
    #[case::locked("Person", &["Person"], true, &[], "locked", false)]
    #[case::extra("Video", &["Video"], true, &[], "extra", false)]
    #[case::channel_item("Video", &["Video"], true, &[], "channel", false)]
    #[tokio::test]
    async fn an_item_in_no_library_asks_plugins_by_the_server_wide_options(
        #[case] kind: &str,
        #[case] declared: &[&str],
        #[case] gated: bool,
        #[case] disabled: &[&str],
        #[case] refusal: &str,
        #[case] is_asked: bool,
    ) {
        let server = crate::mock_http::MockServer::start(vec![]).await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let mut stored = row(kind, "Ada");
        match refusal {
            "locked" => stored.is_locked = true,
            "extra" => stored.extra_type = Some(1),
            "channel" => stored.channel_id = Some(Uuid::max().to_string()),
            _ => {}
        }
        let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
        let options = vec![MetadataOptions {
            item_type: Some(kind.to_owned()),
            disabled_metadata_fetchers: disabled.iter().map(|n| (*n).to_owned()).collect(),
            ..MetadataOptions::default()
        }];
        let mgr = mgr.with_metadata_options(move || options.clone());
        let (plugin, mgr) = MetadataPlugin::attach(mgr, declared, gated, false);
        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");
        let asked: Vec<String> = plugin.asked().into_iter().map(|item| item.kind).collect();
        assert_eq!(asked, if is_asked { vec![kind] } else { vec![] });
        let overview = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .and_then(|row| row.overview.clone());
        assert_eq!(overview.as_deref(), is_asked.then_some("Plugin."));
    }

    /// gl-1773: a plugin that fails is a provider that failed: TheMovieDb's
    /// answer is saved and the refresh is left unstamped, so the next one asks
    /// again. A field the user locked keeps its value whoever answers.
    #[rstest::rstest]
    #[case::fails(true, &[], "Decoy.", false)]
    #[case::overview_locked(false, &[MetadataField::Overview], "Stored.", true)]
    #[tokio::test]
    async fn a_failing_plugin_or_a_locked_field_costs_a_box_set_nothing(
        #[case] fails: bool,
        #[case] locked_fields: &[MetadataField],
        #[case] overview: &str,
        #[case] stamped: bool,
    ) {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let mut stored = row("Movies.BoxSet", "Matrix");
        stored.overview = Some("Stored.".to_owned());
        let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::default());
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(item_id, locked_fields.to_vec())]),
            ..RecordingStore::default()
        });
        let mgr = mgr.with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        let (plugin, mgr) = MetadataPlugin::attach(mgr, &["BoxSet"], true, fails);
        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("a plugin never fails the refresh");
        assert_eq!(plugin.asked().len(), 1);
        let saved = store.saved.lock().expect("lock");
        let row = saved.last().expect("saved");
        assert_eq!(row.overview.as_deref(), Some(overview));
        assert_eq!(row.name.as_deref(), Some("Wrong Collection"));
        assert_eq!(row.date_last_refreshed.is_some(), stamped);
    }

    /// `TmdbBoxSetProvider.GetMetadata` (`TmdbBoxSetProvider.cs:102-109`): a box
    /// set with no Tmdb id searches by `ParseName`, then `TmdbUtils.CleanName`,
    /// and the hit fills the box set. A name holding two years keeps the first:
    /// `CleanDateTimes` is greedy, so only the last year comes out of it.
    #[rstest::rstest]
    #[case::year_suffix("Harry Potter (2001)", "Harry Potter")]
    #[case::year_range("Harry Potter (2001-2011)", "Harry Potter 2001")]
    #[case::release_tag("Alien 4K", "Alien")]
    #[case::punctuation("Star Wars: Saga", "Star Wars Saga")]
    #[case::plain("Matrix", "Matrix")]
    #[tokio::test]
    async fn a_box_set_with_no_id_searches_by_its_parsed_and_cleaned_name(
        #[case] name: &str,
        #[case] query: &str,
    ) {
        let (server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) = box_set_manager(row("Movies.BoxSet", name), tmdb, Arc::clone(&store));

        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");

        assert_eq!(
            server.query_values("/search/collection", "query"),
            vec![query.to_owned()]
        );
        let saved = store.saved.lock().expect("lock");
        assert_eq!(saved[0].overview.as_deref(), Some("Decoy."));
    }

    /// A refresh re-derives the by-name index from the row it just wrote.
    ///
    /// C# does both halves in one call: `BaseItemRepository.SaveItems` saves
    /// the row and then rewrites `ItemValues`/`ItemValuesMap` for it (v10.11.8
    /// `BaseItemRepository.cs:674-735`, unchanged on master).
    #[tokio::test]
    async fn a_refresh_reindexes_the_rows_item_values() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let mut stored = row("Movies.BoxSet", "Matrix");
        stored.tags = Some("Keanu".to_owned());
        let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())]);

        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");

        let saved = store.saved.lock().expect("lock");
        let written = saved.last().expect("a row was saved").clone();
        drop(saved);
        let reindexed = store.item_values.lock().expect("lock");
        let (id, values) = reindexed.last().expect("the index was rewritten").clone();
        assert_eq!(id, item_id);
        assert_eq!(
            values,
            super::item_values_of(&written),
            "the index is derived from the row that was just saved"
        );
        assert!(
            values.contains(&(4, "Keanu".to_owned())),
            "the kept tag is indexed: {values:?}"
        );
    }

    /// A plain refresh of a box set that already carries its TMDB id fetches
    /// that collection instead of re-searching by name.
    #[tokio::test]
    async fn refresh_prefers_the_items_stored_external_id_over_a_title_search() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) =
            box_set_manager(row("Movies.BoxSet", "Matrix"), tmdb, Arc::clone(&store));
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(item_id, vec![("tmdb".to_owned(), "2344".to_owned())]);

        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");

        assert!(store.replaced.lock().expect("lock").is_empty());
        let saved = store.saved.lock().expect("lock");
        assert_eq!(saved[0].overview.as_deref(), Some("Neo."));
    }

    #[tokio::test]
    async fn refresh_without_any_id_falls_back_to_the_title_search() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) =
            box_set_manager(row("Movies.BoxSet", "Matrix"), tmdb, Arc::clone(&store));

        mgr.refresh_full_item(item_id, &full_metadata_refresh())
            .await
            .expect("refresh");

        let saved = store.saved.lock().expect("lock");
        assert_eq!(saved[0].overview.as_deref(), Some("Decoy."));
        // The id the search resolved is recorded, so the next refresh pins it.
        assert_eq!(
            *store.replaced.lock().expect("lock"),
            vec![(item_id, vec![("Tmdb".to_owned(), "999".to_owned())])]
        );
        assert_eq!(
            *store.recovered.lock().expect("lock"),
            vec![(item_id, vec![("Tmdb".to_owned(), "999".to_owned())])],
            "recovery sees the newly persisted provider IDs"
        );
    }

    /// The single-item refresh runs its provider by upstream's decision
    /// (`GetProviders`, shared with the scan through `refresh_plan`) and
    /// merges by upstream's mode rules (`metadata_merge::merge_refresh`):
    /// "Scan for new and updated files" (Default) asks TMDB nothing about a
    /// box set already refreshed — and on its first refresh replaces what TMDB
    /// returned and keeps the rest; "Search for missing metadata" only fills
    /// what is empty; "Replace all metadata" replaces and — with
    /// `RemoveOldMetadata` — clears what TMDB did not return. A locked field
    /// survives every mode; an edit without a lock survives only the fill.
    #[rstest::rstest]
    #[case::default(Mode::Default, false, true, "Stored name", "My overview", Some("Kept"))]
    #[case::default_first(
        Mode::Default,
        false,
        false,
        "Provider name",
        "My overview",
        Some("Kept")
    )]
    #[case::search_missing(
        Mode::FullRefresh,
        false,
        true,
        "Stored name",
        "My overview",
        Some("Kept")
    )]
    #[case::replace_all(Mode::FullRefresh, true, true, "Provider name", "My overview", None)]
    #[tokio::test]
    async fn a_box_set_refresh_merges_by_mode_and_honours_locks(
        #[case] mode: Mode,
        #[case] replace_all: bool,
        #[case] refreshed: bool,
        #[case] name: &str,
        #[case] overview: &str,
        #[case] tags: Option<&str>,
    ) {
        let server = crate::mock_http::MockServer::start(vec![(
            "/collection/2344",
            r#"{"id":2344,"name":"Provider name","overview":"Provider overview"}"#.to_owned(),
        )])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let mut stored = row("Movies.BoxSet", "Stored name");
        stored.overview = Some("My overview".to_owned());
        stored.tags = Some("Kept".to_owned());
        stored.date_last_refreshed = refreshed.then(chrono::Utc::now);
        let item_id = Uuid::new_v4();
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(item_id, vec![MetadataField::Overview])]),
            ..RecordingStore::default()
        });
        stored.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, stored)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())]);

        let options =
            MetadataRefreshOptions::for_item_refresh(mode, Mode::None, replace_all, false, false);
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("refresh");

        let saved = store.saved.lock().expect("lock").clone();
        let saved = saved.last().expect("saved");
        assert_eq!(saved.name.as_deref(), Some(name), "{mode:?}");
        assert_eq!(saved.overview.as_deref(), Some(overview), "locked: kept");
        assert_eq!(saved.tags.as_deref(), tags, "{mode:?}");
        assert!(saved.date_last_refreshed.is_some());
    }

    /// A manager over one `kind` row named `name` with `ids` stored, wired with
    /// `tmdb` plus whatever other clients `wire` attaches.
    fn image_manager(
        kind: &str,
        name: &str,
        ids: &[(&str, &str)],
        tmdb: Arc<crate::tmdb::TmdbClient>,
        wire: impl FnOnce(LocalProviderManager) -> LocalProviderManager,
    ) -> (Uuid, LocalProviderManager) {
        let item_id = Uuid::new_v4();
        let mut entity = row(kind, name);
        entity.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, entity)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store.stored_ids.lock().expect("lock").insert(
            item_id,
            ids.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        );
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(store, std::env::temp_dir());
        (item_id, wire(mgr))
    }

    /// The automatic TMDb pick ranks like `GetImages`: requested, then English
    /// (even rated lower), then untagged, then other languages.
    #[test]
    fn tmdb_download_images_rank_english_above_untagged() {
        let image = |url: &str, language: Option<&str>, rating: f64| crate::tmdb::TmdbImage {
            community_rating: Some(rating),
            language: language.map(str::to_owned),
            ..super::plain_image(ImageType::Primary, url.to_owned())
        };
        let images = vec![
            image("fr", Some("fr"), 9.0),
            image("untagged", None, 8.0),
            image("en", Some("en"), 1.0),
            image("de", Some("de"), 0.5),
        ];
        let urls: Vec<String> = crate::tmdb::ordered_download_images(images, "de")
            .into_iter()
            .map(|image| image.url)
            .collect();
        assert_eq!(urls, ["de", "en", "untagged", "fr"]);
    }

    const TMDB_MIXED_LANGUAGE_IMAGES: &str = r#"{"posters":[
        {"file_path":"/de.jpg","iso_639_1":"de","vote_average":9.9,"vote_count":900},
        {"file_path":"/en.jpg","iso_639_1":"en","vote_average":2.0,"vote_count":2},
        {"file_path":"/none.jpg","vote_average":1.0,"vote_count":1},
        {"file_path":"/sv.jpg","iso_639_1":"sv","vote_average":8.0,"vote_count":80}
    ]}"#;

    /// `ProviderManager.GetImages`: unless `IncludeAllLanguages`, drop every
    /// image whose language is neither blank, nor the preferred one, nor
    /// English — then order by the language ladder. Ferrofin returned the
    /// provider's raw list unfiltered and unsorted, which is why
    /// `GET /Items/{id}/RemoteImages` served 497 images where 10.11.8 served
    /// 139, in a different order.
    #[tokio::test]
    async fn remote_images_filter_and_order_by_preferred_language() {
        let tmdb_server = crate::mock_http::MockServer::always(TMDB_MIXED_LANGUAGE_IMAGES).await;
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "Parity",
            &[("Tmdb", "550")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&tmdb_server.base_url)),
            |mgr| mgr,
        );

        // Default query: no `PreferredMetadataLanguage` anywhere, so the chain
        // ends at the C# server default, "en".
        let filtered = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .expect("images");
        let urls: Vec<&str> = filtered.iter().filter_map(|i| i.url.as_deref()).collect();
        assert_eq!(
            urls,
            [
                "https://image.tmdb.org/t/p/original/en.jpg",
                "https://image.tmdb.org/t/p/original/none.jpg",
            ],
            "de and sv are filtered out; en (rank 4) precedes untagged (rank 2)"
        );

        // `IncludeAllLanguages` keeps everything — still ordered.
        let all = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    include_all_languages: true,
                    ..RemoteImageQuery::default()
                },
            )
            .await
            .expect("images");
        let all_urls: Vec<&str> = all.iter().filter_map(|i| i.url.as_deref()).collect();
        assert_eq!(
            all_urls,
            [
                "https://image.tmdb.org/t/p/original/en.jpg",
                "https://image.tmdb.org/t/p/original/none.jpg",
                // rank 0, so the 9.9-rated German poster sorts LAST despite
                // having the best rating and vote count.
                "https://image.tmdb.org/t/p/original/de.jpg",
                "https://image.tmdb.org/t/p/original/sv.jpg",
            ]
        );
    }

    /// A season and an episode both hop to the parent series for TMDB
    /// artwork (`TmdbSeasonImageProvider` / `TmdbEpisodeImageProvider`, both
    /// `Order = 1`, both `[Primary]`). Ferrofin listed NO provider for a season
    /// and only OMDb (`Order = 90`) for an episode.
    #[tokio::test]
    async fn season_and_episode_offer_tmdb_images_from_the_parent_series() {
        let tmdb_server = crate::mock_http::MockServer::start(vec![
            (
                "/season/1/episode/2/images",
                r#"{"stills":[{"file_path":"/still.jpg"}]}"#.to_owned(),
            ),
            (
                "/season/1/images",
                r#"{"posters":[{"file_path":"/season.jpg"}]}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&tmdb_server.base_url));

        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Parity Show");
        series.id = series_id.to_string();
        let season_id = Uuid::new_v4();
        let mut season = row("TV.Season", "Season 1");
        season.id = season_id.to_string();
        season.series_id = Some(series_id.to_string());
        season.index_number = Some(1);
        let episode_id = Uuid::new_v4();
        let mut episode = row("TV.Episode", "Ep 2");
        episode.id = episode_id.to_string();
        episode.series_id = Some(series_id.to_string());
        episode.parent_index_number = Some(1);
        episode.index_number = Some(2);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([
                (series_id, series),
                (season_id, season),
                (episode_id, episode),
            ]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(series_id, vec![("Tmdb".to_owned(), "1399".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(store, std::env::temp_dir())
            .with_omdb(Arc::new(crate::omdb::OmdbClient::new("key")));

        // Provider info — `Supports()` is type-only in C#, so both are listed
        // regardless of whether the series carries a TMDB id.
        let season_info = mgr.get_remote_image_provider_info(season_id).await.unwrap();
        let names: Vec<&str> = season_info
            .iter()
            .filter_map(|i| i.name.as_deref())
            .collect();
        assert_eq!(names, ["TheMovieDb"]);
        assert_eq!(season_info[0].supported_images, [ImageType::Primary]);

        let episode_info = mgr
            .get_remote_image_provider_info(episode_id)
            .await
            .unwrap();
        let ep_names: Vec<&str> = episode_info
            .iter()
            .filter_map(|i| i.name.as_deref())
            .collect();
        assert_eq!(
            ep_names,
            ["TheMovieDb", "The Open Movie Database"],
            "TMDB Order=1 precedes OMDb Order=90"
        );

        // …and the artwork itself comes back, keyed off the SERIES tmdb id.
        let season_images = mgr
            .get_available_remote_images(season_id, &RemoteImageQuery::default())
            .await
            .expect("season images");
        assert_eq!(
            season_images
                .iter()
                .map(|i| (i.url.as_deref(), i.type_))
                .collect::<Vec<_>>(),
            [(
                Some("https://image.tmdb.org/t/p/original/season.jpg"),
                ImageType::Primary
            )]
        );
        let episode_images = mgr
            .get_available_remote_images(episode_id, &RemoteImageQuery::default())
            .await
            .expect("episode images");
        assert_eq!(
            episode_images
                .iter()
                .map(|i| (i.url.as_deref(), i.type_))
                .collect::<Vec<_>>(),
            [(
                Some("https://image.tmdb.org/t/p/original/still.jpg"),
                ImageType::Primary
            )],
            "stills map to Primary, like ConvertStillsToRemoteImageInfo"
        );
    }

    /// `TmdbEpisodeImageProvider` asks `GetEpisodeAsync` in the series'
    /// display order with no language (gl-1784): an episode of a DVD-ordered
    /// series is offered the stills of the aired episode its group maps it to,
    /// here S01E02 to aired S03E07.
    #[tokio::test]
    async fn an_episode_offers_the_stills_of_its_aired_numbers_in_its_order() {
        let tmdb_server = crate::mock_http::MockServer::start(vec![
            (
                "/tv/1399/episode_groups",
                r#"{"results": [{"id": "dvd1", "type": 3}]}"#.to_owned(),
            ),
            (
                "/tv/episode_group/dvd1",
                r#"{"groups": [{"order": 1, "episodes": [
                    {"order": 1, "season_number": 3, "episode_number": 7}]}]}"#
                    .to_owned(),
            ),
            (
                "/season/3/episode/7/images",
                r#"{"stills":[{"file_path":"/dvd-still.jpg"}]}"#.to_owned(),
            ),
            (
                "/season/1/episode/2/images",
                r#"{"stills":[{"file_path":"/aired-still.jpg"}]}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&tmdb_server.base_url));
        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Parity Show");
        series.id = series_id.to_string();
        series.data = Some(r#"{"DisplayOrder":"dvd"}"#.to_owned());
        let episode_id = Uuid::new_v4();
        let mut episode = row("TV.Episode", "Ep 2");
        episode.id = episode_id.to_string();
        episode.series_id = Some(series_id.to_string());
        episode.parent_index_number = Some(1);
        episode.index_number = Some(2);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series), (episode_id, episode)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(series_id, vec![("Tmdb".to_owned(), "1399".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(store, std::env::temp_dir());

        let images = mgr
            .get_available_remote_images(episode_id, &RemoteImageQuery::default())
            .await
            .expect("episode images");
        assert_eq!(
            images.iter().map(|i| i.url.as_deref()).collect::<Vec<_>>(),
            [Some("https://image.tmdb.org/t/p/original/dvd-still.jpg")]
        );
        assert_eq!(
            tmdb_server.query_values("/tv/episode_group/dvd1", "language"),
            Vec::<String>::new(),
            "no language, as the image provider passes none"
        );
    }

    const FANART_SEASONS: &str = r#"{
        "seasonposter":[{"url":"https://f/poster-1.jpg","lang":"en","season":"1","likes":"4"},
                        {"url":"https://f/poster-2.jpg","lang":"en","season":"2","likes":"9"}],
        "seasonbanner":[{"url":"https://f/banner-1.jpg","season":"1"}],
        "showbackground":[{"url":"https://f/bg-all.jpg","season":"all"}]}"#;

    /// `SeasonProvider` is listed for a season (`Backdrop, Thumb, Banner,
    /// Primary`) and returns the series' fanart document filtered to the
    /// season's number, keyed by the SERIES' Tvdb id.
    #[tokio::test]
    async fn a_season_offers_fanart_artwork_filtered_to_its_number() {
        let fanart =
            crate::mock_http::MockServer::start(vec![("/tv/121361", FANART_SEASONS.to_owned())])
                .await;
        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Parity Show");
        series.id = series_id.to_string();
        let season_id = Uuid::new_v4();
        let mut season = row("TV.Season", "Season 1");
        season.id = season_id.to_string();
        season.series_id = Some(series_id.to_string());
        season.index_number = Some(1);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series), (season_id, season)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(series_id, vec![("Tvdb".to_owned(), "121361".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_image_store(store, std::env::temp_dir())
            .with_fanart(Arc::new(
                crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
            ));

        let info = mgr.get_remote_image_provider_info(season_id).await.unwrap();
        let fanart_info = info
            .iter()
            .find(|i| i.name.as_deref() == Some("FanArt"))
            .expect("FanArt is offered for a season");
        assert_eq!(
            fanart_info.supported_images,
            [
                ImageType::Backdrop,
                ImageType::Thumb,
                ImageType::Banner,
                ImageType::Primary
            ]
        );

        let images = mgr
            .get_available_remote_images(season_id, &RemoteImageQuery::default())
            .await
            .expect("season images");
        let mut found: Vec<_> = images
            .iter()
            .filter(|i| i.provider_name.as_deref() == Some("FanArt"))
            .map(|i| (i.url.as_deref().unwrap_or_default(), i.type_))
            .collect();
        found.sort_unstable_by_key(|(url, _)| *url);
        assert_eq!(
            found,
            [
                ("https://f/banner-1.jpg", ImageType::Banner),
                ("https://f/poster-1.jpg", ImageType::Primary),
            ],
            "season 1 only; the 'all' background and season 2's poster are not its own"
        );
    }

    /// fanart.tv's candidates are rated by likes (`RatingType.Likes`, which
    /// jellyfin-web prints as "N likes"), and carry the plugin's fixed size and
    /// `/bigpreview/` thumbnail; TheMovieDb's stay `Score`.
    #[tokio::test]
    async fn fanart_candidates_are_rated_by_likes() {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/movie/603/images",
                r#"{"posters":[{"file_path":"/p.jpg","iso_639_1":"en","vote_average":5.0}]}"#
                    .to_owned(),
            ),
            (
                "/movies/603",
                r#"{"hdmovielogo":[{"url":"https://assets.fanart.tv/fanart/l.png","lang":"en","likes":"3"}]}"#
                    .to_owned(),
            ),
        ])
        .await;
        let base = server.base_url.clone();
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "The Matrix",
            &[("Tmdb", "603")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&base)),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&base),
                ))
            },
        );
        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let fanart = images
            .iter()
            .find(|i| i.provider_name.as_deref() == Some("FanArt"))
            .expect("a fanart.tv candidate");
        assert_eq!(fanart.rating_type, ferrofin_model::dto::RatingType::Likes);
        assert_eq!(fanart.community_rating, Some(3.0));
        assert_eq!((fanart.width, fanart.height), (Some(800), Some(310)));
        assert_eq!(
            fanart.thumbnail_url.as_deref(),
            Some("https://assets.fanart.tv/bigpreview/l.png")
        );
        let tmdb = images
            .iter()
            .find(|i| i.provider_name.as_deref() == Some("TheMovieDb"))
            .expect("a TMDb candidate");
        assert_eq!(tmdb.rating_type, ferrofin_model::dto::RatingType::Score);
    }

    /// `GetAvailableRemoteImages` narrows to `ProviderName` only when it is not
    /// empty (`IsNullOrEmpty`, no trim): a blank name matches no provider.
    #[tokio::test]
    async fn a_blank_provider_name_matches_no_provider() {
        let server = crate::mock_http::MockServer::always(
            r#"{"posters":[{"file_path":"/p.jpg","iso_639_1":"en"}]}"#,
        )
        .await;
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "The Matrix",
            &[("Tmdb", "603")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url)),
            |mgr| mgr,
        );
        let query = |name: &str| RemoteImageQuery {
            provider_name: name.to_owned(),
            ..RemoteImageQuery::default()
        };
        let all = mgr
            .get_available_remote_images(item_id, &query(""))
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let blank = mgr
            .get_available_remote_images(item_id, &query(" "))
            .await
            .unwrap();
        assert!(blank.is_empty(), "{blank:?}");
    }

    /// The Fanart plugin's `AlbumProvider` needs only the album artist's id and
    /// finds the album by its release id when it has no release group.
    #[tokio::test]
    async fn a_music_albums_fanart_artwork_is_found_by_its_release_id() {
        let fanart = crate::mock_http::MockServer::always(FANART_MUSIC).await;
        let (item_id, mgr) = image_manager(
            "Audio.MusicAlbum",
            "Kind of Blue",
            &[
                ("MusicBrainzAlbum", "RG-1"),
                ("MusicBrainzAlbumArtist", "artist-mbid"),
            ],
            Arc::new(crate::tmdb::TmdbClient::new()),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
                ))
            },
        );
        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let urls: Vec<&str> = images.iter().filter_map(|i| i.url.as_deref()).collect();
        assert_eq!(urls, ["https://f/cover.jpg", "https://f/cd.png"]);
    }

    /// `TmdbUtils.GetImageLanguage` labels an untagged TMDb image (`xx`, or no
    /// tag) `""`, which the API answers as `"Language": ""`; an untagged
    /// backdrop stays a `Backdrop` and ranks below English.
    #[tokio::test]
    async fn untagged_tmdb_candidates_answer_an_empty_language() {
        let server = crate::mock_http::MockServer::always(
            r#"{"backdrops":[{"file_path":"/none.jpg","iso_639_1":"xx"},
                             {"file_path":"/bare.jpg"},
                             {"file_path":"/en.jpg","iso_639_1":"en"}]}"#,
        )
        .await;
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "The Matrix",
            &[("Tmdb", "603")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url)),
            |mgr| mgr,
        );
        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let shape: Vec<(Option<&str>, ImageType)> = images
            .iter()
            .map(|i| (i.language.as_deref(), i.type_))
            .collect();
        assert_eq!(
            shape,
            [
                (Some("en"), ImageType::Thumb),
                (Some(""), ImageType::Backdrop),
                (Some(""), ImageType::Backdrop),
            ]
        );
        let json = serde_json::to_value(&images[1]).unwrap();
        assert_eq!(json["Language"], "");
    }

    const FANART_MUSIC: &str = r#"{"artistthumb":[{"url":"https://f/thumb.jpg","likes":"5"}],"musicbanner":[{"url":"https://f/banner.jpg"}],"albums":[{"release_group_id":"rg-1","albumcover":[{"url":"https://f/cover.jpg"}],"cdart":[{"url":"https://f/cd.png"}]}]}"#;
    const AUDIODB_ARTIST: &str = r#"{"artists":[{"strArtistThumb":"https://a/thumb.jpg","strArtistLogo":"https://a/logo.png","strArtistFanart":"https://a/fan.jpg"}]}"#;
    const AUDIODB_ALBUM: &str =
        r#"{"album":[{"strAlbumThumb":"https://a/cover.jpg","strAlbumCDart":"https://a/cd.png"}]}"#;

    /// `AudioDbArtistImageProvider.GetImages` (v12.4) asks `GetArtist`, which
    /// looks an artist with no MusicBrainz id up by its `AudioDbArtist` id.
    #[tokio::test]
    async fn an_artist_without_a_musicbrainz_id_gets_theaudiodb_images_by_its_own_id() {
        let audiodb = crate::mock_http::MockServer::always(AUDIODB_ARTIST).await;
        let (item_id, mgr) = image_manager(
            "Audio.MusicArtist",
            "Miles Davis",
            &[("AudioDbArtist", "113159")],
            Arc::new(crate::tmdb::TmdbClient::new()),
            |mgr| {
                mgr.with_audiodb(Arc::new(crate::audiodb::AudioDbClient::with_base_url(
                    &audiodb.base_url,
                )))
            },
        );
        let all = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let types: Vec<ImageType> = all.iter().map(|i| i.type_).collect();
        assert_eq!(
            types,
            [ImageType::Primary, ImageType::Logo, ImageType::Backdrop]
        );
        assert_eq!(audiodb.query_values("/artist.php", "i"), ["113159"]);
        assert_eq!(
            audiodb.query_values("/artist-mb.php", "i"),
            Vec::<String>::new()
        );
    }

    #[tokio::test]
    async fn music_artist_remote_images_come_from_audiodb_and_fanart() {
        let fanart = crate::mock_http::MockServer::always(FANART_MUSIC).await;
        let audiodb = crate::mock_http::MockServer::always(AUDIODB_ARTIST).await;
        let (item_id, mgr) = image_manager(
            "Audio.MusicArtist",
            "Miles Davis",
            &[("MusicBrainzArtist", "artist-mbid")],
            Arc::new(crate::tmdb::TmdbClient::new()),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
                ))
                .with_audiodb(Arc::new(
                    crate::audiodb::AudioDbClient::with_base_url(&audiodb.base_url),
                ))
            },
        );

        // Provider info: both providers, each with its C# `GetSupportedImages`.
        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        let names: Vec<&str> = info.iter().filter_map(|i| i.name.as_deref()).collect();
        assert_eq!(names, ["FanArt", "TheAudioDB"]);
        assert_eq!(
            info[1].supported_images,
            [
                ImageType::Primary,
                ImageType::Logo,
                ImageType::Banner,
                ImageType::Backdrop
            ]
        );
        assert_eq!(
            info[0].supported_images,
            [
                ImageType::Primary,
                ImageType::Logo,
                ImageType::Art,
                ImageType::Banner,
                ImageType::Backdrop
            ]
        );

        // All images, in provider order, each stamped with its provider.
        let all = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let by_provider: Vec<(&str, ImageType)> = all
            .iter()
            .map(|i| (i.provider_name.as_deref().unwrap_or_default(), i.type_))
            .collect();
        assert_eq!(
            by_provider,
            [
                ("FanArt", ImageType::Primary),
                ("FanArt", ImageType::Banner),
                ("TheAudioDB", ImageType::Primary),
                ("TheAudioDB", ImageType::Logo),
                ("TheAudioDB", ImageType::Backdrop),
            ]
        );

        // `ProviderName` narrows to one provider (case-insensitively) …
        let only_fanart = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::new("fanart".to_owned()))
            .await
            .unwrap();
        assert_eq!(only_fanart.len(), 2);
        assert!(
            only_fanart
                .iter()
                .all(|i| i.provider_name.as_deref() == Some("FanArt"))
        );
        // … and `ImageType` narrows within it.
        let banners = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    provider_name: "FanArt".to_owned(),
                    image_type: Some(ImageType::Banner),
                    ..RemoteImageQuery::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(banners.len(), 1);
        assert_eq!(banners[0].url.as_deref(), Some("https://f/banner.jpg"));
        // An unknown provider name yields nothing.
        let available_remote_images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::new("Nope".to_owned()))
            .await
            .unwrap();
        assert!(
            available_remote_images.is_empty(),
            "{available_remote_images:?}"
        );
    }

    /// A plugin's image source.
    struct ListedArtwork {
        enabled: bool,
        /// The languages of the logos it offers after its one poster; `None`
        /// fails.
        logos: Option<&'static [Option<&'static str>]>,
        /// How long it takes to answer.
        delay: Duration,
        asked: Mutex<Vec<ferrofin_traits::providers::DynamicMetadataLookup>>,
    }

    impl Default for ListedArtwork {
        fn default() -> Self {
            Self {
                enabled: true,
                logos: Some(&[Some("sv"), None, Some("en")]),
                delay: Duration::ZERO,
                asked: Mutex::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::providers::DynamicMetadataProvider for ListedArtwork {
        fn name(&self) -> &'static str {
            "ArtworkPlugin"
        }
        fn library_gated(&self) -> bool {
            true
        }
        async fn is_enabled(&self) -> bool {
            self.enabled
        }
        async fn lookup(
            &self,
            _: &ferrofin_traits::providers::DynamicMetadataLookup,
        ) -> Result<Option<ferrofin_traits::providers::DynamicMetadataResult>, ServiceError>
        {
            Ok(None)
        }
        fn image_types(&self, kind: &str) -> &[ImageType] {
            if kind == "Movie" {
                &[ImageType::Primary, ImageType::Logo]
            } else {
                &[]
            }
        }
        async fn images(
            &self,
            item: &ferrofin_traits::providers::DynamicMetadataLookup,
        ) -> Result<Vec<RemoteImageInfo>, ServiceError> {
            self.asked.lock().expect("lock").push(item.clone());
            tokio::time::sleep(self.delay).await;
            let logos = self.logos.ok_or_else(|| ServiceError::backend("no"))?;
            let image = |type_, name: &str, language: Option<&str>| RemoteImageInfo {
                type_,
                // jellyfin-web puts the address into the page as it is.
                url: Some(format!("https://art.example/it's/{name}")),
                language: language.map(str::to_owned),
                ..Default::default()
            };
            let logos = logos
                .iter()
                .map(|language| image(ImageType::Logo, language.unwrap_or("none"), *language));
            Ok(std::iter::once(image(ImageType::Primary, "poster", None))
                .chain(logos)
                .collect())
        }
        fn answer_limit(&self) -> Duration {
            Duration::from_millis(200)
        }
    }

    /// The names of the images a listing gives, each with its provider's.
    async fn listed(
        mgr: &LocalProviderManager,
        item_id: Uuid,
        query: RemoteImageQuery,
    ) -> Vec<(String, String)> {
        let images = mgr.get_available_remote_images(item_id, &query).await;
        let images = images.expect("images").into_iter().map(|image| {
            let url = image.url.expect("an address");
            assert!(!url.contains('\''), "{url}");
            let name = url.rsplit('/').next().unwrap_or_default().to_owned();
            (image.provider_name.expect("a provider"), name)
        });
        images.collect()
    }

    /// An administrator gets a plugin's images as a provider's own block, by
    /// the rules every block follows. Anyone else gets its name, and it is not
    /// asked.
    #[tokio::test]
    async fn a_plugins_images_are_listed_for_an_administrator() {
        let tmdb = crate::mock_http::MockServer::always(TMDB_MIXED_LANGUAGE_IMAGES).await;
        let plugin = Arc::new(ListedArtwork::default());
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "Parity",
            &[("Tmdb", "550")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&tmdb.base_url)),
            |mgr| mgr.with_dynamic_providers(vec![Arc::clone(&plugin) as Arc<_>]),
        );
        let tmdb = |name: &str| ("TheMovieDb".to_owned(), name.to_owned());
        let ours = |name: &str| ("ArtworkPlugin".to_owned(), name.to_owned());

        let anyone = RemoteImageQuery::default();
        let built_in = [tmdb("en.jpg"), tmdb("none.jpg")];
        assert_eq!(listed(&mgr, item_id, anyone.clone()).await, built_in);
        assert!(plugin.asked.lock().expect("lock").is_empty());

        let administrator = RemoteImageQuery {
            by_administrator: true,
            ..anyone
        };
        assert_eq!(
            listed(&mgr, item_id, administrator.clone()).await,
            [
                tmdb("en.jpg"),
                tmdb("none.jpg"),
                ours("en"),
                ours("poster"),
                ours("none"),
            ],
            "the plugin's Swedish logo is left out"
        );
        {
            let asked = plugin.asked.lock().expect("lock");
            assert_eq!(asked.len(), 1);
            assert_eq!((asked[0].item_id, &*asked[0].kind), (item_id, "Movie"));
            assert_eq!(
                asked[0].provider_ids,
                [("Tmdb".to_owned(), "550".to_owned())]
            );
        }

        let its_logos = RemoteImageQuery {
            provider_name: "artworkplugin".to_owned(),
            image_type: Some(ImageType::Logo),
            include_all_languages: true,
            ..administrator.clone()
        };
        assert_eq!(
            listed(&mgr, item_id, its_logos).await,
            [ours("en"), ours("none"), ours("sv")]
        );
        let its_banners = RemoteImageQuery {
            image_type: Some(ImageType::Banner),
            ..administrator
        };
        assert_eq!(listed(&mgr, item_id, its_banners).await, []);
        let asked = plugin.asked.lock().expect("lock").len();
        assert_eq!(
            asked, 2,
            "it supplies no banner, so it is not asked for one"
        );

        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        let names: Vec<_> = info.iter().filter_map(|i| i.name.as_deref()).collect();
        assert_eq!(names, ["TheMovieDb", "ArtworkPlugin"]);
        assert_eq!(
            info[1].supported_images,
            [ImageType::Primary, ImageType::Logo]
        );
    }

    /// A plugin that fails or takes too long lists nothing, and one that is
    /// disabled or has no images for the item's kind is no provider of it. The
    /// other providers' images are listed all the same.
    #[rstest::rstest]
    #[case::failing("Movies.Movie", ListedArtwork { logos: None, ..Default::default() }, true)]
    #[case::late("Movies.Movie", ListedArtwork { delay: Duration::from_secs(60), ..Default::default() }, true)]
    #[case::disabled("Movies.Movie", ListedArtwork { enabled: false, ..Default::default() }, false)]
    #[case::another_kind("TV.Series", ListedArtwork::default(), false)]
    #[tokio::test]
    async fn a_plugin_without_images_leaves_the_others(
        #[case] kind: &str,
        #[case] plugin: ListedArtwork,
        #[case] named: bool,
    ) {
        let tmdb = crate::mock_http::MockServer::always(TMDB_MIXED_LANGUAGE_IMAGES).await;
        let (item_id, mgr) = image_manager(
            kind,
            "Parity",
            &[("Tmdb", "550")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&tmdb.base_url)),
            |mgr| mgr.with_dynamic_providers(vec![Arc::new(plugin)]),
        );
        let administrator = RemoteImageQuery {
            by_administrator: true,
            ..Default::default()
        };
        let listed = listed(&mgr, item_id, administrator).await;
        let tmdb = |name: &str| ("TheMovieDb".to_owned(), name.to_owned());
        assert_eq!(listed, [tmdb("en.jpg"), tmdb("none.jpg")]);
        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        let of_plugin = |i: &ImageProviderInfo| i.name.as_deref() == Some("ArtworkPlugin");
        assert_eq!(info.iter().any(of_plugin), named);
    }

    #[tokio::test]
    async fn remote_images_ask_the_providers_together() {
        // Neither server answers until both were asked, so a listing asking
        // the providers one after another never returns.
        let gate = Arc::new(tokio::sync::watch::channel(0).0);
        let fanart = crate::mock_http::MockServer::gated(FANART_MUSIC, Arc::clone(&gate), 2).await;
        let audiodb = crate::mock_http::MockServer::gated(AUDIODB_ARTIST, gate, 2).await;
        let (item_id, mgr) = image_manager(
            "Audio.MusicArtist",
            "Miles Davis",
            &[("MusicBrainzArtist", "artist-mbid")],
            Arc::new(crate::tmdb::TmdbClient::new()),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
                ))
                .with_audiodb(Arc::new(
                    crate::audiodb::AudioDbClient::with_base_url(&audiodb.base_url),
                ))
            },
        );

        let all = tokio::time::timeout(
            Duration::from_secs(5),
            mgr.get_available_remote_images(item_id, &RemoteImageQuery::default()),
        )
        .await
        .expect("the image providers were asked one after another")
        .unwrap();
        let by_provider: Vec<&str> = all
            .iter()
            .map(|i| i.provider_name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            by_provider,
            ["FanArt", "FanArt", "TheAudioDB", "TheAudioDB", "TheAudioDB"],
            "each provider's block, in provider order"
        );
    }

    #[tokio::test]
    async fn typed_remote_images_skip_providers_without_the_type() {
        // `GetAvailableRemoteImages` drops the providers whose
        // `GetSupportedImages` lacks the requested type before asking any:
        // TheAudioDB's artist provider lists no Art, so an Art listing never
        // calls it.
        let fanart = crate::mock_http::MockServer::always(FANART_MUSIC).await;
        let audiodb = crate::mock_http::MockServer::always(AUDIODB_ARTIST).await;
        let (item_id, mgr) = image_manager(
            "Audio.MusicArtist",
            "Miles Davis",
            &[("MusicBrainzArtist", "artist-mbid")],
            Arc::new(crate::tmdb::TmdbClient::new()),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
                ))
                .with_audiodb(Arc::new(
                    crate::audiodb::AudioDbClient::with_base_url(&audiodb.base_url),
                ))
            },
        );

        let art = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    image_type: Some(ImageType::Art),
                    ..RemoteImageQuery::default()
                },
            )
            .await
            .unwrap();
        assert!(art.is_empty(), "{art:?}");
        assert_eq!(
            fanart.query_values("/music/artist-mbid", "api_key").len(),
            1,
            "FanArt lists Art, so it is asked"
        );
        assert!(
            audiodb.query_values("/artist-mb.php", "i").is_empty(),
            "TheAudioDB lists no Art, so it is not asked"
        );
    }

    #[tokio::test]
    async fn music_album_remote_images_need_the_release_group_id() {
        let fanart = crate::mock_http::MockServer::always(FANART_MUSIC).await;
        let audiodb = crate::mock_http::MockServer::always(AUDIODB_ALBUM).await;
        let wire = |mgr: LocalProviderManager| {
            mgr.with_fanart(Arc::new(
                crate::fanart::FanartClient::new(None).with_base_url(&fanart.base_url),
            ))
            .with_audiodb(Arc::new(crate::audiodb::AudioDbClient::with_base_url(
                &audiodb.base_url,
            )))
        };
        let (item_id, mgr) = image_manager(
            "Audio.MusicAlbum",
            "Kind of Blue",
            &[
                ("MusicBrainzReleaseGroup", "rg-1"),
                ("MusicBrainzAlbumArtist", "artist-mbid"),
            ],
            Arc::new(crate::tmdb::TmdbClient::new()),
            wire,
        );
        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        assert_eq!(info.len(), 2);
        assert_eq!(
            info[0].supported_images,
            [ImageType::Primary, ImageType::Disc]
        );
        assert_eq!(
            info[1].supported_images,
            [ImageType::Primary, ImageType::Disc]
        );

        let all = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let urls: Vec<&str> = all.iter().filter_map(|i| i.url.as_deref()).collect();
        assert_eq!(
            urls,
            [
                "https://f/cover.jpg",
                "https://f/cd.png",
                "https://a/cover.jpg",
                "https://a/cd.png"
            ]
        );

        // Without the MusicBrainz ids neither provider can look anything up.
        let (bare_id, bare) = image_manager(
            "Audio.MusicAlbum",
            "Kind of Blue",
            &[],
            Arc::new(crate::tmdb::TmdbClient::new()),
            wire,
        );
        assert_eq!(
            bare.get_remote_image_provider_info(bare_id)
                .await
                .unwrap()
                .len(),
            2
        );
        let available_remote_images = bare
            .get_available_remote_images(bare_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        assert!(
            available_remote_images.is_empty(),
            "{available_remote_images:?}"
        );
    }

    #[tokio::test]
    async fn movie_remote_images_list_tmdb_fanart_and_omdb_with_their_supported_types() {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/movie/603/images",
                r#"{"posters":[{"file_path":"/p.jpg","width":1000,"height":1500,"iso_639_1":"en"}],"backdrops":[{"file_path":"/b.jpg"},{"file_path":"/t.jpg","iso_639_1":"en"}],"logos":[{"file_path":"/l.png"}]}"#.to_owned(),
            ),
            (
                "/movies/603",
                r#"{"movieposter":[{"url":"https://f/poster.jpg","lang":"en","likes":"3"}],"hdmovielogo":[{"url":"https://f/logo.png"}]}"#.to_owned(),
            ),
            (
                "i=tt0133093",
                r#"{"Title":"The Matrix","Poster":"https://o/poster.jpg","Response":"True"}"#.to_owned(),
            ),
        ])
        .await;
        let base = server.base_url.clone();
        let (item_id, mgr) = image_manager(
            "Movies.Movie",
            "The Matrix",
            &[("Tmdb", "603"), ("Imdb", "tt0133093")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&base)),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&base),
                ))
                .with_omdb(Arc::new(
                    crate::omdb::OmdbClient::new("key").with_base_url(&base),
                ))
            },
        );

        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        let names: Vec<&str> = info.iter().filter_map(|i| i.name.as_deref()).collect();
        assert_eq!(names, ["TheMovieDb", "FanArt", "The Open Movie Database"]);
        assert_eq!(
            info[0].supported_images,
            [
                ImageType::Primary,
                ImageType::Backdrop,
                ImageType::Logo,
                ImageType::Thumb
            ]
        );
        assert_eq!(info[2].supported_images, [ImageType::Primary]);

        let all = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let shape: Vec<(&str, ImageType, &str)> = all
            .iter()
            .map(|i| {
                (
                    i.provider_name.as_deref().unwrap_or_default(),
                    i.type_,
                    i.url.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                // Within each provider the block is `OrderByLanguageDescending`,
                // so the two `en`-tagged images (rank 4) come before the two
                // untagged ones (rank 2) — NOT the raw poster/backdrop/logo
                // order TMDB returned. All four tie on rating and votes, and
                // the sort is stable, so each rank keeps TMDB's own sequence.
                (
                    "TheMovieDb",
                    ImageType::Primary,
                    "https://image.tmdb.org/t/p/original/p.jpg"
                ),
                // A languaged backdrop is a Thumb (it carries text) — and that
                // language is what floats it above the untagged backdrop.
                (
                    "TheMovieDb",
                    ImageType::Thumb,
                    "https://image.tmdb.org/t/p/original/t.jpg"
                ),
                (
                    "TheMovieDb",
                    ImageType::Backdrop,
                    "https://image.tmdb.org/t/p/original/b.jpg"
                ),
                (
                    "TheMovieDb",
                    ImageType::Logo,
                    "https://image.tmdb.org/t/p/original/l.png"
                ),
                ("FanArt", ImageType::Primary, "https://f/poster.jpg"),
                ("FanArt", ImageType::Logo, "https://f/logo.png"),
                (
                    "The Open Movie Database",
                    ImageType::Primary,
                    "https://o/poster.jpg"
                ),
            ]
        );
        // TMDB's sizes/ratings/languages ride along.
        assert_eq!(all[0].width, Some(1000));
        assert_eq!(all[0].language.as_deref(), Some("en"));
    }

    /// The Fanart plugin's `MovieProvider.Supports`: `item is Movie || item is
    /// BoxSet || item is MusicVideo`. A trailer is none of them, and a box set's
    /// TMDb collection id is asked as `/movies/{id}`.
    #[rstest::rstest]
    #[case::box_set("Movies.BoxSet", &["TheMovieDb", "FanArt"])]
    #[case::music_video("MusicVideo", &["FanArt"])]
    #[case::trailer("Trailer", &["TheMovieDb"])]
    #[tokio::test]
    async fn fanart_movie_artwork_is_offered_for_the_plugins_kinds(
        #[case] kind: &str,
        #[case] providers: &[&str],
    ) {
        let server = crate::mock_http::MockServer::start(vec![(
            "/movies/8091",
            r#"{"hdmovielogo":[{"url":"https://f/logo.png"}]}"#.to_owned(),
        )])
        .await;
        let base = server.base_url.clone();
        let (item_id, mgr) = image_manager(
            kind,
            "Alien",
            &[("Tmdb", "8091")],
            Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&base)),
            |mgr| {
                mgr.with_fanart(Arc::new(
                    crate::fanart::FanartClient::new(None).with_base_url(&base),
                ))
            },
        );
        let info = mgr.get_remote_image_provider_info(item_id).await.unwrap();
        let names: Vec<&str> = info.iter().filter_map(|i| i.name.as_deref()).collect();
        assert_eq!(names, providers);
        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let urls: Vec<&str> = images.iter().filter_map(|i| i.url.as_deref()).collect();
        let expected: &[&str] = if providers.contains(&"FanArt") {
            &["https://f/logo.png"]
        } else {
            &[]
        };
        assert_eq!(urls, expected);
    }

    #[tokio::test]
    async fn refresh_single_item_refreshes_a_person_and_reports_the_verdict() {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/search/person",
                r#"{"results":[{"id":287,"name":"Brad Pitt","profile_path":"/bp.jpg"}]}"#.to_owned(),
            ),
            (
                "/person/287",
                r#"{"id":287,"name":"Brad Pitt","biography":"An actor.","birthday":"1963-12-18","place_of_birth":"Shawnee, Oklahoma, USA","images":{"profiles":[]}}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let item_id = Uuid::new_v4();
        let mut person = row("Person", "Brad Pitt");
        person.id = item_id.to_string();
        // As the people repository writes it: a person's sort key is its name
        // verbatim (`Person.EnableAlphaNumericSorting => false`), its path is
        // its metadata folder, and its `DateModified` the creation time.
        person.sort_name = Some("Brad Pitt".to_owned());
        let folder = tempfile::tempdir().expect("person folder");
        person.path = Some(folder.path().to_string_lossy().into_owned());
        person.date_modified = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, person)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(
                Arc::clone(&store) as Arc<dyn ferrofin_traits::persistence::ItemPersistenceService>,
                std::env::temp_dir(),
            );

        // The "refresh people" task's call: default options = fetch missing.
        let update = mgr
            .refresh_single_item(item_id, &MetadataRefreshOptions::default())
            .await
            .expect("refresh");
        assert_eq!(update, ItemUpdateType::MetadataDownload);
        // The metadata and the profile images read one `/person` response, as
        // `GetPersonAsync`'s cache serves both upstream (gl-1250).
        assert_eq!(
            server
                .query_values("/person/287", "append_to_response")
                .len(),
            1
        );

        {
            let saved = store.saved.lock().expect("lock");
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].overview.as_deref(), Some("An actor."));
            assert_eq!(
                saved[0].production_locations.as_deref(),
                Some("Shawnee, Oklahoma, USA")
            );
            assert_eq!(
                saved[0].premiere_date.map(|d| d.to_rfc3339()),
                Some("1963-12-18T00:00:00+00:00".to_owned())
            );
            assert!(saved[0].date_last_refreshed.is_some(), "refresh stamped");
            assert_eq!(saved[0].sort_name.as_deref(), Some("Brad Pitt"));
            // The save restats the folder, a directory: no `DateModified` (gl-1586).
            assert_eq!(saved[0].date_modified, None);
        }
        // The resolved TMDB id is persisted, so the next refresh skips the
        // search: the merged id set (`MergeBaseItemData`'s ProviderIds rule
        // over the stored ones) is written whole.
        assert_eq!(
            store.replaced.lock().expect("lock").clone(),
            vec![(item_id, vec![("Tmdb".to_owned(), "287".to_owned())])]
        );

        // A validation-only pass fetches nothing and changes nothing.
        let none = mgr
            .refresh_single_item(
                item_id,
                &MetadataRefreshOptions {
                    metadata_refresh_mode: MetadataRefreshMode::ValidationOnly,
                    image_refresh_mode: MetadataRefreshMode::ValidationOnly,
                    ..MetadataRefreshOptions::default()
                },
            )
            .await
            .expect("refresh");
        assert_eq!(none, ItemUpdateType::None);
    }

    /// The save's restat clears a directory's `DateModified` only: a playlist
    /// file keeps its mtime, and a path that is gone or empty keeps the value
    /// (gl-1586).
    #[tokio::test]
    async fn the_save_restat_clears_only_a_directorys_date_modified() {
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("list.m3u");
        std::fs::write(&file, b"#EXTM3U\n").expect("file");
        let when = Some(chrono::Utc::now());
        for (path, expected) in [
            (Some(dir.path().to_string_lossy().into_owned()), None),
            (Some(file.to_string_lossy().into_owned()), when),
            (
                Some(dir.path().join("gone").to_string_lossy().into_owned()),
                when,
            ),
            (Some(String::new()), when),
            (None, when),
        ] {
            let mut entity = row("Person", "Ada");
            entity.path.clone_from(&path);
            entity.date_modified = when;
            super::restat_directory(&mut entity).await;
            assert_eq!(entity.date_modified, expected, "{path:?}");
        }
    }

    #[test]
    fn a_person_resolves_to_a_person_target() {
        use super::refresh_target_of;
        match refresh_target_of(&row("Person", "Brad Pitt"), None) {
            Some(super::RefreshTarget::Person { name }) => assert_eq!(name, "Brad Pitt"),
            other => panic!(
                "expected a Person target, got {}",
                target_name(other.as_ref())
            ),
        }
        assert!(refresh_target_of(&row("Person", ""), None).is_none());
    }

    #[tokio::test]
    async fn queue_refresh_returns_immediately_and_runs_in_background() {
        // A MusicAlbum short-circuits before any network, so the spawned refresh
        // completes offline; the repo channel proves it actually ran.
        let item_id = Uuid::new_v4();
        let mut album = row("Audio.MusicAlbum", "OK Computer");
        album.id = item_id.to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, album)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items);

        mgr.queue_refresh(
            item_id,
            &MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
                ..MetadataRefreshOptions::default()
            },
            RefreshPriority::High,
        )
        .await
        .expect("enqueue accepted");

        // The spawned task looked the item up — the refresh ran to completion.
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("background refresh ran")
            .expect("channel open");
        assert_eq!(seen, item_id);
    }

    /// A manager over albums (which refresh offline) with the given ids.
    fn queue_fixture(
        ids: &[Uuid],
    ) -> (
        LocalProviderManager,
        tokio::sync::mpsc::UnboundedReceiver<Uuid>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let rows = ids
            .iter()
            .map(|id| {
                let mut album = row("Audio.MusicAlbum", "Album");
                album.id = id.to_string();
                (*id, album)
            })
            .collect();
        let items = Arc::new(FakeItems { rows, seen: tx });
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items);
        (mgr, rx)
    }

    async fn next_seen(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Uuid>) -> Uuid {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("refresh ran")
            .expect("channel open")
    }

    /// `ProviderManager._refreshQueue`: one worker, highest priority first,
    /// arrival order within a priority.
    #[tokio::test]
    async fn queued_refreshes_run_serially_by_priority_then_arrival() {
        let [low_a, low_b, high, normal] = [1_u128, 2, 3, 4].map(Uuid::from_u128);
        let (mgr, mut rx) = queue_fixture(&[low_a, low_b, high, normal]);
        let options = MetadataRefreshOptions::default();
        for (id, priority) in [
            (low_a, RefreshPriority::Low),
            (low_b, RefreshPriority::Low),
            (high, RefreshPriority::High),
            (normal, RefreshPriority::Normal),
        ] {
            mgr.queue_refresh(id, &options, priority).await.unwrap();
        }
        // The worker has not had a turn yet: all four wait.
        let mut waiting = mgr.get_refresh_queue().await.unwrap();
        waiting.sort();
        assert_eq!(waiting, [low_a, low_b, high, normal]);
        let mut order = Vec::new();
        while order.len() < 4 {
            let id = next_seen(&mut rx).await;
            if order.last() != Some(&id) {
                order.push(id);
            }
        }
        assert_eq!(order, [high, normal, low_a, low_b]);
        let refresh_queue = mgr.get_refresh_queue().await.unwrap();
        assert!(refresh_queue.is_empty(), "{refresh_queue:?}");
    }

    #[tokio::test]
    async fn queue_refresh_rejects_an_empty_id_and_restarts_after_draining() {
        let ids = [Uuid::from_u128(11), Uuid::from_u128(12)];
        let (mgr, mut rx) = queue_fixture(&ids);
        let options = MetadataRefreshOptions::default();
        assert!(matches!(
            mgr.queue_refresh(Uuid::nil(), &options, RefreshPriority::High)
                .await,
            Err(ServiceError::InvalidInput(_))
        ));
        mgr.queue_refresh(ids[0], &options, RefreshPriority::Low)
            .await
            .unwrap();
        assert_eq!(next_seen(&mut rx).await, ids[0]);
        // Once the worker stood down, the next request starts a new one.
        while mgr.refresh_queue.lock().unwrap().processing {
            tokio::task::yield_now().await;
        }
        // The first refresh read its row again before its save.
        while rx.try_recv().is_ok() {}
        mgr.queue_refresh(ids[1], &options, RefreshPriority::Low)
            .await
            .unwrap();
        assert_eq!(next_seen(&mut rx).await, ids[1]);
    }

    /// A request that arrives after a worker stood down, but before that
    /// worker's guard is dropped, starts a new worker. Dropping the old guard
    /// must leave the new worker's claim alone, or a third request starts a
    /// second worker beside it.
    #[test]
    fn a_stood_down_worker_leaves_the_next_workers_claim_alone() {
        let queue = claimed_queue();
        let mut worker = super::WorkerGuard(Some(Arc::clone(&queue)));
        assert!(worker.next_refresh().is_none());
        assert!(
            !queue.lock().unwrap().processing,
            "stood down under the lock"
        );
        let started = {
            let mut queue = queue.lock().unwrap();
            queue.push(
                Uuid::from_u128(31),
                MetadataRefreshOptions::default(),
                RefreshPriority::Low,
            );
            !std::mem::replace(&mut queue.processing, true)
        };
        assert!(started, "the request starts a new worker");
        drop(worker);
        assert!(
            queue.lock().unwrap().processing,
            "the new worker's claim survives the old guard"
        );
    }

    /// A worker dropped mid-drain (a panicking refresh, an aborted task) still
    /// holds the claim, and dropping its guard releases it.
    #[test]
    fn a_worker_dropped_mid_drain_releases_its_claim() {
        let queue = claimed_queue();
        queue.lock().unwrap().push(
            Uuid::from_u128(32),
            MetadataRefreshOptions::default(),
            RefreshPriority::Low,
        );
        let mut worker = super::WorkerGuard(Some(Arc::clone(&queue)));
        assert!(worker.next_refresh().is_some());
        assert!(queue.lock().unwrap().processing, "still draining");
        drop(worker);
        assert!(!queue.lock().unwrap().processing, "the claim is released");
    }

    /// A queue a worker has claimed, as `queue_refresh` leaves it.
    fn claimed_queue() -> Arc<std::sync::Mutex<super::RefreshQueue>> {
        Arc::new(std::sync::Mutex::new(super::RefreshQueue {
            processing: true,
            ..super::RefreshQueue::default()
        }))
    }

    /// The worker, and so every refresh it runs, carries the culture of the
    /// request that started it — and a failing refresh does not stop it.
    #[tokio::test]
    async fn the_first_requesters_culture_governs_the_worker() {
        let [missing, first, second] = [21_u128, 22, 23].map(Uuid::from_u128);
        let (mgr, mut rx) = queue_fixture(&[first, second]);
        let options = MetadataRefreshOptions::default();
        for (culture, id) in [("sv", missing), ("de", first), ("fr", second)] {
            ferrofin_util::current_culture::scope(culture.to_owned(), async {
                mgr.queue_refresh(id, &options, RefreshPriority::Low)
                    .await
                    .unwrap();
            })
            .await;
        }
        let mut seen = Vec::new();
        while !seen.contains(&second) {
            seen.push(next_seen(&mut rx).await);
        }
        assert!(seen.contains(&missing), "the failing refresh ran first");
        let cultures: Vec<_> = SEEN_CULTURES
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| [missing, first, second].contains(id))
            .map(|(_, culture)| culture.clone())
            .collect();
        assert!(!cultures.is_empty() && cultures.iter().all(|culture| culture == "sv"));
    }

    #[tokio::test]
    async fn queue_refresh_swallows_refresh_errors() {
        // The item is missing → the spawned refresh errors NotFound; the enqueue
        // still reports Ok and the refresh is passed over.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::new(),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items);
        mgr.queue_refresh(
            Uuid::new_v4(),
            &MetadataRefreshOptions::default(),
            RefreshPriority::Low,
        )
        .await
        .expect("enqueue accepted despite the failing refresh");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("background refresh attempted the lookup");
    }

    /// `StartProcessingRefreshQueue` passes over an item deleted since it was
    /// queued (`if (item is null) continue;`) without a warning, as deleting a
    /// collection right after creating it does to its queued refresh. A
    /// refresh that fails for another reason still warns.
    #[tokio::test]
    async fn the_queue_passes_over_an_item_deleted_since_it_was_queued() {
        use crate::log_capture::{LogBuffer, init_log_capture};
        use tracing::instrument::WithSubscriber as _;
        init_log_capture();
        let gone = Uuid::from_u128(0x1577);
        let failing = Uuid::from_u128(0x1578);
        let mut stored = row("TV.Season", "Pathless");
        stored.id = failing.to_string();
        // Refreshed already, so its Default refresh fetches nothing remote.
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(failing, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::new(RecordingStore::default()), std::env::temp_dir())
            .with_rating_scorer(Arc::new(FailingScores));
        for id in [gone, failing] {
            mgr.refresh_queue.lock().unwrap().push(
                id,
                MetadataRefreshOptions::default(),
                RefreshPriority::High,
            );
        }
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        mgr.drain_refresh_queue().with_subscriber(subscriber).await;
        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let lines_for = |id: Uuid| {
            logs.lines()
                .filter(|line| {
                    line.contains("queued metadata refresh") && line.contains(&id.to_string())
                })
                .collect::<Vec<_>>()
        };
        assert!(
            matches!(&lines_for(gone)[..], [only] if only.contains("DEBUG")
                && only.contains("skipped: the item is gone")),
            "{logs}"
        );
        assert!(
            matches!(&lines_for(failing)[..], [only] if only.contains("WARN")
                && only.contains("queued metadata refresh failed")),
            "{logs}"
        );
    }

    #[tokio::test]
    async fn resolve_refresh_target_fetches_the_parent_series_row() {
        // The async wrapper hops `series_id` → the repo for seasons; a movie
        // resolves without touching the repo at all.
        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Severance");
        series.id = series_id.to_string();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let items: Arc<dyn ferrofin_traits::persistence::ItemRepository> = Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default();

        let mut season = row("TV.Season", "Season 1");
        season.series_id = Some(series_id.to_string());
        season.index_number = Some(1);
        let target = mgr
            .resolve_refresh_target(&items, &season)
            .await
            .expect("resolves");
        assert!(matches!(target, Some(super::RefreshTarget::Season { .. })));
        assert_eq!(rx.try_recv().ok(), Some(series_id), "series row fetched");

        // A movie has a file: it refreshes through the library scan, so it
        // resolves to no target here, without touching the repo.
        let movie = row("Movies.Movie", "Solaris");
        let target = mgr
            .resolve_refresh_target(&items, &movie)
            .await
            .expect("resolves");
        assert!(target.is_none());
        assert!(rx.try_recv().is_err(), "movies never hit the repo");
    }

    #[test]
    fn refresh_target_resolves_season_and_episode_via_parent_series() {
        use super::{RefreshTarget, refresh_target_of};

        let mut series = row("TV.Series", "Severance");
        series.production_year = Some(2022);

        let mut season = row("TV.Season", "Season 2");
        season.series_id = Some(series.id.clone());
        season.index_number = Some(2);
        match refresh_target_of(&season, Some(&series)) {
            Some(RefreshTarget::Season {
                series_id,
                season_number,
            }) => {
                assert_eq!(series_id, Uuid::parse_str(&series.id).ok());
                assert_eq!(season_number, 2);
            }
            other => panic!(
                "expected a Season target, got {}",
                target_name(other.as_ref())
            ),
        }

        let mut episode = row("TV.Episode", "Hello, Ms. Cobel");
        episode.series_id = Some(series.id.clone());
        episode.parent_index_number = Some(1);
        episode.index_number = Some(3);
        match refresh_target_of(&episode, Some(&series)) {
            Some(RefreshTarget::Episode {
                series_id,
                season_number,
                episode_number,
            }) => {
                assert_eq!(series_id, Uuid::parse_str(&series.id).ok());
                assert_eq!(season_number, 1);
                assert_eq!(episode_number, 3);
            }
            other => panic!(
                "expected an Episode target, got {}",
                target_name(other.as_ref())
            ),
        }
    }

    /// A debug label for a [`super::RefreshTarget`] in test panics.
    fn target_name(target: Option<&super::RefreshTarget>) -> &'static str {
        match target {
            Some(super::RefreshTarget::Season { .. }) => "Season",
            Some(super::RefreshTarget::Episode { .. }) => "Episode",
            Some(super::RefreshTarget::BoxSet { .. }) => "BoxSet",
            Some(super::RefreshTarget::Person { .. }) => "Person",
            None => "None",
        }
    }

    #[test]
    fn a_box_set_resolves_to_a_collection_target() {
        use super::refresh_target_of;
        match refresh_target_of(&row("Movies.BoxSet", "The Matrix Collection"), None) {
            Some(super::RefreshTarget::BoxSet { name }) => {
                assert_eq!(name, "The Matrix Collection");
            }
            other => panic!(
                "expected a BoxSet target, got {}",
                target_name(other.as_ref())
            ),
        }
        // An unnamed box set has nothing to search for.
        let mut unnamed = row("Movies.BoxSet", "");
        unnamed.name = None;
        assert!(refresh_target_of(&unnamed, None).is_none());
    }

    /// TheMovieDb's image providers never search (gl-1045): a movie's art is
    /// asked for by its Tmdb id, else its IMDb id through `/find`, every other
    /// kind's by the Tmdb id alone, a season's and an episode's being the
    /// series'. `ids` is what that item has stored (an `own` one is the
    /// season's or episode's), `asked` every request made.
    #[rstest::rstest]
    #[case::movie("Movies.Movie", &[], &[])]
    #[case::movie_imdb("Movies.Movie", &[("Imdb", "tt1")], &["/find/tt1", "/movie/9/images"])]
    #[case::movie_imdb_unknown("Movies.Movie", &[("Imdb", "tt2")], &["/find/tt2"])]
    #[case::movie_tmdb("Movies.Movie", &[("Tmdb", "7"), ("Imdb", "tt1")], &["/movie/7/images"])]
    #[case::movie_no_usable_tmdb(
        "Movies.Movie",
        &[("Tmdb", "nm7"), ("Imdb", "tt1")],
        &["/find/tt1", "/movie/9/images"]
    )]
    #[case::series("TV.Series", &[], &[])]
    #[case::series_other_ids("TV.Series", &[("Imdb", "tt1"), ("Tvdb", "1")], &[])]
    #[case::series_tmdb("TV.Series", &[("Tmdb", "7")], &["/tv/7/images"])]
    #[case::season("TV.Season", &[], &[])]
    #[case::season_other_ids("TV.Season", &[("Imdb", "tt1"), ("Tvdb", "1")], &[])]
    #[case::season_tmdb("TV.Season", &[("Tmdb", "7")], &["/tv/7/season/1/images"])]
    #[case::season_own_tmdb("TV.Season", &[("own Tmdb", "8")], &[])]
    #[case::episode("TV.Episode", &[], &[])]
    #[case::episode_other_ids("TV.Episode", &[("Imdb", "tt1"), ("Tvdb", "1")], &[])]
    #[case::episode_tmdb("TV.Episode", &[("Tmdb", "7")], &["/tv/7/season/1/episode/2/images"])]
    #[case::episode_own_tmdb("TV.Episode", &[("own Tmdb", "8")], &[])]
    #[case::box_set("Movies.BoxSet", &[], &[])]
    #[case::person("Person", &[], &[])]
    #[case::person_other_ids("Person", &[("Imdb", "nm1")], &[])]
    #[case::person_tmdb("Person", &[("Tmdb", "7")], &["/person/7"])]
    #[tokio::test]
    async fn tmdb_images_are_asked_for_by_id_never_by_name(
        #[case] kind: &str,
        #[case] ids: &[(&str, &str)],
        #[case] asked: &[&str],
    ) {
        let hit = r#"{"results":[{"id":5,"name":"A Name","title":"A Name"}]}"#;
        let art = r#"{"posters":[{"file_path":"/p.jpg"}],"stills":[{"file_path":"/s.jpg"}]}"#;
        let server = crate::mock_http::MockServer::start(vec![
            ("/search/", hit.to_owned()),
            (
                "/find/tt1",
                r#"{"movie_results":[{"id":9,"title":"A Name"}]}"#.to_owned(),
            ),
            ("/find/tt2", r#"{"movie_results":[]}"#.to_owned()),
            (
                "/person/7",
                r#"{"id":7,"name":"A Name","images":{"profiles":[{"file_path":"/f.jpg"}]}}"#
                    .to_owned(),
            ),
            ("/images", art.to_owned()),
        ])
        .await;
        let (item_id, series_id) = (Uuid::new_v4(), Uuid::new_v4());
        let mut item = row(kind, "A Name");
        item.id = item_id.to_string();
        item.parent_index_number = Some(1);
        item.index_number = Some(2);
        let mut identified = item_id;
        if matches!(kind, "TV.Season" | "TV.Episode") {
            item.series_id = Some(series_id.to_string());
            identified = series_id;
        }
        if kind == "TV.Season" {
            item.index_number = Some(1);
        }
        let mut series = row("TV.Series", "A Name");
        series.id = series_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, item), (series_id, series)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        for (key, value) in ids {
            let (id, key) = match key.strip_prefix("own ") {
                Some(key) => (item_id, key),
                None => (identified, *key),
            };
            let mut stored = store.stored_ids.lock().expect("lock");
            let stored = stored.entry(id).or_default();
            stored.push((key.to_owned(), (*value).to_owned()));
        }
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(store, std::env::temp_dir());

        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .expect("images");

        let targets = server.targets();
        assert_eq!(targets.len(), asked.len(), "{targets:?}");
        for (target, path) in targets.iter().zip(asked) {
            assert!(target.contains(path), "{targets:?}");
        }
        let art_asked = asked.last().is_some_and(|path| !path.contains("/find/"));
        assert_eq!(!images.is_empty(), art_asked, "{images:?}");
    }

    #[tokio::test]
    async fn box_set_remote_images_come_from_the_tmdb_collection() {
        // "Choose Image" on a box set lists its collection's appended
        // candidate lists, without the single default pick.
        let collection = r#"{"id":2344,"name":"The Matrix Collection","overview":"Neo.",
            "poster_path":"/pick.jpg","backdrop_path":"/back.jpg",
            "images":{"posters":[{"file_path":"/alt.jpg"}],"backdrops":[{"file_path":"/alt-back.jpg"}]}}"#;
        let server =
            crate::mock_http::MockServer::start(vec![("/collection/2344", collection.to_owned())])
                .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) = box_set_manager(
            row("Movies.BoxSet", "The Matrix Collection"),
            tmdb,
            Arc::clone(&store),
        );
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())]);

        let images = mgr
            .get_available_remote_images(item_id, &RemoteImageQuery::default())
            .await
            .expect("images");
        let urls: Vec<_> = images.iter().filter_map(|i| i.url.as_deref()).collect();
        assert_eq!(
            urls,
            [
                "https://image.tmdb.org/t/p/original/alt.jpg",
                "https://image.tmdb.org/t/p/original/alt-back.jpg",
            ]
        );
        assert_eq!(images[0].type_, ImageType::Primary);
        assert_eq!(images[1].type_, ImageType::Backdrop);

        // The query's type filter still applies.
        let posters = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    image_type: Some(ImageType::Backdrop),
                    ..RemoteImageQuery::default()
                },
            )
            .await
            .expect("images");
        assert_eq!(posters.len(), 1);
        assert_eq!(posters[0].type_, ImageType::Backdrop);
    }

    #[tokio::test]
    async fn the_box_set_identify_provider_returns_collection_candidates() {
        let search = r#"{"results":[{"id":2344,"name":"The Matrix Collection",
                         "poster_path":"/c.jpg","overview":"Neo."}]}"#;
        let server =
            crate::mock_http::MockServer::start(vec![("/search/collection", search.to_owned())])
                .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let provider = super::TmdbBoxSetSearchProvider::new(tmdb);
        assert!(provider.supports(BaseItemKind::BoxSet));
        assert!(!provider.supports(BaseItemKind::Movie));
        let results = provider
            .get_search_results(&named_request(BaseItemKind::BoxSet, "Matrix"))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name.as_deref(), Some("The Matrix Collection"));
        // The box set carries `Tmdb`, as C# `TmdbBoxSetProvider` sets it —
        // `TmdbCollection` is a *movie*'s pointer at its collection.
        assert_eq!(results[0].provider_ids.as_ref().unwrap()["Tmdb"], "2344");
        // …and NO overview: the C# search rows carry Name/ImageUrl/Tmdb only.
        assert!(
            results[0].overview.is_none(),
            "the C# box-set search DTO has no Overview"
        );
    }

    #[tokio::test]
    async fn the_box_set_identify_provider_pins_a_collection_by_tmdb_id() {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/collection/119",
                r#"{"id":119,"name":"The Lord of the Rings Collection","overview":"Middle-earth.",
                    "poster_path":"/lotr.jpg"}"#
                    .to_owned(),
            ),
            // No poster of TMDB's own pick, only alternatives.
            (
                "/collection/120",
                r#"{"id":120,"name":"Untitled Collection",
                    "images":{"posters":[{"file_path":"/alt.jpg"}],"backdrops":[]}}"#
                    .to_owned(),
            ),
            // TMDB has no collection 999999 — the mock stands in for that with
            // a body the client cannot read, so `collection()` yields `None`.
            ("/collection/999999", "<not json>".to_owned()),
            (
                "/search/collection",
                r#"{"results":[{"id":2344,"name":"The Matrix Collection"}]}"#.to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let provider = super::TmdbBoxSetSearchProvider::new(tmdb);

        // The id wins over a conflicting name and yields exactly one row.
        let mut req = named_request(BaseItemKind::BoxSet, "The Matrix Collection");
        req.search_info.provider_ids = Some(HashMap::from([("Tmdb".to_owned(), "119".to_owned())]));
        let results = provider.get_search_results(&req).await.expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].name.as_deref(),
            Some("The Lord of the Rings Collection")
        );
        assert_eq!(results[0].provider_ids.as_ref().unwrap()["Tmdb"], "119");
        assert_eq!(
            results[0].image_url.as_deref(),
            Some("https://image.tmdb.org/t/p/original/lotr.jpg")
        );
        assert!(results[0].overview.is_none());

        // The image is `GetPosterUrl(collection.PosterPath)` alone: with no
        // poster_path there is none, whatever alternatives the images list.
        let results = provider
            .get_search_results(&id_request(BaseItemKind::BoxSet, &[("Tmdb", "120")]))
            .await
            .expect("results");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].image_url, None);

        // An id TMDB does not answer for returns nothing — C# returns
        // `Enumerable.Empty` rather than falling back to the name search, which
        // the live `/search/collection` route here would otherwise satisfy.
        let mut req = named_request(BaseItemKind::BoxSet, "The Matrix Collection");
        req.search_info.provider_ids =
            Some(HashMap::from([("Tmdb".to_owned(), "999999".to_owned())]));
        assert!(
            provider
                .get_search_results(&req)
                .await
                .expect("ok")
                .is_empty(),
            "an unanswered collection id must not fall back to the name search"
        );
    }

    #[test]
    fn refresh_target_skips_unsupported_kinds_and_broken_links() {
        use super::refresh_target_of;

        // Music has no provider — the faithful skip.
        assert!(refresh_target_of(&row("Audio.MusicAlbum", "OK Computer"), None).is_none());
        // A season with no resolvable parent series row.
        let mut orphan = row("TV.Season", "Season 1");
        orphan.index_number = Some(1);
        assert!(refresh_target_of(&orphan, None).is_none());
        // An episode missing its season/episode numbers.
        let series = row("TV.Series", "Severance");
        let mut unnumbered = row("TV.Episode", "Mystery");
        unnumbered.series_id = Some(series.id.clone());
        assert!(refresh_target_of(&unnumbered, Some(&series)).is_none());
        // A movie or series has a file: the library scan refreshes it.
        assert!(refresh_target_of(&row("Movies.Movie", "Solaris"), None).is_none());
        assert!(refresh_target_of(&row("TV.Series", "Severance"), None).is_none());
    }

    /// `GET /Tmdb/ClientConfiguration`'s seam: the manager's TMDb client
    /// answers it; a manager with none fails rather than inventing one.
    #[tokio::test]
    async fn the_tmdb_image_configuration_comes_from_the_managers_tmdb_client() {
        let server =
            crate::mock_http::MockServer::start_raw(vec![crate::mock_http::MockServer::raw_ok(
                "Content-Type: application/json\r\n",
                br#"{"images": {"poster_sizes": ["w92", "original"]}}"#,
            )])
            .await;
        let mut mgr = LocalProviderManager::new(Vec::new());
        assert!(mgr.tmdb_image_configuration().await.is_err(), "no client");
        mgr.tmdb = Some(Arc::new(
            crate::tmdb::TmdbClient::new().with_base_url(&server.base_url),
        ));
        let images = mgr
            .tmdb_image_configuration()
            .await
            .expect("configuration")
            .expect("images");
        assert_eq!(
            images.poster_sizes.as_deref(),
            Some(["w92".to_owned(), "original".to_owned()].as_slice())
        );
    }

    /// C# `ProviderManager.CanRefreshMetadata` ("If locked only allow local
    /// providers") and `CanRefreshImages` (locked refuses unless the mode is
    /// `FullRefresh`). Without this gate the dashboard's "Refresh metadata"
    /// re-downloaded TMDB artwork onto an item the user had locked.
    #[tokio::test]
    async fn a_locked_item_refuses_remote_metadata_and_non_full_images() {
        let mut mgr = LocalProviderManager::new(Vec::new());
        mgr.tmdb = Some(Arc::new(crate::tmdb::TmdbClient::new()));
        let locked = BaseItemEntity {
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            is_locked: true,
            ..Default::default()
        };
        let gated = mgr.gated_options(&locked, &Opts::default()).await;
        assert_eq!(gated.metadata_refresh_mode, Mode::None);
        assert_eq!(gated.image_refresh_mode, Mode::None);

        // FullRefresh still bypasses the IsLocked half for IMAGES only.
        let full = Opts {
            metadata_refresh_mode: Mode::FullRefresh,
            image_refresh_mode: Mode::FullRefresh,
            ..Opts::default()
        };
        let gated = mgr.gated_options(&locked, &full).await;
        assert_eq!(gated.metadata_refresh_mode, Mode::None);
        assert_eq!(gated.image_refresh_mode, Mode::FullRefresh);

        // An unlocked item in a library with no saved options is untouched.
        let open = BaseItemEntity {
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            ..Default::default()
        };
        let gated = mgr.gated_options(&open, &Opts::default()).await;
        assert_eq!(gated.metadata_refresh_mode, Mode::Default);
        assert_eq!(gated.image_refresh_mode, Mode::Default);

        // …unless it came from a channel: `BaseItemManager`'s
        // `SourceType.Channel` arm answers `!EnableMediaSourceDisplay` (false
        // with no channel plugin) for every metadata and image fetcher.
        let from_channel = BaseItemEntity {
            channel_id: Some("6f1e4c1a-2b3d-4e5f-6a7b-8c9d0e1f2a3b".to_owned()),
            ..open
        };
        let gated = mgr.gated_options(&from_channel, &Opts::default()).await;
        assert_eq!(gated.metadata_refresh_mode, Mode::None);
        assert_eq!(gated.image_refresh_mode, Mode::None);
    }

    /// `CanRefreshImages`: an extra is never asked a remote image provider,
    /// a plugin's (`remote-images`) included, while its owner is.
    #[tokio::test]
    async fn an_extra_refuses_plugin_artwork() {
        let mgr = LocalProviderManager::new(Vec::new())
            .with_dynamic_providers(vec![Arc::new(OrderingArtwork { enabled: true })]);
        let movie = BaseItemEntity {
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            ..Default::default()
        };
        let gated = mgr.gated_options(&movie, &Opts::default()).await;
        assert_eq!(gated.image_refresh_mode, Mode::Default);
        let trailer = BaseItemEntity {
            type_: "MediaBrowser.Controller.Entities.Trailer".to_owned(),
            owner_id: Some("6f1e4c1a-2b3d-4e5f-6a7b-8c9d0e1f2a3b".to_owned()),
            extra_type: Some(1),
            ..Default::default()
        };
        let gated = mgr.gated_options(&trailer, &Opts::default()).await;
        assert_eq!(gated.image_refresh_mode, Mode::None);
    }
    // ── remote search: the library-options / IsLocked gate ──────────────────
    //
    // C# `ProviderManager.GetRemoteSearchResults` resolves `ItemId` to a
    // reference item, reads THAT library's options and runs every candidate
    // fetcher through `CanRefreshMetadata` before any request goes out
    // (v12.4 `MediaBrowser.Providers/Manager/ProviderManager.cs:920-967`,
    // `:571-615`). Ferrofin used to filter on `supports(kind)` alone, so
    // clearing a library's "Metadata downloaders" checkboxes changed nothing
    // for the Identify dialog.

    /// A [`VirtualFolderManager`] serving one library at `item_id` with the
    /// given saved options. Only the snapshot (`library_folders`) is ever read
    /// on the remote-search path; the mutating half is never reached.
    struct FakeLibraries {
        item_id: Uuid,
        options: ferrofin_model::configuration::LibraryOptions,
    }

    #[async_trait]
    impl ferrofin_traits::library::VirtualFolderManager for FakeLibraries {
        async fn get_virtual_folders(
            &self,
        ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
            unreachable!("a per-item lookup reads library_folders (gl-1180)")
        }
        async fn library_folders(
            &self,
        ) -> Result<Arc<[ferrofin_model::entities_media::VirtualFolderInfo]>, ServiceError>
        {
            Ok(Arc::new([
                ferrofin_model::entities_media::VirtualFolderInfo {
                    name: Some("Music".to_owned()),
                    item_id: Some(self.item_id.to_string()),
                    library_options: Some(self.options.clone()),
                    ..Default::default()
                },
            ]))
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

    /// One `MusicAlbum` row in a library whose saved `TypeOptions` for
    /// `MusicAlbum` lists `fetchers` (empty = every downloader unchecked) in
    /// `order` order, plus a manager wired to both.
    fn album_in_library(
        fetchers: &[&str],
        order: &[&str],
        locked: bool,
    ) -> (Uuid, Arc<FakeItems>, Arc<FakeLibraries>) {
        let library_id = Uuid::new_v4();
        let item_id = Uuid::new_v4();
        let mut album = row("Audio.MusicAlbum", "Abbey Road");
        album.id = item_id.to_string();
        album.top_parent_id = Some(library_id.to_string());
        album.is_locked = locked;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, album)]),
            seen: tx,
        });
        let libraries = Arc::new(FakeLibraries {
            item_id: library_id,
            options: ferrofin_model::configuration::LibraryOptions {
                type_options: vec![ferrofin_model::configuration::TypeOptions {
                    type_: Some("MusicAlbum".to_owned()),
                    metadata_fetchers: fetchers.iter().map(|f| (*f).to_owned()).collect(),
                    metadata_fetcher_order: order.iter().map(|f| (*f).to_owned()).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        });
        (item_id, items, libraries)
    }

    /// A manager serving `providers` over the given item/library fakes.
    fn gated_manager(
        providers: Vec<Arc<dyn RemoteSearchProvider>>,
        items: Arc<FakeItems>,
        libraries: Arc<FakeLibraries>,
    ) -> LocalProviderManager {
        LocalProviderManager::default()
            .with_remote_search_providers(providers)
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_virtual_folders(libraries)
    }

    fn album_provider(name: &str, ids: &[(&str, &str)]) -> Arc<dyn RemoteSearchProvider> {
        Arc::new(FakeProvider {
            name: name.to_owned(),
            kind: BaseItemKind::MusicAlbum,
            results: vec![result_with(name, ids, None)],
            fail: false,
        })
    }

    #[tokio::test]
    async fn remote_search_honours_the_librarys_metadata_downloader_checkboxes() {
        let (item_id, items, libraries) = album_in_library(&[], &[], false);
        let mgr = gated_manager(
            vec![album_provider("MusicBrainz", &[("MusicBrainzAlbum", "a")])],
            items,
            libraries,
        );

        // Every "Metadata downloaders" box cleared: the allow-list is empty, so
        // no fetcher may run — Jellyfin answers `[]` here, Ferrofin used to
        // answer with the MusicBrainz hit.
        let mut req = request(BaseItemKind::MusicAlbum);
        req.item_id = item_id;
        let results = mgr.remote_search(&req).await.expect("search");
        assert!(results.is_empty(), "{results:?}");

        // `IncludeDisabledProviders` short-circuits the whole gate
        // (`CanRefreshMetadata`'s `if (includeDisabled) return true`) — this is
        // how the dashboard's "search all providers" toggle works.
        req.include_disabled_providers = true;
        assert_eq!(mgr.remote_search(&req).await.expect("search").len(), 1);

        // With the box ticked the fetcher runs without the override.
        let (item_id, items, libraries) = album_in_library(&["MusicBrainz"], &[], false);
        let mgr = gated_manager(
            vec![album_provider("MusicBrainz", &[("MusicBrainzAlbum", "a")])],
            items,
            libraries,
        );
        let mut req = request(BaseItemKind::MusicAlbum);
        req.item_id = item_id;
        assert_eq!(mgr.remote_search(&req).await.expect("search").len(), 1);
    }

    #[tokio::test]
    async fn remote_search_refuses_a_locked_item() {
        // "If locked only allow local providers" — and no remote-search
        // provider is an `ILocalMetadataProvider`/`IForcedProvider`, so a
        // locked item can only answer `[]`.
        let (item_id, items, libraries) = album_in_library(&["MusicBrainz"], &[], true);
        let mgr = gated_manager(
            vec![album_provider("MusicBrainz", &[("MusicBrainzAlbum", "a")])],
            items,
            libraries,
        );
        let mut req = request(BaseItemKind::MusicAlbum);
        req.item_id = item_id;
        let results = mgr.remote_search(&req).await.expect("search");
        assert!(results.is_empty(), "{results:?}");

        // …unless the caller explicitly asked for disabled providers.
        req.include_disabled_providers = true;
        assert_eq!(mgr.remote_search(&req).await.expect("search").len(), 1);
    }

    #[tokio::test]
    async fn remote_search_refuses_an_extra() {
        // v12.4 `CanRefreshMetadata`: an extra (`ExtraType` set) has no identity
        // of its own online, so every remote provider is dropped for it.
        let search = |extra_type: Option<i32>, include_disabled: bool| async move {
            let library_id = Uuid::new_v4();
            let item_id = Uuid::new_v4();
            let mut trailer = row("Trailer", "Making Of");
            trailer.id = item_id.to_string();
            trailer.top_parent_id = Some(library_id.to_string());
            trailer.owner_id = Some(Uuid::new_v4().to_string());
            trailer.extra_type = extra_type;
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let items = Arc::new(FakeItems {
                rows: HashMap::from([(item_id, trailer)]),
                seen: tx,
            });
            let libraries = Arc::new(FakeLibraries {
                item_id: library_id,
                options: ferrofin_model::configuration::LibraryOptions::default(),
            });
            let provider: Arc<dyn RemoteSearchProvider> = Arc::new(FakeProvider {
                name: "The Open Movie Database".to_owned(),
                kind: BaseItemKind::Trailer,
                results: vec![result_with(
                    "The Open Movie Database",
                    &[("Imdb", "tt1")],
                    None,
                )],
                fail: false,
            });
            let mgr = gated_manager(vec![provider], items, libraries);
            let mut req = request(BaseItemKind::Trailer);
            req.item_id = item_id;
            req.include_disabled_providers = include_disabled;
            mgr.remote_search(&req).await.expect("search").len()
        };
        // `ExtraType.Trailer` is 2.
        assert_eq!(search(Some(2), false).await, 0);
        // The same row as a plain item is searched…
        assert_eq!(search(None, false).await, 1);
        // …and `includeDisabled` is tested before the extra, as upstream
        // orders it.
        assert_eq!(search(Some(2), true).await, 1);
    }

    #[tokio::test]
    async fn remote_search_without_an_item_id_is_ungated() {
        // C# builds a dummy item under a fresh `new LibraryOptions()` when
        // `ItemId` is empty, so an unattached search sees nothing disabled —
        // even though the ONE library on this server has every box cleared.
        let (_item_id, items, libraries) = album_in_library(&[], &[], false);
        let mgr = gated_manager(
            vec![album_provider("MusicBrainz", &[("MusicBrainzAlbum", "a")])],
            items,
            libraries,
        );
        let req = request(BaseItemKind::MusicAlbum);
        assert_eq!(mgr.remote_search(&req).await.expect("search").len(), 1);
    }

    #[tokio::test]
    async fn remote_search_orders_fetchers_by_the_librarys_fetcher_order() {
        // Both fetchers answer with the SAME `MusicBrainzAlbum` id, so
        // `merge_search_result`'s dedup keeps whichever ran first — which makes
        // `MetadataFetcherOrder` decide what the Identify dialog shows.
        async fn winner(providers: Vec<Arc<dyn RemoteSearchProvider>>, order: &[&str]) -> String {
            let (item_id, items, libraries) =
                album_in_library(&["MusicBrainz", "TheAudioDB"], order, false);
            let mgr = gated_manager(providers, items, libraries);
            let mut req = request(BaseItemKind::MusicAlbum);
            req.item_id = item_id;
            let out = mgr.remote_search(&req).await.expect("search");
            assert_eq!(out.len(), 1, "the shared id dedups to one candidate");
            out[0].search_provider_name.clone().expect("stamped")
        }
        let providers = || {
            vec![
                album_provider("MusicBrainz", &[("MusicBrainzAlbum", "shared")]),
                album_provider("TheAudioDB", &[("MusicBrainzAlbum", "shared")]),
            ]
        };
        assert_eq!(
            winner(providers(), &["TheAudioDB", "MusicBrainz"]).await,
            "TheAudioDB"
        );
        assert_eq!(
            winner(providers(), &["MusicBrainz", "TheAudioDB"]).await,
            "MusicBrainz"
        );
        assert_eq!(
            winner(providers(), &["theaudiodb", "MusicBrainz"]).await,
            "MusicBrainz",
            "Array.IndexOf ranks only the provider's exact name"
        );
    }

    /// A provider that records the request it was handed.
    struct CapturingProvider {
        seen: std::sync::Mutex<Option<RemoteSearchRequest>>,
    }

    #[async_trait]
    impl RemoteSearchProvider for CapturingProvider {
        #[allow(clippy::unnecessary_literal_bound)]
        fn name(&self) -> &str {
            "MusicBrainz"
        }
        fn supports(&self, item_kind: BaseItemKind) -> bool {
            item_kind == BaseItemKind::MusicAlbum
        }
        async fn get_search_results(
            &self,
            request: &RemoteSearchRequest,
        ) -> Result<Vec<RemoteSearchResult>, ServiceError> {
            *self.seen.lock().expect("lock") = Some(request.clone());
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn remote_search_defaults_blank_language_and_country_from_server_config() {
        // `ProviderManager.GetRemoteSearchResults` fills a blank
        // `SearchInfo.MetadataLanguage` / `MetadataCountryCode` from the SERVER
        // configuration before dispatching (v12.4 `ProviderManager.cs:969-977`).
        let provider = Arc::new(CapturingProvider {
            seen: std::sync::Mutex::new(None),
        });
        let mgr = LocalProviderManager::default()
            .with_remote_search_providers(vec![provider.clone()])
            .with_metadata_language(
                Arc::new(ferrofin_traits::stubs::DisabledVirtualFolderManager),
                Arc::new(|| "de".to_owned()),
            )
            .with_metadata_country(Arc::new(|| "DE".to_owned()));

        mgr.remote_search(&request(BaseItemKind::MusicAlbum))
            .await
            .expect("search");
        let seen = provider.seen.lock().expect("lock").clone().expect("called");
        assert_eq!(seen.search_info.metadata_language.as_deref(), Some("de"));
        assert_eq!(
            seen.search_info.metadata_country_code.as_deref(),
            Some("DE")
        );

        // An explicit value from the client is never overwritten.
        let mut req = request(BaseItemKind::MusicAlbum);
        req.search_info.metadata_language = Some("fr".to_owned());
        req.search_info.metadata_country_code = Some("FR".to_owned());
        mgr.remote_search(&req).await.expect("search");
        let seen = provider.seen.lock().expect("lock").clone().expect("called");
        assert_eq!(seen.search_info.metadata_language.as_deref(), Some("fr"));
        assert_eq!(
            seen.search_info.metadata_country_code.as_deref(),
            Some("FR")
        );
    }
    // ── the artwork writer believes the RESPONSE, not the URL ───────────────

    /// Enough of a PNG for the content check.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

    /// A manager caching remote images in `dir`, with a negative cache of `ttl`.
    fn remote_image_manager(dir: &tempfile::TempDir, ttl: Duration) -> LocalProviderManager {
        LocalProviderManager::default().with_remote_image_cache(dir.path().to_path_buf(), ttl)
    }

    /// `count` requests for `url` in flight together, and their answers.
    async fn ask_at_once(
        mgr: &LocalProviderManager,
        url: &str,
        count: usize,
    ) -> Vec<Result<String, ServiceError>> {
        let requests: Vec<_> = Vec::from_fn(count, |_| {
            let (mgr, url) = (mgr.clone(), url.to_owned());
            tokio::spawn(async move { mgr.cached_remote_image(&url).await })
        });
        let mut answers = Vec::new();
        for request in requests {
            answers.push(request.await.expect("request"));
        }
        answers
    }

    /// What `dir`, a remote image cache, holds below its URL folders.
    fn cached_files(dir: &tempfile::TempDir) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir.path())
            .expect("cache")
            .flat_map(|folder| std::fs::read_dir(folder.expect("folder").path()).expect("folder"))
            .map(|file| file.expect("file").path())
            .collect()
    }

    /// That `dir`, a remote image cache, holds nothing, not even a folder.
    fn assert_cache_is_empty(dir: &tempfile::TempDir) {
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("cache")
            .map(|entry| entry.expect("entry").path())
            .collect();
        assert_eq!(left, Vec::<std::path::PathBuf>::new());
    }

    /// `ProviderManager._imageSaveLock`: one image asked for any number of
    /// times at once is one request to its source, and everyone gets the same
    /// file.
    #[tokio::test]
    async fn one_url_is_downloaded_once_however_many_ask_at_once() {
        use crate::mock_http::MockServer;
        let server =
            MockServer::start_raw(vec![MockServer::raw_ok("Content-Type: image/png\r\n", PNG)])
                .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        let answers: Vec<String> = ask_at_once(&mgr, &url, 8)
            .await
            .into_iter()
            .collect::<Result<_, _>>()
            .expect("cached");

        assert_eq!(server.requests(), 1);
        assert!(answers.iter().all(|answer| *answer == answers[0]));
        assert_eq!(std::fs::read(&answers[0]).expect("file"), PNG);
    }

    /// The same when the answer is no image: the requests that waited find the
    /// refusal instead of asking again.
    #[tokio::test]
    async fn waiters_share_a_refusal() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![MockServer::raw_status("404 Not Found")]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        let answers = ask_at_once(&mgr, &url, 8).await;
        assert!(answers.iter().all(Result::is_err));
        assert_eq!(server.requests(), 1);
    }

    /// A failure says nothing about the image, so it is not remembered, but
    /// those already waiting share it instead of each taking a turn at the
    /// timeout of a source that has stopped responding. The next one tries.
    #[tokio::test]
    async fn waiters_share_a_failure_and_the_next_request_tries_again() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![
            MockServer::raw_status("401 Unauthorized"),
            MockServer::raw_ok("Content-Type: image/png\r\n", PNG),
        ])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        // gl-2014: hold the URL's download lock until all 8 wait on it, or a
        // request that arrives after the 401 is "the next request" and gets the
        // PNG. `remote_image_file` takes `arrived` just before
        // `downloads.get` clones the lock's `Arc` (keep that order), so one
        // clone per request means all of them arrived first.
        let name = ferrofin_common::extensions::get_md5(&url)
            .simple()
            .to_string();
        let lock = mgr.remote_image_requests.downloads.get(&name);
        let guard = lock.lock().await;
        let base = Arc::strong_count(&lock);
        let waiters = 8;
        let requests: Vec<_> = Vec::from_fn(waiters, |_| {
            let (mgr, url) = (mgr.clone(), url.clone());
            tokio::spawn(async move { mgr.cached_remote_image(&url).await })
        });
        tokio::time::timeout(Duration::from_secs(30), async {
            while Arc::strong_count(&lock) < base + waiters {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("every request waits on the download");
        drop(guard);
        for request in requests {
            assert!(request.await.expect("request").is_err());
        }
        assert_eq!(server.requests(), 1);

        let cached = mgr.cached_remote_image(&url).await.expect("the image");
        assert_eq!(std::fs::read(&cached).expect("file"), PNG);
        assert_eq!(server.requests(), 2);
    }

    /// `_imageSaveLock` is one lock: saving a URL to an item and caching the
    /// same URL for an image request take turns.
    #[tokio::test]
    async fn saving_a_url_shares_the_lock_of_the_image_requests() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_stalled(MockServer::raw_ok(
            "Content-Type: image/png\r\nContent-Length: 1000\r\n",
            PNG,
        ))
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1)).with_image_store(
            Arc::new(RecordingStore::default()),
            dir.path().to_path_buf(),
        );
        let url = format!("{}/logo.png", server.base_url);

        let save = tokio::spawn({
            let (mgr, url) = (mgr.clone(), url.clone());
            async move {
                mgr.save_image_from_url(Uuid::new_v4(), &url, ImageType::Logo, None)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while server.requests() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the save started");
        let image_request = tokio::spawn({
            let (mgr, url) = (mgr.clone(), url.clone());
            async move { mgr.cached_remote_image(&url).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(server.requests(), 1, "the image request waited its turn");
        assert!(!image_request.is_finished());
        save.abort();
        image_request.abort();
    }

    use ferrofin_traits::stubs::{ImageDownloadFailureAction, SchedulesDirectImages};
    use std::sync::Mutex;

    /// Records what was reported to it. A refusal whose body names the daily
    /// limit withdraws every image; `action` answers any refusal.
    #[derive(Default)]
    struct FakeSchedulesDirect {
        succeeded: Mutex<Vec<String>>,
        failed: Mutex<Vec<(Option<u16>, String)>>,
        withdrawn: std::sync::atomic::AtomicBool,
        action: Option<ImageDownloadFailureAction>,
    }

    impl SchedulesDirectImages for FakeSchedulesDirect {
        fn can_download_image(&self, _: &str) -> bool {
            !self.withdrawn.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn report_image_download_success(&self, url: &str) {
            self.succeeded.lock().expect("lock").push(url.to_owned());
        }
        fn report_image_download_failure(
            &self,
            _: &str,
            status: Option<u16>,
            body: &[u8],
        ) -> ImageDownloadFailureAction {
            let body = String::from_utf8_lossy(body).into_owned();
            if body.contains("5002") {
                self.withdrawn
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            self.failed.lock().expect("lock").push((status, body));
            self.action.unwrap_or(ImageDownloadFailureAction::None)
        }
    }

    const SD_LIMIT: &str = r#"{"response":"MAX_IMAGE_DOWNLOADS","code":5002}"#;

    /// A raw response of `status` with an SD error body.
    fn sd_refusal(status: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// `ProviderManagerTests.SaveImage_ProviderRefusesWithBody_KeepsTheBody`
    /// and `LibraryManagerConvertImageTests`
    /// (jellyfin/jellyfin#18048, merged after v12.4): the refused body reaches
    /// the Schedules Direct client, whatever the status. A `429` or a `5xx`
    /// is not asked for again to get it.
    #[rstest::rstest]
    #[case("200 OK", 200)]
    #[case("403 Forbidden", 403)]
    #[case("404 Not Found", 404)]
    #[case("429 Too Many Requests", 429)]
    #[case("503 Service Unavailable", 503)]
    #[tokio::test]
    async fn a_schedules_direct_refusal_is_reported_with_its_body(
        #[case] line: &str,
        #[case] status: u16,
    ) {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![sd_refusal(line, SD_LIMIT)]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let sd = Arc::new(FakeSchedulesDirect::default());
        let mgr =
            remote_image_manager(&dir, Duration::from_hours(1)).with_schedules_direct(sd.clone());

        let url = format!("{}/schedulesdirect/image/a.jpg?token=x", server.base_url);
        let err = mgr.cached_remote_image(&url).await.expect_err("refused");
        assert!(matches!(err, ServiceError::Backend(_)), "{err}");
        assert_eq!(
            *sd.failed.lock().expect("lock"),
            [(Some(status), SD_LIMIT.to_owned())]
        );

        // The limit now holds: another image is not asked for at all.
        let url = format!("{}/schedulesdirect/image/b.jpg?token=x", server.base_url);
        let err = mgr.cached_remote_image(&url).await.expect_err("withdrawn");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err}");
        assert_eq!(server.requests(), 1);
        assert_cache_is_empty(&dir);
    }

    /// Images wanted at once wait for each other's answer, so the limit the
    /// first one runs into stops the rest.
    #[tokio::test]
    async fn the_schedules_direct_limit_stops_the_images_already_waiting() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![sd_refusal("200 OK", SD_LIMIT)]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1))
            .with_schedules_direct(Arc::new(FakeSchedulesDirect::default()));

        let requests: Vec<_> = Vec::from_fn(10, |i| {
            let url = format!("{}/schedulesdirect/image/{i}.jpg", server.base_url);
            let mgr = mgr.clone();
            tokio::spawn(async move { mgr.cached_remote_image(&url).await })
        });
        for request in requests {
            assert!(request.await.expect("request").is_err());
        }

        assert_eq!(server.requests(), 1);
    }

    /// Schedules Direct counts a request whether or not the client that caused
    /// it is still there, so its answer is kept, as upstream keeps it: the next
    /// view waits for it and sends no request of its own.
    #[rstest::rstest]
    #[case(
        crate::mock_http::MockServer::raw_ok("Content-Type: image/png\r\n", PNG),
        true
    )]
    #[case(sd_refusal("400 Bad Request", "{}"), false)]
    #[tokio::test]
    async fn a_schedules_direct_answer_is_kept_after_the_client_left(
        #[case] answer: Vec<u8>,
        #[case] image: bool,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        crate::destination::test_support::allow_loopback_images();
        let (listener, _ipv6) = crate::mock_http::loopback_listener().await;
        let address = listener.local_addr().expect("address");
        let url = format!("http://{address}/schedulesdirect/image/a.png");
        let dir = tempfile::tempdir().expect("tempdir");
        let sd = Arc::new(FakeSchedulesDirect::default());
        let mgr =
            remote_image_manager(&dir, Duration::from_hours(1)).with_schedules_direct(sd.clone());
        let view = || {
            let (mgr, url) = (mgr.clone(), url.clone());
            tokio::spawn(async move { mgr.cached_remote_image(&url).await })
        };

        let client = view();
        let (mut request, _) = listener.accept().await.expect("a request");
        // Another request would be refused, and reported as a failure.
        drop(listener);
        let read = request.read(&mut [0; 4096]).await.expect("read");
        assert_ne!(read, 0);
        client.abort();
        assert!(client.await.expect_err("aborted").is_cancelled());
        let next = view();
        tokio::time::sleep(Duration::from_millis(100)).await;
        request.write_all(&answer).await.expect("answer");
        drop(request);

        assert_eq!(next.await.expect("next view").is_ok(), image);
        assert_eq!(sd.succeeded.lock().expect("lock").len(), usize::from(image));
        let refusal = (!image).then(|| (Some(400), "{}".to_owned()));
        assert_eq!(*sd.failed.lock().expect("lock"), Vec::from_iter(refusal));
    }

    /// An image Schedules Direct says to drop is reported as gone, where any
    /// other failure only means "not now". Neither is asked for again on the
    /// next view, whatever the status: a stale token stays in the row's URL
    /// until the next guide refresh.
    #[rstest::rstest]
    #[case(ImageDownloadFailureAction::RemoveImage, true)]
    #[case(ImageDownloadFailureAction::None, false)]
    #[tokio::test]
    async fn a_dropped_schedules_direct_image_is_not_found(
        #[case] action: ImageDownloadFailureAction,
        #[case] gone: bool,
    ) {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![sd_refusal("400 Bad Request", "{}")]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1)).with_schedules_direct(
            Arc::new(FakeSchedulesDirect {
                action: Some(action),
                ..FakeSchedulesDirect::default()
            }),
        );

        let url = format!("{}/SchedulesDirect/a.jpg", server.base_url);
        let err = mgr.cached_remote_image(&url).await.expect_err("refused");
        assert_eq!(matches!(err, ServiceError::NotFound(_)), gone, "{err}");

        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert_eq!(server.requests(), 1);
    }

    /// `ConvertImageToLocal_Blocked_DoesNotDownload`: a withdrawn image is not
    /// asked for, but one already cached is still served, and nobody else's
    /// images are touched or reported.
    #[tokio::test]
    async fn the_schedules_direct_limit_leaves_cached_and_other_images_alone() {
        use crate::mock_http::MockServer;
        let png = MockServer::raw_ok("Content-Type: image/png\r\n", PNG);
        let server = MockServer::start_raw(vec![png]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let sd = Arc::new(FakeSchedulesDirect::default());
        let mgr =
            remote_image_manager(&dir, Duration::from_hours(1)).with_schedules_direct(sd.clone());
        let cached = format!("{}/schedulesdirect/image/a.jpg", server.base_url);
        mgr.cached_remote_image(&cached).await.expect("downloaded");
        assert_eq!(*sd.succeeded.lock().expect("lock"), [cached.as_str()]);

        sd.withdrawn
            .store(true, std::sync::atomic::Ordering::SeqCst);

        mgr.cached_remote_image(&cached).await.expect("cached");
        assert_eq!(server.requests(), 1);
        let new = format!("{}/schedulesdirect/image/b.jpg", server.base_url);
        assert!(mgr.cached_remote_image(&new).await.is_err());
        assert_eq!(server.requests(), 1);
        let other = format!("{}/image/b.jpg", server.base_url);
        mgr.cached_remote_image(&other).await.expect("downloaded");
        assert_eq!(server.requests(), 2);
        assert_eq!(sd.succeeded.lock().expect("lock").len(), 1);
        assert!(sd.failed.lock().expect("lock").is_empty());
    }

    /// Upstream counts a failed connection, and nothing that Schedules Direct
    /// never answered for: a cooldown sends no request at all.
    #[tokio::test]
    async fn a_schedules_direct_cooldown_is_not_reported() {
        crate::destination::test_support::allow_loopback_images();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", closed.local_addr().expect("addr"));
        drop(closed);
        let dir = tempfile::tempdir().expect("tempdir");
        let sd = Arc::new(FakeSchedulesDirect::default());
        let mgr = remote_image_manager(&dir, Duration::ZERO).with_schedules_direct(sd.clone());

        for image in ["a", "b", "c"] {
            let url = format!("{base}/schedulesdirect/image/{image}.jpg");
            assert!(mgr.cached_remote_image(&url).await.is_err());
        }

        assert_eq!(*sd.failed.lock().expect("lock"), [(None, String::new())]);
    }

    /// Each kind of answer that holds no image costs one request per lifetime
    /// of its entry, and leaves nothing in the cache.
    #[rstest::rstest]
    #[case::not_found(crate::mock_http::MockServer::raw_status("404 Not Found"))]
    #[case::forbidden(crate::mock_http::MockServer::raw_status("403 Forbidden"))]
    #[case::a_page(crate::mock_http::MockServer::raw_ok(
        "Content-Type: text/html\r\n",
        b"<html></html>",
    ))]
    #[case::a_page_declared_an_image(crate::mock_http::MockServer::raw_ok(
        "Content-Type: image/png\r\n",
        b"<html></html>",
    ))]
    #[case::over_the_limit(crate::mock_http::MockServer::raw_ok(
        "Content-Type: image/png\r\nContent-Length: 999999999999\r\n",
        b"",
    ))]
    #[tokio::test]
    async fn a_url_that_gave_no_image_is_left_alone_until_its_entry_expires(
        #[case] answer: Vec<u8>,
    ) {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![answer]).await;
        let url = format!("{}/logo.png", server.base_url);

        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        for _ in 0..3 {
            assert!(mgr.cached_remote_image(&url).await.is_err());
        }
        assert_eq!(server.requests(), 1);
        assert_cache_is_empty(&dir);

        let mgr = remote_image_manager(&dir, Duration::ZERO);
        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert_eq!(server.requests(), 3, "an expired entry asks again");
    }

    /// A blip must not hide a good image for the cache's lifetime: only an
    /// answer about the image is remembered.
    #[rstest::rstest]
    #[case::another_status(crate::mock_http::MockServer::raw_status("401 Unauthorized"))]
    #[case::a_body_cut_off(crate::mock_http::MockServer::raw_ok(
        "Content-Type: image/png\r\nContent-Length: 9000\r\n",
        PNG,
    ))]
    #[tokio::test]
    async fn a_failure_that_says_nothing_about_the_image_is_tried_again(#[case] first: Vec<u8>) {
        use crate::mock_http::MockServer;
        let good = MockServer::raw_ok("Content-Type: image/png\r\n", PNG);
        let server = MockServer::start_raw(vec![first, good]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert_cache_is_empty(&dir);
        let cached = mgr.cached_remote_image(&url).await.expect("the image");
        assert_eq!(std::fs::read(&cached).expect("file"), PNG);
        assert_eq!(server.requests(), 2);
    }

    /// A provider cooldown refuses the request before it is sent, so it says
    /// nothing about the URL.
    #[tokio::test]
    async fn a_cooldown_is_not_remembered() {
        use crate::mock_http::MockServer;
        let quota = "Content-Type: image/png\r\nX-RateLimit-Remaining: 0\r\n\
                     X-RateLimit-Reset-In: 120\r\n";
        let server = MockServer::start_raw(vec![MockServer::raw_ok(quota, PNG)]).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));

        let first = format!("{}/first.png", server.base_url);
        mgr.cached_remote_image(&first).await.expect("cached");
        let second = format!("{}/second.png", server.base_url);
        assert!(mgr.cached_remote_image(&second).await.is_err());
        assert_eq!(server.requests(), 1);
        let key = ferrofin_common::extensions::get_md5(&second);
        assert!(!mgr.remote_image_requests.negative.contains(key));
    }

    /// A refused URL moves on to the next one in the row, each request.
    #[tokio::test]
    async fn the_next_url_answers_for_a_refused_one() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_typed(vec![
            ("/page", "text/html", b"<html/>".to_vec()),
            ("/logo.png", "image/png", PNG.to_vec()),
        ])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let path = format!("{0}/page|{0}/logo.png", server.base_url);
        for _ in 0..2 {
            let cached = mgr.cached_remote_image(&path).await.expect("the second");
            assert_eq!(std::fs::read(&cached).expect("file"), PNG);
        }
    }

    /// A body that goes past the limit part way stops there and leaves no
    /// partial file, with the URL remembered like any other refusal.
    #[tokio::test]
    async fn a_body_past_the_limit_is_stopped_and_leaves_nothing() {
        use crate::mock_http::MockServer;
        let limit = crate::rate_limit::request_limits().download_max_bytes;
        let mut body = vec![0_u8; usize::try_from(limit).expect("limit") + 1];
        body[..PNG.len()].copy_from_slice(PNG);
        let server = MockServer::start_raw(vec![MockServer::raw_ok(
            "Content-Type: image/png\r\n",
            &body,
        )])
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert_cache_is_empty(&dir);
        assert!(mgr.cached_remote_image(&url).await.is_err());
        assert_eq!(server.requests(), 1);
    }

    /// A client that disconnects cancels the download with its request. Its
    /// partial file goes with it, and the next request starts over.
    #[tokio::test]
    async fn a_cancelled_download_leaves_nothing() {
        use crate::mock_http::MockServer;
        let mut body = vec![0_u8; 64 * 1024];
        body[..PNG.len()].copy_from_slice(PNG);
        let server = MockServer::start_stalled(MockServer::raw_ok(
            "Content-Type: image/png\r\nContent-Length: 1000000\r\n",
            &body,
        ))
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = remote_image_manager(&dir, Duration::from_hours(1));
        let url = format!("{}/logo.png", server.base_url);

        let download = tokio::spawn({
            let (mgr, url) = (mgr.clone(), url.clone());
            async move { mgr.cached_remote_image(&url).await }
        });
        tokio::time::timeout(Duration::from_secs(10), async {
            while cached_files(&dir).is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the download started");

        download.abort();
        assert!(download.await.is_err_and(|err| err.is_cancelled()));
        assert_cache_is_empty(&dir);
    }

    /// `POST /Items/{id}/RemoteImages/Download` goes through the same limit
    /// and content check, and says why.
    #[tokio::test]
    async fn saving_a_url_refuses_what_the_cache_would() {
        use crate::mock_http::MockServer;
        let dir = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let mgr = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            dir.path().to_path_buf(),
        );
        let over_limit = MockServer::start_raw(vec![MockServer::raw_ok(
            "Content-Type: image/png\r\nContent-Length: 999999999999\r\n",
            b"",
        )])
        .await;
        let err = mgr
            .save_image_from_url(item_id, &over_limit.base_url, ImageType::Logo, None)
            .await
            .expect_err("over the limit");
        assert!(err.to_string().contains("image_download_max_mb"), "{err}");

        let mislabelled = MockServer::start_raw(vec![MockServer::raw_ok(
            "Content-Type: image/png\r\n",
            b"<html></html>",
        )])
        .await;
        let err = mgr
            .save_image_from_url(item_id, &mislabelled.base_url, ImageType::Logo, None)
            .await
            .expect_err("not an image");
        assert!(err.to_string().contains("not an image"), "{err}");

        // A private address no setting allows (gl-1096): the admin is told
        // which setting would.
        let err = mgr
            .save_image_from_url(
                item_id,
                "http://10.255.255.1/logo.png",
                ImageType::Logo,
                None,
            )
            .await
            .expect_err("refused");
        assert!(
            err.to_string().contains("image_private_http_allow"),
            "{err}"
        );
        assert!(!crate::local_images::own_art_dir(dir.path(), item_id).exists());
    }

    /// The download half of `LibraryManager.ConvertImageToLocal`: each
    /// `|`-separated URL in turn, the first image kept in a cache folder named
    /// by its URL and served from there afterwards; the row is left alone.
    #[tokio::test]
    async fn a_remote_image_is_cached_once_by_its_url() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_typed(vec![
            ("/logo.png", "image/png", PNG.to_vec()),
            ("/page", "text/html", b"<html/>".to_vec()),
        ])
        .await;
        let base = server.base_url.clone();
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = LocalProviderManager::default()
            .with_remote_image_cache(dir.path().to_path_buf(), std::time::Duration::from_hours(1));

        // The first URL is missing (404), so the second one is kept.
        let logo = format!("{base}/logo.png");
        let path = format!("{base}/gone.png|{logo}");
        let cached = mgr.cached_remote_image(&path).await.expect("cached");
        let folder = dir.path().join(
            ferrofin_common::extensions::get_md5(&logo)
                .simple()
                .to_string(),
        );
        assert_eq!(std::path::Path::new(&cached), folder.join("image.png"));
        assert_eq!(std::fs::read(&cached).expect("file"), PNG);

        // Served from the cache once the remote is gone.
        drop(server);
        assert_eq!(
            mgr.cached_remote_image(&path).await.expect("cached"),
            cached
        );

        // A page that is not an image is not cached, and no cache is no copy.
        let server =
            MockServer::start_typed(vec![("/page", "text/html", b"<html/>".to_vec())]).await;
        let page = format!("{}/page", server.base_url);
        assert!(mgr.cached_remote_image(&page).await.is_err());
        assert!(
            LocalProviderManager::default()
                .cached_remote_image(&page)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_downloaded_image_is_typed_from_the_response_and_a_non_image_is_refused() {
        // C# `ProviderManager.SaveImage` reads
        // `response.Content.Headers.ContentType`, falls back to the URL PATH
        // only when that is missing/`application/octet-stream`, and THROWS on
        // anything that is not `image/*`. Ferrofin used to guess from the URL
        // suffix alone ("ends with .png ? png : jpeg"), which stored a PNG
        // served from an extensionless URL as `.jpg` and served it back as
        // `image/jpeg` — and stored a JSON document as the item's artwork.
        use crate::mock_http::MockServer;
        // A 1x1 PNG, so the bytes are a real image too.
        const PNG: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52,
        ];
        let server = MockServer::start_typed(vec![
            ("/extensionless", "image/png", PNG.to_vec()),
            ("/notanimage", "application/json", b"{\"hello\":1}".to_vec()),
        ])
        .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let mgr = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            dir.path().to_path_buf(),
        );
        let item_dir = crate::local_images::own_art_dir(dir.path(), item_id);

        // An extensionless URL serving `image/png` lands as a `.png`.
        mgr.save_image_from_url(
            item_id,
            &format!("{}/extensionless", server.base_url),
            ImageType::Logo,
            None,
        )
        .await
        .expect("png saved");
        assert!(
            item_dir.join("logo.png").is_file(),
            "typed from the response"
        );
        assert!(
            !item_dir.join("logo.jpg").exists(),
            "not the URL-suffix guess"
        );

        // A URL that answers JSON is refused, and nothing is written.
        let err = mgr
            .save_image_from_url(
                item_id,
                &format!("{}/notanimage", server.base_url),
                ImageType::Art,
                None,
            )
            .await
            .expect_err("a non-image is refused");
        assert!(
            err.to_string().contains("instead of an image type"),
            "the C# message names what came back: {err}"
        );
        assert!(
            !item_dir.join("clearart.jpg").exists() && !item_dir.join("clearart.json").exists(),
            "a refused download writes no artwork"
        );
    }

    /// The error is logged at the handler boundary, and an image URL can carry
    /// an account or a token (Schedules Direct's `?token=`).
    #[tokio::test]
    async fn a_failed_image_download_names_only_the_host() {
        crate::destination::test_support::allow_loopback_images();
        let dir = tempfile::tempdir().expect("tempdir");
        let mgr = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            dir.path().to_path_buf(),
        );

        let err = mgr
            .save_image_from_url(
                Uuid::new_v4(),
                "http://acct-user:info-secret@127.0.0.1:0/path-secret/1.jpg?token=query-secret",
                ImageType::Primary,
                None,
            )
            .await
            .expect_err("nothing listens there");

        assert_eq!(
            err.to_string(),
            "backend error: could not download remote image http://127.0.0.1:0"
        );

        // A refused one names only the host too.
        let err = mgr
            .save_image_from_url(
                Uuid::new_v4(),
                "http://acct-user:info-secret@10.255.255.1/path-secret/1.jpg?token=query-secret",
                ImageType::Primary,
                None,
            )
            .await
            .expect_err("a private address");
        assert_eq!(
            err.to_string(),
            "backend error: remote image http://10.255.255.1 is at a private address, which \
             image downloads may not reach unless image_private_http_allow lists it"
        );
    }

    #[rstest::rstest]
    #[case::first(ImageType::Backdrop, 0, &[], Some(0))]
    #[case::count_collision(ImageType::Backdrop, 1, &["backdrop1.png"], Some(2))]
    #[case::gap(ImageType::Backdrop, 2, &["backdrop.png", "backdrop2.png"], Some(1))]
    #[case::case_and_extension(ImageType::Backdrop, 2, &["BACKDROP1.JPG", "backdrop2.webp"], Some(3))]
    #[case::other_stems(ImageType::Backdrop, 2, &["fanart.png", "not-backdrop1.png"], Some(1))]
    #[case::replacement_slot(ImageType::Backdrop, 1, &["backdrop.png", "backdrop1.png", "backdrop2.png"], Some(3))]
    #[case::explicit_zero(ImageType::Backdrop, 0, &["backdrop.png", "backdrop1.png"], Some(0))]
    #[case::screenshot_single(ImageType::Screenshot, 2, &["backdrop2.png"], None)]
    #[case::single_image_unchanged(ImageType::Primary, 2, &["backdrop1.png"], None)]
    fn image_upload_backdrop_filenames_match_pinned_source(
        #[case] kind: ImageType,
        #[case] slot: usize,
        #[case] paths: &[&str],
        #[case] expected: Option<i32>,
    ) {
        use super::image_upload_file_index;
        let images: Vec<_> = paths
            .iter()
            .map(|path| ItemImageInfo {
                path: format!("/metadata/{path}"),
                image_type: ImageType::Backdrop,
                date_modified: chrono::Utc::now(),
                width: 1,
                height: 1,
                blur_hash: None,
            })
            .collect();
        assert_eq!(
            image_upload_file_index(kind, slot, &images).unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn image_upload_backdrop_append_does_not_overwrite_a_referenced_file() {
        use super::image_upload_file_index;
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9020);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        // One existing slot whose filename is backdrop1. Slot count 1 must
        // append a distinct path rather than overwrite that referenced file.
        let existing = manager
            .write_image_file(
                item_id,
                "Movie",
                b"earlier",
                "image/png",
                ImageType::Backdrop,
                Some(1),
            )
            .await
            .unwrap();
        let index =
            image_upload_file_index(ImageType::Backdrop, 1, std::slice::from_ref(&existing))
                .unwrap();
        let appended = manager
            .write_image_file(
                item_id,
                "Movie",
                b"later",
                "image/png",
                ImageType::Backdrop,
                index,
            )
            .await
            .unwrap();
        assert_ne!(appended.path, existing.path);
        assert_eq!(std::fs::read(&existing.path).unwrap(), b"earlier");
        assert_eq!(std::fs::read(&appended.path).unwrap(), b"later");
        assert!(appended.path.strip_suffix("backdrop2.png").is_some());
        // The same PNG bytes do not change filename allocation or ownership.
        let current = [existing.clone(), appended];
        let index = image_upload_file_index(ImageType::Backdrop, 2, &current).unwrap();
        let identical = manager
            .write_image_file(
                item_id,
                "Movie",
                b"earlier",
                "image/png",
                ImageType::Backdrop,
                index,
            )
            .await
            .unwrap();
        assert!(identical.path.strip_suffix("backdrop3.png").is_some());
        assert_eq!(std::fs::read(existing.path).unwrap(), b"earlier");
    }

    /// An image processor that measures every file `size` (or fails to,
    /// `None`) and gives it the blurhash `hash` (or fails to), running
    /// `during` once, at its first measure.
    struct MeasuringProcessor {
        size: Option<(i32, i32)>,
        hash: Option<&'static str>,
        during: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl MeasuringProcessor {
        fn new(size: Option<(i32, i32)>, hash: Option<&'static str>) -> Self {
            Self {
                size,
                hash,
                during: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl ferrofin_traits::drawing::ImageProcessor for MeasuringProcessor {
        fn supported_input_formats(&self) -> Vec<String> {
            vec![]
        }
        fn supports_image_collage_creation(&self) -> bool {
            false
        }
        fn supported_image_output_formats(&self) -> Vec<ferrofin_model::drawing::ImageFormat> {
            vec![]
        }
        async fn get_image_dimensions(
            &self,
            _path: &str,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ServiceError> {
            if let Some(during) = self.during.lock().unwrap().take() {
                during();
            }
            self.size
                .map(|(width, height)| ferrofin_model::drawing::ImageDimensions { width, height })
                .ok_or_else(|| ServiceError::backend("undecodable"))
        }
        async fn get_item_image_dimensions(
            &self,
            _item_id: Uuid,
            info: &ItemImageInfo,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ServiceError> {
            self.get_image_dimensions(&info.path).await
        }
        async fn get_image_blur_hash(&self, _path: &str) -> Result<String, ServiceError> {
            self.hash
                .map(str::to_owned)
                .ok_or_else(|| ServiceError::backend("no hash"))
        }
        async fn get_image_blur_hash_sized(
            &self,
            path: &str,
            size: ferrofin_model::drawing::ImageDimensions,
        ) -> Result<String, ServiceError> {
            if size.width <= 0 || size.height <= 0 {
                return Ok(String::new());
            }
            self.get_image_blur_hash(path).await
        }
        async fn get_image_cache_tag(
            &self,
            _item_path: Option<&str>,
            _image: &ItemImageInfo,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn get_image_cache_tag_for_path(
            &self,
            _base_item_path: &str,
            _image_date_modified: chrono::DateTime<chrono::Utc>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn process_image(
            &self,
            _options: &ferrofin_traits::options::ImageProcessingOptions,
        ) -> Result<ferrofin_traits::drawing::ProcessedImage, ServiceError> {
            Err(ServiceError::backend("not drawn"))
        }
        async fn create_image_collage(
            &self,
            _options: &ferrofin_traits::options::ImageCollageOptions,
            _library_name: Option<&str>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A manager over `store` whose saves measure images with `processor`.
    fn measuring(
        store: &Arc<RecordingStore>,
        dir: &std::path::Path,
        size: Option<(i32, i32)>,
        hash: Option<&'static str>,
    ) -> LocalProviderManager {
        LocalProviderManager::default()
            .with_image_store(Arc::clone(store) as _, dir.to_path_buf())
            .with_image_processor(Arc::new(MeasuringProcessor::new(size, hash)))
    }

    /// A stored row for a file written under `dir`, recorded with `size` and
    /// `hash` and dated by its file.
    fn stored_image(
        dir: &std::path::Path,
        name: &str,
        image_type: ImageType,
        (width, height): (i32, i32),
        hash: Option<&str>,
    ) -> ItemImageInfo {
        let path = dir.join(name);
        std::fs::write(&path, b"art").unwrap();
        ItemImageInfo {
            date_modified: ferrofin_traits::options::file_date_modified(&path),
            path: path.to_string_lossy().into_owned(),
            image_type,
            width,
            height,
            blur_hash: hash.map(str::to_owned),
        }
    }

    /// gl-1054: an upload, like every image save (`UpdateItemAsync` with
    /// `ImageUpdate`, `RunMetadataSavers` → `UpdateImagesAsync(force)`), stores
    /// the new image measured, and measures the item's other images again.
    #[tokio::test]
    async fn an_image_save_measures_the_items_images() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x1054);
        let logo = stored_image(dir.path(), "logo.png", ImageType::Logo, (0, 0), None);
        store.images.lock().unwrap().push((item, logo.clone()));
        measuring(&store, dir.path(), Some((120, 180)), Some("LKO2"))
            .save_image(item, b"art", "image/png", ImageType::Primary, None)
            .await
            .expect("upload");
        let saved: Vec<_> = store
            .images
            .lock()
            .unwrap()
            .iter()
            .map(|(_, image)| {
                (
                    image.image_type,
                    image.width,
                    image.height,
                    image.blur_hash.clone(),
                )
            })
            .collect();
        assert_eq!(
            saved,
            [
                (ImageType::Logo, 120, 180, Some("LKO2".to_owned())),
                (ImageType::Primary, 120, 180, Some("LKO2".to_owned())),
            ]
        );
    }

    /// A save that is no image or edit save measures only what
    /// `ImageNeedsRefresh` flags: a missing size or blurhash, or a file whose
    /// time moved; a local image whose file is gone is dropped
    /// (`ValidateImages`), and a remote one is left as it is.
    #[tokio::test]
    async fn a_plain_save_measures_only_the_images_that_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x1055);
        let current = stored_image(
            dir.path(),
            "poster.png",
            ImageType::Primary,
            (10, 20),
            Some("OLD"),
        );
        let unmeasured = stored_image(dir.path(), "logo.png", ImageType::Logo, (0, 0), None);
        // Complete, but its file is gone.
        let gone = stored_image(
            dir.path(),
            "landscape.png",
            ImageType::Thumb,
            (10, 20),
            Some("OLD"),
        );
        std::fs::remove_file(&gone.path).unwrap();
        let remote = ItemImageInfo {
            path: "https://img.example/backdrop.jpg".into(),
            image_type: ImageType::Backdrop,
            ..ItemImageInfo::default()
        };
        store.images.lock().unwrap().extend(
            [&current, &unmeasured, &gone, &remote]
                .into_iter()
                .map(|image| (item, image.clone())),
        );
        measuring(&store, dir.path(), Some((120, 180)), Some("NEW"))
            .update_to_repository(item, ItemUpdateType::MetadataImport)
            .await
            .expect("save");
        let saved: Vec<_> = store
            .images
            .lock()
            .unwrap()
            .iter()
            .map(|(_, image)| (image.image_type, image.width, image.blur_hash.clone()))
            .collect();
        assert_eq!(
            saved,
            [
                (ImageType::Primary, 10, Some("OLD".to_owned())),
                (ImageType::Logo, 120, Some("NEW".to_owned())),
                (ImageType::Backdrop, 0, None),
            ]
        );
    }

    /// A save from `ImageUpdate` up in upstream's order (`ImageUpdate`,
    /// `MetadataDownload`, `MetadataEdit`) measures every local image, current
    /// or not; a lower one measures only what needs it.
    #[rstest::rstest]
    #[case(ItemUpdateType::ImageUpdate, 120)]
    #[case(ItemUpdateType::MetadataDownload, 120)]
    #[case(ItemUpdateType::MetadataEdit, 120)]
    #[case(ItemUpdateType::MetadataImport, 10)]
    #[tokio::test]
    async fn an_image_download_or_edit_save_measures_every_image(
        #[case] update: ItemUpdateType,
        #[case] width: i32,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x1057);
        let current = stored_image(
            dir.path(),
            "poster.png",
            ImageType::Primary,
            (10, 20),
            Some("OLD"),
        );
        store.images.lock().unwrap().push((item, current));
        measuring(&store, dir.path(), Some((120, 180)), Some("NEW"))
            .update_to_repository(item, update)
            .await
            .expect("save");
        assert_eq!(store.images.lock().unwrap()[0].1.width, width);
    }

    /// A guide programme's images are left alone (`isLiveTvShow`), and a Live
    /// TV channel's file outside the metadata directory is never read.
    #[rstest::rstest]
    #[case(BaseItemKind::LiveTvProgram, "metadata", 0)]
    #[case(BaseItemKind::LiveTvChannel, "elsewhere", 0)]
    #[case(BaseItemKind::LiveTvChannel, "metadata", 120)]
    #[tokio::test]
    async fn live_tv_images_are_measured_only_where_they_may_be_read(
        #[case] kind: BaseItemKind,
        #[case] folder: &str,
        #[case] width: i32,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let art_root = dir.path().join("metadata").join("library");
        let files = dir.path().join(folder).join("library");
        std::fs::create_dir_all(&files).unwrap();
        let store = Arc::new(RecordingStore::default());
        let mut row = row("Folder", "Channel 4");
        row.type_ = kind.stored_type_name().expect("stored type").to_owned();
        let item = Uuid::parse_str(&row.id).unwrap();
        let logo = stored_image(&files, "logo.png", ImageType::Primary, (0, 0), None);
        store.images.lock().unwrap().push((item, logo));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item, row)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, art_root)
            .with_image_processor(Arc::new(MeasuringProcessor::new(
                Some((120, 180)),
                Some("NEW"),
            )))
            .update_to_repository(item, ItemUpdateType::ImageUpdate)
            .await
            .expect("save");
        assert_eq!(store.images.lock().unwrap()[0].1.width, width);
    }

    /// The rows are read again before they are written: an image saved while
    /// the others are measured stays, and so does a row saved again at the
    /// same path (a new upload) in the meantime; only the rows still as they
    /// were read take their measure.
    #[tokio::test]
    async fn an_image_saved_while_measuring_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x1058);
        let poster = stored_image(dir.path(), "poster.png", ImageType::Primary, (0, 0), None);
        let logo = stored_image(dir.path(), "logo.png", ImageType::Logo, (0, 0), None);
        let thumb = stored_image(
            dir.path(),
            "landscape.png",
            ImageType::Thumb,
            (7, 7),
            Some("T"),
        );
        let reuploaded = ItemImageInfo {
            date_modified: logo.date_modified + chrono::TimeDelta::seconds(5),
            ..logo.clone()
        };
        store
            .images
            .lock()
            .unwrap()
            .extend([(item, poster), (item, logo)]);
        let processor = MeasuringProcessor::new(Some((120, 180)), Some("NEW"));
        let meanwhile = Arc::clone(&store);
        let (added, replaced) = (thumb.clone(), reuploaded.clone());
        *processor.during.lock().unwrap() = Some(Box::new(move || {
            let mut images = meanwhile.images.lock().unwrap();
            images[1].1 = replaced;
            images.push((item, added));
        }));
        LocalProviderManager::default()
            .with_image_store(Arc::clone(&store) as _, dir.path().to_path_buf())
            .with_image_processor(Arc::new(processor))
            .update_to_repository(item, ItemUpdateType::MetadataImport)
            .await
            .expect("save");
        let saved: Vec<_> = store
            .images
            .lock()
            .unwrap()
            .iter()
            .map(|(_, image)| image.clone())
            .collect();
        assert_eq!(saved.len(), 3, "{saved:?}");
        assert_eq!(
            (saved[0].width, saved[0].blur_hash.as_deref()),
            (120, Some("NEW"))
        );
        assert_eq!(
            saved[1], reuploaded,
            "the row saved again keeps its new date"
        );
        assert_eq!(saved[2], thumb, "the image saved meanwhile stays");
    }

    /// gl-2262: a refresh that replaces the images deletes their files first
    /// and saves the new rows later, often under an old path. An image list
    /// that found the files gone drops only the rows it read, even when the
    /// refresh saves between its last read and its write, and what it measured
    /// still lands.
    #[tokio::test]
    async fn images_saved_just_before_the_measured_ones_are_written_stay() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x2262);
        let old = stored_image(
            dir.path(),
            "backdrop.png",
            ImageType::Backdrop,
            (7, 7),
            Some("B"),
        );
        std::fs::remove_file(&old.path).unwrap();
        let logo = stored_image(dir.path(), "logo.png", ImageType::Logo, (0, 0), None);
        let new = ItemImageInfo {
            date_modified: old.date_modified + chrono::TimeDelta::seconds(5),
            ..old.clone()
        };
        let thumb = stored_image(
            dir.path(),
            "landscape.png",
            ImageType::Thumb,
            (7, 7),
            Some("T"),
        );
        store
            .images
            .lock()
            .unwrap()
            .extend([(item, old), (item, logo.clone())]);
        *store.saved_meanwhile.lock().unwrap() = Some(vec![
            (item, new.clone()),
            (item, logo.clone()),
            (item, thumb.clone()),
        ]);
        measuring(&store, dir.path(), Some((120, 180)), Some("NEW"))
            .update_outdated_images(item)
            .await
            .expect("update");
        let logo = ItemImageInfo {
            width: 120,
            height: 180,
            blur_hash: Some("NEW".to_owned()),
            ..logo
        };
        assert_eq!(store.stored(), [new, logo, thumb]);
    }

    /// As upstream, a size that cannot be read is stored 0x0, and a blurhash
    /// that cannot be computed is empty (as a 0x0 image's is).
    #[rstest::rstest]
    #[case::no_size(None, Some("LKO2"), (0, 0))]
    #[case::no_hash(Some((120, 180)), None, (120, 180))]
    #[tokio::test]
    async fn a_failed_measure_stores_upstreams_values(
        #[case] size: Option<(i32, i32)>,
        #[case] hash: Option<&'static str>,
        #[case] stored: (i32, i32),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RecordingStore::default());
        let item = Uuid::from_u128(0x1056);
        let image = stored_image(
            dir.path(),
            "poster.png",
            ImageType::Primary,
            (10, 20),
            Some("OLD"),
        );
        store.images.lock().unwrap().push((item, image));
        measuring(&store, dir.path(), size, hash)
            .update_to_repository(item, ItemUpdateType::ImageUpdate)
            .await
            .expect("save");
        let (_, saved) = store.images.lock().unwrap()[0].clone();
        assert_eq!((saved.width, saved.height), stored);
        assert_eq!(saved.blur_hash.as_deref(), Some(""));
    }

    /// `ImageSaver.GetStandardSavePath` with `saveLocally` false: an upload, a
    /// chosen image or a refresh download is saved in the item's
    /// `GetInternalMetadataPath()` (`{root}/{xx}/{idN}`) under upstream's
    /// name for the item's kind, as Jellyfin 12.4 saves it.
    #[rstest::rstest]
    #[case("Movie", ImageType::Primary, None, "poster.png")]
    #[case("MusicAlbum", ImageType::Primary, None, "folder.png")]
    #[case("Person", ImageType::Primary, None, "folder.png")]
    #[case("Movie", ImageType::Thumb, None, "landscape.png")]
    #[case("Movie", ImageType::Art, None, "clearart.png")]
    #[case("Movie", ImageType::BoxRear, None, "back.png")]
    #[case("MusicAlbum", ImageType::Disc, None, "cdart.png")]
    #[case("Movie", ImageType::Disc, None, "disc.png")]
    #[case("Movie", ImageType::Logo, None, "logo.png")]
    #[case("Movie", ImageType::Backdrop, Some(0), "backdrop.png")]
    #[case("Movie", ImageType::Backdrop, Some(2), "backdrop2.png")]
    #[tokio::test]
    async fn an_image_is_saved_where_jellyfin_saves_it(
        #[case] kind: &str,
        #[case] image_type: ImageType,
        #[case] index: Option<i32>,
        #[case] file: &str,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::parse_str("0c6efd17-cf3f-915e-4920-09bd22e572ed").unwrap();
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let image = manager
            .write_image_file(item_id, kind, b"art", "image/png", image_type, index)
            .await
            .unwrap();
        assert_eq!(
            std::path::Path::new(&image.path),
            directory
                .path()
                .join("0c/0c6efd17cf3f915e492009bd22e572ed")
                .join(file)
        );
    }

    /// An upload is named for the item it is saved for, read from its row:
    /// a music album's Primary is `folder`, a movie's `poster`.
    #[rstest::rstest]
    #[case("MusicAlbum", "folder.png")]
    #[case("Movie", "poster.png")]
    #[tokio::test]
    async fn an_upload_is_named_for_the_items_kind(#[case] kind: &str, #[case] file: &str) {
        let dir = tempfile::tempdir().expect("tmp");
        let store = Arc::new(RecordingStore::default());
        let item = row(kind, "Item");
        let id = Uuid::parse_str(&item.id).expect("id");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(id, item)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, dir.path().to_path_buf());
        mgr.save_image(id, b"art", "image/png", ImageType::Primary, None)
            .await
            .expect("save");
        let saved = store.images.lock().unwrap().last().cloned().expect("row").1;
        assert_eq!(
            std::path::Path::new(&saved.path),
            crate::local_images::own_art_dir(dir.path(), id).join(file)
        );
    }

    /// `ImageSaver.SaveImage`'s "Delete the current path": an image an
    /// earlier build saved in the item's `{ID}` folder is the item's own, so
    /// its file goes once a new one replaces it.
    #[tokio::test]
    async fn replacing_an_image_an_earlier_build_saved_removes_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9592);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let earlier = crate::local_images::earlier_art_dir(directory.path(), item_id);
        std::fs::create_dir_all(&earlier).unwrap();
        let previous_path = earlier.join("primary.png");
        std::fs::write(&previous_path, b"earlier").unwrap();
        let replacement = manager
            .write_image_file(
                item_id,
                "Movie",
                b"later",
                "image/png",
                ImageType::Primary,
                None,
            )
            .await
            .unwrap();
        let previous = ItemImageInfo {
            path: previous_path.to_string_lossy().into_owned(),
            ..replacement.clone()
        };
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                0,
                &replacement,
            )
            .unwrap();
        assert!(!previous_path.exists());
        assert_eq!(std::fs::read(&replacement.path).unwrap(), b"later");
    }

    /// A refresh replacing every image deletes the files of the types it
    /// acquired that the item kept in its own folders, an earlier build's
    /// `{ID}` folder too, once the new rows are stored; a type it acquired
    /// nothing of keeps its file.
    #[tokio::test]
    async fn a_replacing_refresh_deletes_the_files_it_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x1575_1054);
        let store = Arc::new(RecordingStore::default());
        let manager = LocalProviderManager::default()
            .with_image_store(Arc::clone(&store) as _, directory.path().to_path_buf());
        let earlier = crate::local_images::earlier_art_dir(directory.path(), item_id);
        std::fs::create_dir_all(&earlier).unwrap();
        let stored_at = |name: &str, image_type| {
            let path = earlier.join(name);
            std::fs::write(&path, b"earlier").unwrap();
            ItemImageInfo {
                path: path.to_string_lossy().into_owned(),
                image_type,
                date_modified: chrono::Utc::now(),
                width: 0,
                height: 0,
                blur_hash: None,
            }
        };
        let stored = [
            stored_at("primary.jpg", ImageType::Primary),
            stored_at("logo.png", ImageType::Logo),
        ];
        store
            .images
            .lock()
            .unwrap()
            .extend(stored.iter().map(|image| (item_id, image.clone())));
        let acquired = super::AcquiredImage {
            image_type: ImageType::Primary,
            bytes: b"new".to_vec(),
            mime: "image/png".to_owned(),
        };
        assert!(
            manager
                .persist_acquired_images(
                    item_id,
                    &row("Movie", "Heat"),
                    vec![acquired],
                    &stored,
                    crate::image_policy::ImageAcquisitionPolicy::new(None, "Movie"),
                    super::ImageFetch::All,
                )
                .await
                .unwrap()
        );
        let saved = store.images.lock().unwrap().clone();
        let new = &saved
            .iter()
            .find(|(_, image)| image.image_type == ImageType::Primary)
            .unwrap()
            .1;
        assert_eq!(std::fs::read(&new.path).unwrap(), b"new");
        assert_eq!(saved.len(), 2);
        assert!(!std::path::Path::new(&stored[0].path).exists(), "replaced");
        assert!(std::path::Path::new(&stored[1].path).is_file(), "kept");
    }

    /// An image uploaded since the refresh started is neither removed nor
    /// replaced, and takes one of its type's slots.
    #[tokio::test]
    async fn a_replacing_refresh_keeps_what_was_uploaded_since_it_started() {
        use ferrofin_model::configuration::{ImageOption, LibraryOptions, TypeOptions};
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x2277);
        let store = Arc::new(RecordingStore::default());
        let manager = LocalProviderManager::default()
            .with_image_store(Arc::clone(&store) as _, directory.path().to_path_buf());
        let own = crate::local_images::own_art_dir(directory.path(), item_id);
        std::fs::create_dir_all(&own).unwrap();
        let backdrop = |name: &str| {
            let path = own.join(name);
            std::fs::write(&path, name).unwrap();
            ItemImageInfo {
                path: path.to_string_lossy().into_owned(),
                image_type: ImageType::Backdrop,
                date_modified: chrono::Utc::now(),
                width: 0,
                height: 0,
                blur_hash: None,
            }
        };
        let at_start = [backdrop("backdrop.png")];
        let upload = backdrop("backdrop1.png");
        store
            .images
            .lock()
            .unwrap()
            .extend([(item_id, at_start[0].clone()), (item_id, upload.clone())]);

        let movie = row("Movie", "Heat");
        let removed = manager.remove_own_images(item_id, &movie, &at_start).await;
        assert!(removed.unwrap());
        assert_eq!(store.stored(), std::slice::from_ref(&upload));
        assert!(!std::path::Path::new(&at_start[0].path).exists());

        let library = LibraryOptions {
            type_options: vec![TypeOptions {
                type_: Some("Movie".to_owned()),
                image_options: vec![ImageOption {
                    type_: ImageType::Backdrop,
                    limit: 2,
                    min_width: 0,
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let acquired = |bytes: &[u8]| super::AcquiredImage {
            image_type: ImageType::Backdrop,
            bytes: bytes.to_vec(),
            mime: "image/png".to_owned(),
        };
        let changed = manager
            .persist_acquired_images(
                item_id,
                &movie,
                vec![acquired(b"first"), acquired(b"second")],
                &at_start,
                crate::image_policy::ImageAcquisitionPolicy::new(Some(&library), "Movie"),
                super::ImageFetch::All,
            )
            .await;
        assert!(changed.unwrap());
        let content: Vec<_> = store
            .stored()
            .iter()
            .map(|image| std::fs::read(&image.path).unwrap())
            .collect();
        assert_eq!(content, [b"backdrop1.png".to_vec(), b"first".to_vec()]);
        assert_eq!(
            std::fs::read_dir(&own).unwrap().count(),
            2,
            "no file left over"
        );
    }

    /// A writer that does not wait for the lock can store an image after the
    /// refresh wrote its own of that type: the refresh's file goes, though it
    /// changes no row.
    #[tokio::test]
    async fn an_acquired_image_dropped_at_the_save_leaves_no_file() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x2277);
        let store = Arc::new(RecordingStore::default());
        let manager = LocalProviderManager::default()
            .with_image_store(Arc::clone(&store) as _, directory.path().to_path_buf());
        let photo = ItemImageInfo {
            path: "https://img.example/photo.jpg".to_owned(),
            image_type: ImageType::Primary,
            ..ItemImageInfo::default()
        };
        *store.saved_meanwhile.lock().unwrap() = Some(vec![(item_id, photo.clone())]);
        let changed = manager
            .persist_acquired_images(
                item_id,
                &row("Person", "Al Pacino"),
                vec![super::AcquiredImage {
                    image_type: ImageType::Primary,
                    bytes: b"acquired".to_vec(),
                    mime: "image/png".to_owned(),
                }],
                &[],
                crate::image_policy::ImageAcquisitionPolicy::new(None, "Person"),
                super::ImageFetch::MissingOnly,
            )
            .await;
        assert!(!changed.unwrap());
        assert_eq!(store.stored(), [photo]);
        let own = crate::local_images::own_art_dir(directory.path(), item_id);
        assert_eq!(std::fs::read_dir(own).unwrap().count(), 0);
    }

    /// `SetImagePath(…, FileInfo)`: an upload records its file's own
    /// modification time, so the dynamic image providers' date gate sees an
    /// upload left in the internal folder as current (gl-590).
    #[tokio::test]
    async fn image_upload_records_the_file_modification_time() {
        let directory = tempfile::tempdir().unwrap();
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let image = manager
            .write_image_file(
                Uuid::from_u128(0x9590),
                "Movie",
                b"art",
                "image/png",
                ImageType::Primary,
                None,
            )
            .await
            .unwrap();
        let modified = std::fs::metadata(&image.path).unwrap().modified().unwrap();
        assert_eq!(
            image.date_modified,
            chrono::DateTime::<chrono::Utc>::from(modified)
        );
    }

    /// The fsync'd image write runs on the blocking pool, not on the runtime
    /// thread awaiting it (gl-1269): while the pool's only thread is held, the
    /// write cannot finish.
    #[test]
    fn image_write_runs_on_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let manager = LocalProviderManager::default().with_image_store(
                Arc::new(RecordingStore::default()),
                directory.path().to_path_buf(),
            );
            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            let mut write = std::pin::pin!(manager.write_image_file(
                Uuid::from_u128(0x9591),
                "Movie",
                b"art",
                "image/png",
                ImageType::Primary,
                None,
            ));
            let early =
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut write).await;
            assert!(early.is_err(), "the write ran on the runtime thread");
            release.send(()).unwrap();
            let image = write.await.unwrap();
            assert_eq!(std::fs::read(image.path).unwrap(), b"art");
            blocker.await.unwrap().unwrap();
        });
    }

    #[tokio::test]
    async fn image_upload_backdrop_replacement_preserves_a_case_only_path_change() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9022);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let replacement = manager
            .write_image_file(
                item_id,
                "Movie",
                b"later",
                "image/png",
                ImageType::Backdrop,
                Some(0),
            )
            .await
            .unwrap();
        let previous_path = std::path::Path::new(&replacement.path).with_file_name("BACKDROP.PNG");
        std::fs::write(&previous_path, b"earlier").unwrap();
        let previous = ItemImageInfo {
            path: previous_path.to_string_lossy().into_owned(),
            ..replacement.clone()
        };
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                0,
                &replacement,
            )
            .unwrap();
        assert!(
            previous_path.is_file(),
            "source compares saved paths ignoring case"
        );
    }

    /// A failed deletion of the replaced internal backdrop is reported, while
    /// an already-missing file is not.
    #[tokio::test]
    async fn replaced_backdrop_deletion_failures_are_returned() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9023);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let replacement = manager
            .write_image_file(
                item_id,
                "Movie",
                b"later",
                "image/png",
                ImageType::Backdrop,
                Some(0),
            )
            .await
            .unwrap();
        let previous_path = std::path::Path::new(&replacement.path).with_file_name("old.jpg");
        let previous = ItemImageInfo {
            path: previous_path.to_string_lossy().into_owned(),
            ..replacement.clone()
        };
        // Missing: forgiven.
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                0,
                &replacement,
            )
            .unwrap();
        // A non-empty directory cannot be removed as a file.
        std::fs::create_dir(&previous_path).unwrap();
        std::fs::write(previous_path.join("keep"), b"x").unwrap();
        let error = manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                0,
                &replacement,
            )
            .unwrap_err();
        assert!(error.to_string().contains("remove replaced image"));
    }

    #[tokio::test]
    async fn image_upload_backdrop_replacement_preserves_another_slots_case_alias() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9023);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let previous = manager
            .write_image_file(
                item_id,
                "Movie",
                b"referenced",
                "image/png",
                ImageType::Backdrop,
                Some(1),
            )
            .await
            .unwrap();
        let replacement = manager
            .write_image_file(
                item_id,
                "Movie",
                b"replacement",
                "image/png",
                ImageType::Backdrop,
                Some(2),
            )
            .await
            .unwrap();
        let alias = ItemImageInfo {
            path: std::path::Path::new(&previous.path)
                .with_file_name("BACKDROP1.PNG")
                .to_string_lossy()
                .into_owned(),
            ..previous.clone()
        };
        // Another slot can carry the same file's case alias on a
        // case-insensitive filesystem. Preserve its owned backing file.
        manager
            .remove_replaced_internal_file(item_id, &[previous.clone(), alias], 0, &replacement)
            .unwrap();
        assert_eq!(std::fs::read(previous.path).unwrap(), b"referenced");
        assert_eq!(std::fs::read(replacement.path).unwrap(), b"replacement");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn image_upload_backdrop_replacement_cleans_only_owned_unshared_files() {
        let directory = tempfile::tempdir().unwrap();
        let item_id = Uuid::from_u128(0x9021);
        let manager = LocalProviderManager::default().with_image_store(
            Arc::new(RecordingStore::default()),
            directory.path().to_path_buf(),
        );
        let previous = manager
            .write_image_file(
                item_id,
                "Movie",
                b"earlier",
                "image/png",
                ImageType::Backdrop,
                Some(1),
            )
            .await
            .unwrap();
        let replacement = manager
            .write_image_file(
                item_id,
                "Movie",
                b"later",
                "image/png",
                ImageType::Backdrop,
                Some(2),
            )
            .await
            .unwrap();
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                0,
                &replacement,
            )
            .unwrap();
        assert!(!std::path::Path::new(&previous.path).exists());
        assert_eq!(std::fs::read(&replacement.path).unwrap(), b"later");
        let outside = tempfile::tempdir().unwrap();
        let external_path = outside.path().join("external.png");
        std::fs::write(&external_path, b"external").unwrap();
        let external = ItemImageInfo {
            path: external_path.to_string_lossy().into_owned(),
            ..previous.clone()
        };
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&external),
                0,
                &replacement,
            )
            .unwrap();
        assert!(external_path.is_file());
        #[cfg(unix)]
        {
            let linked_parent =
                crate::local_images::own_art_dir(directory.path(), item_id).join("external-link");
            std::os::unix::fs::symlink(outside.path(), &linked_parent).unwrap();
            let linked = ItemImageInfo {
                path: linked_parent
                    .join("external.png")
                    .to_string_lossy()
                    .into_owned(),
                ..previous.clone()
            };
            manager
                .remove_replaced_internal_file(
                    item_id,
                    std::slice::from_ref(&linked),
                    0,
                    &replacement,
                )
                .unwrap();
            assert!(external_path.is_file());
        }
        let shared_path = crate::local_images::own_art_dir(directory.path(), item_id)
            .join(super::SHARED_ALBUM_ARTWORK_DIR)
            .join("shared.png");
        std::fs::create_dir_all(shared_path.parent().unwrap()).unwrap();
        std::fs::write(&shared_path, b"shared").unwrap();
        let shared = ItemImageInfo {
            path: shared_path.to_string_lossy().into_owned(),
            ..previous.clone()
        };
        manager
            .remove_replaced_internal_file(item_id, std::slice::from_ref(&shared), 0, &replacement)
            .unwrap();
        assert!(shared_path.is_file());
        // A historical duplicate path still used by another slot is retained.
        std::fs::write(&previous.path, b"retained").unwrap();
        let duplicate = [previous.clone(), previous.clone()];
        manager
            .remove_replaced_internal_file(item_id, &duplicate, 0, &replacement)
            .unwrap();
        assert_eq!(std::fs::read(&previous.path).unwrap(), b"retained");
        // Appending has no previous slot to delete.
        manager
            .remove_replaced_internal_file(
                item_id,
                std::slice::from_ref(&previous),
                1,
                &replacement,
            )
            .unwrap();
        assert_eq!(std::fs::read(previous.path).unwrap(), b"retained");
    }

    /// "Identify → Apply" (`RemoveOldMetadata` + `ReplaceAllMetadata`) on a
    /// box set TMDB answers for: the provider result replaces the row and
    /// clears what it did not return — the year, genres, studios, tags,
    /// trailers — but never a locked field, and gives back what upstream's
    /// `temp` starts with (`ParentIndexNumber`, the preferred metadata
    /// language and country, `MetadataService.cs:790-795`); every other key
    /// of the `Data` blob survives.
    #[tokio::test]
    async fn remove_old_metadata_clears_what_the_answer_did_not_resupply() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let mut stored = row("Movies.BoxSet", "Box 0410");
        stored.production_year = Some(2020);
        stored.genres = Some("Action|Comedy".to_owned());
        stored.studios = Some("Parity Pictures".to_owned());
        stored.tags = Some("Old".to_owned());
        stored.overview = Some("My own overview".to_owned());
        stored.parent_index_number = Some(3);
        stored.preferred_metadata_language = Some("en".to_owned());
        stored.preferred_metadata_country_code = Some("US".to_owned());
        stored.data = Some(
            r#"{"RemoteTrailers":[{"Url":"https://example.invalid/t","Name":"Trailer"}],"Keep":1}"#
                .to_owned(),
        );
        let item_id = Uuid::new_v4();
        stored.id = item_id.to_string();
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(item_id, vec![MetadataField::Overview])]),
            ..RecordingStore::default()
        });
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, stored)]),
            seen: tx,
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::None,
            replace_all_metadata: true,
            search_result: Some(RemoteSearchResult {
                name: Some("The Matrix Collection".to_owned()),
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    "2344".to_owned(),
                )])),
                ..RemoteSearchResult::default()
            }),
            remove_old_metadata: true,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("apply succeeds");
        let saved = store.saved.lock().expect("lock").clone();
        let row = saved.last().expect("the replaced row was persisted");
        assert_eq!(row.name.as_deref(), Some("The Matrix Collection"));
        assert_eq!(row.overview.as_deref(), Some("My own overview"), "locked");
        assert_eq!(row.production_year, None);
        assert_eq!(row.genres, None);
        assert_eq!(row.studios, None);
        assert_eq!(row.tags, None);
        assert_eq!(row.parent_index_number, Some(3));
        assert_eq!(row.preferred_metadata_language.as_deref(), Some("en"));
        assert_eq!(row.preferred_metadata_country_code.as_deref(), Some("US"));
        let data: serde_json::Value =
            serde_json::from_str(row.data.as_deref().expect("data")).expect("json");
        assert!(
            data.get("RemoteTrailers")
                .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty)),
            "target.RemoteTrailers = source.RemoteTrailers under replaceData: {data}"
        );
        assert_eq!(
            data.get("Keep").and_then(serde_json::Value::as_i64),
            Some(1)
        );
    }

    /// Upstream merges nothing when no provider answered (`if
    /// (refreshResult.UpdateType > ItemUpdateType.None)`,
    /// `MetadataService.cs:895-897`): an Apply into a library with every
    /// metadata downloader unticked records the chosen ids and saves the row
    /// (`SaveInternal` always writes under `ReplaceAllMetadata`), but erases
    /// nothing — there is nothing to replace the old values with.
    #[tokio::test]
    async fn identify_apply_persists_the_chosen_ids_even_when_every_fetcher_is_gated_off() {
        let item_id = Uuid::new_v4();
        let library_id = Uuid::new_v4();
        let mut boxset = row("Movies.BoxSet", "Box 0401");
        boxset.id = item_id.to_string();
        boxset.top_parent_id = Some(library_id.to_string());
        boxset.genres = Some("Drama".to_owned());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, boxset)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        let libraries = Arc::new(FakeLibraries {
            item_id: library_id,
            options: ferrofin_model::configuration::LibraryOptions {
                type_options: vec![ferrofin_model::configuration::TypeOptions {
                    type_: Some("BoxSet".to_owned()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir())
            .with_virtual_folders(libraries);

        let options = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::FullRefresh,
            replace_all_metadata: true,
            replace_all_images: true,
            search_result: Some(RemoteSearchResult {
                name: Some("Inception".to_owned()),
                production_year: Some(2010),
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    "27205".to_owned(),
                )])),
                ..RemoteSearchResult::default()
            }),
            remove_old_metadata: true,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("apply succeeds");

        let replaced = store.replaced.lock().expect("lock").clone();
        assert_eq!(
            replaced,
            vec![(item_id, vec![("Tmdb".to_owned(), "27205".to_owned())])],
            "the chosen ids are written before the gate can stop the fetch"
        );
        let saved = store.saved.lock().expect("lock").clone();
        let row = saved.last().expect("saved under ReplaceAllMetadata");
        assert_eq!(
            row.genres.as_deref(),
            Some("Drama"),
            "nothing answered: kept"
        );
        assert_eq!(row.name.as_deref(), Some("Box 0401"));
    }

    /// Owner decision D1, the scan's rule on this path too: a provider that
    /// answered with nothing still stamps `DateLastRefreshed` (so a Default
    /// refresh does not ask again), one that failed leaves it unstamped (so
    /// it is retried). A never-refreshed item is saved either way
    /// (`isFirstRefresh`).
    #[rstest::rstest]
    #[case::found_nothing(r#"{"results":[]}"#, true)]
    #[case::failed("<not json>", false)]
    #[tokio::test]
    async fn a_refresh_is_stamped_unless_a_provider_failed(
        #[case] search: &'static str,
        #[case] stamped: bool,
    ) {
        let server =
            crate::mock_http::MockServer::start(vec![("/search/collection", search.to_owned())])
                .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) =
            box_set_manager(row("Movies.BoxSet", "Nowhere"), tmdb, Arc::clone(&store));
        mgr.refresh_full_item(item_id, &MetadataRefreshOptions::default())
            .await
            .expect("refresh");
        let saved = store.saved.lock().expect("lock").clone();
        let row = saved.last().expect("a first refresh saves");
        assert_eq!(row.date_last_refreshed.is_some(), stamped);
    }

    /// A locked item takes no remote metadata: its fields stay as stored and
    /// only the chosen ids are recorded.
    #[tokio::test]
    async fn a_locked_item_keeps_its_metadata_through_an_apply() {
        let (_server, tmdb) = tmdb_with_decoy_search().await;
        let mut stored = row("Movies.BoxSet", "Locked Box");
        stored.is_locked = true;
        stored.overview = Some("Mine".to_owned());
        let store = Arc::new(RecordingStore::default());
        let (item_id, mgr) = box_set_manager(stored, tmdb, Arc::clone(&store));
        let options = MetadataRefreshOptions {
            search_result: Some(RemoteSearchResult {
                provider_ids: Some(indexmap::IndexMap::from([(
                    "Tmdb".to_owned(),
                    "2344".to_owned(),
                )])),
                ..RemoteSearchResult::default()
            }),
            remove_old_metadata: true,
            ..full_metadata_refresh()
        };
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("apply succeeds");
        let saved = store.saved.lock().expect("lock").clone();
        let row = saved.last().expect("saved under ReplaceAllMetadata");
        assert_eq!(row.overview.as_deref(), Some("Mine"));
        assert_eq!(row.name.as_deref(), Some("Locked Box"));
        assert_eq!(
            store.replaced.lock().expect("lock").clone(),
            vec![(item_id, vec![("Tmdb".to_owned(), "2344".to_owned())])]
        );
    }

    /// Core's parental scoring as the refresh sees it: each row's own custom,
    /// else official, rating, scored by [`EnglishAndFrench`]. The display
    /// chain and the metadata country it also follows are core's, tested
    /// there and end to end.
    struct OwnRatingScores;

    #[async_trait]
    impl ferrofin_traits::providers::ParentalRatingScorer for OwnRatingScores {
        async fn update_rating_scores(
            &self,
            items: &mut [BaseItemEntity],
        ) -> Result<(), ServiceError> {
            use ferrofin_traits::localization::LocalizationManager as _;
            for item in items {
                let score = [&item.custom_rating, &item.official_rating]
                    .into_iter()
                    .find_map(|rating| rating.as_deref().filter(|r| !r.is_empty()))
                    .and_then(|rating| EnglishAndFrench.get_rating_score(rating, None));
                item.inherited_parental_rating_value = score.map(|s| i64::from(s.score));
                item.inherited_parental_rating_sub_value =
                    score.and_then(|s| s.sub_score.map(i64::from));
            }
            Ok(())
        }
    }

    /// gl-325: the refresh of an item with no file of its own re-derives its
    /// stored parental score whatever its kind (`MetadataService.BeforeSave` →
    /// `OnMetadataChanged`), locked or not, from the row it saves: a score left
    /// by an older rating table is replaced, and a rating that is gone takes
    /// its score with it.
    #[rstest::rstest]
    #[case::season("TV.Season", Some("R"), None, false, Some(17))]
    #[case::person_locked("Person", Some("PG"), Some(17), true, Some(10))]
    #[case::rating_gone("TV.Season", None, Some(17), false, None)]
    #[tokio::test]
    async fn a_refresh_stores_the_score_of_the_rating_it_saves(
        #[case] kind: &str,
        #[case] rating: Option<&str>,
        #[case] stored_score: Option<i64>,
        #[case] is_locked: bool,
        #[case] score: Option<i64>,
    ) {
        let item_id = Uuid::new_v4();
        let mut stored = row(kind, "Pathless");
        stored.id = item_id.to_string();
        stored.official_rating = rating.map(str::to_owned);
        stored.inherited_parental_rating_value = stored_score;
        stored.date_last_refreshed = Some(chrono::Utc::now());
        stored.is_locked = is_locked;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_rating_scorer(Arc::new(OwnRatingScores));
        mgr.refresh_full_item(item_id, &MetadataRefreshOptions::default())
            .await
            .expect("refresh succeeds");
        let saved = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("saved: the score changed");
        assert_eq!(saved.official_rating.as_deref(), rating);
        assert_eq!(saved.inherited_parental_rating_value, score);
    }

    /// A scorer whose storage read fails.
    struct FailingScores;

    #[async_trait]
    impl ferrofin_traits::providers::ParentalRatingScorer for FailingScores {
        async fn update_rating_scores(
            &self,
            _items: &mut [BaseItemEntity],
        ) -> Result<(), ServiceError> {
            Err(ServiceError::backend("parent chain unreadable"))
        }
    }

    /// A path-less season's refresh through `scorer`, its stored row rated
    /// `R` with `stored_score`; the refresh's result and the rows it saved.
    async fn refresh_scored_season(
        scorer: Arc<dyn ferrofin_traits::providers::ParentalRatingScorer>,
        stored_score: Option<i64>,
    ) -> (Result<(), ServiceError>, Vec<BaseItemEntity>) {
        let item_id = Uuid::new_v4();
        let mut stored = row("TV.Season", "Pathless");
        stored.id = item_id.to_string();
        // Settled, so the score is the only thing a refresh could change.
        stored.sort_name = Some("Pathless".to_owned());
        stored.official_rating = Some("R".to_owned());
        stored.inherited_parental_rating_value = stored_score;
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_rating_scorer(scorer);
        let result = mgr
            .refresh_full_item(item_id, &MetadataRefreshOptions::default())
            .await;
        let saved = store.saved.lock().expect("lock").clone();
        (result, saved)
    }

    /// A score the refresh would store again is no change: a Default refresh
    /// of a refreshed item saves nothing.
    #[tokio::test]
    async fn a_refresh_whose_score_holds_saves_nothing() {
        let (result, saved) = refresh_scored_season(Arc::new(OwnRatingScores), Some(17)).await;
        result.expect("refresh succeeds");
        assert!(saved.is_empty(), "nothing changed: {saved:?}");
    }

    /// A score that cannot be derived fails the refresh before anything is
    /// saved, as a metadata edit's save does: the row keeps the score it had.
    #[tokio::test]
    async fn a_score_that_cannot_be_derived_fails_the_refresh() {
        let (result, saved) = refresh_scored_season(Arc::new(FailingScores), None).await;
        assert!(result.is_err(), "the scorer's error reaches the caller");
        assert!(saved.is_empty(), "nothing saved: {saved:?}");
    }

    /// A container's members, for its rating (`GetLinkedChildren`).
    struct Members(Vec<Uuid>);

    #[async_trait]
    impl ferrofin_traits::persistence::LinkedChildrenService for Members {
        async fn get_linked_children_ids(
            &self,
            _parent_id: Uuid,
            _child_type: Option<i32>,
        ) -> Result<Vec<Uuid>, ServiceError> {
            Ok(self.0.clone())
        }
        async fn find_artists(
            &self,
            _artist_names: &[String],
        ) -> Result<HashMap<String, Vec<BaseItemEntity>>, ServiceError> {
            unimplemented!()
        }
        async fn get_manual_linked_parent_ids(
            &self,
            _child_id: Uuid,
            _parent_type: Option<BaseItemKind>,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn reroute_linked_children(
            &self,
            _from_child_id: Uuid,
            _to_child_id: Uuid,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn upsert_linked_child(
            &self,
            _parent_id: Uuid,
            _child_id: Uuid,
            _child_type: i32,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    /// Issue #55: past `isFullRefresh` a playlist (as a box set) takes the
    /// least restrictive of its members' ratings, unrated members ignored, and
    /// its stored parental score follows. A Default refresh of a refreshed
    /// playlist, a locked `OfficialRating` and a locked item keep the rating.
    #[rstest::rstest]
    #[case::force_save(true, false, &[], Some("PG"), Some(10))]
    #[case::not_a_full_refresh(false, false, &[], Some("R"), Some(17))]
    #[case::locked_rating(true, false, &[MetadataField::OfficialRating], Some("R"), Some(17))]
    #[case::locked_item(true, true, &[], Some("R"), Some(17))]
    #[tokio::test]
    async fn a_playlist_refresh_takes_its_members_rating(
        #[case] force_save: bool,
        #[case] is_locked: bool,
        #[case] locked: &[MetadataField],
        #[case] rating: Option<&str>,
        #[case] score: Option<i64>,
    ) {
        let item_id = Uuid::new_v4();
        let mut stored = row("Movies.BoxSet", "Mix");
        stored.type_ = "MediaBrowser.Controller.Playlists.Playlist".to_owned();
        stored.id = item_id.to_string();
        stored.official_rating = Some("R".to_owned());
        stored.date_last_refreshed = Some(chrono::Utc::now());
        stored.is_locked = is_locked;
        let mut rows = HashMap::from([(item_id, stored.clone())]);
        let mut members = Vec::new();
        for member_rating in [Some("R"), None, Some("PG")] {
            let mut member = row("Movie", "Member");
            member.official_rating = member_rating.map(str::to_owned);
            let id = Uuid::parse_str(&member.id).expect("uuid");
            members.push(id);
            rows.insert(id, member);
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(item_id, locked.to_vec())]),
            ..RecordingStore::default()
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems { rows, seen: tx }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_localization(Arc::new(EnglishAndFrench))
            .with_linked_children(Arc::new(Members(members)))
            .with_rating_scorer(Arc::new(OwnRatingScores));
        let options = MetadataRefreshOptions {
            force_save,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("refresh succeeds");
        let row = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("saved: the stored parental score starts unset");
        assert_eq!(row.official_rating.as_deref(), rating);
        assert_eq!(row.inherited_parental_rating_value, score);
    }

    /// A refresh of a container `kind` stored as `stored`, whose members are
    /// `members` in link order, with `locked` fields; the row it saves.
    async fn refresh_container(
        mut stored: BaseItemEntity,
        members: Vec<BaseItemEntity>,
        locked: &[MetadataField],
        options: MetadataRefreshOptions,
    ) -> BaseItemEntity {
        let item_id = Uuid::new_v4();
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let mut rows = HashMap::from([(item_id, stored)]);
        let mut ids = Vec::new();
        for member in members {
            let id = Uuid::parse_str(&member.id).expect("uuid");
            ids.push(id);
            rows.insert(id, member);
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(item_id, locked.to_vec())]),
            ..RecordingStore::default()
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems { rows, seen: tx }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_localization(Arc::new(EnglishAndFrench))
            .with_linked_children(Arc::new(Members(ids)));
        mgr.refresh_full_item(item_id, &options)
            .await
            .expect("refresh succeeds");
        store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("saved")
    }

    /// A box set refreshed recently enough that no remote provider runs,
    /// under a manager whose store parks every refresh in its save.
    fn held_box_set() -> (
        Uuid,
        LocalProviderManager,
        Arc<RecordingStore>,
        Arc<SaveHold>,
    ) {
        let item_id = Uuid::new_v4();
        let mut stored = row("Movies.BoxSet", "Saga");
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let hold = Arc::new(SaveHold {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Semaphore::new(0),
        });
        let store = Arc::new(RecordingStore {
            hold_save: Some(Arc::clone(&hold)),
            ..RecordingStore::default()
        });
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_linked_children(Arc::new(Members(Vec::new())));
        (item_id, mgr, store, hold)
    }

    /// A refresh that always saves.
    fn force_save() -> MetadataRefreshOptions {
        MetadataRefreshOptions {
            force_save: true,
            ..MetadataRefreshOptions::default()
        }
    }

    /// A refresh holds the item's metadata lock from its re-read after its
    /// fetches to its save, so an edit waits for that save and lands on the
    /// saved row instead of under it
    /// (gl-1852: a box set's edited Overview was lost to the refresh a
    /// membership change had queued).
    #[tokio::test]
    async fn an_edit_waits_for_the_refresh_of_its_item_to_save() {
        let (item_id, mgr, store, hold) = held_box_set();
        let options = force_save();
        let refresh = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.refresh_full_item(item_id, &options).await }
        });
        // The refresh has loaded the row and is saving it (a refresh that
        // never got there fails here rather than hanging).
        tokio::time::timeout(std::time::Duration::from_secs(5), hold.reached.notified())
            .await
            .expect("the refresh reached its save");
        let edit = tokio::spawn({
            let mgr = mgr.clone();
            let store = Arc::clone(&store);
            async move {
                let _metadata = mgr.lock_item_metadata(item_id).await;
                store.saved.lock().expect("lock").len()
            }
        });
        // Enough turns for the edit to take an uncontended lock.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        hold.release.add_permits(1);
        let done = std::time::Duration::from_secs(5);
        tokio::time::timeout(done, refresh)
            .await
            .expect("the refresh finished once released")
            .expect("join")
            .expect("refresh succeeds");
        let saved_before_the_edit = tokio::time::timeout(done, edit)
            .await
            .expect("the edit got the lock once the refresh was done")
            .expect("join");
        assert!(
            saved_before_the_edit > 0,
            "the edit took the lock while the refresh was still saving"
        );
    }

    /// Two refreshes of one item run one after the other (its refresh lock),
    /// so neither reads and saves the item's images over the other's, while
    /// an edit, which takes only the metadata lock, waits for neither's
    /// fetches (gl-1961).
    #[tokio::test]
    async fn a_refresh_waits_for_another_refresh_of_its_item_but_an_edit_does_not() {
        let item_id = Uuid::new_v4();
        let mut stored = row("Movies.BoxSet", "Saga");
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_linked_children(Arc::new(Members(Vec::new())));
        // Another refresh of the item is running.
        let running = mgr
            .item_refresh_locks
            .get(&item_id.to_string())
            .lock_owned()
            .await;
        let refresh = tokio::spawn({
            let mgr = mgr.clone();
            async move { mgr.refresh_full_item(item_id, &force_save()).await }
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            store.saved.lock().expect("lock").is_empty(),
            "the refresh ran beside the other one"
        );
        let edit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.lock_item_metadata(item_id),
        )
        .await;
        assert!(edit.is_ok(), "an edit waited for a refresh's lock");
        drop(edit);
        drop(running);
        tokio::time::timeout(std::time::Duration::from_secs(5), refresh)
            .await
            .expect("the refresh ran once the other was done")
            .expect("join")
            .expect("refresh succeeds");
        assert!(!store.saved.lock().expect("lock").is_empty());
    }

    /// `is_processing_refresh_queue` (`_isProcessingRefreshQueue`) reads true
    /// while the worker runs a refresh it has already taken off the queue,
    /// which `get_refresh_queue` no longer lists, and false once it is done.
    #[tokio::test]
    async fn the_queue_reads_as_processing_until_its_running_refresh_is_done() {
        let (item_id, mgr, _store, hold) = held_box_set();
        assert!(
            !mgr.is_processing_refresh_queue().await,
            "nothing queued yet"
        );
        mgr.queue_refresh(item_id, &force_save(), RefreshPriority::High)
            .await
            .expect("queued");
        tokio::time::timeout(std::time::Duration::from_secs(5), hold.reached.notified())
            .await
            .expect("the worker reached the refresh's save");
        assert!(
            mgr.get_refresh_queue().await.expect("queue").is_empty(),
            "the running refresh has left the queue"
        );
        assert!(
            mgr.is_processing_refresh_queue().await,
            "the worker is still running it"
        );
        hold.release.add_permits(1);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while mgr.is_processing_refresh_queue().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the worker stood down once the refresh was done");
    }

    /// A member row of `type_` with the given genres, studios and runtime.
    fn member(
        type_: &str,
        genres: Option<&str>,
        studios: Option<&str>,
        run_time_ticks: Option<i64>,
    ) -> BaseItemEntity {
        let mut member = row(type_, "Member");
        member.genres = genres.map(str::to_owned);
        member.studios = studios.map(str::to_owned);
        member.run_time_ticks = run_time_ticks;
        member.is_folder = type_ == "Folder";
        member
    }

    /// `UpdateMetadataFromChildren` for a playlist, past `isFullRefresh`:
    /// its runtime is the sum of its non-folder members' (before the lock
    /// check), and an unlocked playlist takes the union of their genres and
    /// studios (distinct ignoring case, in member order) unless that field is
    /// locked. A Default refresh of a refreshed playlist derives nothing.
    #[rstest::rstest]
    #[case::force_save(true, false, &[], Some("Rock|Jazz|Pop"), Some("A24|Neon"), Some(300))]
    #[case::locked_genres(true, false, &[MetadataField::Genres], Some("Mine"), Some("A24|Neon"), Some(300))]
    #[case::locked_studios(true, false, &[MetadataField::Studios], Some("Rock|Jazz|Pop"), Some("Own"), Some(300))]
    #[case::locked_item(true, true, &[], Some("Mine"), Some("Own"), Some(300))]
    #[case::not_a_full_refresh(false, false, &[], Some("Mine"), Some("Own"), None)]
    #[tokio::test]
    async fn a_playlist_refresh_takes_its_members_genres_studios_and_runtime(
        #[case] force_save: bool,
        #[case] is_locked: bool,
        #[case] locked: &[MetadataField],
        #[case] genres: Option<&str>,
        #[case] studios: Option<&str>,
        #[case] run_time_ticks: Option<i64>,
    ) {
        let mut stored = row("Movies.BoxSet", "Mix");
        stored.type_ = "MediaBrowser.Controller.Playlists.Playlist".to_owned();
        stored.genres = Some("Mine".to_owned());
        stored.studios = Some("Own".to_owned());
        stored.is_locked = is_locked;
        let members = vec![
            member("Audio", Some("Rock|Jazz"), Some("A24"), Some(100)),
            member("Audio", Some("rock|Pop"), Some("Neon|a24"), Some(200)),
            member("Audio", None, None, None),
            member("Folder", Some(""), None, Some(1000)),
        ];
        let options = MetadataRefreshOptions {
            force_save,
            ..MetadataRefreshOptions::default()
        };
        let row = refresh_container(stored, members, locked, options).await;
        assert_eq!(row.genres.as_deref(), genres);
        assert_eq!(row.studios.as_deref(), studios);
        assert_eq!(row.run_time_ticks, run_time_ticks);
        assert_eq!(row.premiere_date, None, "a playlist takes no date");
    }

    /// `UpdatePremiereDate` for a box set: the earliest member premiere date
    /// and its year; with none, the smallest member year, where a member
    /// without one counts as 0 and so keeps the stored year. A box set has no
    /// cumulative runtime.
    #[rstest::rstest]
    #[case::earliest_date(&[Some("2001-05-01"), Some("1999-03-04"), None], &[None, None, None], Some("1999-03-04"), Some(1999))]
    #[case::smallest_year(&[None, None], &[Some(2005), Some(2003)], None, Some(2003))]
    #[case::a_member_without_a_year(&[None, None], &[Some(2005), None], None, Some(1980))]
    #[case::an_unset_date(&[Some("0001-01-01"), None], &[Some(2005), Some(2003)], None, Some(2003))]
    #[tokio::test]
    async fn a_box_set_refresh_takes_its_earliest_members_date(
        #[case] dates: &[Option<&str>],
        #[case] years: &[Option<i64>],
        #[case] premiere: Option<&str>,
        #[case] year: Option<i64>,
    ) {
        let mut stored = row("Movies.BoxSet", "Box");
        stored.production_year = Some(1980);
        let members = dates
            .iter()
            .zip(years)
            .map(|(date, year)| {
                let mut member = member("Movie", None, None, Some(100));
                member.premiere_date = date.map(|d| {
                    chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d")
                        .expect("date")
                        .and_hms_opt(0, 0, 0)
                        .expect("time")
                        .and_utc()
                });
                member.production_year = *year;
                member
            })
            .collect();
        let options = MetadataRefreshOptions {
            force_save: true,
            ..MetadataRefreshOptions::default()
        };
        let row = refresh_container(stored, members, &[], options).await;
        assert_eq!(
            row.premiere_date
                .map(|d| d.format("%Y-%m-%d").to_string())
                .as_deref(),
            premiere
        );
        assert_eq!(row.production_year, year);
        assert_eq!(row.run_time_ticks, None, "a box set sums no runtime");
    }

    /// Each container's members (`GetLinkedChildren`), keyed by container.
    struct LinkTable(HashMap<Uuid, Vec<Uuid>>);

    #[async_trait]
    impl ferrofin_traits::persistence::LinkedChildrenService for LinkTable {
        async fn get_linked_children_ids(
            &self,
            parent_id: Uuid,
            _child_type: Option<i32>,
        ) -> Result<Vec<Uuid>, ServiceError> {
            Ok(self.0.get(&parent_id).cloned().unwrap_or_default())
        }
        async fn find_artists(
            &self,
            _artist_names: &[String],
        ) -> Result<HashMap<String, Vec<BaseItemEntity>>, ServiceError> {
            unimplemented!()
        }
        async fn get_manual_linked_parent_ids(
            &self,
            _child_id: Uuid,
            _parent_type: Option<BaseItemKind>,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn reroute_linked_children(
            &self,
            _from_child_id: Uuid,
            _to_child_id: Uuid,
        ) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!()
        }
        async fn upsert_linked_child(
            &self,
            _parent_id: Uuid,
            _child_id: Uuid,
            _child_type: i32,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
    }

    /// Libraries `(id, locations)`; only the snapshot (`library_folders`) is
    /// read.
    struct Folders(Vec<(Uuid, &'static str)>);

    #[async_trait]
    impl ferrofin_traits::library::VirtualFolderManager for Folders {
        async fn get_virtual_folders(
            &self,
        ) -> Result<Vec<ferrofin_model::entities_media::VirtualFolderInfo>, ServiceError> {
            unreachable!("a per-item lookup reads library_folders (gl-1180)")
        }
        async fn library_folders(
            &self,
        ) -> Result<Arc<[ferrofin_model::entities_media::VirtualFolderInfo]>, ServiceError>
        {
            Ok(self
                .0
                .iter()
                .map(
                    |(id, location)| ferrofin_model::entities_media::VirtualFolderInfo {
                        item_id: Some(id.simple().to_string()),
                        locations: vec![(*location).to_owned()],
                        ..Default::default()
                    },
                )
                .collect())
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

    /// `BoxSetMetadataService.BeforeSaveInternal`: every refresh of a box
    /// set, a plain one of a locked box set too, stores the libraries its
    /// members live in as its `LibraryFolderIds`. A location two libraries
    /// share counts for both; a nested box set is flattened in place, and a
    /// cycle back to the box set ends there; the order is the members'.
    /// The rest of `Data` is kept, and a list that is already right is not
    /// rewritten.
    #[rstest::rstest]
    #[case::stale(r#"{"DisplayOrder":"PremiereDate","LibraryFolderIds":["00000000000000000000000000000001"]}"#, true)]
    #[case::current(r#"{"LibraryFolderIds":["0000000000000000000000000000000a","0000000000000000000000000000000c","0000000000000000000000000000000b"],"DisplayOrder":"PremiereDate"}"#, false)]
    #[tokio::test]
    async fn a_box_set_refresh_keeps_its_library_folder_ids_current(
        #[case] data: &str,
        #[case] rewritten: bool,
    ) {
        let (movies, shows, shared) = (
            Uuid::from_u128(0xA),
            Uuid::from_u128(0xB),
            Uuid::from_u128(0xC),
        );
        let box_set = Uuid::new_v4();
        let mut stored = row("Movies.BoxSet", "Box");
        stored.id = box_set.to_string();
        stored.is_locked = true;
        stored.date_last_refreshed = Some(chrono::Utc::now());
        stored.data = Some(data.to_owned());
        let mut movie = row("Movie", "Heat");
        movie.path = Some("/m/movies/Heat/Heat.mkv".to_owned());
        let mut series = row("TV.Series", "Lost");
        series.path = Some("/m/shows/Lost".to_owned());
        let mut elsewhere = row("Movie", "Loose");
        elsewhere.path = Some("/nowhere/Loose.mkv".to_owned());
        let nested = row("Movies.BoxSet", "Inner");
        let id = |row: &BaseItemEntity| Uuid::parse_str(&row.id).expect("uuid");
        let links = LinkTable(HashMap::from([
            (box_set, vec![id(&movie), id(&nested), id(&series)]),
            (id(&nested), vec![id(&elsewhere), box_set, id(&series)]),
        ]));
        let rows = [stored.clone(), movie, series, elsewhere, nested]
            .into_iter()
            .map(|row| (id(&row), row))
            .collect();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems { rows, seen: tx }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_linked_children(Arc::new(links))
            .with_virtual_folders(Arc::new(Folders(vec![
                (movies, "/m/movies"),
                (shared, "/m/movies"),
                (shows, "/m/shows"),
            ])));
        mgr.refresh_full_item(box_set, &MetadataRefreshOptions::default())
            .await
            .expect("refresh succeeds");
        let saved = store.saved.lock().expect("lock").last().cloned();
        if !rewritten {
            assert!(
                saved.is_none_or(|row| row.data.as_deref() == Some(data)),
                "a current list is left as stored"
            );
            return;
        }
        let data: serde_json::Value =
            serde_json::from_str(saved.expect("saved").data.as_deref().expect("data"))
                .expect("json");
        assert_eq!(
            data["LibraryFolderIds"],
            serde_json::json!([
                movies.simple().to_string(),
                shared.simple().to_string(),
                shows.simple().to_string()
            ])
        );
        assert_eq!(
            data["DisplayOrder"], "PremiereDate",
            "the rest of Data is kept"
        );
    }

    /// The generated-image providers, recording each call's `force`.
    #[derive(Default)]
    struct GeneratedImages {
        forced: std::sync::Mutex<Vec<bool>>,
        /// Every draw fails.
        fail: bool,
    }

    #[async_trait]
    impl GeneratedImageProvider for GeneratedImages {
        async fn refresh_generated_image(
            &self,
            _item: &BaseItemEntity,
            force: bool,
        ) -> Result<ItemUpdateType, ServiceError> {
            self.forced.lock().expect("lock").push(force);
            if self.fail {
                return Err(ServiceError::backend("the collage could not be drawn"));
            }
            Ok(ItemUpdateType::ImageUpdate)
        }
    }

    /// gl-576: a genre's refresh runs the generated-image providers as
    /// upstream's custom providers (`MetadataService.GetProviders`, `:785-788`):
    /// forced when the refresh runs every provider ("Replace all metadata", a
    /// full refresh, a first refresh), gated otherwise, never for a locked
    /// item or with metadata mode `None`. A drawn image saves the row.
    #[rstest::rstest]
    #[case::full_refresh(MetadataRefreshMode::FullRefresh, false, true, false, Some(true))]
    #[case::replace_all(MetadataRefreshMode::Default, true, true, false, Some(true))]
    #[case::first_refresh(MetadataRefreshMode::Default, false, false, false, Some(true))]
    #[case::default(MetadataRefreshMode::Default, false, true, false, Some(false))]
    #[case::validation_only(MetadataRefreshMode::ValidationOnly, false, true, false, Some(false))]
    #[case::mode_none(MetadataRefreshMode::None, false, true, false, None)]
    #[case::locked(MetadataRefreshMode::FullRefresh, false, true, true, None)]
    #[tokio::test]
    async fn a_genre_refresh_runs_the_generated_image_providers(
        #[case] mode: MetadataRefreshMode,
        #[case] replace_all_metadata: bool,
        #[case] refreshed_before: bool,
        #[case] is_locked: bool,
        #[case] forced: Option<bool>,
    ) {
        let item_id = Uuid::new_v4();
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.is_locked = is_locked;
        stored.date_last_refreshed = refreshed_before.then(chrono::Utc::now);
        // Settled as the refresh settles it, so only the image changes.
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let generated = Arc::new(GeneratedImages::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_generated_images(Arc::clone(&generated) as _);
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: mode,
            replace_all_metadata,
            ..MetadataRefreshOptions::default()
        };
        let update = mgr
            .refresh_single_item(item_id, &options)
            .await
            .expect("refresh succeeds");
        let calls = generated.forced.lock().expect("lock").clone();
        assert_eq!(calls, forced.into_iter().collect::<Vec<_>>());
        if forced.is_some() && !replace_all_metadata {
            assert_eq!(update, ItemUpdateType::ImageUpdate);
            assert!(
                !store.saved.lock().expect("lock").is_empty(),
                "a drawn image saves the row"
            );
        }
    }

    /// gl-1209: a by-name genre (and its kin) off its rebased path is required
    /// to refresh (`Genre.RequiresRefresh`) and is saved at the rebased path
    /// (`BeforeMetadataRefresh`) in every mode but `None`, locked or not. One
    /// already in place, refreshed just now, saves nothing.
    #[rstest::rstest]
    #[case::default(
        MetadataRefreshMode::Default,
        "/old/Genre/Crime",
        false,
        Some("/new/Genre/Crime")
    )]
    #[case::validation_only(
        MetadataRefreshMode::ValidationOnly,
        "/old/Genre/Crime",
        false,
        Some("/new/Genre/Crime")
    )]
    #[case::locked(
        MetadataRefreshMode::Default,
        "/old/Genre/Crime",
        true,
        Some("/new/Genre/Crime")
    )]
    #[case::mode_none(MetadataRefreshMode::None, "/old/Genre/Crime", false, None)]
    #[case::in_place(MetadataRefreshMode::Default, "/new/Genre/Crime", false, None)]
    #[tokio::test]
    async fn a_moved_by_name_item_is_saved_at_its_rebased_path(
        #[case] mode: MetadataRefreshMode,
        #[case] stored_path: &str,
        #[case] is_locked: bool,
        #[case] moved_to: Option<&str>,
    ) {
        let item_id = Uuid::new_v4();
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.path = Some(stored_path.to_owned());
        stored.is_locked = is_locked;
        // Refreshed just now: only a moved path asks for this refresh.
        stored.date_last_refreshed = Some(chrono::Utc::now());
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_by_name_rebase(|kind, path: &str| {
                (kind == BaseItemKind::Genre)
                    .then(|| format!("/new/Genre/{}", path.rsplit('/').next().unwrap_or(path)))
            });
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: mode,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_single_item(item_id, &options)
            .await
            .expect("refresh succeeds");
        let saved: Vec<String> = store
            .saved
            .lock()
            .expect("lock")
            .iter()
            .filter_map(|row| row.path.clone())
            .collect();
        match moved_to {
            Some(path) => assert_eq!(saved.last().map(String::as_str), Some(path), "{saved:?}"),
            None => assert!(saved.iter().all(|path| path == stored_path), "{saved:?}"),
        }
    }

    /// gl-1209: the moved path makes the refresh required
    /// (`Person.RequiresRefresh`), so a person refreshed just now still asks
    /// its remote provider in the default mode, as a first refresh would. In
    /// place, or with no path, it asks nothing.
    #[rstest::rstest]
    #[case::moved(Some("/old/People/B/Brad Pitt"), true)]
    #[case::in_place(Some("/new/People/B/Brad Pitt"), false)]
    #[case::no_path(None, false)]
    #[tokio::test]
    async fn a_moved_person_is_required_to_refresh(
        #[case] stored_path: Option<&str>,
        #[case] asks_tmdb: bool,
    ) {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/search/person",
                r#"{"results":[{"id":287,"name":"Brad Pitt","profile_path":"/bp.jpg"}]}"#
                    .to_owned(),
            ),
            (
                "/person/287",
                r#"{"id":287,"name":"Brad Pitt","biography":"An actor.","images":{"profiles":[]}}"#
                    .to_owned(),
            ),
        ])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let store = Arc::new(RecordingStore::default());
        let item_id = Uuid::new_v4();
        let mut person = row("Person", "Brad Pitt");
        person.id = item_id.to_string();
        person.sort_name = Some("Brad Pitt".to_owned());
        person.path = stored_path.map(str::to_owned);
        person.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                tmdb,
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, person)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_by_name_rebase(|kind, path: &str| {
                (kind == BaseItemKind::Person)
                    .then(|| format!("/new/People/B/{}", path.rsplit('/').next().unwrap_or(path)))
            });
        mgr.refresh_single_item(item_id, &MetadataRefreshOptions::default())
            .await
            .expect("refresh");
        assert_eq!(
            !server
                .query_values("/person/287", "append_to_response")
                .is_empty(),
            asks_tmdb,
            "TMDB asked for the person"
        );
        if asks_tmdb {
            let saved = store.saved.lock().expect("lock");
            assert_eq!(
                saved.last().and_then(|row| row.path.as_deref()),
                Some("/new/People/B/Brad Pitt")
            );
        }
    }

    /// A draw that fails is a provider failure (`RunCustomProvider`): the
    /// refresh goes on, but `DateLastRefreshed` is not stamped, as it is when
    /// the draw succeeds.
    #[rstest::rstest]
    #[case::drawn(false, true)]
    #[case::failed(true, false)]
    #[tokio::test]
    async fn a_failed_generated_image_withholds_the_refresh_stamp(
        #[case] fail: bool,
        #[case] stamped: bool,
    ) {
        let item_id = Uuid::new_v4();
        let before = chrono::Utc::now() - chrono::TimeDelta::days(1);
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(before);
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_generated_images(Arc::new(GeneratedImages {
                fail,
                ..GeneratedImages::default()
            }));
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_single_item(item_id, &options)
            .await
            .expect("a failed draw does not fail the refresh");
        let restamped = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .is_some_and(|row| row.date_last_refreshed.is_some_and(|at| at > before));
        assert_eq!(restamped, stamped);
    }

    /// gl-1054: a refresh that saves the item measures its images, as its save
    /// runs `UpdateImagesAsync`: here "Replace all metadata" with "Replace
    /// existing images" removes the own Primary, an image update, and the logo
    /// it keeps is measured.
    #[tokio::test]
    async fn a_refresh_save_measures_the_items_images() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let own = crate::local_images::own_art_dir(tmp.path(), item_id);
        let elsewhere = tmp.path().join("Genre").join("Crime");
        for dir in [&own, &elsewhere] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        let poster = stored_image(
            &own,
            "poster.jpg",
            ImageType::Primary,
            (10, 20),
            Some("OLD"),
        );
        let logo = stored_image(&elsewhere, "logo.png", ImageType::Logo, (0, 0), None);
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(chrono::Utc::now());
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store
            .images
            .lock()
            .expect("lock")
            .extend([(item_id, poster), (item_id, logo.clone())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, tmp.path().to_path_buf())
            .with_image_processor(Arc::new(MeasuringProcessor::new(
                Some((120, 180)),
                Some("NEW"),
            )));
        let update = mgr
            .refresh_single_item(
                item_id,
                &Opts {
                    remove_old_metadata: true,
                    replace_all_images: true,
                    ..Opts::default()
                },
            )
            .await
            .expect("refresh");
        assert_eq!(update, ItemUpdateType::ImageUpdate);
        let kept: Vec<_> = store
            .images
            .lock()
            .expect("lock")
            .iter()
            .map(|(_, image)| (image.path.clone(), image.width, image.blur_hash.clone()))
            .collect();
        assert_eq!(kept, [(logo.path, 120, Some("NEW".to_owned()))]);
    }

    /// `SaveIsVirtualItem` over the season's episodes (`GetEpisodes`,
    /// gl-1621), on a refresh that forces a save (`isFullRefresh`): a
    /// path-less season stored virtual is real while one episode has a file,
    /// and a real special that airs within it counts only with "Display
    /// specials within seasons" on (`FilterEpisodesBySeason`).
    #[rstest::rstest]
    #[case::a_real_episode(true, false, true, false)]
    #[case::only_missing_episodes(false, false, true, true)]
    #[case::a_special_within_it(false, true, true, false)]
    #[case::a_special_with_the_setting_off(false, true, false, true)]
    #[tokio::test]
    async fn a_seasons_episodes_decide_its_virtual_flag(
        #[case] real_episode: bool,
        #[case] real_special: bool,
        #[case] specials_within_seasons: bool,
        #[case] expected: bool,
    ) {
        let mut series = row("TV.Series", "Show");
        let series_key = series.id.clone();
        series.path = Some("/tv/Show".to_owned());
        let mut season = row("TV.Season", "Season 1");
        let season_id = Uuid::parse_str(&season.id).expect("id");
        season.series_id = Some(series.id.clone());
        season.parent_id = Some(series.id.clone());
        season.series_presentation_unique_key = Some(series_key.clone());
        season.index_number = Some(1);
        season.is_virtual_item = true;
        season.date_last_refreshed = Some(chrono::Utc::now());
        crate::metadata_merge::settle_sort_name(&mut season);
        let mut specials = row("TV.Season", "Specials");
        specials.series_id = Some(series.id.clone());
        specials.parent_id = Some(series.id.clone());
        specials.series_presentation_unique_key = Some(series_key.clone());
        specials.index_number = Some(0);
        let episode = |name: &str, season_number: i64, path: Option<&str>| {
            let mut episode = row("TV.Episode", name);
            episode.series_id = Some(series.id.clone());
            episode.series_presentation_unique_key = Some(series_key.clone());
            episode.parent_index_number = Some(season_number);
            episode.index_number = Some(1);
            episode.path = path.map(str::to_owned);
            let parent = if season_number == 1 {
                &season
            } else {
                episode.data = Some(r#"{"AirsBeforeSeasonNumber":1}"#.to_owned());
                &specials
            };
            episode.season_id = Some(parent.id.clone());
            episode.parent_id = Some(parent.id.clone());
            episode
        };
        let mut rows = vec![
            series.clone(),
            season.clone(),
            specials.clone(),
            episode("Missing", 1, None),
        ];
        if real_episode {
            rows.push(episode("Real", 1, Some("/tv/Show/Show S01E01.mkv")));
        }
        if real_special {
            rows.push(episode("Special", 0, Some("/tv/Show/Show S00E01.mkv")));
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: rows
                        .into_iter()
                        .map(|row| (Uuid::parse_str(&row.id).expect("id"), row))
                        .collect(),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, std::env::temp_dir())
            .with_display_specials_within_seasons(move || specials_within_seasons);
        let update = mgr
            .refresh_single_item(
                season_id,
                &Opts {
                    force_save: true,
                    ..Opts::default()
                },
            )
            .await
            .expect("refresh");
        let saved = store.saved.lock().expect("lock");
        let flag = saved.last().map(|row| row.is_virtual_item);
        assert_eq!(flag, Some(expected), "{saved:?}");
        let changed = !expected;
        assert_eq!(update == ItemUpdateType::MetadataEdit, changed);
    }

    /// `SaveIsVirtualItem`'s gate past a plain refresh (gl-1621): the images
    /// `RemoveImages` took out before `BeforeSave` make `updateType > None`
    /// (`MetadataService.cs:112-118,150`), so a path-less season with no
    /// episode becomes virtual (a `MetadataEdit`); without them a refreshed
    /// season's plain refresh leaves its flag.
    #[rstest::rstest]
    #[case::images_removed(true, ItemUpdateType::MetadataEdit)]
    #[case::plain(false, ItemUpdateType::None)]
    #[tokio::test]
    async fn removed_images_open_a_seasons_virtual_flag(
        #[case] replace: bool,
        #[case] expected_update: ItemUpdateType,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let ours = crate::local_images::own_art_dir(tmp.path(), item_id);
        std::fs::create_dir_all(&ours).expect("dir");
        let poster = ours.join("poster.jpg");
        std::fs::write(&poster, b"x").expect("write");
        let mut stored = row("TV.Season", "Season 1");
        stored.id = item_id.to_string();
        stored.index_number = Some(1);
        stored.date_last_refreshed = Some(chrono::Utc::now());
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store.images.lock().expect("lock").push((
            item_id,
            ItemImageInfo {
                path: poster.to_string_lossy().into_owned(),
                image_type: ImageType::Primary,
                date_modified: chrono::Utc::now(),
                width: 0,
                height: 0,
                blur_hash: None,
            },
        ));
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, tmp.path().to_path_buf());
        let options = Opts {
            remove_old_metadata: replace,
            replace_all_images: replace,
            ..Opts::default()
        };
        let update = mgr
            .refresh_single_item(item_id, &options)
            .await
            .expect("refresh");
        assert_eq!(update, expected_update);
        // Saved virtual, or (the flag unchanged and nothing else to write)
        // not saved at all.
        let saved = store.saved.lock().expect("lock");
        assert_eq!(
            saved.last().map(|row| row.is_virtual_item),
            replace.then_some(true),
            "{saved:?}"
        );
    }

    /// gl-592: "Replace all metadata" with "Replace existing images" removes
    /// the item's images in its own metadata folders before any provider runs
    /// (`MetadataService.cs:112-118`, `ItemImageProvider.RemoveImages`): the
    /// first image of each singular type and every backdrop, in Ferrofin's
    /// and Jellyfin's layout, whatever the lock. A second Primary, a
    /// screenshot and an image stored elsewhere stay; either option alone
    /// removes nothing.
    #[rstest::rstest]
    #[case::replace_all(true, true, false, true)]
    #[case::locked(true, true, true, true)]
    #[case::metadata_only(true, false, false, false)]
    #[case::images_only(false, true, false, false)]
    #[tokio::test]
    async fn replacing_all_metadata_and_images_removes_the_items_own_images(
        #[case] remove_old_metadata: bool,
        #[case] replace_all_images: bool,
        #[case] is_locked: bool,
        #[case] removed: bool,
    ) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let [jellyfins, ours, _] = crate::local_images::internal_metadata_dirs(tmp.path(), item_id);
        let elsewhere = tmp.path().join("Genre").join("Crime");
        let image = |dir: &std::path::Path, name: &str, image_type| {
            std::fs::create_dir_all(dir).expect("dir");
            let path = dir.join(name);
            std::fs::write(&path, b"x").expect("write");
            ItemImageInfo {
                path: path.to_string_lossy().into_owned(),
                image_type,
                date_modified: chrono::Utc::now(),
                width: 0,
                height: 0,
                blur_hash: None,
            }
        };
        let poster = image(&jellyfins, "poster.jpg", ImageType::Primary);
        let second = image(&ours, "primary1.jpg", ImageType::Primary);
        let backdrop = image(&ours, "backdrop.jpg", ImageType::Backdrop);
        let screenshot = image(&ours, "screenshot.jpg", ImageType::Screenshot);
        let logo = image(&elsewhere, "logo.png", ImageType::Logo);
        let all = [&poster, &second, &backdrop, &screenshot, &logo];
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.is_locked = is_locked;
        stored.date_last_refreshed = Some(chrono::Utc::now());
        // Settled as the refresh settles it, so only the images change.
        crate::metadata_merge::settle_sort_name(&mut stored);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store
            .images
            .lock()
            .expect("lock")
            .extend(all.iter().map(|image| (item_id, (*image).clone())));
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, tmp.path().to_path_buf());
        let options = Opts {
            remove_old_metadata,
            replace_all_images,
            ..Opts::default()
        };
        let update = mgr
            .refresh_single_item(item_id, &options)
            .await
            .expect("refresh");
        // The removal is the refresh's only change: an image update, saved.
        let (expected_update, saves) = if removed {
            (ItemUpdateType::ImageUpdate, true)
        } else {
            (ItemUpdateType::None, false)
        };
        assert_eq!(update, expected_update);
        assert_eq!(!store.saved.lock().expect("lock").is_empty(), saves);
        let kept: Vec<ItemImageInfo> = store
            .images
            .lock()
            .expect("lock")
            .iter()
            .map(|(_, image)| image.clone())
            .collect();
        let expected: Vec<ItemImageInfo> = if removed {
            vec![second.clone(), screenshot.clone(), logo.clone()]
        } else {
            all.iter().map(|image| (*image).clone()).collect()
        };
        assert_eq!(kept, expected);
        for image in all {
            assert_eq!(
                std::path::Path::new(&image.path).exists(),
                expected.contains(image),
                "{}",
                image.path
            );
        }
    }

    /// An image saved while "Replace all metadata" removes the item's own ones
    /// stays: only the removed rows go.
    #[tokio::test]
    async fn an_image_saved_while_the_own_ones_are_removed_stays() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let item_id = Uuid::new_v4();
        let ours = crate::local_images::own_art_dir(tmp.path(), item_id);
        std::fs::create_dir_all(&ours).expect("dir");
        let poster = stored_image(&ours, "poster.jpg", ImageType::Primary, (1, 1), Some("P"));
        let logo = stored_image(tmp.path(), "logo.png", ImageType::Logo, (1, 1), Some("L"));
        let mut stored = row("Genre", "Crime");
        stored.id = item_id.to_string();
        stored.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store.images.lock().unwrap().push((item_id, poster.clone()));
        *store.saved_meanwhile.lock().unwrap() =
            Some(vec![(item_id, poster), (item_id, logo.clone())]);
        LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new()),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, stored)]),
                    seen: tx,
                }),
            )
            .with_image_store(Arc::clone(&store) as _, tmp.path().to_path_buf())
            .refresh_single_item(
                item_id,
                &Opts {
                    remove_old_metadata: true,
                    replace_all_images: true,
                    ..Opts::default()
                },
            )
            .await
            .expect("refresh");
        assert_eq!(store.stored(), [logo]);
    }

    /// A season with no folder of its own (a virtual season) refreshes here,
    /// through its series' TMDB season, by the refresh decision and mode: a
    /// Default refresh of a season already refreshed asks nothing, "Search
    /// for missing metadata" fills what it lacks, `ValidationOnly` fetches
    /// nothing. The season keeps its number, and its sort key is the scan's
    /// (`Season.CreateSortName`).
    #[rstest::rstest]
    // An already-refreshed season: Default asks TMDB nothing.
    #[case::default(Mode::Default, "Stored", "")]
    #[case::search_missing(Mode::FullRefresh, "Stored", "Plot.")]
    #[case::validation_only(Mode::ValidationOnly, "Stored", "")]
    #[tokio::test]
    async fn a_virtual_season_refresh_merges_by_mode(
        #[case] mode: Mode,
        #[case] name: &str,
        #[case] overview: &str,
    ) {
        let server = crate::mock_http::MockServer::start(vec![(
            "/tv/1399/season/1",
            r#"{"name":"Season One","overview":"Plot.","episodes":[]}"#.to_owned(),
        )])
        .await;
        let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Severance");
        series.id = series_id.to_string();
        let season_id = Uuid::new_v4();
        let mut season = row("TV.Season", "Stored");
        season.id = season_id.to_string();
        season.series_id = Some(series_id.to_string());
        season.index_number = Some(1);
        season.date_last_refreshed = Some(chrono::Utc::now());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series), (season_id, season)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(series_id, vec![("Tmdb".to_owned(), "1399".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(tmdb, items)
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: mode,
            image_refresh_mode: Mode::None,
            ..MetadataRefreshOptions::default()
        };
        mgr.refresh_full_item(season_id, &options)
            .await
            .expect("refresh");
        let saved = store.saved.lock().expect("lock").clone();
        if let Some(row) = saved.last() {
            assert_eq!(row.name.as_deref(), Some(name), "{mode:?}");
            assert_eq!(row.overview.as_deref().unwrap_or_default(), overview);
            assert_eq!(row.index_number, Some(1));
            assert_eq!(row.sort_name.as_deref(), Some("0001"));
        } else {
            assert_ne!(mode, Mode::FullRefresh, "a full refresh always saves");
            assert_eq!((name, overview), ("Stored", ""));
        }
    }

    // ── a path-less season: every season provider ───────────────────────────

    /// TheMovieDb's season: its own id, overview, air date, one actor and
    /// the TheTVDB id of its `external_ids`.
    const TMDB_SEASON: &str = r#"{"id": 3624, "overview": "TMDB season.",
        "air_date": "2011-04-17", "poster_path": "/poster.jpg",
        "credits": {"cast": [{"id": 22, "name": "Sean Bean", "character": "Ned", "order": 0}],
                    "crew": []},
        "external_ids": {"tvdb_id": 364731}, "episodes": []}"#;

    /// A stand-in serving TheMovieDb under `/tmdb` and TheTVDB under `/tvdb`
    /// (`/series/121361` lists `official` season 1 = 77, whose record has an
    /// English translation), logging every request line. With `fail` every
    /// request but TheTVDB login is refused (403: not a miss, a failure).
    fn spawn_season_providers(fail: bool) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read as _, Write as _};
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = Arc::clone(&log);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = req.lines().next().unwrap_or_default().to_owned();
                let routes = [
                    ("/tvdb/login", r#"{"data": {"token": "tok"}}"#),
                    (
                        "/tvdb/series/121361/extended",
                        r#"{"data": {"seasons": [{"id": 77, "number": 1, "type": {"type": "official"}}]}}"#,
                    ),
                    (
                        "/tvdb/seasons/77/extended",
                        r#"{"data": {"id": 77, "translations": {"overviewTranslations": [
                            {"language": "fra", "overview": "Saison TVDB."},
                            {"language": "eng", "overview": "TVDB season."}]}}}"#,
                    ),
                    ("/tmdb/tv/1399/season/1", TMDB_SEASON),
                ];
                let found = routes.iter().find(|(route, _)| line.contains(route));
                let (status, body) = match found {
                    Some((route, _)) if fail && *route != "/tvdb/login" => ("403 Forbidden", "{}"),
                    Some((_, body)) => ("200 OK", *body),
                    None => ("404 Not Found", "{}"),
                };
                requests.lock().expect("log").push(line);
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}"), log)
    }

    /// The credits a refresh wrote, per item.
    #[derive(Default)]
    struct RecordingPeople {
        written: std::sync::Mutex<Vec<(Uuid, Vec<String>)>>,
    }

    #[async_trait]
    impl ferrofin_traits::persistence::PeopleRepository for RecordingPeople {
        async fn get_people(
            &self,
            _filter: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_db::entities::base_items::PeopleEntity>,
            ServiceError,
        > {
            unimplemented!()
        }
        async fn update_people(
            &self,
            item_id: Uuid,
            people: &[ferrofin_db::entities::base_items::PeopleEntity],
        ) -> Result<Vec<ferrofin_traits::persistence::WrittenPerson>, ServiceError> {
            self.written
                .lock()
                .expect("lock")
                .push((item_id, people.iter().map(|p| p.name.clone()).collect()));
            Ok(Vec::new())
        }
        async fn set_person_metadata(
            &self,
            _person_id: Uuid,
            _metadata: ferrofin_traits::persistence::PersonMetadata,
        ) -> Result<(), ServiceError> {
            unimplemented!()
        }
        async fn get_people_names(
            &self,
            _filter: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<String>, ServiceError> {
            unimplemented!()
        }
    }

    /// What a path-less season's refresh needs: the season (number 1, under a
    /// series whose stored ids are `series_ids`, in a library saved with
    /// `options`), the stores it writes to, and a manager over `base`.
    struct VirtualSeason {
        season_id: Uuid,
        store: Arc<RecordingStore>,
        people: Arc<RecordingPeople>,
        mgr: LocalProviderManager,
    }

    impl VirtualSeason {
        fn new(
            base: &str,
            series_ids: &[(&str, &str)],
            options: ferrofin_model::configuration::LibraryOptions,
            stored: impl FnOnce(&mut BaseItemEntity),
        ) -> Self {
            let library_id = Uuid::new_v4();
            let series_id = Uuid::new_v4();
            let mut series = row("TV.Series", "Show");
            series.id = series_id.to_string();
            let season_id = Uuid::new_v4();
            let mut season = row("TV.Season", "Season 1");
            season.id = season_id.to_string();
            season.series_id = Some(series_id.to_string());
            season.top_parent_id = Some(library_id.to_string());
            season.index_number = Some(1);
            stored(&mut season);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let items = Arc::new(FakeItems {
                rows: HashMap::from([(series_id, series), (season_id, season)]),
                seen: tx,
            });
            let store = Arc::new(RecordingStore::default());
            store.stored_ids.lock().expect("lock").insert(
                series_id,
                series_ids
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            );
            let people = Arc::new(RecordingPeople::default());
            let mgr = LocalProviderManager::default()
                .with_remote_images(
                    Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&format!("{base}/tmdb"))),
                    items,
                )
                .with_tvdb(Arc::new(
                    crate::tvdb::TvdbClient::new().with_base_url(&format!("{base}/tvdb")),
                ))
                .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir())
                .with_people(Arc::clone(&people) as Arc<_>)
                .with_localization(Arc::new(EnglishAndFrench))
                .with_virtual_folders(Arc::new(FakeLibraries {
                    item_id: library_id,
                    options,
                }));
            Self {
                season_id,
                store,
                people,
                mgr,
            }
        }

        /// The refresh's last saved row.
        fn saved(&self) -> Option<BaseItemEntity> {
            self.store.saved.lock().expect("lock").last().cloned()
        }
    }

    /// "Search for missing metadata" (metadata only).
    fn search_missing() -> Opts {
        Opts {
            metadata_refresh_mode: Mode::FullRefresh,
            image_refresh_mode: Mode::None,
            ..Opts::default()
        }
    }

    /// A library that saved `order` as its Season fetchers and their order.
    fn season_fetchers(order: &[&str]) -> ferrofin_model::configuration::LibraryOptions {
        let names: Vec<String> = order.iter().map(|n| (*n).to_owned()).collect();
        ferrofin_model::configuration::LibraryOptions {
            type_options: vec![ferrofin_model::configuration::TypeOptions {
                type_: Some("Season".to_owned()),
                metadata_fetchers: names.clone(),
                metadata_fetcher_order: names,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A season with no folder of its own refreshes through every season
    /// provider the library ticks, in its fetcher order, as the scan's
    /// season does (`ExecuteRemoteProviders`): the first answer wins a
    /// field (here the overview and the season's Tvdb id), a later one fills
    /// what is still empty (TMDB's air date and cast after TVDB's), and the
    /// credits TheMovieDb answers with are saved (`SaveItemAsync` →
    /// `UpdatePeopleAsync`). Both providers resolve by the series' ids, but
    /// TheTVDB by the season's own `Tvdb` id first, which TheMovieDb's answer
    /// carries when it ran first (`MergeNewData`; plugin `v24`). With
    /// no saved order (an empty `order` here: no `TypeOptions` at all),
    /// registration breaks the tie of two providers that declare no
    /// `IHasOrder`: TheTVDB first, as the TVDB plugin registers before the
    /// server's providers in Jellyfin.
    #[rstest::rstest]
    #[case::tmdb_first(&[crate::library_options::fetcher_names::TMDB, crate::library_options::fetcher_names::TVDB], "TMDB season.", "364731", "/tvdb/seasons/364731/extended")]
    #[case::tvdb_first(&[crate::library_options::fetcher_names::TVDB, crate::library_options::fetcher_names::TMDB], "TVDB season.", "77", "/tvdb/seasons/77/extended")]
    #[case::no_saved_order(&[], "TVDB season.", "77", "/tvdb/seasons/77/extended")]
    #[tokio::test]
    async fn a_virtual_season_runs_every_season_provider_in_the_librarys_order(
        #[case] order: &[&str],
        #[case] overview: &str,
        #[case] tvdb_id: &str,
        #[case] tvdb_record: &str,
    ) {
        let (base, log) = spawn_season_providers(false);
        let options = if order.is_empty() {
            ferrofin_model::configuration::LibraryOptions::default()
        } else {
            season_fetchers(order)
        };
        let season = VirtualSeason::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361")],
            options,
            |_| {},
        );
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        let row = season.saved().expect("a full refresh saves");
        assert_eq!(row.overview.as_deref(), Some(overview));
        assert_eq!(row.production_year, Some(2011), "TMDB's air date");
        assert_eq!(row.name.as_deref(), Some("Season 1"), "never TMDB's name");
        assert!(row.date_last_refreshed.is_some());
        let replaced = season.store.replaced.lock().expect("lock").clone();
        let (_, ids) = replaced.last().expect("the ids are written");
        assert!(
            ids.contains(&("Tmdb".to_owned(), "3624".to_owned())),
            "{ids:?}"
        );
        assert!(
            ids.contains(&("Tvdb".to_owned(), tvdb_id.to_owned())),
            "{ids:?}"
        );
        assert_eq!(
            season.people.written.lock().expect("lock").clone(),
            [(season.season_id, vec!["Sean Bean".to_owned()])]
        );
        let asked = log.lock().expect("log").clone();
        assert_eq!(
            asked
                .iter()
                .filter(|l| l.contains("/tmdb/tv/1399/season/1"))
                .count(),
            1,
            "{asked:?}"
        );
        assert!(asked.iter().any(|l| l.contains(tvdb_record)), "{asked:?}");
        assert!(
            !asked.iter().any(|l| l.contains("/search")),
            "the series' ids, never a search: {asked:?}"
        );
    }

    /// A series with no Tmdb or Tvdb id: neither season provider has
    /// anything to resolve by, so nothing is asked — TheMovieDb's season
    /// provider never searches for the series (`TmdbSeasonProvider.cs:
    /// 49-56`) — and the refresh completes with nothing to merge.
    #[tokio::test]
    async fn a_virtual_season_under_a_series_with_no_ids_asks_nothing() {
        let (base, log) = spawn_season_providers(false);
        let season = VirtualSeason::new(
            &base,
            &[],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| row.overview = Some("Stored.".to_owned()),
        );
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        assert_eq!(log.lock().expect("log").clone(), Vec::<String>::new());
        let row = season.saved().expect("a full refresh saves");
        assert_eq!(row.overview.as_deref(), Some("Stored."));
        assert!(row.date_last_refreshed.is_some(), "no provider failed");
        assert!(season.people.written.lock().expect("lock").is_empty());
    }

    /// A season with no folder of its own, under a series whose folder holds
    /// `season01-poster.jpg`, `season01-fanart.jpg`, another season's poster
    /// and the series' own poster, stored with a downloaded Primary, in a
    /// library saved with `options`; refreshed before, so a Default refresh
    /// runs no remote provider, and with its sort key settled, so a refresh
    /// changes nothing but its images.
    struct SeriesArtSeason {
        show: tempfile::TempDir,
        season_id: Uuid,
        /// The season's stored `DateLastRefreshed`.
        refreshed: chrono::DateTime<chrono::Utc>,
        store: Arc<RecordingStore>,
        mgr: LocalProviderManager,
    }

    impl SeriesArtSeason {
        fn new(options: ferrofin_model::configuration::LibraryOptions) -> Self {
            Self::with_store(options, RecordingStore::default())
        }

        fn with_store(
            options: ferrofin_model::configuration::LibraryOptions,
            store: RecordingStore,
        ) -> Self {
            let show = tempfile::tempdir().expect("tmp");
            for file in [
                "season01-poster.jpg",
                "season01-fanart.jpg",
                "season02-poster.jpg",
                "poster.jpg",
            ] {
                std::fs::write(show.path().join(file), b"jpeg").expect("art");
            }
            let library_id = Uuid::new_v4();
            let series_id = Uuid::new_v4();
            let mut series = row("TV.Series", "Show");
            series.id = series_id.to_string();
            series.path = Some(show.path().to_string_lossy().into_owned());
            let season_id = Uuid::new_v4();
            let mut season = row("TV.Season", "Season 1");
            season.id = season_id.to_string();
            season.series_id = Some(series_id.to_string());
            season.top_parent_id = Some(library_id.to_string());
            season.index_number = Some(1);
            // No episode: the images' `updateType` opens `SaveIsVirtualItem`,
            // which keeps it virtual.
            season.is_virtual_item = true;
            let refreshed = chrono::Utc::now() - chrono::Duration::days(1);
            season.date_last_refreshed = Some(refreshed);
            crate::metadata_merge::settle_sort_name(&mut season);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let items = Arc::new(FakeItems {
                rows: HashMap::from([(series_id, series), (season_id, season)]),
                seen: tx,
            });
            let store = Arc::new(store);
            store.images.lock().expect("lock").push((
                season_id,
                ItemImageInfo {
                    path: "/metadata/library/ab/primary.jpg".to_owned(),
                    image_type: ImageType::Primary,
                    ..ItemImageInfo::default()
                },
            ));
            let mgr = LocalProviderManager::default()
                .with_remote_images(
                    Arc::new(crate::tmdb::TmdbClient::new().with_base_url("http://127.0.0.1:9")),
                    items,
                )
                .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir())
                .with_virtual_folders(Arc::new(FakeLibraries {
                    item_id: library_id,
                    options,
                }));
            Self {
                show,
                season_id,
                refreshed,
                store,
                mgr,
            }
        }

        /// The path of `file` in the series folder.
        fn art(&self, file: &str) -> String {
            self.show.path().join(file).to_string_lossy().into_owned()
        }

        /// The season's stored images.
        fn images(&self) -> Vec<(String, ImageType)> {
            self.store
                .images
                .lock()
                .expect("lock")
                .iter()
                .filter(|(id, _)| *id == self.season_id)
                .map(|(_, image)| (image.path.clone(), image.image_type))
                .collect()
        }
    }

    /// A season with no folder of its own takes its series folder's
    /// `season01-*` files on a refresh through this route, with no remote
    /// provider running: `ValidateImages` runs the local image providers
    /// first, and `LocalImageProvider` supports a virtual season whose series
    /// is on the file system. The downloaded Primary gives way to the local
    /// poster (`MergeImages`); another season's files and the series' own
    /// poster are not the season's. A second refresh finds nothing new.
    #[tokio::test]
    async fn a_virtual_seasons_refresh_takes_its_series_folder_artwork() {
        let season = SeriesArtSeason::new(ferrofin_model::configuration::LibraryOptions::default());
        let update = season
            .mgr
            .refresh_single_item(season.season_id, &Opts::default())
            .await
            .expect("refresh");
        assert_eq!(update, ItemUpdateType::ImageUpdate);
        assert_eq!(
            season.images(),
            [
                (season.art("season01-poster.jpg"), ImageType::Primary),
                (season.art("season01-fanart.jpg"), ImageType::Backdrop),
            ]
        );
        assert_eq!(
            season.store.saved.lock().expect("lock").len(),
            1,
            "the item is saved"
        );

        let update = season
            .mgr
            .refresh_single_item(season.season_id, &Opts::default())
            .await
            .expect("second refresh");
        assert_eq!(update, ItemUpdateType::None);
        assert_eq!(season.store.saved.lock().expect("lock").len(), 1);
    }

    /// An image saved just before the series folder's artwork is written stays:
    /// the artwork merges onto the rows as they are then.
    #[tokio::test]
    async fn an_image_saved_while_a_seasons_artwork_is_merged_stays() {
        let season = SeriesArtSeason::new(ferrofin_model::configuration::LibraryOptions::default());
        let banner = ItemImageInfo {
            path: "https://img.example/banner.jpg".to_owned(),
            image_type: ImageType::Banner,
            ..ItemImageInfo::default()
        };
        let mut rows = season.store.images.lock().expect("lock").clone();
        rows.push((season.season_id, banner.clone()));
        *season.store.saved_meanwhile.lock().expect("lock") = Some(rows);
        season
            .mgr
            .refresh_single_item(season.season_id, &Opts::default())
            .await
            .expect("refresh");
        assert_eq!(
            season.images(),
            [
                (season.art("season01-poster.jpg"), ImageType::Primary),
                (banner.path, ImageType::Banner),
                (season.art("season01-fanart.jpg"), ImageType::Backdrop),
            ]
        );
    }

    /// The refresh's own validation counts only the images it found as the
    /// item's from before, not an upload stored meanwhile (gl-2277).
    #[tokio::test]
    async fn a_seasons_validation_counts_only_the_images_it_found() {
        let season = SeriesArtSeason::new(ferrofin_model::configuration::LibraryOptions::default());
        let upload = ItemImageInfo {
            path: "https://img.example/banner.jpg".to_owned(),
            image_type: ImageType::Banner,
            ..ItemImageInfo::default()
        };
        *season.store.saved_meanwhile.lock().expect("lock") =
            Some(vec![(season.season_id, upload.clone())]);
        let items = season.mgr.items.as_ref().expect("items");
        let row = items.retrieve_item(season.season_id).await.expect("read");
        let mut at_start = Vec::new();
        let changed = season
            .mgr
            .validate_virtual_season_images(season.season_id, &row.expect("row"), &mut at_start)
            .await;
        assert!(changed.expect("validated"));
        assert!(season.images().contains(&(upload.path, ImageType::Banner)));
        for (path, _) in season.images() {
            let found = at_start.iter().any(|image| image.path == path);
            assert_eq!(found, !path.starts_with("https:"), "{path}");
        }
    }

    /// A local image validation that fails (here the image store refuses the
    /// write) does not fail the refresh: upstream logs it and goes on
    /// without the remote image providers, and the item is saved unstamped
    /// (`localImagesFailed`, `MetadataService.cs:127-143,195-198`). The same
    /// forced save with a store that writes stamps the refresh.
    #[rstest::rstest]
    #[case::store_refuses_writes(true)]
    #[case::store_writes(false)]
    #[tokio::test]
    async fn a_failed_local_image_validation_leaves_the_refresh_unstamped(
        #[case] fail_image_saves: bool,
    ) {
        let season = SeriesArtSeason::with_store(
            ferrofin_model::configuration::LibraryOptions::default(),
            RecordingStore {
                fail_image_saves,
                ..RecordingStore::default()
            },
        );
        let stored = season.images();
        let forced = Opts {
            force_save: true,
            ..Opts::default()
        };
        season
            .mgr
            .refresh_single_item(season.season_id, &forced)
            .await
            .expect("the refresh goes on");
        let saved = season
            .store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("a forced save");
        if fail_image_saves {
            assert_eq!(season.images(), stored);
            assert_eq!(saved.date_last_refreshed, Some(season.refreshed));
        } else {
            assert_ne!(season.images(), stored);
            assert!(saved.date_last_refreshed > Some(season.refreshed));
        }
    }

    /// "Replace existing images" in a library that saves artwork into its
    /// media folders registers no local file: upstream only validates the
    /// stored images then (`IsSaveLocalMetadataEnabled() &&
    /// ReplaceAllImages`, `MetadataService.cs:121-125`). The same refresh in a
    /// library that does not save artwork beside the media registers them.
    #[rstest::rstest]
    #[case::saves_artwork_beside_the_media(true, false)]
    #[case::keeps_artwork_in_the_metadata_folder(false, true)]
    #[tokio::test]
    async fn replacing_all_images_registers_local_files_unless_the_library_saves_them(
        #[case] save_local_metadata: bool,
        #[case] registered: bool,
    ) {
        let season = SeriesArtSeason::new(ferrofin_model::configuration::LibraryOptions {
            save_local_metadata,
            ..Default::default()
        });
        let replace_images = Opts {
            image_refresh_mode: Mode::FullRefresh,
            replace_all_images: true,
            ..Opts::default()
        };
        season
            .mgr
            .refresh_single_item(season.season_id, &replace_images)
            .await
            .expect("refresh");
        let poster = (season.art("season01-poster.jpg"), ImageType::Primary);
        assert_eq!(
            season.images().contains(&poster),
            registered,
            "{:?}",
            season.images()
        );
    }

    /// Both season providers failing under "Replace all metadata" (which
    /// re-adds no stored value, `RemoveOldMetadata`): nothing answered, so
    /// nothing is erased (`Failures > 0 && !hasRemoteMetadata`,
    /// `MetadataService.cs:897-906`), no credits are written and the refresh
    /// is not stamped.
    #[tokio::test]
    async fn failing_virtual_season_providers_never_clear_the_season() {
        let (base, _log) = spawn_season_providers(true);
        let season = VirtualSeason::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| {
                row.overview = Some("Stored.".to_owned());
                row.production_year = Some(1999);
            },
        );
        let replace_all = Opts {
            replace_all_metadata: true,
            remove_old_metadata: true,
            ..search_missing()
        };
        season
            .mgr
            .refresh_full_item(season.season_id, &replace_all)
            .await
            .expect("refresh");
        let row = season.saved().expect("a replace saves");
        assert_eq!(row.overview.as_deref(), Some("Stored."));
        assert_eq!(row.production_year, Some(1999));
        assert_eq!(
            row.date_last_refreshed, None,
            "a failed refresh is not stamped"
        );
        assert!(season.people.written.lock().expect("lock").is_empty());
    }

    /// A `Cast` lock keeps a season's credits as stored: TheMovieDb's cast
    /// is not written (`MetadataService.cs:1235`).
    #[tokio::test]
    async fn a_virtual_seasons_cast_lock_keeps_its_credits() {
        let (base, _log) = spawn_season_providers(false);
        let mut season = VirtualSeason::new(
            &base,
            &[("Tmdb", "1399")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |_| {},
        );
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(season.season_id, vec![MetadataField::Cast])]),
            ..RecordingStore::default()
        });
        store
            .stored_ids
            .lock()
            .expect("lock")
            .clone_from(&season.store.stored_ids.lock().expect("lock"));
        season.mgr = season
            .mgr
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        season.store = store;
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        assert_eq!(
            season.saved().and_then(|r| r.overview).as_deref(),
            Some("TMDB season.")
        );
        assert!(season.people.written.lock().expect("lock").is_empty());
    }

    /// A library that ticks only TheTVDB for seasons — the fetchers a new
    /// library starts with (TheMovieDb is unticked for seasons by default):
    /// the path-less season's refresh still runs, through TheTVDB alone, and
    /// saves its overview and Tvdb id; TheMovieDb is asked nothing.
    #[tokio::test]
    async fn a_virtual_season_in_a_tvdb_only_library_takes_tvdbs_answer() {
        let (base, log) = spawn_season_providers(false);
        let season = VirtualSeason::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361")],
            season_fetchers(&[crate::library_options::fetcher_names::TVDB]),
            |_| {},
        );
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        let row = season.saved().expect("a full refresh saves");
        assert_eq!(row.overview.as_deref(), Some("TVDB season."));
        assert_eq!(row.production_year, None, "TheTVDB supplies no date");
        let replaced = season.store.replaced.lock().expect("lock").clone();
        let (_, ids) = replaced.last().expect("the ids are written");
        assert_eq!(ids, &[("Tvdb".to_owned(), "77".to_owned())]);
        let asked = log.lock().expect("log").clone();
        assert!(!asked.iter().any(|l| l.contains("/tmdb/")), "{asked:?}");
        assert!(season.people.written.lock().expect("lock").is_empty());
    }

    /// A path-less season with a TheTVDB id of its own is fetched by it, its
    /// series not asked (plugin `v24`, `228f7b3`); one whose id
    /// `Convert.ToInt32` cannot read asks TheTVDB nothing and is a failure,
    /// so its refresh is not stamped.
    #[rstest::rstest]
    #[case::own_id("77", true)]
    #[case::unreadable_id("x77", false)]
    #[tokio::test]
    async fn a_virtual_season_with_its_own_tvdb_id_is_fetched_by_it(
        #[case] own_id: &str,
        #[case] answers: bool,
    ) {
        let (base, log) = spawn_season_providers(false);
        let season = VirtualSeason::new(
            &base,
            &[("Tvdb", "121361")],
            season_fetchers(&[crate::library_options::fetcher_names::TVDB]),
            |_| {},
        );
        season.store.stored_ids.lock().expect("lock").insert(
            season.season_id,
            vec![("Tvdb".to_owned(), own_id.to_owned())],
        );
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        let asked = log.lock().expect("log").clone();
        assert!(!asked.iter().any(|l| l.contains("/series/")), "{asked:?}");
        let row = season.saved();
        if answers {
            let row = row.expect("a full refresh saves");
            assert_eq!(row.overview.as_deref(), Some("TVDB season."));
            assert!(row.date_last_refreshed.is_some());
        } else {
            assert!(!asked.iter().any(|l| l.contains("/seasons/")), "{asked:?}");
            assert_eq!(row.as_ref().and_then(|r| r.overview.as_deref()), None);
            assert_eq!(
                row.and_then(|r| r.date_last_refreshed),
                None,
                "a failure is not stamped"
            );
        }
    }

    /// Identify clears a path-less season's own ids (`ApplySearchResult`,
    /// `MetadataService.cs:282-283`): TheTVDB looks it up through the chosen
    /// series, never by a stored id or the chosen series' id as its own.
    #[tokio::test]
    async fn an_identified_virtual_season_reaches_tvdb_through_the_chosen_series() {
        let (base, log) = spawn_season_providers(false);
        let season = VirtualSeason::new(
            &base,
            &[],
            season_fetchers(&[crate::library_options::fetcher_names::TVDB]),
            |_| {},
        );
        season
            .store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(season.season_id, vec![("Tvdb".to_owned(), "99".to_owned())]);
        season
            .mgr
            .refresh_full_item(season.season_id, &identify_series(&[("Tvdb", "121361")]))
            .await
            .expect("refresh");
        let asked = log.lock().expect("log").clone();
        assert!(
            asked
                .iter()
                .any(|l| l.contains("/tvdb/series/121361/extended")),
            "{asked:?}"
        );
        assert!(
            !asked
                .iter()
                .any(|l| l.contains("/tvdb/seasons/99/") || l.contains("/tvdb/seasons/121361/")),
            "{asked:?}"
        );
        assert_eq!(
            season.saved().and_then(|row| row.overview).as_deref(),
            Some("TVDB season.")
        );
    }

    // ── an episode with no file of its own: its episode providers ──────────

    /// TheMovieDb's season listing with episode 2, and the episode's own
    /// request (its external ids and one guest star).
    const TMDB_EPISODE_SEASON: &str = r#"{"id": 3624, "episodes": [
        {"id": 9002, "episode_number": 2, "name": "TMDB Episode",
         "overview": "TMDB synopsis.", "air_date": "2011-04-24", "vote_average": 8.5},
        {"id": 9003, "episode_number": 3, "name": "TMDB Third",
         "overview": "Third synopsis.", "air_date": "2011-05-01", "vote_average": 7.0}]}"#;
    const TMDB_EPISODE: &str = r#"{"external_ids": {"imdb_id": "tt0002002", "tvdb_id": 5002},
        "credits": {"cast": [], "guest_stars": [{"id": 31, "name": "Guest Star",
        "character": "Visitor", "order": 0}], "crew": []}, "videos": {"results": []}}"#;

    /// A stand-in serving TheMovieDb under `/tmdb`, TheTVDB under `/tvdb`
    /// (series `121361`, `official` season 1 episode 2 = 5002, translated) and
    /// OMDb under `/omdb` (series `tt0000001`, season 1), logging every
    /// request line. With `fail` every request but TheTVDB login is refused.
    fn spawn_episode_providers(fail: bool) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read as _, Write as _};
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = Arc::clone(&log);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let line = req.lines().next().unwrap_or_default().to_owned();
                let routes = [
                    ("/tvdb/login", r#"{"data": {"token": "tok"}}"#),
                    (
                        "/tvdb/series/121361/episodes/official",
                        r#"{"data": {"episodes": [{"id": 5002, "seasonNumber": 1, "number": 2}]}}"#,
                    ),
                    (
                        "/tvdb/episodes/5002/extended",
                        r#"{"data": {"id": 5002, "name": "Le nom", "overview": "Le résumé.",
                            "aired": "2011-04-23",
                            "remoteIds": [{"sourceName": "IMDB", "id": "tt0005002"}],
                            "characters": [{"personName": "TVDB Guest", "name": "Visitor",
                                "type": 3, "peopleType": "Guest Star"}],
                            "translations": {
                              "nameTranslations": [{"language": "eng", "name": "TVDB Episode"},
                                                   {"language": "fra", "name": "Épisode TVDB"}],
                              "overviewTranslations": [{"language": "eng", "overview": "TVDB synopsis."},
                                                       {"language": "fra", "overview": "Résumé TVDB."}]}}}"#,
                    ),
                    ("/tmdb/tv/1399/season/1/episode/2", TMDB_EPISODE),
                    ("/tmdb/tv/1399/season/1", TMDB_EPISODE_SEASON),
                    (
                        "/tmdb/tv/1399/episode_groups",
                        r#"{"results": [{"id": "dvd1", "type": 3}]}"#,
                    ),
                    // On DVD, season 1's second episode is aired S01E03.
                    (
                        "/tmdb/tv/episode_group/dvd1",
                        r#"{"groups": [{"order": 1, "episodes": [
                            {"order": 1, "season_number": 1, "episode_number": 3}]}]}"#,
                    ),
                    (
                        "/omdb/",
                        r#"{"Episodes": [{"Title": "OMDb Episode", "Episode": "2",
                            "imdbID": "tt0002002", "Plot": "OMDb plot.", "imdbRating": "7.7"}]}"#,
                    ),
                ];
                let found = routes.iter().find(|(route, _)| line.contains(route));
                let (status, body) = match found {
                    Some((route, _)) if fail && *route != "/tvdb/login" => ("403 Forbidden", "{}"),
                    Some((_, body)) => ("200 OK", *body),
                    None => ("404 Not Found", "{}"),
                };
                requests.lock().expect("log").push(line);
                let _ = write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://{addr}"), log)
    }

    /// What a path-less episode's refresh needs: episode 2 of season 1 under a
    /// series whose stored ids are `series_ids`, in a library saved with
    /// `options`, the stores it writes to, and a manager over `base` with all
    /// three episode providers wired. `stored` may give it a path ([`remote`]).
    struct VirtualEpisode {
        episode_id: Uuid,
        store: Arc<RecordingStore>,
        people: Arc<RecordingPeople>,
        mgr: LocalProviderManager,
    }

    impl VirtualEpisode {
        fn new(
            base: &str,
            series_ids: &[(&str, &str)],
            options: ferrofin_model::configuration::LibraryOptions,
            stored: impl FnOnce(&mut BaseItemEntity),
        ) -> Self {
            Self::with_series(base, series_ids, options, None, stored)
        }

        /// [`new`](Self::new) under a series whose `Data` is `series_data`.
        fn with_series(
            base: &str,
            series_ids: &[(&str, &str)],
            options: ferrofin_model::configuration::LibraryOptions,
            series_data: Option<&str>,
            stored: impl FnOnce(&mut BaseItemEntity),
        ) -> Self {
            let library_id = Uuid::new_v4();
            let series_id = Uuid::new_v4();
            let mut series = row("TV.Series", "Show");
            series.id = series_id.to_string();
            series.data = series_data.map(str::to_owned);
            let episode_id = Uuid::new_v4();
            let mut episode = row("TV.Episode", "Stored");
            // A fill-only refresh keeps a stored title; a new episode has none.
            episode.name = None;
            episode.id = episode_id.to_string();
            episode.series_id = Some(series_id.to_string());
            episode.top_parent_id = Some(library_id.to_string());
            episode.parent_index_number = Some(1);
            episode.index_number = Some(2);
            stored(&mut episode);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let items = Arc::new(FakeItems {
                rows: HashMap::from([(series_id, series), (episode_id, episode)]),
                seen: tx,
            });
            let store = Arc::new(RecordingStore::default());
            store.stored_ids.lock().expect("lock").insert(
                series_id,
                series_ids
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            );
            let people = Arc::new(RecordingPeople::default());
            let mgr = LocalProviderManager::default()
                .with_remote_images(
                    Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&format!("{base}/tmdb"))),
                    items,
                )
                .with_tvdb(Arc::new(
                    crate::tvdb::TvdbClient::new().with_base_url(&format!("{base}/tvdb")),
                ))
                .with_omdb(Arc::new(
                    crate::omdb::OmdbClient::new("key").with_base_url(&format!("{base}/omdb/")),
                ))
                .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir())
                .with_people(Arc::clone(&people) as Arc<_>)
                .with_localization(Arc::new(EnglishAndFrench))
                .with_virtual_folders(Arc::new(FakeLibraries {
                    item_id: library_id,
                    options,
                }));
            Self {
                episode_id,
                store,
                people,
                mgr,
            }
        }

        /// The refresh's last saved row.
        fn saved(&self) -> Option<BaseItemEntity> {
            self.store.saved.lock().expect("lock").last().cloned()
        }
    }

    /// A library that saved `order` as its Episode fetchers and their order.
    fn episode_fetchers(order: &[&str]) -> ferrofin_model::configuration::LibraryOptions {
        let names: Vec<String> = order.iter().map(|n| (*n).to_owned()).collect();
        ferrofin_model::configuration::LibraryOptions {
            type_options: vec![ferrofin_model::configuration::TypeOptions {
                type_: Some("Episode".to_owned()),
                metadata_fetchers: names.clone(),
                metadata_fetcher_order: names,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// A remote path: `LocationType.Remote`, so no missing episode.
    const REMOTE_PATH: &str = "https://media.invalid/Show/S01E02.mkv";

    /// Gives the episode [`REMOTE_PATH`], so every episode provider answers
    /// for it.
    fn remote(row: &mut BaseItemEntity) {
        row.path = Some(REMOTE_PATH.to_owned());
    }

    /// A missing episode (no path: `IsMissingEpisode`) is asked of TheTVDB
    /// alone: `TmdbEpisodeProvider` and `OmdbEpisodeProvider` return an empty
    /// result for one (`TmdbEpisodeProvider.cs:86-90`,
    /// `OmdbEpisodeProvider.cs:52-56`), so neither TheMovieDb nor OMDb is
    /// requested, and the refresh is still stamped, in a library or not. An
    /// episode with a remote path, or a path outside every library, is no
    /// missing episode: all three are asked.
    #[rstest::rstest]
    #[case::no_path(None, true, false)]
    #[case::empty_path(Some(""), true, false)]
    #[case::no_path_outside_every_library(None, false, false)]
    #[case::remote_path(Some(REMOTE_PATH), true, true)]
    #[case::outside_every_library(Some("/elsewhere/Show/S01E02.mkv"), false, true)]
    #[tokio::test]
    async fn only_a_missing_episode_skips_tmdb_and_omdb(
        #[case] path: Option<&str>,
        #[case] in_library: bool,
        #[case] asks_tmdb_and_omdb: bool,
    ) {
        let (base, log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361"), ("Imdb", "tt0000001")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| {
                row.path = path.map(str::to_owned);
                if !in_library {
                    row.top_parent_id = None;
                }
            },
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let asked = log.lock().expect("log").clone();
        for provider in ["/tmdb/", "/omdb/"] {
            assert_eq!(
                asked.iter().any(|l| l.contains(provider)),
                asks_tmdb_and_omdb,
                "{provider}: {asked:?}"
            );
        }
        assert!(asked.iter().any(|l| l.contains("/tvdb/")), "{asked:?}");
        let row = episode.saved().expect("a full refresh saves");
        if !asks_tmdb_and_omdb {
            assert_eq!(row.name.as_deref(), Some("TVDB Episode"));
        }
        assert!(row.date_last_refreshed.is_some());
    }

    /// A missing episode with a TheTVDB id of its own is fetched by it, its
    /// series' episode listing not asked (plugin `v24`, `228f7b3`); one whose
    /// id `Convert.ToInt32` cannot read asks TheTVDB nothing and is a
    /// failure, so its refresh is not stamped.
    #[rstest::rstest]
    #[case::own_id("5002", true)]
    #[case::unreadable_id("x5002", false)]
    #[tokio::test]
    async fn a_missing_episode_with_its_own_tvdb_id_is_fetched_by_it(
        #[case] own_id: &str,
        #[case] answers: bool,
    ) {
        let (base, log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tvdb", "121361")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |_| {},
        );
        episode.store.stored_ids.lock().expect("lock").insert(
            episode.episode_id,
            vec![("Tvdb".to_owned(), own_id.to_owned())],
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let asked = log.lock().expect("log").clone();
        assert!(!asked.iter().any(|l| l.contains("/series/")), "{asked:?}");
        let row = episode.saved();
        if answers {
            assert!(
                asked
                    .iter()
                    .any(|l| l.contains("/tvdb/episodes/5002/extended")),
                "{asked:?}"
            );
            let row = row.expect("a full refresh saves");
            assert_eq!(row.name.as_deref(), Some("TVDB Episode"));
            assert!(row.date_last_refreshed.is_some());
        } else {
            assert!(!asked.iter().any(|l| l.contains("/tvdb/")), "{asked:?}");
            assert_eq!(
                row.and_then(|r| r.date_last_refreshed),
                None,
                "a failure is not stamped"
            );
        }
    }

    /// An episode with no file of its own that is no missing episode (a
    /// remote path) refreshes through every episode provider the library
    /// ticks, in its fetcher order, as the scan's episode does: the first
    /// answer wins a field (title, synopsis, air date), a later one fills what
    /// is still empty (OMDb's rating), the ids all gather on the row, and each
    /// credited provider's credits are folded. Every provider resolves by the
    /// series' ids — never a search — but TheTVDB by the episode's own `Tvdb`
    /// id first, which TheMovieDb's answer carries when it ran first
    /// (`MergeNewData`; plugin `v24`). With no saved order (an empty `order`:
    /// no `TypeOptions` at all) the providers' own `IHasOrder` ranks them:
    /// TheMovieDb's 1 before TheTVDB's 50.
    #[rstest::rstest]
    #[case::no_saved_order(&[], "TMDB Episode", "TMDB synopsis.", "2011-04-24", "tt0002002", "/tvdb/episodes/5002/extended")]
    #[case::tmdb_first(&[crate::library_options::fetcher_names::TMDB, crate::library_options::fetcher_names::TVDB, crate::library_options::fetcher_names::OMDB], "TMDB Episode", "TMDB synopsis.", "2011-04-24", "tt0002002", "/tvdb/episodes/5002/extended")]
    #[case::tvdb_first(&[crate::library_options::fetcher_names::TVDB, crate::library_options::fetcher_names::TMDB, crate::library_options::fetcher_names::OMDB], "TVDB Episode", "TVDB synopsis.", "2011-04-23", "tt0005002", "/tvdb/series/121361/episodes/official")]
    #[tokio::test]
    async fn a_remote_episode_runs_every_episode_provider_in_the_librarys_order(
        #[case] order: &[&str],
        #[case] name: &str,
        #[case] overview: &str,
        #[case] premiere: &str,
        #[case] imdb: &str,
        #[case] tvdb_request: &str,
    ) {
        let (base, log) = spawn_episode_providers(false);
        let options = if order.is_empty() {
            ferrofin_model::configuration::LibraryOptions::default()
        } else {
            episode_fetchers(order)
        };
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361"), ("Imdb", "tt0000001")],
            options,
            remote,
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        assert_eq!(row.name.as_deref(), Some(name));
        assert_eq!(row.overview.as_deref(), Some(overview));
        assert_eq!(
            row.premiere_date
                .map(|d| d.format("%Y-%m-%d").to_string())
                .as_deref(),
            Some(premiere)
        );
        // TMDB's rating stands in both orders; OMDb's would only fill it.
        assert_eq!(
            row.community_rating
                .map(|rating| (rating * 10.0).round() / 10.0),
            Some(8.5)
        );
        assert_eq!(
            (row.parent_index_number, row.index_number),
            (Some(1), Some(2))
        );
        let replaced = episode.store.replaced.lock().expect("lock").clone();
        let (_, ids) = replaced.last().expect("the ids are written");
        // The first provider's `Imdb` id wins the field; every other id gathers.
        for expected in [("Tmdb", "9002"), ("Tvdb", "5002"), ("Imdb", imdb)] {
            assert!(
                ids.iter()
                    .any(|(k, v)| (k.as_str(), v.as_str()) == expected),
                "{expected:?} in {ids:?}"
            );
        }
        let asked = log.lock().expect("log").clone();
        for expected in ["/tmdb/tv/1399/season/1/episode/2", tvdb_request, "/omdb/"] {
            assert!(
                asked.iter().any(|l| l.contains(expected)),
                "{expected}: {asked:?}"
            );
        }
        assert!(
            !asked.iter().any(|l| l.contains("/search")),
            "the series' ids, never a search: {asked:?}"
        );
        assert!(row.date_last_refreshed.is_some());
    }

    /// A library that ticks one provider asks only that one; a series with no
    /// ids for a provider spares it the request. OMDb reads the episode's own
    /// `Imdb` id from TheMovieDb's answer (it ran first).
    #[tokio::test]
    async fn a_remote_episode_asks_only_the_providers_it_has_ids_for() {
        let (base, log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Imdb", "tt0000001")],
            episode_fetchers(&[crate::library_options::fetcher_names::OMDB]),
            remote,
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        assert_eq!(row.name.as_deref(), Some("OMDb Episode"));
        assert_eq!(row.overview.as_deref(), Some("OMDb plot."));
        assert_eq!(
            row.community_rating
                .map(|rating| (rating * 10.0).round() / 10.0),
            Some(7.7)
        );
        let asked = log.lock().expect("log").clone();
        assert!(
            asked.iter().all(|l| l.contains("/omdb/")),
            "only OMDb is asked: {asked:?}"
        );

        let (base, log) = spawn_episode_providers(false);
        let none = VirtualEpisode::new(
            &base,
            &[],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| {
                remote(row);
                row.overview = Some("Stored.".to_owned());
            },
        );
        none.mgr
            .refresh_full_item(none.episode_id, &search_missing())
            .await
            .expect("refresh");
        assert_eq!(log.lock().expect("log").clone(), Vec::<String>::new());
        assert_eq!(
            none.saved().and_then(|r| r.overview).as_deref(),
            Some("Stored.")
        );
    }

    /// A multi-episode file (`IndexNumberEnd`) takes TheMovieDb's entries for
    /// every episode in its range: the first one's date, rating and ids, and
    /// the names and overviews joined with ` / ` (`TmdbEpisodeProvider.cs:
    /// 106-158`); only the first episode's own request is made.
    #[tokio::test]
    async fn a_multi_episode_takes_every_tmdb_episode_in_its_range() {
        let (base, log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399")],
            episode_fetchers(&[crate::library_options::fetcher_names::TMDB]),
            |row| {
                remote(row);
                row.data = Some(r#"{"IndexNumberEnd":3}"#.to_owned());
            },
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        assert_eq!(row.name.as_deref(), Some("TMDB Episode / TMDB Third"));
        assert_eq!(
            row.overview.as_deref(),
            Some("TMDB synopsis. / Third synopsis.")
        );
        assert_eq!(
            row.premiere_date
                .map(|d| d.format("%Y-%m-%d").to_string())
                .as_deref(),
            Some("2011-04-24")
        );
        let replaced = episode.store.replaced.lock().expect("lock").clone();
        let (_, ids) = replaced.last().expect("the ids are written");
        assert!(
            ids.iter()
                .any(|(k, v)| (k.as_str(), v.as_str()) == ("Tmdb", "9002")),
            "{ids:?}"
        );
        let asked = log.lock().expect("log").clone();
        assert!(
            asked
                .iter()
                .any(|l| l.contains("/tmdb/tv/1399/season/1/episode/2")),
            "{asked:?}"
        );
        assert!(!asked.iter().any(|l| l.contains("/episode/3")), "{asked:?}");
    }

    /// `info.SeriesDisplayOrder` (gl-1784): an episode of a DVD-ordered series
    /// is TheMovieDb's aired episode the series' DVD group maps it to, here
    /// S01E02 to aired S01E03, its text and its own request; the aired S01E02
    /// is never asked. The group is asked in the episode's language.
    #[tokio::test]
    async fn a_dvd_ordered_episode_takes_tmdbs_episode_its_group_maps_it_to() {
        let (base, log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::with_series(
            &base,
            &[("Tmdb", "1399")],
            episode_fetchers(&[crate::library_options::fetcher_names::TMDB]),
            Some(r#"{"DisplayOrder":"dvd"}"#),
            remote,
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        assert_eq!(row.name.as_deref(), Some("TMDB Third"));
        assert_eq!(row.index_number, Some(2), "its own number stays");
        let asked = log.lock().expect("log").clone();
        assert!(
            asked
                .iter()
                .any(|l| l.contains("/tmdb/tv/1399/season/1/episode/3?")),
            "{asked:?}"
        );
        assert!(!asked.iter().any(|l| l.contains("/episode/2")), "{asked:?}");
        assert!(
            asked
                .iter()
                .any(|l| l.contains("/tmdb/tv/episode_group/dvd1?") && l.contains("language=en")),
            "{asked:?}"
        );
    }

    /// A series' Identify result: its TheMovieDb id and an id no season or
    /// episode provider answers with.
    const CHOSEN: &[(&str, &str)] = &[("Tmdb", "1399"), ("Zap2It", "SH0001")];

    /// The options "Identify → Apply" refreshes with for a series' result
    /// `ids`: a season or an episode supports no Identify, so a result is
    /// always its series' (`ApplySearchResult`).
    fn identify_series(ids: &[(&str, &str)]) -> MetadataRefreshOptions {
        MetadataRefreshOptions {
            search_result: Some(RemoteSearchResult {
                name: Some("Show".to_owned()),
                provider_ids: Some(
                    ids.iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                ),
                search_provider_name: Some(crate::library_options::fetcher_names::TMDB.to_owned()),
                ..RemoteSearchResult::default()
            }),
            remove_old_metadata: true,
            ..full_metadata_refresh()
        }
    }

    /// `ids` as owned pairs, sorted.
    fn sorted_ids(ids: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut ids: Vec<(String, String)> = ids
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        ids.sort();
        ids
    }

    /// A stored season or episode, as it was.
    fn as_stored(_: &mut BaseItemEntity) {}

    /// A locked one.
    fn locked(row: &mut BaseItemEntity) {
        row.is_locked = true;
    }

    /// One without a number, which resolves to no provider target.
    fn unnumbered(row: &mut BaseItemEntity) {
        row.index_number = None;
    }

    /// Identify on a season or an episode the provider manager refreshes (a
    /// path-less season; here a remote-path episode, which the rule does not
    /// tell from a path-less one): `ApplySearchResult` hands the chosen
    /// result's ids to the lookup as its series'
    /// (`SeriesProviderIds`) and clears the lookup's own `ProviderIds`, which
    /// are the item's (`GetItemLookupInfo` shares the dictionary the
    /// controller's `SetProviderIds` just replaced), whenever the item has a
    /// provider. So it keeps only the ids its providers return, none when
    /// they fail or cannot look it up: never the series' ids from the result.
    /// An episode always has a provider (the forced `ProbeProvider` and
    /// `TrickplayProvider`), locked or with every fetcher unticked. A
    /// path-less season has only remote ones: locked or with none ticked,
    /// nothing clears the chosen ids.
    #[rstest::rstest]
    #[case::season_providers_run("TV.Season", &[crate::library_options::fetcher_names::TMDB], as_stored, false, &[("Tmdb", "3624"), ("Tvdb", "364731")])]
    #[case::season_providers_fail("TV.Season", &[crate::library_options::fetcher_names::TMDB], as_stored, true, &[])]
    #[case::season_without_a_number("TV.Season", &[crate::library_options::fetcher_names::TMDB], unnumbered, false, &[])]
    #[case::season_no_provider("TV.Season", &[], as_stored, false, CHOSEN)]
    #[case::season_locked("TV.Season", &[crate::library_options::fetcher_names::TMDB], locked, false, CHOSEN)]
    #[case::episode_providers_run("TV.Episode", &[crate::library_options::fetcher_names::TMDB], as_stored, false, &[("Imdb", "tt0002002"), ("Tmdb", "9002"), ("Tvdb", "5002")])]
    #[case::episode_providers_fail("TV.Episode", &[crate::library_options::fetcher_names::TMDB], as_stored, true, &[])]
    #[case::episode_no_provider("TV.Episode", &[], as_stored, false, &[])]
    #[case::episode_locked("TV.Episode", &[crate::library_options::fetcher_names::TMDB], locked, false, &[])]
    #[tokio::test]
    async fn identifying_a_virtual_season_or_episode_keeps_only_its_providers_ids(
        #[case] kind: &str,
        #[case] fetchers: &[&str],
        #[case] edit: fn(&mut BaseItemEntity),
        #[case] fail: bool,
        #[case] expected: &[(&str, &str)],
    ) {
        let (item_id, store, mgr, log) = if kind == "TV.Season" {
            let (base, log) = spawn_season_providers(fail);
            let season = VirtualSeason::new(&base, &[], season_fetchers(fetchers), edit);
            (season.season_id, season.store, season.mgr, log)
        } else {
            let (base, log) = spawn_episode_providers(fail);
            let episode = VirtualEpisode::new(&base, &[], episode_fetchers(fetchers), |row| {
                remote(row);
                edit(row);
            });
            (episode.episode_id, episode.store, episode.mgr, log)
        };
        mgr.refresh_full_item(item_id, &identify_series(CHOSEN))
            .await
            .expect("apply");
        let mut ids = store
            .stored_ids
            .lock()
            .expect("lock")
            .get(&item_id)
            .cloned()
            .expect("ids");
        ids.sort();
        assert_eq!(ids, sorted_ids(expected));
        if !fail && expected.iter().any(|&(key, _)| key == "Tvdb") {
            let asked = log.lock().expect("log").clone();
            assert!(
                asked.iter().any(|l| l.contains("/tmdb/tv/1399/season/1")),
                "the series is resolved by the chosen ids: {asked:?}"
            );
        }
    }

    /// gl-1773: a path-less season and a missing episode ask a plugin's metadata
    /// source at its rank too. The ids it gets are the item's own and those
    /// answered before it, beside its numbers, the series' ids and the metadata
    /// language and country. Under an Identify of the series it gets the item's
    /// own name and year, the chosen ids as the series' and none of them as the
    /// item's (`ApplySearchResult`).
    #[rstest::rstest]
    #[case::season("Season", None, "Plugin.")]
    #[case::season_after_tmdb("Season", Some(&["TheMovieDb", "MetadataPlugin"][..]), "TMDB season.")]
    #[case::missing_episode("Episode", None, "Plugin.")]
    #[tokio::test]
    async fn a_virtual_season_or_episode_asks_a_plugin(
        #[case] kind: &str,
        #[case] order: Option<&[&str]>,
        #[case] overview: &str,
    ) {
        let options = order.map_or_else(Default::default, |names| fetchers_of(kind, names, names));
        let ids = [("Tmdb", "1399")];
        let stored = |r: &mut BaseItemEntity| {
            r.production_year = Some(2011);
            r.preferred_metadata_language = Some("de".to_owned());
            r.preferred_metadata_country_code = Some("AT".to_owned());
        };
        let (item_id, store, mgr) = if kind == "Season" {
            let (base, _log) = spawn_season_providers(false);
            let season = VirtualSeason::new(&base, &ids, options, stored);
            (season.season_id, season.store, season.mgr)
        } else {
            let (base, _log) = spawn_episode_providers(false);
            let episode = VirtualEpisode::new(&base, &ids, options, |r| {
                stored(r);
                r.data = Some(r#"{"IndexNumberEnd":3}"#.to_owned());
            });
            (episode.episode_id, episode.store, episode.mgr)
        };
        let (plugin, mgr) = MetadataPlugin::attach(mgr, &["Season", "Episode"], true, false);
        mgr.refresh_full_item(item_id, &search_missing())
            .await
            .expect("refresh");
        let row = store
            .saved
            .lock()
            .expect("lock")
            .last()
            .cloned()
            .expect("saved");
        assert_eq!(row.overview.as_deref(), Some(overview));
        assert_eq!(row.tagline.as_deref(), Some("Plugin tagline."));
        let only = |asked: Vec<ferrofin_traits::providers::DynamicMetadataLookup>| {
            let [request] = asked.as_slice() else {
                panic!("asked once: {asked:?}");
            };
            assert_eq!(request.kind, kind);
            request.clone()
        };
        let own = only(plugin.asked());
        assert_eq!(own.provider_ids.is_empty(), order.is_none());
        let pairs = |ids: &[(&str, &str)]| -> Vec<(String, String)> {
            let owned = |&(name, id): &(&str, &str)| (name.to_owned(), id.to_owned());
            ids.iter().map(owned).collect()
        };
        assert_eq!(own.series_provider_ids, pairs(&ids));
        assert_eq!((&*own.language, &*own.country), ("de", "AT"));
        assert_eq!(
            (
                own.index_number,
                own.index_number_end,
                own.parent_index_number
            ),
            match kind {
                "Season" => (Some(1), None, None),
                _ => (Some(2), Some(3), Some(1)),
            }
        );

        plugin.asked.lock().expect("lock").clear();
        mgr.refresh_full_item(item_id, &identify_series(CHOSEN))
            .await
            .expect("apply");
        let identified = only(plugin.asked());
        assert_eq!(
            (identified.name, identified.production_year),
            (own.name, Some(2011)),
            "its own name and year, not the series'"
        );
        assert_eq!(identified.series_provider_ids, pairs(CHOSEN));
        let known = identified.provider_ids;
        assert!(
            CHOSEN
                .iter()
                .all(|(k, v)| !known.contains(&((*k).to_owned(), (*v).to_owned()))),
            "the series' ids are not the item's: {known:?}"
        );
    }

    /// The episode's own credits: TheMovieDb's guest star and TheTVDB's guest are
    /// both written (each provider answers with its own list), and a `Cast`
    /// lock keeps the stored ones.
    #[tokio::test]
    async fn a_remote_episodes_credits_are_written_and_a_cast_lock_keeps_them() {
        let (base, _log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361")],
            episode_fetchers(&[
                crate::library_options::fetcher_names::TMDB,
                crate::library_options::fetcher_names::TVDB,
            ]),
            remote,
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let written = episode.people.written.lock().expect("lock").clone();
        let (id, names) = written.last().expect("credits are written");
        assert_eq!(*id, episode.episode_id);
        assert!(names.contains(&"Guest Star".to_owned()), "{names:?}");

        let mut locked = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399")],
            ferrofin_model::configuration::LibraryOptions::default(),
            remote,
        );
        let store = Arc::new(RecordingStore {
            locked: HashMap::from([(locked.episode_id, vec![MetadataField::Cast])]),
            ..RecordingStore::default()
        });
        store
            .stored_ids
            .lock()
            .expect("lock")
            .clone_from(&locked.store.stored_ids.lock().expect("lock"));
        locked.mgr = locked
            .mgr
            .with_image_store(Arc::clone(&store) as Arc<_>, std::env::temp_dir());
        locked.store = store;
        locked
            .mgr
            .refresh_full_item(locked.episode_id, &search_missing())
            .await
            .expect("refresh");
        assert!(locked.people.written.lock().expect("lock").is_empty());
    }

    /// An answer in another language than the library's does not displace one in
    /// its language: with French preferred, TheTVDB's French synopsis is the
    /// episode's although OMDb's English plot ran (and was taken) first.
    #[tokio::test]
    async fn a_remote_episodes_preferred_language_beats_an_english_fallback() {
        let (base, _log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tvdb", "121361"), ("Imdb", "tt0000001")],
            ferrofin_model::configuration::LibraryOptions {
                preferred_metadata_language: Some("fr".to_owned()),
                ..episode_fetchers(&[
                    crate::library_options::fetcher_names::OMDB,
                    crate::library_options::fetcher_names::TVDB,
                ])
            },
            remote,
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        assert_eq!(row.overview.as_deref(), Some("Résumé TVDB."));
    }

    /// Every provider failing under "Replace all metadata" erases nothing and
    /// leaves the refresh unstamped, as for a season.
    #[tokio::test]
    async fn failing_remote_episode_providers_never_clear_the_episode() {
        let (base, _log) = spawn_episode_providers(true);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399"), ("Tvdb", "121361"), ("Imdb", "tt0000001")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| {
                remote(row);
                row.overview = Some("Stored.".to_owned());
            },
        );
        let replace_all = Opts {
            replace_all_metadata: true,
            remove_old_metadata: true,
            ..search_missing()
        };
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &replace_all)
            .await
            .expect("refresh");
        let row = episode.saved().expect("a replace saves");
        assert_eq!(row.overview.as_deref(), Some("Stored."));
        assert_eq!(row.date_last_refreshed, None);
        assert!(episode.people.written.lock().expect("lock").is_empty());
    }

    /// The path-less refresh runs `EpisodeMetadataService.BeforeSaveInternal`'s
    /// range guard before it saves (v12.2): a stored range ending before the
    /// episode starts (an adopted 2..1) is dropped from `Data`, and the rest of
    /// the blob stays.
    #[tokio::test]
    async fn a_virtual_episode_refresh_drops_a_range_that_ends_before_it_starts() {
        let (base, _log) = spawn_episode_providers(false);
        let episode = VirtualEpisode::new(
            &base,
            &[("Tmdb", "1399")],
            ferrofin_model::configuration::LibraryOptions::default(),
            |row| {
                row.data = Some(r#"{"IndexNumberEnd":1,"AirsBeforeSeasonNumber":2}"#.to_owned());
            },
        );
        episode
            .mgr
            .refresh_full_item(episode.episode_id, &search_missing())
            .await
            .expect("refresh");
        let row = episode.saved().expect("a full refresh saves");
        let data: serde_json::Value =
            serde_json::from_str(row.data.as_deref().expect("data")).expect("json");
        assert_eq!(row.index_number, Some(2));
        assert_eq!(data.get("IndexNumberEnd"), None);
        assert_eq!(
            data.get("AirsBeforeSeasonNumber"),
            Some(&serde_json::json!(2))
        );
    }

    /// A path-less season has no library location, so its preferred
    /// language comes from the library its `TopParentId` names (upstream
    /// reaches `GetLibraryOptions` through the season's parents), before the
    /// server's `en`: TheTVDB's French translation is the overview.
    #[tokio::test]
    async fn a_virtual_season_takes_its_librarys_metadata_language() {
        let (base, _log) = spawn_season_providers(false);
        let season = VirtualSeason::new(
            &base,
            &[("Tvdb", "121361")],
            ferrofin_model::configuration::LibraryOptions {
                preferred_metadata_language: Some("fr".to_owned()),
                ..season_fetchers(&[crate::library_options::fetcher_names::TVDB])
            },
            |_| {},
        );
        season
            .mgr
            .refresh_full_item(season.season_id, &search_missing())
            .await
            .expect("refresh");
        let row = season.saved().expect("a full refresh saves");
        assert_eq!(row.overview.as_deref(), Some("Saison TVDB."));
    }

    /// "Choose Image" on an item with no path of its own (a virtual season)
    /// ranks the artwork by its library's metadata language, found through
    /// its `TopParentId` — no library location holds a path-less item — not
    /// by the server's `en`: the French poster comes first.
    #[tokio::test]
    async fn a_path_less_items_images_rank_by_its_librarys_language() {
        let server = crate::mock_http::MockServer::start(vec![(
            "/season/1/images",
            r#"{"posters":[{"file_path":"/en.jpg","iso_639_1":"en","vote_average":9.0},
                           {"file_path":"/fr.jpg","iso_639_1":"fr","vote_average":1.0}]}"#
                .to_owned(),
        )])
        .await;
        let library_id = Uuid::new_v4();
        let series_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Show");
        series.id = series_id.to_string();
        let season_id = Uuid::new_v4();
        let mut season = row("TV.Season", "Season 1");
        season.id = season_id.to_string();
        season.series_id = Some(series_id.to_string());
        season.top_parent_id = Some(library_id.to_string());
        season.index_number = Some(1);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series), (season_id, season)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .expect("lock")
            .insert(series_id, vec![("Tmdb".to_owned(), "1399".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url)),
                items,
            )
            .with_image_store(store, std::env::temp_dir())
            .with_virtual_folders(Arc::new(FakeLibraries {
                item_id: library_id,
                options: ferrofin_model::configuration::LibraryOptions {
                    preferred_metadata_language: Some("fr".to_owned()),
                    ..Default::default()
                },
            }));
        let images = mgr
            .get_available_remote_images(season_id, &RemoteImageQuery::default())
            .await
            .expect("images");
        let languages: Vec<Option<&str>> = images.iter().map(|i| i.language.as_deref()).collect();
        assert_eq!(languages, [Some("fr"), Some("en")]);
    }

    struct OrderingArtwork {
        enabled: bool,
    }
    #[async_trait::async_trait]
    impl ferrofin_traits::providers::DynamicMetadataProvider for OrderingArtwork {
        fn name(&self) -> &'static str {
            "ArtworkPlugin"
        }
        fn library_gated(&self) -> bool {
            true
        }
        async fn is_enabled(&self) -> bool {
            self.enabled
        }
        async fn lookup(
            &self,
            _: &ferrofin_traits::providers::DynamicMetadataLookup,
        ) -> Result<
            Option<ferrofin_traits::providers::DynamicMetadataResult>,
            ferrofin_traits::error::ServiceError,
        > {
            Ok(None)
        }
        fn image_types(&self, _: &str) -> &[ferrofin_model::entities::ImageType] {
            &[ferrofin_model::entities::ImageType::Primary]
        }
        async fn images(
            &self,
            _: &ferrofin_traits::providers::DynamicMetadataLookup,
        ) -> Result<
            Vec<ferrofin_model::providers::RemoteImageInfo>,
            ferrofin_traits::error::ServiceError,
        > {
            Ok(vec![ferrofin_model::providers::RemoteImageInfo {
                type_: ferrofin_model::entities::ImageType::Primary,
                url: Some("plugin:poster".to_owned()),
                ..Default::default()
            }])
        }
        async fn download_image(
            &self,
            _: &str,
        ) -> Result<Option<Vec<u8>>, ferrofin_traits::error::ServiceError> {
            Ok(Some(b"\x89PNG\r\n\x1a\nplugin".to_vec()))
        }
    }
    /// `identified_by` is an Identify → Apply's `SearchProviderName`: that
    /// provider runs first (`GetNonLocalImageProviders`).
    #[rstest::rstest]
    #[case::none(&[], &[], None, None)]
    #[case::plugin_only(&["ArtworkPlugin"], &[], None, Some("plugin"))]
    #[case::plugin_first(&["ArtworkPlugin", "TheMovieDb"], &["ArtworkPlugin", "TheMovieDb"], None, Some("plugin"))]
    #[case::plugin_last(&["ArtworkPlugin", "TheMovieDb"], &["TheMovieDb", "ArtworkPlugin"], None, Some("tmdb"))]
    #[case::plugin_default(&["ArtworkPlugin", "TheMovieDb"], &[], None, Some("tmdb"))]
    #[case::fanart_only(&["FanArt"], &[], None, Some("fanart"))]
    #[case::tmdb_only(&["TheMovieDb"], &[], None, Some("tmdb"))]
    #[case::fanart_first(&["FanArt", "TheMovieDb"], &["FanArt", "TheMovieDb"], None, Some("fanart"))]
    #[case::tmdb_first(&["FanArt", "TheMovieDb"], &["TheMovieDb", "FanArt"], None, Some("tmdb"))]
    #[case::default_order(&["FanArt", "TheMovieDb"], &[], None, Some("tmdb"))]
    #[case::identified_tmdb(&["FanArt", "TheMovieDb"], &["FanArt", "TheMovieDb"], Some("themoviedb"), Some("tmdb"))]
    #[case::identified_plugin(&["ArtworkPlugin", "TheMovieDb"], &["TheMovieDb", "ArtworkPlugin"], Some("ArtworkPlugin"), Some("plugin"))]
    #[case::identified_disabled(&["FanArt"], &[], Some("TheMovieDb"), Some("fanart"))]
    #[tokio::test]
    async fn pathless_refresh_obeys_image_selection_and_order(
        #[case] enabled: &[&str],
        #[case] order: &[&str],
        #[case] identified_by: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        use ferrofin_model::configuration::{LibraryOptions, TypeOptions};
        let images = crate::mock_http::MockServer::start_typed(vec![
            ("/fanart.jpg", "image/jpeg", b"GIF89afanart".to_vec()),
            ("/tmdb.jpg", "image/jpeg", b"GIF89atmdb".to_vec()),
        ])
        .await;
        let origin = images.base_url.clone();
        let server = crate::mock_http::MockServer::start(vec![
            (
                "/movie/603/images",
                r#"{"posters":[{"file_path":"/tmdb.jpg","iso_639_1":"en"}]}"#.to_owned(),
            ),
            (
                "/movies/603",
                format!(r#"{{"movieposter":[{{"url":"{origin}/fanart.jpg","lang":"en"}}]}}"#),
            ),
        ])
        .await;
        let root = tempfile::tempdir().unwrap();
        let item_id = Uuid::new_v4();
        let library_id = Uuid::new_v4();
        let mut movie = row("Movies.Movie", "Movie");
        movie.id = item_id.to_string();
        movie.top_parent_id = Some(library_id.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .unwrap()
            .insert(item_id, vec![("Tmdb".to_owned(), "603".to_owned())]);
        let mgr = LocalProviderManager::default()
            .with_dynamic_providers(vec![Arc::new(OrderingArtwork { enabled: true })])
            .with_remote_images(
                Arc::new(
                    crate::tmdb::TmdbClient::new()
                        .with_base_url(&server.base_url)
                        .with_image_root(&origin),
                ),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, movie)]),
                    seen: tx,
                }),
            )
            .with_image_store(store.clone(), root.path())
            .with_fanart(Arc::new(
                crate::fanart::FanartClient::new(None).with_base_url(&server.base_url),
            ))
            .with_virtual_folders(Arc::new(FakeLibraries {
                item_id: library_id,
                options: LibraryOptions {
                    type_options: vec![TypeOptions {
                        type_: Some("Movie".to_owned()),
                        image_fetchers: enabled.iter().map(|name| (*name).to_owned()).collect(),
                        image_fetcher_order: order.iter().map(|name| (*name).to_owned()).collect(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            }));
        mgr.refresh_full_item(
            item_id,
            &MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::None,
                image_refresh_mode: MetadataRefreshMode::FullRefresh,
                replace_all_images: true,
                search_result: identified_by.map(|name| RemoteSearchResult {
                    provider_ids: Some(indexmap::IndexMap::from([(
                        "Tmdb".to_owned(),
                        "603".to_owned(),
                    )])),
                    search_provider_name: Some(name.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        {
            let written = store.images.lock().unwrap();
            assert_eq!(written.len(), usize::from(expected.is_some()));
            if let Some(expected) = expected {
                assert_eq!(
                    std::fs::read(&written[0].1.path).unwrap(),
                    if expected == "plugin" {
                        b"\x89PNG\r\n\x1a\nplugin".to_vec()
                    } else {
                        format!("GIF89a{expected}").into_bytes()
                    }
                );
            }
        }
        // The manual Choose Image dialog explicitly includes disabled providers.
        let manual = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    include_disabled_providers: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(manual.len(), 2);
    }
    #[rstest::rstest]
    #[case::disabled(0)]
    #[case::two_backdrops(2)]
    #[tokio::test]
    async fn pathless_acquisition_obeys_limits_and_preserves_multiple_backdrops(
        #[case] limit: i32,
    ) {
        use ferrofin_model::configuration::{ImageOption, LibraryOptions, TypeOptions};
        let images = crate::mock_http::MockServer::start_typed(vec![
            ("/first.png", "image/png", b"GIF89afirst".to_vec()),
            ("/second.png", "image/png", b"GIF89asecond".to_vec()),
            ("/too-small.png", "image/png", b"GIF89asmall".to_vec()),
            ("/poster.png", "image/png", b"GIF89aposter".to_vec()),
        ])
        .await;
        let server = crate::mock_http::MockServer::start(vec![(
            "/movie/603/images",
            r#"{
            "posters":[{"file_path":"/poster.png","width":1000}],
            "backdrops":[{"file_path":"/too-small.png","width":1279},
                         {"file_path":"/first.png","width":1280},
                         {"file_path":"/second.png"}]}"#
                .to_owned(),
        )])
        .await;
        let root = tempfile::tempdir().unwrap();
        let item_id = Uuid::new_v4();
        let library_id = Uuid::new_v4();
        let mut movie = row("Movies.Movie", "Movie");
        movie.id = item_id.to_string();
        movie.top_parent_id = Some(library_id.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        let ids = vec![("Tmdb".to_owned(), "603".to_owned())];
        store
            .stored_ids
            .lock()
            .unwrap()
            .insert(item_id, ids.clone());
        let mgr = LocalProviderManager::default()
            .with_remote_images(
                Arc::new(
                    crate::TmdbClient::new()
                        .with_base_url(&server.base_url)
                        .with_image_root(&images.base_url),
                ),
                Arc::new(FakeItems {
                    rows: HashMap::from([(item_id, movie.clone())]),
                    seen: tx,
                }),
            )
            .with_image_store(store.clone(), root.path())
            .with_virtual_folders(Arc::new(FakeLibraries {
                item_id: library_id,
                options: LibraryOptions {
                    type_options: vec![TypeOptions {
                        type_: Some("Movie".to_owned()),
                        image_fetchers: vec!["TheMovieDb".to_owned()],
                        image_options: vec![
                            ImageOption {
                                type_: ImageType::Primary,
                                limit: 0,
                                min_width: 0,
                            },
                            ImageOption {
                                type_: ImageType::Backdrop,
                                limit,
                                min_width: 1280,
                            },
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            }));
        mgr.refresh_full_item(
            item_id,
            &MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::None,
                image_refresh_mode: MetadataRefreshMode::FullRefresh,
                replace_all_images: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let first = store.images.lock().unwrap().clone();
        assert_eq!(first.len(), usize::try_from(limit).unwrap());
        assert!(
            first
                .iter()
                .all(|(_, image)| image.image_type == ImageType::Backdrop)
        );
        if limit > 0 {
            let bytes: Vec<_> = first
                .iter()
                .map(|(_, image)| std::fs::read(&image.path).unwrap())
                .collect();
            assert_eq!(bytes, [b"GIF89afirst".to_vec(), b"GIF89asecond".to_vec()]);
            let at_start: Vec<_> = first.iter().map(|(_, image)| image.clone()).collect();
            assert!(
                !mgr.refresh_ordered_images(
                    item_id,
                    &movie,
                    &ids,
                    super::ImageFetch::MissingOnly,
                    None,
                    &at_start,
                )
                .await
                .unwrap()
            );
            assert_eq!(*store.images.lock().unwrap(), first);
            assert!(
                mgr.refresh_ordered_images(
                    item_id,
                    &movie,
                    &ids,
                    super::ImageFetch::All,
                    None,
                    &at_start,
                )
                .await
                .unwrap()
            );
            assert!(
                first
                    .iter()
                    .all(|(_, image)| !std::path::Path::new(&image.path).exists()),
                "old backdrops pruned only after new ones were acquired"
            );
            assert_eq!(store.images.lock().unwrap().len(), 2);
        }
        let manual = mgr
            .get_available_remote_images(
                item_id,
                &RemoteImageQuery {
                    include_disabled_providers: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            manual.len(),
            4,
            "manual selection ignores acquisition limits and dimensions"
        );
    }

    #[rstest::rstest]
    #[case("ENG", Some("en"))]
    #[case("fr", Some("fr"))]
    #[case("French", Some("fr"))]
    #[case("fra", Some("fr"))]
    #[case("zhtw", Some("zh-tw"))]
    #[case("pt", Some("pt-br"))]
    #[case("por", Some("pt-pt"))]
    #[case("unknown", None)]
    #[test]
    fn tvdb_artwork_language_uses_the_culture_table(
        #[case] input: &str,
        #[case] expected: Option<&str>,
    ) {
        let mgr = LocalProviderManager::default().with_localization(Arc::new(EnglishAndFrench));
        assert_eq!(mgr.tvdb_image_language(input).as_deref(), expected);
    }

    /// OMDb's episode answer assigns `OriginalLanguage` through the
    /// `BaseItem` setter: a known name becomes its two-letter code, an
    /// unknown one is kept, and without a localization manager (C#'s
    /// `LocalizationManager?.`) nothing changes.
    #[rstest::rstest]
    #[case(Some("English"), Some("en"))]
    #[case(Some("fra"), Some("fr"))]
    #[case(Some("Klingon"), Some("Klingon"))]
    #[case(None, None)]
    fn omdb_original_language_runs_the_setter(
        #[case] value: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let item = || BaseItemEntity {
            original_language: value.map(str::to_owned),
            ..BaseItemEntity::default()
        };
        let mgr = LocalProviderManager::default().with_localization(Arc::new(EnglishAndFrench));
        let mut normalized = item();
        mgr.normalize_original_language(&mut normalized);
        assert_eq!(normalized.original_language.as_deref(), expected);

        let mut kept = item();
        LocalProviderManager::default().normalize_original_language(&mut kept);
        assert_eq!(kept.original_language.as_deref(), value);
    }

    /// TheTVDB's artwork without metadata refresh: a series by its id, a
    /// season and an episode through the series and their numbers, and (plugin
    /// `v24`, `228f7b3`) a season or an episode with a TheTVDB id of its own
    /// by that id — the episode's still without the series' listing, the
    /// season's own art, the official season's when it has none — and none
    /// for an own id `Convert.ToInt32` cannot read.
    #[rstest::rstest]
    #[case::through_the_series(None, None, "season.jpg", Some("episode.jpg"))]
    #[case::by_their_own_ids(Some("61"), Some("999"), "own-season.jpg", Some("own-episode.jpg"))]
    #[case::own_season_without_art(Some("62"), None, "official.jpg", Some("episode.jpg"))]
    #[case::unreadable_episode_id(None, Some("x999"), "season.jpg", None)]
    #[tokio::test]
    async fn tvdb_images_resolve_series_season_and_episode_with_disabled_metadata(
        #[case] season_own: Option<&str>,
        #[case] episode_own: Option<&str>,
        #[case] season_url: &str,
        #[case] episode_url: Option<&str>,
    ) {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            ("/artwork/types", r#"{"data":[{"id":2,"name":"Poster","recordType":"series"},{"id":7,"name":"Poster","recordType":"season"}]}"#.to_owned()),
            ("/series/5/extended", r#"{"data":{"id":5,"seasons":[{"id":51,"number":1,"type":{"type":"dvd"}},{"id":52,"number":1,"type":{"type":"official"}}],"artworks":[{"type":2,"image":"series.jpg","language":"eng"}]}}"#.to_owned()),
            ("/seasons/51/extended", r#"{"data":{"artwork":[{"type":7,"image":"season.jpg","language":"fre"}]}}"#.to_owned()),
            ("/seasons/52/extended", r#"{"data":{"artwork":[{"type":7,"image":"official.jpg","language":"fre"}]}}"#.to_owned()),
            ("/seasons/61/extended", r#"{"data":{"artwork":[{"type":7,"image":"own-season.jpg","language":"fre"}]}}"#.to_owned()),
            ("/seasons/62/extended", r#"{"data":{"artwork":[]}}"#.to_owned()),
            ("/series/5/episodes/dvd", r#"{"data":{"episodes":[{"id":9,"seasonNumber":1,"number":2}]}}"#.to_owned()),
            ("/episodes/9/extended", r#"{"data":{"id":9,"image":"episode.jpg"}}"#.to_owned()),
            ("/episodes/999/extended", r#"{"data":{"id":999,"image":"own-episode.jpg"}}"#.to_owned()),
        ]).await;
        let series_id = Uuid::new_v4();
        let season_id = Uuid::new_v4();
        let episode_id = Uuid::new_v4();
        let library_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Show");
        series.id = series_id.to_string();
        series.data = Some(r#"{"DisplayOrder":"dvd"}"#.to_owned());
        let mut season = row("TV.Season", "Season");
        season.id = season_id.to_string();
        season.index_number = Some(1);
        season.series_id = Some(series_id.to_string());
        let mut episode = row("TV.Episode", "Episode");
        episode.id = episode_id.to_string();
        episode.index_number = Some(2);
        episode.parent_index_number = Some(1);
        episode.series_id = Some(series_id.to_string());
        for item in [&mut series, &mut season, &mut episode] {
            item.top_parent_id = Some(library_id.to_string());
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .unwrap()
            .insert(series_id, vec![("Tvdb".to_owned(), "5".to_owned())]);
        for (id, own) in [(season_id, season_own), (episode_id, episode_own)] {
            if let Some(own) = own {
                store
                    .stored_ids
                    .lock()
                    .unwrap()
                    .insert(id, vec![("Tvdb".to_owned(), own.to_owned())]);
            }
        }
        let mut mgr = LocalProviderManager::default()
            .with_tvdb(Arc::new(
                crate::tvdb::TvdbClient::new().with_base_url(&server.base_url),
            ))
            .with_image_store(store, std::env::temp_dir())
            .with_localization(Arc::new(EnglishAndFrench))
            .with_virtual_folders(Arc::new(FakeLibraries {
                item_id: library_id,
                options: ferrofin_model::configuration::LibraryOptions {
                    type_options: ["Series", "Season", "Episode"]
                        .into_iter()
                        .map(|kind| ferrofin_model::configuration::TypeOptions {
                            type_: Some(kind.to_owned()),
                            image_fetchers: vec!["TheTVDB".to_owned()],
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                },
            }));
        mgr.items = Some(Arc::new(FakeItems {
            rows: HashMap::from([
                (series_id, series),
                (season_id, season),
                (episode_id, episode),
            ]),
            seen: tx,
        }));
        for (id, url, language) in [
            (series_id, Some("series.jpg"), Some("en")),
            (season_id, Some(season_url), Some("fr")),
            (episode_id, episode_url, None),
        ] {
            let providers = mgr.get_remote_image_provider_info(id).await.unwrap();
            assert_eq!(providers.len(), 1);
            assert_eq!(providers[0].name.as_deref(), Some("TheTVDB"));
            let images = mgr
                .get_available_remote_images(
                    id,
                    &RemoteImageQuery {
                        include_all_languages: true,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let Some(url) = url else {
                assert!(images.is_empty(), "{id}: {images:?}");
                continue;
            };
            assert_eq!(images.len(), 1, "{id}: {images:?}");
            assert_eq!(images[0].url.as_deref(), Some(url));
            assert_eq!(images[0].language.as_deref(), language);
        }
    }

    /// A manager whose one item, the returned series, has the Tvdb id 5 in a
    /// library with TheTVDB as its image fetcher, TheTVDB being at `base_url`.
    fn tvdb_series_manager(base_url: &str) -> (LocalProviderManager, Uuid) {
        let series_id = Uuid::new_v4();
        let library_id = Uuid::new_v4();
        let mut series = row("TV.Series", "Show");
        series.id = series_id.to_string();
        series.top_parent_id = Some(library_id.to_string());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let store = Arc::new(RecordingStore::default());
        store
            .stored_ids
            .lock()
            .unwrap()
            .insert(series_id, vec![("Tvdb".to_owned(), "5".to_owned())]);
        let mut mgr = LocalProviderManager::default()
            .with_tvdb(Arc::new(
                crate::tvdb::TvdbClient::new().with_base_url(base_url),
            ))
            .with_image_store(store, std::env::temp_dir())
            .with_localization(Arc::new(EnglishAndFrench))
            .with_virtual_folders(Arc::new(FakeLibraries {
                item_id: library_id,
                options: ferrofin_model::configuration::LibraryOptions {
                    type_options: vec![ferrofin_model::configuration::TypeOptions {
                        type_: Some("Series".to_owned()),
                        image_fetchers: vec!["TheTVDB".to_owned()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            }));
        mgr.items = Some(Arc::new(FakeItems {
            rows: HashMap::from([(series_id, series)]),
            seen: tx,
        }));
        (mgr, series_id)
    }

    /// TheTVDB's series artwork carries TheTVDB's score as its
    /// `CommunityRating` and keeps a missing dimension unknown, as v1.5.1 did
    /// (accepted divergence from jellyfin-plugin-tvdb's `CreateRemoteImageInfo`,
    /// see `tvdb::TvdbArtwork::into_series_image`). `OrderByLanguageDescending`
    /// breaks a same-language tie by rating, so the higher-scored poster comes
    /// first although TheTVDB lists it second.
    #[tokio::test]
    async fn tvdb_series_images_carry_the_score_and_sort_by_it() {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            ("/artwork/types", r#"{"data":[{"id":2,"name":"Poster","recordType":"series"}]}"#.to_owned()),
            ("/series/5/extended", r#"{"data":{"id":5,"artworks":[{"type":2,"image":"low.jpg","language":"eng","score":1,"width":680,"height":1000},{"type":2,"image":"high.jpg","language":"eng","score":9}]}}"#.to_owned()),
        ]).await;
        let (mgr, series_id) = tvdb_series_manager(&server.base_url);
        let images = mgr
            .get_available_remote_images(series_id, &RemoteImageQuery::default())
            .await
            .unwrap();
        let candidates: Vec<_> = images
            .iter()
            .map(|image| {
                (
                    image.url.as_deref(),
                    image.community_rating,
                    image.width,
                    image.height,
                )
            })
            .collect();
        assert_eq!(
            candidates,
            [
                (Some("high.jpg"), Some(9.0), None, None),
                (Some("low.jpg"), Some(1.0), Some(680), Some(1000)),
            ]
        );
    }

    /// A series' TheTVDB clear logo is offered as its Logo and its clear art
    /// as its Art, by the names TheTVDB's `/artwork/types` gives 23 and 22
    /// (gl-1856: a fixed table had them the other way round).
    #[rstest::rstest]
    #[case::logo(ImageType::Logo, "clearlogo.png")]
    #[case::art(ImageType::Art, "clearart.png")]
    #[tokio::test]
    async fn tvdb_series_clear_logo_and_clear_art_are_offered_as_logo_and_art(
        #[case] image_type: ImageType,
        #[case] url: &str,
    ) {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            ("/artwork/types", r#"{"data":[{"id":22,"name":"ClearArt","recordType":"series"},{"id":23,"name":"ClearLogo","recordType":"series"}]}"#.to_owned()),
            ("/series/5/extended", r#"{"data":{"id":5,"artworks":[{"type":22,"image":"clearart.png"},{"type":23,"image":"clearlogo.png"}]}}"#.to_owned()),
        ]).await;
        let (mgr, series_id) = tvdb_series_manager(&server.base_url);
        let query = RemoteImageQuery {
            image_type: Some(image_type),
            ..Default::default()
        };
        let images = mgr
            .get_available_remote_images(series_id, &query)
            .await
            .unwrap();
        let urls: Vec<_> = images.iter().map(|image| image.url.as_deref()).collect();
        assert_eq!(urls, [Some(url)]);
    }

    #[tokio::test]
    async fn pathless_provider_refresh_inherits_the_request_culture_across_awaits() {
        let item_id = Uuid::new_v4();
        let mut album = row("Audio.MusicAlbum", "Culture fixture");
        album.id = item_id.to_string();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let items = Arc::new(FakeItems {
            rows: HashMap::from([(item_id, album)]),
            seen: tx,
        });
        let store = Arc::new(RecordingStore {
            record_culture: true,
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let mgr = LocalProviderManager::default()
            .with_remote_images(Arc::new(crate::tmdb::TmdbClient::new()), items)
            .with_image_store(store.clone(), dir.path().to_path_buf());
        ferrofin_util::current_culture::scope(
            "sv".into(),
            mgr.queue_refresh(
                item_id,
                &MetadataRefreshOptions {
                    metadata_refresh_mode: MetadataRefreshMode::None,
                    image_refresh_mode: MetadataRefreshMode::None,
                    ..Default::default()
                },
                RefreshPriority::High,
            ),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store.culture_reads.lock().unwrap().len() < 2
                || mgr.is_processing_refresh_queue().await
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Each read records the culture before and after an await; the
        // refresh reads the ids at its start and again before its save.
        let reads = store.culture_reads.lock().unwrap().clone();
        assert!(reads.iter().all(|culture| culture == "sv"), "{reads:?}");
    }

    #[tokio::test]
    async fn live_server_defaults_reach_pathless_person_and_collection_metadata() {
        use std::sync::RwLock;
        let server = crate::mock_http::MockServer::start(
            ["fr", "de", "es-AR"]
                .into_iter()
                .map(|language| {
                    let key = match language {
                        "fr" => "language=fr",
                        "de" => "language=de",
                        _ => "language=es-AR",
                    };
                    (
                        key,
                        serde_json::json!({
                            "id":2344,"name":format!("Collection {language}"),
                            "overview":format!("Collection overview {language}"),
                            "biography":format!("Person biography {language}")
                        })
                        .to_string(),
                    )
                })
                .collect(),
        )
        .await;
        let locale = Arc::new(RwLock::new(("fr".to_owned(), "AR".to_owned())));
        for kind in ["Person", "Movies.BoxSet"] {
            let store = Arc::new(RecordingStore::default());
            let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
            let (id, manager) = box_set_manager(row(kind, "Original"), tmdb, store.clone());
            store
                .stored_ids
                .lock()
                .unwrap()
                .insert(id, vec![("Tmdb".to_owned(), "2344".to_owned())]);
            let lang_source = Arc::clone(&locale);
            let country_source = Arc::clone(&locale);
            let library = Arc::new(OneLibrary(
                ferrofin_model::entities_media::VirtualFolderInfo::default(),
            ));
            let manager = manager
                .with_metadata_language(
                    library,
                    Arc::new(move || lang_source.read().unwrap().0.clone()),
                )
                .with_metadata_country(Arc::new(move || country_source.read().unwrap().1.clone()));
            for (language, expected) in [("fr", "fr"), ("de", "de"), ("es-419", "es-AR")] {
                *locale.write().unwrap() = (language.to_owned(), "AR".to_owned());
                manager
                    .refresh_single_item(id, &full_metadata_refresh())
                    .await
                    .unwrap();
                let saved = store.saved.lock().unwrap();
                let saved = saved.last().unwrap();
                let label = if kind == "Person" {
                    "Person biography"
                } else {
                    "Collection overview"
                };
                assert_eq!(saved.overview, Some(format!("{label} {expected}")));
                if kind != "Person" {
                    assert_eq!(saved.name, Some(format!("Collection {expected}")));
                }
            }
        }
    }

    #[tokio::test]
    async fn collection_locale_preserves_independent_library_and_item_overrides() {
        let server = crate::mock_http::MockServer::start(vec![
            (
                "language=de",
                r#"{"id":2344,"name":"German","overview":"Library de"}"#.to_owned(),
            ),
            (
                "language=pt-BR",
                r#"{"id":2344,"name":"Brazilian","overview":"Item pt-BR"}"#.to_owned(),
            ),
        ])
        .await;
        let library_id = Uuid::from_u128(0x4d03);
        for own in [false, true] {
            let store = Arc::new(RecordingStore::default());
            let mut stored = row("Movies.BoxSet", "Original");
            stored.top_parent_id = Some(library_id.to_string());
            stored.preferred_metadata_language = own.then(|| "pt-br".to_owned());
            stored.preferred_metadata_country_code = own.then(|| "BR".to_owned());
            let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
            let (id, manager) = box_set_manager(stored, tmdb, store.clone());
            store
                .stored_ids
                .lock()
                .unwrap()
                .insert(id, vec![("Tmdb".to_owned(), "2344".to_owned())]);
            let library = Arc::new(OneLibrary(
                ferrofin_model::entities_media::VirtualFolderInfo {
                    item_id: Some(library_id.to_string()),
                    library_options: Some(ferrofin_model::configuration::LibraryOptions {
                        preferred_metadata_language: Some("de".to_owned()),
                        metadata_country_code: Some("DE".to_owned()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ));
            let manager = manager
                .with_metadata_language(library, Arc::new(|| "fr".to_owned()))
                .with_metadata_country(Arc::new(|| "AR".to_owned()));
            manager
                .refresh_single_item(id, &full_metadata_refresh())
                .await
                .unwrap();
            assert_eq!(
                store
                    .saved
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .overview
                    .as_deref(),
                Some(if own { "Item pt-BR" } else { "Library de" })
            );
        }
    }

    #[tokio::test]
    async fn by_name_artwork_keeps_language_candidates_and_updates_regional_preference() {
        use std::sync::RwLock;
        let body = r#"{"id":2344,"name":"Collection", "poster_path":"/default.jpg", "images":{
            "posters":[{"file_path":"/fr.jpg","iso_639_1":"fr","width":1600,"height":2400,"vote_average":7,"vote_count":9},
                       {"file_path":"/en.jpg","iso_639_1":"en","width":1500},
                       {"file_path":"/de.jpg","iso_639_1":"de","width":1700},
                       {"file_path":"/none.jpg","iso_639_1":"xx","width":1800}],
            "profiles":[{"file_path":"/fr.jpg","iso_639_1":"fr","width":1600,"height":2400,"vote_average":7,"vote_count":9},
                        {"file_path":"/en.jpg","iso_639_1":"en","width":1500},
                        {"file_path":"/de.jpg","iso_639_1":"de","width":1700},
                        {"file_path":"/none.jpg","iso_639_1":"xx","width":1800}]}}"#;
        let server = crate::mock_http::MockServer::always(body).await;
        let preferred = Arc::new(RwLock::new("fr-CA".to_owned()));
        for kind in ["Person", "Movies.BoxSet"] {
            let source = Arc::clone(&preferred);
            let library = Arc::new(OneLibrary(
                ferrofin_model::entities_media::VirtualFolderInfo::default(),
            ));
            let (id, manager) = image_manager(
                kind,
                "Original",
                &[("Tmdb", "2344")],
                Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url)),
                |manager| {
                    manager.with_metadata_language(
                        library,
                        Arc::new(move || source.read().unwrap().clone()),
                    )
                },
            );
            for language in ["fr-CA", "de"] {
                *preferred.write().unwrap() = language.to_owned();
                let images = manager
                    .get_available_remote_images(id, &RemoteImageQuery::default())
                    .await
                    .unwrap();
                assert_eq!(images.len(), 3, "{kind}: {images:?}");
                assert_eq!(images[0].language.as_deref(), Some(language));
                assert!(
                    images[0]
                        .url
                        .as_ref()
                        .unwrap()
                        .ends_with(if language == "de" {
                            "/de.jpg"
                        } else {
                            "/fr.jpg"
                        })
                );
                // Jellyfin 12's ladder: English (3) before untagged (2).
                assert_eq!(images[1].language.as_deref(), Some("en"));
                assert_eq!(
                    images[2].language.as_deref(),
                    Some(""),
                    "xx is untagged: GetImageLanguage's \"\""
                );
                if language == "fr-CA" {
                    assert_eq!(images[0].width, Some(1600));
                    assert_eq!(images[0].height, Some(2400));
                    assert_eq!(images[0].vote_count, Some(9));
                }
            }
        }
    }

    #[tokio::test]
    async fn country_overrides_are_independent_from_the_inherited_language() {
        let server = crate::mock_http::MockServer::start(vec![
            ("language=es-AR", r#"{"id":2344,"name":"Argentina","overview":"Collection es-AR","biography":"Person es-AR"}"#.to_owned()),
            ("language=es-MX", r#"{"id":2344,"name":"Mexico","overview":"Collection es-MX","biography":"Person es-MX"}"#.to_owned()),
        ]).await;
        let library_id = Uuid::from_u128(0x4d05);
        for kind in ["Person", "Movies.BoxSet"] {
            for (index, (country, library_country, own_country, expected)) in [
                ("AR", None, None, "es-AR"),
                ("FR", None, None, "es-MX"),
                ("AR", Some("FR"), None, "es-MX"),
                ("FR", Some("AR"), None, "es-AR"),
                ("FR", Some("FR"), Some("AR"), "es-AR"),
                ("AR", Some("AR"), Some("FR"), "es-MX"),
            ]
            .into_iter()
            .enumerate()
            {
                let mut item = row(kind, "Original");
                item.top_parent_id = library_country.map(|_| library_id.to_string());
                item.preferred_metadata_country_code = own_country.map(str::to_owned);
                let store = Arc::new(RecordingStore::default());
                let tmdb = Arc::new(crate::tmdb::TmdbClient::new().with_base_url(&server.base_url));
                let (id, manager) = box_set_manager(item, tmdb, store.clone());
                store
                    .stored_ids
                    .lock()
                    .unwrap()
                    .insert(id, vec![("Tmdb".to_owned(), (70_000 + index).to_string())]);
                let library = Arc::new(OneLibrary(
                    ferrofin_model::entities_media::VirtualFolderInfo {
                        item_id: Some(library_id.to_string()),
                        library_options: Some(ferrofin_model::configuration::LibraryOptions {
                            metadata_country_code: library_country.map(str::to_owned),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ));
                let manager = manager
                    .with_metadata_language(library, Arc::new(|| "es-419".to_owned()))
                    .with_metadata_country(Arc::new(move || country.to_owned()));
                manager
                    .refresh_single_item(id, &full_metadata_refresh())
                    .await
                    .unwrap();
                let label = if kind == "Person" {
                    "Person"
                } else {
                    "Collection"
                };
                assert_eq!(
                    store.saved.lock().unwrap().last().unwrap().overview,
                    Some(format!("{label} {expected}")),
                    "{kind}/{country}/{library_country:?}/{own_country:?}"
                );
            }
        }
    }
}
