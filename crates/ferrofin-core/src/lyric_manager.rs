//! [`FerrofinLyricManager`] — local lyric reading (`.lrc`/`.elrc`/`.txt`) plus
//! remote lyric search/download through registered [`LyricProvider`]s.
//!
//! Port of `MediaBrowser.Providers.Lyric.LyricManager` +
//! `LrcLyricParser`/`TxtLyricParser`.
//!
//! **Where a lyric lives.** Jellyfin's `LyricManager.TrySaveLyric` builds a
//! *list* of save paths: the media folder only when the item's library has
//! `LibraryOptions.SaveLyricsWithMedia` (which defaults to **false**), and the
//! item's internal metadata folder (`{metadata}/library/{id2}/{idN}`)
//! **always**; `TrySaveToFiles` then writes the first path that succeeds. That
//! is why an upload works on a read-only media mount — the normal deployment —
//! and it is what `Self::save_lyric` / `Self::download_lyrics` do here.
//! Reads and deletes go through the item's `Lyric` media streams, as
//! `GetLyricsAsync` / `DeleteLyricsAsync` do: the scan's audio probe records
//! them from the sidecars `LyricResolver` matches in both places, so a saved
//! lyric is read once the refresh that follows the save has run. A stream
//! whose file can no longer be read is skipped, where upstream's
//! `File.ReadAllTextAsync` throws and the request fails with a 500: a lyric
//! removed behind the scan's back reads as no lyric until the next refresh.
//!
//! **What a lyric parses to.** `LrcLyricParser` (priority Fourth) handles
//! `.lrc`/`.elrc`, then `TxtLyricParser` (Fifth) handles `.lrc`/`.elrc`/`.txt`
//! — so an `.lrc` with no usable timestamps falls through to the plain-text
//! parser. Neither parser ever populates `LyricDto.Metadata`: it is stamped
//! only from a remote provider's search result
//! (`LyricManager.InternalSearchProviderAsync`), so a locally parsed lyric
//! always serialises `"Metadata":{}`.
//!
//! `LrcLyricParser` does not parse LRC itself — it delegates to the `LrcParser`
//! NuGet package, which Jellyfin 10.11.8 ships as `LrcParser.dll`
//! `2025.0623.0+ae8e5a182e7841a8150e852bb8cd6a9e01be3548`. `parse_lrc` here is a
//! port of that library's `Lrc` decoder at that exact commit —
//! `LrcStartTimeUtils.SplitLyricAndTimeTag`, `LrcLyricParser.Decode` and
//! `LrcTimedTextUtils.TimedTextToObject` — because the two behaviours a
//! from-first-principles reading misses are both in there: the word-tag list is
//! seeded with the LINE's own start time (so text before the first `<mm:ss.xx>`
//! owes a cue at position 0), and a line with zero or more than one `[mm:ss.xx]`
//! start time is returned verbatim with its word tags NOT parsed at all.
//!
//! Remote lyrics mirror the C# manager over its `ILyricProvider[]` registry:
//! [`search_lyrics`](LyricManager::search_lyrics) builds a
//! [`LyricSearchRequest`] from the resolved item and queries the providers one
//! at a time until one has results (the `SearchAllProviders == false` default);
//! [`download_lyrics`](LyricManager::download_lyrics) routes the namespaced id
//! (`"{provider_id}_{provider_local_id}"`, provider id = MD5 of the lowercased
//! provider name — `LyricManager.GetProviderId`) back to its provider, saves
//! the fetched lyric, and returns the parsed [`LyricDto`]. With no providers
//! registered the manager behaves like a server without a lyric plugin: search
//! is empty, download misses.

use ferrofin_util::directory_path::DirectoryPath;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::lyrics::{
    LyricDto, LyricLine, LyricLineCue, LyricMetadata, LyricSearchRequest, RemoteLyricInfoDto,
};
use ferrofin_model::providers::LyricProviderInfo;
use uuid::Uuid;

use ferrofin_model::entities::MediaStreamType;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{SelfWrite, SelfWriteGuard, VirtualFolderManager};
use ferrofin_traits::persistence::{
    ItemPersistenceService, ItemRepository, MediaStreamQuery, MediaStreamRepository,
};
use ferrofin_traits::stubs::{LYRIC_FORMATS, LyricManager, LyricProvider};
use ferrofin_util::ticks::TICKS_PER_MS;

use crate::item_type_lookup::kind_from_type_name;

/// The lyric manager: reads/writes `.lrc`/`.elrc`/`.txt` sidecars for an item
/// (media folder and/or internal metadata folder, see the module docs), and
/// searches/downloads remote lyrics through the registered [`LyricProvider`]s.
#[derive(Clone, Default)]
pub struct FerrofinLyricManager {
    /// Resolves an item id to its media path (to locate the sidecar) and its
    /// name/artists/album/runtime (to build a provider search request). Absent
    /// → the manager behaves as an empty stub (unit tests).
    items: Option<Arc<dyn ItemRepository>>,
    /// The registered remote lyric providers. Empty → search returns nothing
    /// and download misses (a server with no lyric plugin).
    providers: Vec<Arc<dyn LyricProvider>>,
    /// Internal-metadata base (`{program-data}/metadata`). Uploaded and
    /// downloaded lyrics always land under `{metadata}/library/{id2}/{idN}`,
    /// which is what makes an upload work over a read-only media mount. Absent
    /// → only the media folder can be written (unit-test default).
    metadata_path: Option<DirectoryPath>,
    /// The virtual-folder seam used to resolve the item's library options, i.e.
    /// `LibraryOptions.SaveLyricsWithMedia`. Absent → treated as `false`, the
    /// upstream default: never write into the media folder unasked.
    virtual_folders: Option<Arc<dyn VirtualFolderManager>>,
    /// The item's stored media streams, whose `Lyric` rows are the lyric
    /// files read and deleted. Absent → the item has no lyrics (unit-test
    /// default).
    media_streams: Option<Arc<dyn MediaStreamRepository>>,
    /// Brackets the files written beside the media, so the library monitor
    /// takes them for the server's own writes (`ILibraryMonitor`). `None` in
    /// unit tests.
    self_writes: Option<Arc<dyn SelfWriteGuard>>,
    /// The items' external ids, for a provider that looks a track up by them.
    /// Absent → searches carry none (unit-test default).
    provider_ids: Option<Arc<dyn ItemPersistenceService>>,
}

impl std::fmt::Debug for FerrofinLyricManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinLyricManager")
            .field("has_item_store", &self.items.is_some())
            .field("providers", &self.providers.len())
            .field("metadata_path", &self.metadata_path)
            .finish_non_exhaustive()
    }
}

impl FerrofinLyricManager {
    /// Creates a lyric manager with no item store and no remote providers
    /// (empty stub).
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: None,
            providers: Vec::new(),
            metadata_path: None,
            virtual_folders: None,
            media_streams: None,
            self_writes: None,
            provider_ids: None,
        }
    }

    /// Reads the external ids a search carries from `ids`. Called once by the
    /// composition root.
    #[must_use]
    pub fn with_provider_ids(mut self, ids: Arc<dyn ItemPersistenceService>) -> Self {
        self.provider_ids = Some(ids);
        self
    }

    /// Brackets each lyric file written or deleted, as `LyricManager` does
    /// (`ReportFileSystemChangeBeginning`/`Complete`). Called once by the
    /// composition root.
    #[must_use]
    pub fn with_self_writes(mut self, guard: Arc<dyn SelfWriteGuard>) -> Self {
        self.self_writes = Some(guard);
        self
    }

    /// Attaches the item store used to resolve an item's media path, enabling
    /// local sidecar reading/writing.
    #[must_use]
    pub fn with_items(mut self, items: Arc<dyn ItemRepository>) -> Self {
        self.items = Some(items);
        self
    }

    /// Registers the remote lyric providers searched/downloaded through.
    #[must_use]
    pub fn with_providers(mut self, mut providers: Vec<Arc<dyn LyricProvider>>) -> Self {
        providers.sort_by_key(|provider| provider.order());
        self.providers = providers;
        self
    }

    /// Sets the internal-metadata base (`{program-data}/metadata`) that
    /// uploaded/downloaded lyrics are always written under — Jellyfin's
    /// `Audio.GetInternalMetadataPath()` target.
    #[must_use]
    pub fn with_metadata_path(mut self, metadata_path: impl Into<DirectoryPath>) -> Self {
        self.metadata_path = Some(metadata_path.into());
        self
    }

    /// Attaches the virtual-folder seam used to read the item's library
    /// `SaveLyricsWithMedia` option.
    #[must_use]
    pub fn with_virtual_folders(mut self, folders: Arc<dyn VirtualFolderManager>) -> Self {
        self.virtual_folders = Some(folders);
        self
    }

    /// Attaches the media-stream store whose `Lyric` rows locate the lyric
    /// files read and deleted.
    #[must_use]
    pub fn with_media_streams(mut self, streams: Arc<dyn MediaStreamRepository>) -> Self {
        self.media_streams = Some(streams);
        self
    }

    /// The item row for `item_id`, or `None` when unknown / no store attached.
    async fn item(&self, item_id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
        let Some(items) = &self.items else {
            return Ok(None);
        };
        items.retrieve_item(item_id).await
    }

    /// The item's internal-metadata folder (`{metadata}/library/{id2}/{idN}`) —
    /// `BaseItem.GetInternalMetadataPath()`. `None` when no metadata base is
    /// configured.
    fn item_metadata_dir(&self, item_id: Uuid) -> Option<PathBuf> {
        let dashless = item_id.simple().to_string();
        Some(
            self.metadata_path
                .as_ref()?
                .join("library")
                .join(&dashless[..2])
                .join(&dashless),
        )
    }

    /// `LibraryOptions.SaveLyricsWithMedia` for the library that owns the
    /// item. Older collection-folder ids take precedence; adopted physical
    /// parent ids use the innermost matching location, as the shared library
    /// resolver does for metadata. Options come from the library snapshot,
    /// which every library write refreshes.
    async fn save_with_media(&self, item: &BaseItemEntity) -> bool {
        let Some(folders) = &self.virtual_folders else {
            return false;
        };
        let Ok(folders) = folders.library_folders().await else {
            return false;
        };
        ferrofin_model::entities_media::owning_library(
            &folders,
            item.top_parent_id.as_deref(),
            item.path.as_deref(),
        )
        .and_then(|f| f.library_options.as_ref())
        .is_some_and(|o| o.save_lyrics_with_media)
    }

    /// The item's save-path list ([`save_targets`]) under its library's live
    /// `SaveLyricsWithMedia`.
    async fn save_targets(
        &self,
        item_id: Uuid,
        item: &BaseItemEntity,
        media_path: &Path,
        format: &str,
    ) -> Vec<PathBuf> {
        save_targets(
            media_path,
            self.save_with_media(item).await,
            self.item_metadata_dir(item_id).as_deref(),
            format,
        )
    }

    /// The paths of the item's `Lyric` streams, in stream order —
    /// `audio.GetMediaStreams().Where(s => s.Type == MediaStreamType.Lyric)`.
    async fn lyric_files(&self, item_id: Uuid) -> Result<Vec<PathBuf>, ServiceError> {
        let Some(streams) = &self.media_streams else {
            return Ok(Vec::new());
        };
        let query = MediaStreamQuery {
            item_id,
            stream_type: Some(MediaStreamType::Lyric),
            index: None,
        };
        Ok(streams
            .get_media_streams(&query)
            .await?
            .into_iter()
            .filter_map(|stream| stream.path.filter(|p| !p.is_empty()))
            .map(PathBuf::from)
            .collect())
    }

    /// The search for `item`'s lyrics. Upstream leaves its `ProviderIds` empty,
    /// so no provider there can look a track up by its id.
    async fn request_for(
        &self,
        item_id: Uuid,
        item: &BaseItemEntity,
    ) -> Result<LyricSearchRequest, ServiceError> {
        let mut request = search_request_for(item);
        if let Some(service) = &self.provider_ids {
            let ids = service.provider_ids_for_items(&[item_id]).await?;
            request.provider_ids = ids.into_values().flatten().collect();
        }
        Ok(request)
    }

    /// The registered providers that take part: upstream loads none of a
    /// disabled plugin's.
    async fn enabled_providers(&self) -> Vec<&Arc<dyn LyricProvider>> {
        let mut enabled = Vec::with_capacity(self.providers.len());
        for provider in &self.providers {
            if provider.is_enabled().await {
                enabled.push(provider);
            }
        }
        enabled
    }

    /// The request overload of LyricManager.SearchLyricsAsync: disabled names
    /// compare without case, but provider order uses exact names and keeps
    /// intrinsic/default order when two providers have the same configured rank.
    async fn search_request(&self, request: &LyricSearchRequest) -> Vec<RemoteLyricInfoDto> {
        let mut providers: Vec<_> = self
            .enabled_providers()
            .await
            .into_iter()
            .filter(|provider| {
                !request
                    .disabled_lyric_fetchers
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(provider.name()))
            })
            .collect();
        providers.sort_by_key(|provider| {
            request
                .lyric_fetcher_order
                .iter()
                .position(|name| name == provider.name())
                .unwrap_or(usize::MAX)
        });
        if request.search_all_providers {
            return futures_util::future::join_all(
                providers
                    .iter()
                    .map(|provider| self.search_provider(provider, request)),
            )
            .await
            .into_iter()
            .flatten()
            .collect();
        }
        for provider in providers {
            let results = self.search_provider(provider, request).await;
            if !results.is_empty() {
                return results;
            }
        }
        Vec::new()
    }

    /// Routes a namespaced lyric id (`"{provider_id}_{provider_local_id}"`,
    /// `GetProviderId` namespacing) back to its owning provider and fetches
    /// the raw lyric — port of `LyricManager.InternalGetRemoteLyricsAsync`.
    /// `None` when no registered provider owns the prefix (logged, as upstream
    /// `GetProvider` does) or the provider has no such lyric.
    async fn fetch_remote(
        &self,
        lyric_id: &str,
    ) -> Result<Option<ferrofin_traits::stubs::LyricResponse>, ServiceError> {
        // `id.Split('_', 2)`: the prefix before the first underscore is the
        // provider id, the remainder is the provider-local id.
        let (namespace, local_id) = lyric_id.split_once('_').unwrap_or((lyric_id, lyric_id));
        let Some(provider) = self
            .enabled_providers()
            .await
            .into_iter()
            .find(|p| provider_id(p.name()) == namespace)
        else {
            tracing::warn!(lyric_id, "unknown lyric provider id");
            return Ok(None);
        };
        provider.get_lyrics(local_id).await
    }

    /// Runs one provider's search and maps its results into namespaced
    /// [`RemoteLyricInfoDto`]s. A provider that errors yields an empty list
    /// (logged) rather than failing the whole search, and a result whose lyric
    /// no parser accepts is skipped — port of
    /// `LyricManager.InternalSearchProviderAsync`.
    async fn search_provider(
        &self,
        provider: &Arc<dyn LyricProvider>,
        request: &LyricSearchRequest,
    ) -> Vec<RemoteLyricInfoDto> {
        let results = match provider.search(request).await {
            Ok(results) => results,
            Err(e) => {
                tracing::error!(provider = provider.name(), error = %e, "lyric search failed");
                return Vec::new();
            }
        };
        let namespace = provider_id(provider.name());
        let mut room = MAX_LYRICS_TEXT;
        results
            .into_iter()
            .filter_map(|result| {
                // Parse the raw text and stamp the provider's metadata over the
                // parsed lyric (upstream `parsedLyrics.Metadata = result.Metadata`
                // — the only place a `LyricDto` ever gets metadata).
                let mut lyrics = parse_by_format(&result.lyrics.format, &result.lyrics.text)?;
                let text = lyrics.lyrics.iter().map(|line| line.text.len()).sum();
                let Some(left) = room.checked_sub(text) else {
                    tracing::debug!(provider = provider.name(), "lyrics too long to list");
                    return None;
                };
                room = left;
                lyrics.metadata = result.metadata;
                Some(RemoteLyricInfoDto {
                    id: format!("{namespace}_{}", result.id),
                    provider_name: result.provider_name,
                    lyrics,
                })
            })
            .collect()
    }
}

/// The stable id of a provider: the MD5 of its lowercased name, hex-encoded.
/// Port of `LyricManager.GetProviderId` (`name.ToLowerInvariant().GetMD5()`,
/// `"N"` format) — [`get_md5`](ferrofin_common::extensions::get_md5) reproduces
/// the .NET UTF-16LE `GetMD5` extension byte-for-byte.
fn provider_id(name: &str) -> String {
    ferrofin_common::extensions::get_md5(&name.to_lowercase())
        .simple()
        .to_string()
}

/// The characters .NET's `string.ReplaceLineEndings` treats as line endings:
/// CR and LF (so CRLF too), NEL, FF, LS and PS.
const LINE_ENDINGS: [char; 6] = ['\r', '\n', '\u{0085}', '\u{000C}', '\u{2028}', '\u{2029}'];

/// The extension `TrySaveLyric` saves a lyric of `format` under:
/// `format.ReplaceLineEndings(string.Empty).ToLowerInvariant()`, and nothing
/// more. It does not trim and keeps any dots, so `.lrc` saves as `song..lrc`
/// there too.
fn save_extension(format: &str) -> String {
    ferrofin_util::string_extensions::lower_invariant(&format.replace(LINE_ENDINGS, ""))
}

/// `{media base name}.{ext}` — the sidecar file name Jellyfin saves and resolves
/// (`Path.GetFileNameWithoutExtension(audio.Path) + "." + format`).
fn sidecar_file_name(media_path: &Path, ext: &str) -> std::ffi::OsString {
    let mut name = media_path
        .file_stem()
        .map_or_else(std::ffi::OsString::new, std::ffi::OsStr::to_os_string);
    name.push(".");
    name.push(ext);
    name
}

/// The save-path list for a lyric of `media_path`, in `TrySaveLyric` order:
/// the media folder only when the library opts in (`SaveLyricsWithMedia`),
/// then always the item's internal metadata folder. The file name is the
/// media base name plus [`save_extension`]. A target that leaves its
/// folder is dropped (`PathHelper.IsContainedIn`, `LyricManager.cs:407,416`).
pub(crate) fn save_targets(
    media_path: &Path,
    save_with_media: bool,
    metadata_dir: Option<&Path>,
    format: &str,
) -> Vec<PathBuf> {
    let name = sidecar_file_name(media_path, &save_extension(format));
    let media_folder = media_path.parent().filter(|_| save_with_media);
    [media_folder, metadata_dir]
        .into_iter()
        .flatten()
        // An empty folder (a bare file name) has nothing to contain
        // the target; `is_contained_in` would panic on it.
        .filter(|folder| !folder.as_os_str().is_empty())
        .filter_map(|folder| {
            let target = folder.join(&name);
            let contained = ferrofin_util::path_helper::is_contained_in(
                &folder.to_string_lossy(),
                &target.to_string_lossy(),
            );
            if !contained {
                tracing::debug!(path = %target.display(), "refusing a lyric save path outside its folder");
            }
            contained.then_some(target)
        })
        .collect()
}

/// Writes `content` to the first path that accepts it and returns that path
/// — port of `TrySaveToFiles`, which returns after the first successful write
/// and only throws when every candidate failed. With no target at all,
/// `TrySaveLyric` logs an error and saves nothing (`None`), without failing.
/// Each path tried is bracketed on `self_writes`, as upstream brackets it.
pub(crate) fn try_save_to_files<'a>(
    targets: &'a [PathBuf],
    content: impl AsRef<[u8]>,
    self_writes: Option<&Arc<dyn SelfWriteGuard>>,
) -> Result<Option<&'a Path>, ServiceError> {
    let content = content.as_ref();
    if targets.is_empty() {
        tracing::error!("lyric could not be saved because the resulting paths were invalid");
        return Ok(None);
    }
    let mut last_error: Option<std::io::Error> = None;
    for target in targets {
        let _write = SelfWrite::begin(self_writes, target.to_string_lossy());
        let written = target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(target, content));
        match written {
            Ok(()) => return Ok(Some(target)),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.map_or_else(
        || ServiceError::backend("write lyrics"),
        |e| ServiceError::backend(format!("write lyrics: {e}")),
    ))
}

/// Runs the parser chain over a named lyric file — port of
/// `LyricManager.InternalParseRemoteLyricsAsync`/`GetLyricsAsync`, which walk
/// `_lyricParsers` in priority order and take the first non-null result:
/// `LrcLyricParser` (`.lrc`/`.elrc`) then `TxtLyricParser`
/// (`.lrc`/`.elrc`/`.txt`). `None` when no parser claims the extension, which is
/// what turns an upload of `x.foo` into a `400`.
fn parse_by_name(name: &str, content: &str) -> Option<LyricDto> {
    let ext = Path::new(name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "lrc" | "elrc")
        && let Some(dto) = parse_lrc(content)
    {
        return Some(dto);
    }
    if LYRIC_FORMATS.contains(&ext.as_str()) {
        return Some(parse_txt(content));
    }
    None
}

/// The parser chain for a bare format string — `new LyricFile($"lyric.{format}")`,
/// the format as given. Neither parser trims the extension it compares, so a
/// padded `"lrc "` or a `"lrc\n"` matches none (gl-1027).
///
/// One with a path separator is no format either: the lyrics are saved under
/// it, so `/../other.lrc` would be another track's file. An upload's never has
/// one; a plugin's may.
fn parse_by_format(format: &str, text: &str) -> Option<LyricDto> {
    if format.contains(std::path::is_separator) {
        return None;
    }
    parse_by_name(&format!("lyric.{format}"), text)
}

/// Builds the provider search request from the resolved item — the fields
/// `LyricManager.SearchLyricsAsync(Audio…)` copies out of the `Audio` domain
/// object (path, name, album, album artists, artists, runtime).
fn search_request_for(item: &BaseItemEntity) -> LyricSearchRequest {
    /// Splits a stored pipe-delimited multi-value column (Jellyfin joins
    /// `Artists`/`AlbumArtists` with `|`), `None` when empty.
    fn split_multi(stored: Option<&str>) -> Option<Vec<String>> {
        let values: Vec<String> = stored?
            .split('|')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        (!values.is_empty()).then_some(values)
    }

    LyricSearchRequest {
        media_path: item.path.clone().filter(|p| !p.is_empty()),
        song_name: item.name.clone(),
        album_name: item.album.clone(),
        album_artists_names: split_multi(item.album_artists.as_deref()),
        artist_names: split_multi(item.artists.as_deref()),
        duration: item.run_time_ticks,
        ..LyricSearchRequest::default()
    }
}

/// True for the item kinds Jellyfin's `GetItemById<Audio>` accepts: `Audio` and
/// its `AudioBook` subclass.
fn is_audio_kind(type_name: &str) -> bool {
    matches!(
        kind_from_type_name(type_name),
        Some(BaseItemKind::Audio | BaseItemKind::AudioBook)
    )
}

#[async_trait]
impl LyricManager for FerrofinLyricManager {
    async fn get_lyrics(&self, item_id: Uuid) -> Result<Option<LyricDto>, ServiceError> {
        // `GetLyricsAsync`: walk the item's lyric streams and return the first
        // one a parser claims.
        for file in self.lyric_files(item_id).await? {
            // `File.ReadAllTextAsync(path, Encoding.UTF8)`: BOM-aware and lossy,
            // and off the runtime workers.
            let Ok(bytes) = tokio::fs::read(&file).await else {
                continue;
            };
            let content = ferrofin_util::stream_extensions::decode_stream_text(bytes);
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            if let Some(dto) = parse_by_name(&name, &content) {
                return Ok(Some(dto));
            }
        }
        Ok(None)
    }

    async fn search_lyrics(&self, item_id: Uuid) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
        let Some(item) = self.item(item_id).await? else {
            return Ok(Vec::new());
        };
        // The Audio overload used by LyricsController intentionally leaves
        // disabled/order switches at their defaults for a manual search.
        let request = self.request_for(item_id, &item).await?;
        Ok(self.search_request(&request).await)
    }

    async fn search_lyrics_automatically(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
        let Some(item) = self.item(item_id).await? else {
            return Ok(Vec::new());
        };
        let mut request = self.request_for(item_id, &item).await?;
        request.is_automated = true;
        if let Some(folders) = &self.virtual_folders {
            let folders = folders.library_folders().await?;
            if let Some(options) = ferrofin_model::entities_media::owning_library(
                &folders,
                item.top_parent_id.as_deref(),
                item.path.as_deref(),
            )
            .and_then(|folder| folder.library_options.as_ref())
            {
                request
                    .disabled_lyric_fetchers
                    .clone_from(&options.disabled_lyric_fetchers);
                request
                    .lyric_fetcher_order
                    .clone_from(&options.lyric_fetcher_order);
            }
        }
        Ok(self.search_request(&request).await)
    }

    async fn download_lyrics(
        &self,
        item_id: Uuid,
        lyric_id: &str,
    ) -> Result<Option<LyricDto>, ServiceError> {
        let item = self
            .item(item_id)
            .await?
            .ok_or_else(|| ServiceError::not_found("item has no media path for lyrics"))?;
        let Some(path) = item
            .path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(Path::new)
        else {
            return Err(ServiceError::not_found("item has no media path for lyrics"));
        };

        // `DownloadLyricsAsync`: fetch, parse, and only then save. An unknown
        // provider prefix or a provider miss is a plain `null` → 404.
        let Some(response) = self.fetch_remote(lyric_id).await? else {
            tracing::debug!(lyric_id, "unable to download lyrics");
            return Ok(None);
        };
        let Some(dto) = parse_by_format(&response.format, &response.text) else {
            return Ok(None);
        };

        let targets = self
            .save_targets(item_id, &item, path, &response.format)
            .await;
        if let Some(saved) = try_save_to_files(&targets, &response.text, self.self_writes.as_ref())?
        {
            tracing::info!(path = %saved.display(), "saved lyrics");
        }
        Ok(Some(dto))
    }

    async fn get_remote_lyrics(&self, lyric_id: &str) -> Result<Option<LyricDto>, ServiceError> {
        // `LyricManager.GetRemoteLyricsAsync`: fetch + parse only — no item,
        // no sidecar. An unknown provider id or a provider miss is `None`.
        let Some(response) = self.fetch_remote(lyric_id).await? else {
            return Ok(None);
        };
        Ok(parse_by_format(&response.format, &response.text))
    }

    async fn save_lyric(
        &self,
        item_id: Uuid,
        format: &str,
        lyrics: &[u8],
    ) -> Result<Option<LyricDto>, ServiceError> {
        let item = self
            .item(item_id)
            .await?
            .ok_or_else(|| ServiceError::not_found("item has no media path for lyrics"))?;
        let Some(path) = item
            .path
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(Path::new)
        else {
            return Err(ServiceError::not_found("item has no media path for lyrics"));
        };
        // `SaveLyricAsync` parses FIRST and returns null — the controller's
        // `400` — when no parser claims the format. Nothing is written then.
        // `InternalParseRemoteLyricsAsync` reads it with a `StreamReader`;
        // `TrySaveLyric` copies the original bytes.
        let text = ferrofin_util::stream_extensions::decode_stream_text(lyrics.to_vec());
        let Some(dto) = parse_by_format(format, &text) else {
            return Ok(None);
        };
        let targets = self.save_targets(item_id, &item, path, format).await;
        if let Some(saved) = try_save_to_files(&targets, lyrics, self.self_writes.as_ref())? {
            tracing::info!(path = %saved.display(), "saved lyrics");
        }
        Ok(Some(dto))
    }

    async fn delete_lyrics(&self, item_id: Uuid) -> Result<(), ServiceError> {
        // `DeleteLyricsAsync` deletes each lyric stream's file with no
        // `catch`: a failed unlink is an error, never a silent `204`.
        for file in self.lyric_files(item_id).await? {
            let _write = SelfWrite::begin(self.self_writes.as_ref(), file.to_string_lossy());
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(ServiceError::backend(format!("delete lyrics: {e}"))),
            }
        }
        Ok(())
    }

    async fn get_supported_providers(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<LyricProviderInfo>, ServiceError> {
        // Only audio items have lyric providers (upstream `item is not Audio`).
        let is_audio = self
            .item(item_id)
            .await?
            .is_some_and(|i| is_audio_kind(&i.type_));
        if !is_audio {
            return Ok(Vec::new());
        }
        Ok(self
            .enabled_providers()
            .await
            .into_iter()
            .map(|p| LyricProviderInfo {
                name: p.name().to_owned(),
                id: provider_id(p.name()),
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Parsers
// ---------------------------------------------------------------------------

/// Splits on `\r\n` | `\r` | `\n` keeping every element, including the trailing
/// empty one a file ending in a newline produces — .NET
/// `Split(_lineBreakCharacters, StringSplitOptions.None)`. `str::lines()` is
/// **not** equivalent: it swallows that trailing element.
fn split_lines(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0usize, 0usize);
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                out.push(&content[start..i]);
                i += usize::from(bytes.get(i + 1) == Some(&b'\n')) + 1;
                start = i;
            }
            b'\n' => {
                out.push(&content[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    out.push(&content[start..]);
    out
}

/// Parses an LRC time-tag body (`mm:ss.ff` / `mm:ss.fff`) into milliseconds.
///
/// The grammar is exactly the one the `LrcParser` library accepts and no wider:
/// one or more minute digits, **exactly two** second digits, and a two- or
/// three-digit fraction (centiseconds / milliseconds). `[00:12]`, `[00:5.00]`,
/// `[00:12.3]` and `[00:12.1234]` are all rejected by Jellyfin (measured), and a
/// rejected tag stays in the lyric text verbatim rather than becoming a line.
fn parse_time_tag(inner: &str) -> Option<i64> {
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }
    let (min_s, rest) = inner.split_once(':')?;
    let (sec_s, fraction) = rest.split_once('.')?;
    if !digits(min_s) || sec_s.len() != 2 || !digits(sec_s) {
        return None;
    }
    if !matches!(fraction.len(), 2 | 3) || !digits(fraction) {
        return None;
    }
    let minutes: i64 = min_s.parse().ok()?;
    let seconds: i64 = sec_s.parse().ok()?;
    let parsed: i64 = fraction.parse().ok()?;
    // Two digits are centiseconds, three are milliseconds.
    let millis = if fraction.len() == 2 {
        parsed * 10
    } else {
        parsed
    };
    minutes
        .checked_mul(60)?
        .checked_add(seconds)?
        .checked_mul(1000)?
        .checked_add(millis)
}

/// One time tag matched inside a source line: its byte range and its value in
/// milliseconds.
struct TimeTag {
    /// Byte offset of the opening delimiter.
    start: usize,
    /// Byte offset one past the closing delimiter.
    end: usize,
    /// The tag's value in milliseconds.
    ms: i64,
}

/// Finds every valid time tag delimited by `open`/`close`, in source order.
///
/// Equivalent to the `LrcParser` library's `TimeTagUtils` regexes
/// (`\[(\d{1,}):(\d{2})\.(\d{2,3})\]` and its `<>` twin): a delimited run that
/// is not a valid time tag is left in the surrounding text verbatim, which is
/// why Jellyfin keeps `[ti:T]` and `<00:08>` inside the lyric (measured). A tag
/// holds no delimiter, so only the last `[` before a `]` can open one:
/// `[abc[00:05.00]` yields the inner timestamp, as the regex engine does, and
/// each part of the line is read once however many `[` it has.
fn find_time_tags(line: &str, open: char, close: char) -> Vec<TimeTag> {
    let mut out = Vec::new();
    let mut base = 0usize;
    while let Some(rel) = line[base..].find(close) {
        let inner_to = base + rel;
        let end = inner_to + close.len_utf8();
        if let Some(rel) = line[base..inner_to].rfind(open) {
            let start = base + rel;
            if let Some(ms) = parse_time_tag(&line[start + open.len_utf8()..inner_to]) {
                out.push(TimeTag { start, end, ms });
            }
        }
        base = end;
    }
    out
}

/// Splits an LRC line into its `[mm:ss.xx]` line time tags and the remaining
/// text. Port of `LrcStartTimeUtils.SplitLyricAndTimeTag`: **every** line time
/// tag is collected wherever it occurs, all of them are removed from the text,
/// and what is left is `.Trim()`ed.
fn split_lyric_and_time_tag(line: &str) -> (Vec<i64>, String) {
    if line.trim().is_empty() {
        return (Vec::new(), String::new());
    }
    let tags = find_time_tags(line, '[', ']');
    let mut text = String::new();
    let mut prev = 0usize;
    for tag in &tags {
        text.push_str(&line[prev..tag.start]);
        prev = tag.end;
    }
    text.push_str(&line[prev..]);
    (tags.iter().map(|t| t.ms).collect(), text.trim().to_owned())
}

/// `LrcParser.Model.TextIndex`: a UTF-16 index into the rendered line plus the
/// `IndexState` saying whether the tag sits *before* that character (`Start`)
/// or *after* it (`End`).
#[derive(Clone, Copy, PartialEq, Eq)]
struct TextIndex {
    /// The UTF-16 index. `-1` is reachable — `lyricText.Length - 1` on an empty
    /// builder — and resolves to position 0.
    index: i32,
    /// True for `IndexState.End`.
    end_state: bool,
}

impl TextIndex {
    /// The character position `LrcLyricParser` slices at:
    /// `State == IndexState.End ? Index + 1 : Index`.
    fn position(self) -> i32 {
        if self.end_state {
            self.index.saturating_add(1)
        } else {
            self.index
        }
    }
}

/// The rendered text of one LRC line plus its ordered word time tags.
struct TimedText {
    /// The lyric text with every word time tag removed.
    text: String,
    /// `(index, milliseconds)` in `SortedDictionary` order — which is also
    /// insertion order here, because both the `Start` indices and the trailing
    /// `End` index only ever move forward.
    tags: Vec<(TextIndex, i64)>,
}

/// `SortedDictionary.TryAdd`: the FIRST value written at a key wins.
///
/// It matters — a line ending in a whitespace-only segment inserts the same
/// `(len - 1, End)` key twice (once from the blank-segment branch, once from
/// the no-remaining-text branch) and Jellyfin keeps the earlier time. The keys
/// only move forward, so a key that is there already is the last one.
fn try_add_tag(tags: &mut Vec<(TextIndex, i64)>, index: TextIndex, ms: i64) {
    if tags.last().is_none_or(|(k, _)| *k != index) {
        tags.push((index, ms));
    }
}

/// Parses one LRC line's text for enhanced-LRC `<mm:ss.xx>` word time tags.
/// Faithful port of `LrcParser`'s `LrcTimedTextUtils.TimedTextToObject`
/// (v2025.0623.0, the build Jellyfin 10.11.8 ships as `LrcParser.dll`).
///
/// The detail that is easy to miss, and that a corpus of lines all starting
/// with a word tag cannot expose: `lastTimeTag` is seeded with the **line's own
/// start time**, so a line carrying text before its first word tag records a
/// tag at index 0 holding that line start — `[00:01.00]hello <00:02.00>there`
/// has cues for *both* "hello" and "there", not just "there".
///
/// Whitespace: each segment is `Trim()`ed, a single space is inserted when the
/// previous segment ended with whitespace or the next one starts with it, and
/// whitespace *inside* a segment survives verbatim.
fn timed_text_to_object(timed_text: &str, line_start_ms: i64) -> TimedText {
    if timed_text.trim().is_empty() {
        return TimedText {
            text: String::new(),
            tags: Vec::new(),
        };
    }
    let matches = find_time_tags(timed_text, '<', '>');
    if matches.is_empty() {
        // No word time tags: the line is returned exactly as it came in.
        return TimedText {
            text: timed_text.to_owned(),
            tags: Vec::new(),
        };
    }

    let mut text = String::new();
    // The C# tracks `lyricText.Length`, i.e. UTF-16 code units.
    let mut len16: i32 = 0;
    let mut tags: Vec<(TextIndex, i64)> = Vec::new();
    let mut last_ms = line_start_ms;
    let mut segment_start = 0usize;
    let mut insert_space = false;
    let mut last_tag_was_start = false;

    for m in &matches {
        let segment = &timed_text[segment_start..m.start];
        segment_start = m.end;

        if segment.trim().is_empty() {
            if last_tag_was_start {
                // The previous tag opened a run that this tag closes.
                try_add_tag(
                    &mut tags,
                    TextIndex {
                        index: len16 - 1,
                        end_state: true,
                    },
                    last_ms,
                );
                last_tag_was_start = false;
            }
            last_ms = m.ms;
            if !segment.is_empty() {
                insert_space = true;
            }
            continue;
        }

        if (segment.starts_with(char::is_whitespace) || insert_space) && len16 > 0 {
            text.push(' ');
            len16 += 1;
        }
        try_add_tag(
            &mut tags,
            TextIndex {
                index: len16,
                end_state: false,
            },
            last_ms,
        );
        last_tag_was_start = true;
        let core = segment.trim();
        text.push_str(core);
        len16 = len16.saturating_add(to_i32(core.encode_utf16().count()));
        last_ms = m.ms;
        insert_space = segment.ends_with(char::is_whitespace);
    }

    let remaining = &timed_text[segment_start..];
    if remaining.trim().is_empty() {
        try_add_tag(
            &mut tags,
            TextIndex {
                index: len16 - 1,
                end_state: true,
            },
            last_ms,
        );
    } else {
        if (remaining.starts_with(char::is_whitespace) || insert_space) && len16 > 0 {
            text.push(' ');
            len16 += 1;
        }
        try_add_tag(
            &mut tags,
            TextIndex {
                index: len16,
                end_state: false,
            },
            last_ms,
        );
        text.push_str(remaining.trim());
    }

    TimedText { text, tags }
}

/// True when the UTF-16 slice `[a, b)` trims to nothing (C#
/// `currentSlice.Trim().Length == 0`). Positions are clamped, because a tag at
/// `TextIndex(-1, End)` resolves to 0 and the final slice runs to the end.
fn slice_is_blank(units: &[u16], a: i32, b: i32) -> bool {
    let clamp = |v: i32| usize::try_from(v).unwrap_or(0).min(units.len());
    let (a, b) = (clamp(a), clamp(b));
    a >= b || String::from_utf16_lossy(&units[a..b]).trim().is_empty()
}

/// A character index narrowed to the `i32` the DTO carries; saturates rather
/// than wrapping (a lyric line long enough to overflow cannot occur).
fn to_i32(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// One decoded LRC line — `LrcParser.Model.Lyric` after
/// `LrcParser.PostProcess` has expanded a multi-start line into one entry per
/// start time.
struct LrcLine {
    /// The rendered lyric text.
    text: String,
    /// This entry's start time, in milliseconds.
    start_ms: i64,
    /// The line's word time tags (empty unless it had exactly one start time).
    tags: Vec<(TextIndex, i64)>,
}

/// The most text the lines of one LRC document, or of all the lyrics one source
/// finds in a search, may have between them: 30 MB, as much as an upload may be.
/// A line counts once for every start time it has. Without a limit 2 MB of
/// lyrics can stand for 100 GB.
const MAX_LYRICS_TEXT: usize = 30_000_000;

/// Parses an LRC/ELRC document into a [`LyricDto`]. Port of
/// `LrcLyricParser.ParseLyrics` over the `LrcParser` library's decoder.
///
/// `Metadata` is **never** populated — upstream returns
/// `new LyricDto { Lyrics = lyricList }` and leaves `Metadata` at its empty
/// default even for a file carrying `[ar:]`/`[ti:]`/`[al:]` tags (those lines
/// carry no line time tag, so `StartTimes` is empty and they produce no lyric
/// at all). Returns `None` when no timestamped line was produced
/// (`sortedLyricData.Count == 0`), which is what makes an untimed `.lrc` fall
/// through to [`parse_txt`], and so does one of more than [`MAX_LYRICS_TEXT`].
fn parse_lrc(content: &str) -> Option<LyricDto> {
    let mut lines: Vec<LrcLine> = Vec::new();
    let mut text_len = 0usize;
    for raw in split_lines(content) {
        // `LyricParser.Decode` drops whitespace-only lines before parsing.
        if raw.trim().is_empty() {
            continue;
        }
        let (start_times, raw_lyric) = split_lyric_and_time_tag(raw);
        // `LrcLyricParser.Decode`: with no start time, or with more than one,
        // the word time tags cannot be attributed to a start time, so the
        // library deliberately returns the line as-is and parses none of them
        // — `[00:01.00][00:05.00]a <00:10.00>b` keeps `<00:10.00>` in the text.
        let decoded = if start_times.len() == 1 {
            timed_text_to_object(&raw_lyric, start_times[0])
        } else {
            TimedText {
                text: raw_lyric,
                tags: Vec::new(),
            }
        };
        text_len = text_len.saturating_add(decoded.text.len().saturating_mul(start_times.len()));
        if text_len > MAX_LYRICS_TEXT {
            return None;
        }
        for start_ms in start_times {
            lines.push(LrcLine {
                text: decoded.text.clone(),
                start_ms,
                tags: decoded.tags.clone(),
            });
        }
    }
    if lines.is_empty() {
        return None;
    }

    // `OrderBy(x => x.StartTime)` — .NET's stable sort, as is `sort_by_key`.
    lines.sort_by_key(|l| l.start_ms);

    let mut out = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let units: Vec<u16> = line.text.encode_utf16().collect();
        let mut cues = Vec::new();
        if let Some((last, pairs)) = line.tags.split_last() {
            for (cur, next) in pairs.iter().zip(line.tags.iter().skip(1)) {
                let (a, b) = (cur.0.position(), next.0.position());
                if slice_is_blank(&units, a, b) {
                    continue;
                }
                cues.push(LyricLineCue {
                    position: a,
                    end_position: b,
                    start: cur.1.saturating_mul(TICKS_PER_MS),
                    end: Some(next.1.saturating_mul(TICKS_PER_MS)),
                });
            }
            // The last tag runs to the end of the line; its `end` is the next
            // SORTED line's start, or absent on the final line.
            let a = last.0.position();
            let end_of_text = to_i32(units.len());
            if !slice_is_blank(&units, a, end_of_text) {
                cues.push(LyricLineCue {
                    position: a,
                    end_position: end_of_text,
                    start: last.1.saturating_mul(TICKS_PER_MS),
                    end: lines
                        .get(i + 1)
                        .map(|n| n.start_ms.saturating_mul(TICKS_PER_MS)),
                });
            }
        }
        out.push(LyricLine {
            text: line.text.clone(),
            start: Some(line.start_ms.saturating_mul(TICKS_PER_MS)),
            cues: Some(cues),
        });
    }

    Some(LyricDto {
        metadata: LyricMetadata::default(),
        lyrics: out,
    })
}

/// Parses a plain-text lyric file. Port of `TxtLyricParser.ParseLyrics`: every
/// split element becomes a line (blank lines **kept**, including the trailing
/// one), each `.Trim()`ed, with no start and no cues, and an empty `Metadata`.
fn parse_txt(content: &str) -> LyricDto {
    LyricDto {
        metadata: LyricMetadata::default(),
        lyrics: split_lines(content)
            .into_iter()
            .map(|line| LyricLine {
                text: line.trim().to_owned(),
                start: None,
                cues: None,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use ferrofin_db::Database;
    use ferrofin_db::sql;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::CollectionTypeOptions;
    use ferrofin_model::entities_media::VirtualFolderInfo;
    use ferrofin_model::lyrics::{LyricLineCue, LyricMetadata, LyricSearchRequest};
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::library::VirtualFolderManager;
    use ferrofin_traits::stubs::{LyricManager, LyricProvider, LyricResponse, RemoteLyricInfo};
    use uuid::Uuid;

    use super::{
        FerrofinLyricManager, parse_by_name, parse_lrc, parse_txt, provider_id, save_targets,
        split_lines,
    };
    use crate::test_support;

    /// Jellyfin's own enhanced-LRC oracle
    /// (`tests/Jellyfin.Providers.Tests/Test Data/Lyrics/Fleetwood Mac - Rumors.elrc`),
    /// asserted against below exactly as `LrcLyricParserTests.ParseElrcCues` does.
    const RUMORS_ELRC: &str = include_str!("data/fleetwood-mac-rumors.elrc");

    /// A scripted in-memory [`LyricProvider`]: records the search request it
    /// received and replays canned search/fetch results.
    struct FakeLyricProvider {
        name: &'static str,
        order: i32,
        enabled: bool,
        search_barrier: Option<Arc<tokio::sync::Barrier>>,
        search_results: Vec<RemoteLyricInfo>,
        fetch_response: Option<LyricResponse>,
        fail_search: bool,
        last_request: Mutex<Option<LyricSearchRequest>>,
        last_fetch_id: Mutex<Option<String>>,
    }

    impl FakeLyricProvider {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                order: 0,
                enabled: true,
                search_barrier: None,
                search_results: Vec::new(),
                fetch_response: None,
                fail_search: false,
                last_request: Mutex::new(None),
                last_fetch_id: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl LyricProvider for FakeLyricProvider {
        fn name(&self) -> &'static str {
            self.name
        }

        fn order(&self) -> i32 {
            self.order
        }

        async fn is_enabled(&self) -> bool {
            self.enabled
        }

        async fn search(
            &self,
            request: &LyricSearchRequest,
        ) -> Result<Vec<RemoteLyricInfo>, ServiceError> {
            *self.last_request.lock().expect("lock") = Some(request.clone());
            if let Some(barrier) = &self.search_barrier {
                barrier.wait().await;
            }
            if self.fail_search {
                return Err(ServiceError::backend("provider down"));
            }
            Ok(self.search_results.clone())
        }

        async fn get_lyrics(
            &self,
            provider_local_id: &str,
        ) -> Result<Option<LyricResponse>, ServiceError> {
            *self.last_fetch_id.lock().expect("lock") = Some(provider_local_id.to_owned());
            Ok(self.fetch_response.clone())
        }
    }

    /// A virtual-folder seam that reports one library over `root` with
    /// `SaveLyricsWithMedia` set as given — the only option the lyric manager
    /// reads. Every mutation is unreachable here.
    struct FakeFolders {
        root: String,
        save_with_media: bool,
    }

    #[async_trait]
    impl VirtualFolderManager for FakeFolders {
        async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
            Ok(vec![VirtualFolderInfo {
                name: Some("Music".to_owned()),
                locations: vec![self.root.clone()],
                library_options: Some(LibraryOptions {
                    save_lyrics_with_media: self.save_with_media,
                    ..LibraryOptions::default()
                }),
                ..VirtualFolderInfo::default()
            }])
        }

        async fn add_virtual_folder(
            &self,
            _name: &str,
            _collection_type: Option<CollectionTypeOptions>,
            _options: &LibraryOptions,
        ) -> Result<Option<uuid::Uuid>, ServiceError> {
            unreachable!()
        }

        async fn remove_virtual_folder(&self, _name: &str) -> Result<(), ServiceError> {
            unreachable!()
        }

        async fn rename_virtual_folder(&self, _n: &str, _new: &str) -> Result<(), ServiceError> {
            unreachable!()
        }

        async fn add_media_path(
            &self,
            _name: &str,
            _info: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unreachable!()
        }

        async fn update_media_path(
            &self,
            _name: &str,
            _info: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unreachable!()
        }

        async fn remove_media_path(&self, _name: &str, _path: &str) -> Result<(), ServiceError> {
            unreachable!()
        }

        async fn update_library_options(
            &self,
            _name: &str,
            _options: &LibraryOptions,
        ) -> Result<(), ServiceError> {
            unreachable!()
        }
    }

    /// A synced provider-local search candidate named `id`.
    fn synced_result(id: &str, text: &str) -> RemoteLyricInfo {
        RemoteLyricInfo {
            id: id.to_owned(),
            provider_name: "Fake".to_owned(),
            metadata: LyricMetadata {
                artist: Some("Borislav Slavov".to_owned()),
                title: Some("I Want to Live".to_owned()),
                is_synced: Some(true),
                ..LyricMetadata::default()
            },
            lyrics: LyricResponse {
                format: "lrc".to_owned(),
                text: text.to_owned(),
            },
        }
    }

    /// Seeds an `Audio` row with the search-relevant columns and a media path.
    async fn seed_audio(db: &Database, path: &str) -> Uuid {
        let id = Uuid::new_v4();
        test_support::seed_named_item(db, id, BaseItemKind::Audio, "I Want to Live").await;
        sql::query(
            r#"UPDATE "BaseItems"
               SET "Path" = ?2, "Album" = ?3, "Artists" = ?4,
                   "AlbumArtists" = ?5, "RunTimeTicks" = ?6
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .bind(path)
        .bind("Baldur's Gate 3")
        .bind("Borislav Slavov|Extra Artist")
        .bind("Borislav Slavov")
        .bind(233 * 10_000_000_i64)
        .execute(db.writer())
        .await
        .expect("update audio row");
        id
    }

    /// A manager over a fresh in-memory item store plus the given providers.
    fn manager_over(db: &Database, providers: Vec<Arc<dyn LyricProvider>>) -> FerrofinLyricManager {
        use crate::item_repository::FerrofinItemRepository;
        use crate::item_type_lookup::ItemTypeLookup;
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinLyricManager::new()
            .with_items(Arc::new(FerrofinItemRepository::new(db.clone(), lookup)))
            .with_provider_ids(Arc::new(
                crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
            ))
            .with_providers(providers)
            .with_media_streams(Arc::new(
                crate::media_stream_repository::FerrofinMediaStreamRepository::new(db.clone()),
            ))
    }

    /// What the refresh after a save or delete leaves behind: the item's
    /// stream rows become one `Lyric` stream per path (none for `[]`).
    async fn record_lyric_streams(db: &Database, item_id: Uuid, paths: &[&std::path::Path]) {
        use ferrofin_db::entities::base_items::MediaStreamInfoEntity;
        use ferrofin_traits::persistence::MediaStreamRepository;
        let rows: Vec<_> = paths
            .iter()
            .zip(0..)
            .map(|(path, index)| MediaStreamInfoEntity {
                item_id: item_id.to_string(),
                stream_index: index,
                stream_type: crate::db_error::media_stream_type_disc(
                    ferrofin_model::entities::MediaStreamType::Lyric,
                ),
                path: Some(path.to_string_lossy().into_owned()),
                ..MediaStreamInfoEntity::default()
            })
            .collect();
        crate::media_stream_repository::FerrofinMediaStreamRepository::new(db.clone())
            .save_media_streams(item_id, &rows)
            .await
            .expect("save lyric streams");
    }

    /// `{metadata}/library/{id2}/{idN}/{stem}.{ext}` — where a saved lyric lands.
    fn metadata_sidecar(meta: &std::path::Path, id: Uuid, stem: &str, ext: &str) -> PathBuf {
        let dashless = id.simple().to_string();
        meta.join("library")
            .join(&dashless[..2])
            .join(&dashless)
            .join(format!("{stem}.{ext}"))
    }

    #[tokio::test]
    async fn search_builds_request_and_namespaces_results() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;

        let mut fake = FakeLyricProvider::new("Fake");
        fake.search_results = vec![synced_result("42_synced", "[00:01.00]Hello")];
        let fake = Arc::new(fake);
        let mgr = manager_over(&db, vec![Arc::clone(&fake) as Arc<dyn LyricProvider>]);

        let results = mgr.search_lyrics(item_id).await.expect("search");
        assert_eq!(results.len(), 1);
        // The id is namespaced with the md5 provider id.
        assert_eq!(results[0].id, format!("{}_42_synced", provider_id("Fake")));
        assert_eq!(results[0].provider_name, "Fake");
        // The lyric text is parsed and the provider metadata stamped over it.
        assert_eq!(results[0].lyrics.lyrics[0].text, "Hello");
        assert_eq!(results[0].lyrics.lyrics[0].start, Some(1_000 * 10_000));
        assert_eq!(
            results[0].lyrics.metadata.artist.as_deref(),
            Some("Borislav Slavov")
        );

        // The provider saw the item-derived request.
        let seen = fake
            .last_request
            .lock()
            .expect("lock")
            .clone()
            .expect("request");
        assert_eq!(seen.song_name.as_deref(), Some("I Want to Live"));
        assert_eq!(seen.album_name.as_deref(), Some("Baldur's Gate 3"));
        assert_eq!(
            seen.artist_names.as_deref(),
            Some(&["Borislav Slavov".to_owned(), "Extra Artist".to_owned()][..])
        );
        assert_eq!(
            seen.album_artists_names.as_deref(),
            Some(&["Borislav Slavov".to_owned()][..])
        );
        assert_eq!(seen.duration, Some(233 * 10_000_000));
        assert_eq!(seen.media_path.as_deref(), Some(&*media.to_string_lossy()));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // Several saved policies on one live manager.
    async fn automated_lyrics_use_live_library_provider_selection_and_exact_order() {
        let db = test_support::test_db().await;
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("music");
        let inner = outer.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let item_id = seed_audio(&db, &inner.join("song.flac").to_string_lossy()).await;
        let mut audio = test_support::fetch_item(&db, item_id).await;
        audio.top_parent_id = Some(guid_to_db(Uuid::new_v4()));
        test_support::save_item(&db, &audio).await;
        let folders = Arc::new(crate::FerrofinVirtualFolderManager::new(
            tmp.path().join("views"),
        ));
        folders
            .add_virtual_folder(
                "A outer",
                Some(CollectionTypeOptions::music),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: outer.to_string_lossy().into_owned(),
                    }],
                    disabled_lyric_fetchers: vec!["First".to_owned(), "Second".to_owned()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mut options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: inner.to_string_lossy().into_owned(),
            }],
            disabled_lyric_fetchers: vec!["fIrSt".to_owned()],
            lyric_fetcher_order: vec!["Second".to_owned(), "First".to_owned()],
            ..Default::default()
        };
        folders
            .add_virtual_folder("Z inner", Some(CollectionTypeOptions::music), &options)
            .await
            .unwrap();
        let mut first = FakeLyricProvider::new("First");
        first.search_results = vec![synced_result("1", "[00:01.00]First")];
        let first = Arc::new(first);
        let mut second = FakeLyricProvider::new("Second");
        second.search_results = vec![synced_result("2", "[00:01.00]Second")];
        let second = Arc::new(second);
        let mgr = manager_over(&db, vec![first.clone(), second.clone()])
            .with_virtual_folders(folders.clone());
        test_support::seed_provider_id(&db, item_id, "MusicBrainzTrack", "mbid").await;
        let expected = |name: &str| provider_id(name);
        let automated = mgr.search_lyrics_automatically(item_id).await.unwrap();
        assert!(automated[0].id.starts_with(&expected("Second")));
        assert!(
            first.last_request.lock().unwrap().is_none(),
            "disabled provider ran"
        );
        let request = second.last_request.lock().unwrap().clone().unwrap();
        assert!(request.is_automated);
        assert_eq!(request.provider_ids["MusicBrainzTrack"], "mbid");
        assert_eq!(
            request.disabled_lyric_fetchers,
            options.disabled_lyric_fetchers
        );
        assert_eq!(request.lyric_fetcher_order, options.lyric_fetcher_order);
        let manual = mgr.search_lyrics(item_id).await.unwrap();
        assert!(
            manual[0].id.starts_with(&expected("First")),
            "manual search retains the Audio-overload defaults"
        );
        let request = first.last_request.lock().unwrap().clone().unwrap();
        assert!(!request.is_automated);
        assert!(
            request.disabled_lyric_fetchers.is_empty(),
            "{:?}",
            request.disabled_lyric_fetchers
        );
        assert!(
            request.lyric_fetcher_order.is_empty(),
            "{:?}",
            request.lyric_fetcher_order
        );
        options.disabled_lyric_fetchers.clear();
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        assert!(
            mgr.search_lyrics_automatically(item_id).await.unwrap()[0]
                .id
                .starts_with(&expected("Second"))
        );
        options.lyric_fetcher_order = vec!["second".to_owned()];
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        assert!(
            mgr.search_lyrics_automatically(item_id).await.unwrap()[0]
                .id
                .starts_with(&expected("First")),
            "wrong case is unranked; registration order remains stable"
        );
        options.lyric_fetcher_order = vec!["Second".to_owned()];
        options.disabled_lyric_fetchers = vec!["sEcOnD".to_owned()];
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        assert!(
            mgr.search_lyrics_automatically(item_id).await.unwrap()[0]
                .id
                .starts_with(&expected("First"))
        );
        options.disabled_lyric_fetchers.push("FIRST".to_owned());
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        *first.last_request.lock().unwrap() = None;
        *second.last_request.lock().unwrap() = None;
        let lyrics = mgr.search_lyrics_automatically(item_id).await.unwrap();
        assert!(lyrics.is_empty(), "{lyrics:?}");
        assert!(first.last_request.lock().unwrap().is_none());
        assert!(second.last_request.lock().unwrap().is_none());
    }

    /// Upstream never loads a disabled plugin's `ILyricProvider`: it is not
    /// searched, and an id it gave out before is a miss.
    #[tokio::test]
    async fn a_disabled_provider_is_neither_searched_nor_downloaded_from() {
        let mut off = FakeLyricProvider::new("Off");
        off.enabled = false;
        off.search_results = vec![synced_result("1", "Off")];
        off.fetch_response = Some(LyricResponse {
            format: "txt".to_owned(),
            text: "la".to_owned(),
        });
        let mut on = FakeLyricProvider::new("On");
        on.search_results = vec![synced_result("2", "On")];
        let off = Arc::new(off);
        let manager = FerrofinLyricManager::new().with_providers(vec![
            Arc::clone(&off) as Arc<dyn LyricProvider>,
            Arc::new(on),
        ]);
        let found = manager
            .search_request(&LyricSearchRequest {
                search_all_providers: true,
                ..Default::default()
            })
            .await;
        assert_eq!(found.len(), 1);
        assert!(found[0].id.starts_with(&provider_id("On")));
        assert!(off.last_request.lock().unwrap().is_none());

        let id = format!("{}_1", provider_id("Off"));
        assert!(manager.get_remote_lyrics(&id).await.unwrap().is_none());
        assert!(off.last_fetch_id.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn lyric_intrinsic_order_is_stable_and_exact_request_order_overrides_it() {
        let mut late = FakeLyricProvider::new("Late");
        late.order = 3;
        late.search_results = vec![synced_result("1", "Late")];
        let mut early = FakeLyricProvider::new("Early");
        early.order = -2;
        early.search_results = vec![synced_result("2", "Early")];
        let mut tie = FakeLyricProvider::new("Tie");
        tie.order = -2;
        tie.search_results = vec![synced_result("3", "Tie")];
        let manager = FerrofinLyricManager::new().with_providers(vec![
            Arc::new(late),
            Arc::new(early),
            Arc::new(tie),
        ]);
        let mut request = LyricSearchRequest {
            search_all_providers: true,
            ..Default::default()
        };
        let ids = |rows: Vec<ferrofin_model::lyrics::RemoteLyricInfoDto>| {
            rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
        };
        let default = ids(manager.search_request(&request).await);
        assert!(default[0].starts_with(&provider_id("Early")));
        assert!(
            default[1].starts_with(&provider_id("Tie")),
            "equal intrinsic order retains registration order"
        );
        assert!(default[2].starts_with(&provider_id("Late")));
        request.lyric_fetcher_order = vec!["Late".to_owned()];
        let overridden = ids(manager.search_request(&request).await);
        assert!(overridden[0].starts_with(&provider_id("Late")));
        request.lyric_fetcher_order = vec!["late".to_owned()];
        assert_eq!(
            ids(manager.search_request(&request).await),
            default,
            "configured names are case-sensitive"
        );
    }

    #[tokio::test]
    async fn lyric_search_all_starts_providers_concurrently_and_returns_configured_order() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut first = FakeLyricProvider::new("First");
        first.search_results = vec![synced_result("1", "First")];
        first.search_barrier = Some(Arc::clone(&barrier));
        let mut second = FakeLyricProvider::new("Second");
        second.search_results = vec![synced_result("2", "Second")];
        second.search_barrier = Some(barrier);
        let manager =
            FerrofinLyricManager::new().with_providers(vec![Arc::new(first), Arc::new(second)]);
        let request = LyricSearchRequest {
            search_all_providers: true,
            lyric_fetcher_order: vec!["Second".to_owned()],
            ..Default::default()
        };
        let results = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            manager.search_request(&request),
        )
        .await
        .expect("all providers must reach the barrier concurrently");
        assert!(results[0].id.starts_with(&provider_id("Second")));
        assert!(results[1].id.starts_with(&provider_id("First")));
    }

    #[tokio::test]
    async fn lyric_request_search_all_keeps_configured_provider_order() {
        let mut first = FakeLyricProvider::new("First");
        first.search_results = vec![synced_result("1", "[00:01.00]First")];
        let mut second = FakeLyricProvider::new("Second");
        second.search_results = vec![synced_result("2", "[00:01.00]Second")];
        let mgr =
            FerrofinLyricManager::new().with_providers(vec![Arc::new(first), Arc::new(second)]);
        let request = LyricSearchRequest {
            search_all_providers: true,
            lyric_fetcher_order: vec!["Second".to_owned()],
            ..Default::default()
        };
        let results = mgr.search_request(&request).await;
        assert_eq!(results.len(), 2);
        assert!(results[0].id.starts_with(&provider_id("Second")));
        assert!(results[1].id.starts_with(&provider_id("First")));
    }

    #[tokio::test]
    async fn search_skips_failing_provider_and_falls_through() {
        let db = test_support::test_db().await;
        let item_id = seed_audio(&db, "/nonexistent/song.mp3").await;

        let mut broken = FakeLyricProvider::new("Broken");
        broken.fail_search = true;
        let mut second = FakeLyricProvider::new("Second");
        second.search_results = vec![synced_result("7_synced", "[00:02.00]Fallback")];

        let mgr = manager_over(
            &db,
            vec![
                Arc::new(broken) as Arc<dyn LyricProvider>,
                Arc::new(second) as Arc<dyn LyricProvider>,
            ],
        );

        let results = mgr.search_lyrics(item_id).await.expect("search");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, format!("{}_7_synced", provider_id("Second")));
    }

    /// `LyricsController.SearchRemoteLyrics` builds its request with
    /// `SearchAllProviders` at its initialiser, `true`: every provider is
    /// asked, not just the first that answers.
    #[tokio::test]
    async fn a_manual_search_asks_every_provider() {
        let db = test_support::test_db().await;
        let item_id = seed_audio(&db, "/nonexistent/song.mp3").await;

        let mut first = FakeLyricProvider::new("First");
        first.search_results = vec![synced_result("1_synced", "[00:01.00]One")];
        let first = Arc::new(first);
        let mut second = FakeLyricProvider::new("Second");
        second.search_results = vec![synced_result("2_synced", "[00:02.00]Two")];
        let mgr = manager_over(
            &db,
            vec![
                Arc::clone(&first) as Arc<dyn LyricProvider>,
                Arc::new(second) as Arc<dyn LyricProvider>,
            ],
        );

        let results = mgr.search_lyrics(item_id).await.expect("search");
        let ids: Vec<_> = results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                format!("{}_1_synced", provider_id("First")),
                format!("{}_2_synced", provider_id("Second")),
            ]
        );
        let seen = first.last_request.lock().expect("lock").clone();
        assert!(seen.expect("request").search_all_providers);
    }

    /// Each of these is short of what one document may hold, but a source can
    /// send many of them at once.
    #[tokio::test]
    async fn a_search_lists_no_more_text_than_one_document_may_hold() {
        let db = test_support::test_db().await;
        let item_id = seed_audio(&db, "/nonexistent/song.mp3").await;
        let long = format!("{}{}", "[00:01.00]".repeat(1_000), "a".repeat(20_000));
        let mut provider = FakeLyricProvider::new("First");
        provider.search_results = vec![
            synced_result("long", &long),
            synced_result("too_much", &long),
            synced_result("short", "[00:02.00]Two"),
        ];
        let mgr = manager_over(&db, vec![Arc::new(provider) as Arc<dyn LyricProvider>]);

        let results = mgr.search_lyrics(item_id).await.expect("search");
        let ids: Vec<_> = results.iter().map(|r| r.id.as_str()).collect();
        let source = provider_id("First");
        assert_eq!(ids, [format!("{source}_long"), format!("{source}_short")]);
    }

    /// Reading an item's lyric files (`File.ReadAllTextAsync` upstream) runs
    /// on the blocking pool, never inline on a runtime worker: with the
    /// pool's only thread held busy, the read cannot complete.
    #[test]
    fn reading_lyrics_goes_through_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let db = test_support::test_db().await;
            let dir = tempfile::tempdir().expect("tempdir");
            let media = dir.path().join("song.flac");
            std::fs::write(&media, b"flac").expect("write media");
            let lyric = dir.path().join("song.lrc");
            std::fs::write(&lyric, "[00:17.12]I want to live").expect("write lyric");
            let item_id = seed_audio(&db, &media.to_string_lossy()).await;
            record_lyric_streams(&db, item_id, &[&lyric]).await;
            let mgr = Arc::new(manager_over(&db, Vec::new()));

            let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hog = tokio::task::spawn_blocking(move || {
                busy_tx.send(()).ok();
                release_rx.recv().ok();
            });
            busy_rx.await.unwrap();

            let mut read = tokio::spawn(async move { mgr.get_lyrics(item_id).await });
            let starved =
                tokio::time::timeout(std::time::Duration::from_millis(250), &mut read).await;
            assert!(
                starved.is_err(),
                "the lyric file was read with the blocking pool starved, so inline on the runtime"
            );

            release_tx.send(()).unwrap();
            hog.await.unwrap();
            let dto = read.await.unwrap().expect("get").expect("a lyric");
            assert_eq!(dto.lyrics[0].text, "I want to live");
        });
    }

    #[tokio::test]
    async fn download_saves_into_the_internal_metadata_folder() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;

        let mut fake = FakeLyricProvider::new("Fake");
        fake.fetch_response = Some(LyricResponse {
            format: "lrc".to_owned(),
            text: "[00:17.12]I want to live".to_owned(),
        });
        let fake = Arc::new(fake);
        let current = Arc::new(std::sync::RwLock::new(meta.path().to_path_buf()));
        let source = Arc::clone(&current);
        let mgr = manager_over(&db, vec![Arc::clone(&fake) as Arc<dyn LyricProvider>])
            .with_metadata_path(ferrofin_util::directory_path::DirectoryPath::live(
                move || source.read().unwrap().clone(),
            ));

        let lyric_id = format!("{}_42_synced", provider_id("Fake"));
        let dto = mgr
            .download_lyrics(item_id, &lyric_id)
            .await
            .expect("download")
            .expect("lyric saved");

        // The provider got the local id with the namespace stripped.
        assert_eq!(
            fake.last_fetch_id.lock().expect("lock").as_deref(),
            Some("42_synced")
        );
        // `SaveLyricsWithMedia` defaults to false: nothing is written next to
        // the media file (which is what makes a read-only mount work).
        assert!(!media.with_extension("lrc").exists());
        let saved = metadata_sidecar(meta.path(), item_id, "song", "lrc");
        assert_eq!(
            std::fs::read_to_string(&saved).expect("sidecar exists"),
            "[00:17.12]I want to live"
        );
        // A locally parsed lyric never carries metadata.
        assert_eq!(dto.metadata, LyricMetadata::default());
        assert_eq!(dto.lyrics[0].text, "I want to live");

        // Nothing is read before the refresh records the saved file's stream…
        assert!(mgr.get_lyrics(item_id).await.expect("get").is_none());
        record_lyric_streams(&db, item_id, &[&saved]).await;
        // …then the local read path serves the saved lyric…
        let read_back = mgr.get_lyrics(item_id).await.expect("get").expect("some");
        assert_eq!(read_back, dto);
        // …and the delete removes it again.
        mgr.delete_lyrics(item_id).await.expect("delete");
        assert!(!saved.exists());
        record_lyric_streams(&db, item_id, &[]).await;
        assert!(mgr.get_lyrics(item_id).await.expect("get").is_none());
        let replacement = tempfile::tempdir().expect("new metadata");
        *current.write().unwrap() = replacement.path().to_path_buf();
        mgr.download_lyrics(item_id, &lyric_id)
            .await
            .expect("download after change");
        let moved = metadata_sidecar(replacement.path(), item_id, "song", "lrc");
        assert!(moved.is_file());
        assert!(!saved.exists());
        record_lyric_streams(&db, item_id, &[&moved]).await;
        assert_eq!(mgr.get_lyrics(item_id).await.expect("get"), Some(dto));
    }

    #[tokio::test]
    async fn save_lyrics_with_media_adds_the_media_folder_target() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;

        let folders: Arc<dyn VirtualFolderManager> = Arc::new(FakeFolders {
            root: dir.path().to_string_lossy().into_owned(),
            save_with_media: true,
        });
        let mgr = manager_over(&db, Vec::new())
            .with_metadata_path(meta.path())
            .with_virtual_folders(folders);

        mgr.save_lyric(item_id, "lrc", "[00:01.00]hi".as_bytes())
            .await
            .expect("save")
            .expect("parsed");

        // The media folder is first in `TrySaveLyric`'s list and writable here,
        // so `TrySaveToFiles` stops there — nothing lands in metadata.
        assert_eq!(
            std::fs::read_to_string(media.with_extension("lrc")).expect("media sidecar"),
            "[00:01.00]hi"
        );
        assert!(!metadata_sidecar(meta.path(), item_id, "song", "lrc").exists());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One live off/on/root/fallback sequence.
    async fn save_lyrics_uses_live_innermost_library_options_and_falls_back() {
        let db = test_support::test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("music");
        let inner = root.join("nested");
        std::fs::create_dir_all(&inner).unwrap();
        let media = inner.join("song.flac");
        std::fs::write(&media, b"flac").unwrap();
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        // Adopted rows name a physical root, not either collection folder.
        let mut audio = test_support::fetch_item(&db, item_id).await;
        audio.top_parent_id = Some(guid_to_db(Uuid::new_v4()));
        test_support::save_item(&db, &audio).await;
        let folders = Arc::new(crate::FerrofinVirtualFolderManager::new(
            tmp.path().join("views"),
        ));
        let mut options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: inner.to_string_lossy().into_owned(),
            }],
            ..Default::default()
        };
        folders
            .add_virtual_folder(
                "A outer",
                Some(CollectionTypeOptions::music),
                &LibraryOptions {
                    path_infos: vec![MediaPathInfo {
                        path: root.to_string_lossy().into_owned(),
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        folders
            .add_virtual_folder("Z inner", Some(CollectionTypeOptions::music), &options)
            .await
            .unwrap();
        let current = Arc::new(std::sync::RwLock::new(tmp.path().join("metadata-a")));
        let source = Arc::clone(&current);
        let mgr = manager_over(&db, Vec::new())
            .with_virtual_folders(folders.clone())
            .with_metadata_path(ferrofin_util::directory_path::DirectoryPath::live(
                move || source.read().unwrap().clone(),
            ));
        mgr.save_lyric(item_id, "lrc", "[00:01.00]internal".as_bytes())
            .await
            .unwrap();
        let first = metadata_sidecar(&current.read().unwrap(), item_id, "song", "lrc");
        assert!(first.is_file());
        assert!(!media.with_extension("lrc").exists());
        record_lyric_streams(&db, item_id, &[&first]).await;
        mgr.delete_lyrics(item_id).await.unwrap();
        options.save_lyrics_with_media = true;
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        mgr.save_lyric(item_id, "lrc", "[00:01.00]adjacent".as_bytes())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(media.with_extension("lrc")).unwrap(),
            "[00:01.00]adjacent"
        );
        assert!(
            !first.exists(),
            "the writable media target ends the fallback list"
        );
        record_lyric_streams(&db, item_id, &[&media.with_extension("lrc")]).await;
        mgr.delete_lyrics(item_id).await.unwrap();
        options.save_lyrics_with_media = false;
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        *current.write().unwrap() = tmp.path().join("metadata-b");
        mgr.save_lyric(item_id, "lrc", "[00:01.00]new root".as_bytes())
            .await
            .unwrap();
        let replacement = metadata_sidecar(&current.read().unwrap(), item_id, "song", "lrc");
        assert!(replacement.is_file());
        assert!(!first.exists());
        record_lyric_streams(&db, item_id, &[&replacement]).await;
        assert_eq!(
            mgr.get_lyrics(item_id).await.unwrap().unwrap().lyrics[0].text,
            "new root"
        );
        mgr.delete_lyrics(item_id).await.unwrap();
        options.save_lyrics_with_media = true;
        folders
            .update_library_options("Z inner", &options)
            .await
            .unwrap();
        // A directory reliably blocks the media filename even in elevated tests.
        std::fs::create_dir(media.with_extension("lrc")).unwrap();
        mgr.save_lyric(item_id, "lrc", "[00:01.00]fallback".as_bytes())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(replacement).unwrap(),
            "[00:01.00]fallback"
        );
        assert_eq!(
            mgr.get_lyrics(item_id).await.unwrap().unwrap().lyrics[0].text,
            "fallback"
        );
    }

    /// `File.ReadAllTextAsync(path, Encoding.UTF8)` honours a UTF-16 BOM and
    /// turns a stray Latin-1 byte into U+FFFD; neither drops the lyric.
    #[rstest::rstest]
    #[case::utf16_le(
        b"\xFF\xFE[\x000\x000\x00:\x000\x001\x00.\x000\x000\x00]\x00C\x00a\x00f\x00\xE9\x00",
        "Café"
    )]
    #[case::latin1(b"[00:01.00]Caf\xE9", "Caf\u{FFFD}")]
    #[tokio::test]
    async fn get_lyrics_reads_a_sidecar_that_is_not_utf8(
        #[case] bytes: &[u8],
        #[case] expected: &str,
    ) {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        let lrc = media.with_extension("lrc");
        std::fs::write(&lrc, bytes).expect("write lrc");
        record_lyric_streams(&db, item_id, &[&lrc]).await;

        let dto = manager_over(&db, Vec::new())
            .get_lyrics(item_id)
            .await
            .expect("get")
            .expect("lyric read");
        assert_eq!(dto.lyrics[0].text, expected);
    }

    #[tokio::test]
    async fn save_lyric_rejects_an_unparsable_format_without_writing() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        let mgr = manager_over(&db, Vec::new()).with_metadata_path(meta.path());

        // `x.foo`: no parser claims it → null → the controller's 400, no file.
        assert!(
            mgr.save_lyric(item_id, "foo", "hello".as_bytes())
                .await
                .expect("runs")
                .is_none()
        );
        assert!(!metadata_sidecar(meta.path(), item_id, "song", "foo").exists());

        // A `.txt` upload is stored and read back through the plain parser.
        let dto = mgr
            .save_lyric(item_id, "txt", "alpha\n\nbeta\n".as_bytes())
            .await
            .expect("save")
            .expect("parsed");
        assert_eq!(
            dto.lyrics
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "", "beta", ""]
        );
        let saved = metadata_sidecar(meta.path(), item_id, "song", "txt");
        record_lyric_streams(&db, item_id, &[&saved]).await;
        assert_eq!(mgr.get_lyrics(item_id).await.expect("get"), Some(dto));
    }

    /// gl-1027: `SaveLyricAsync` parses `new LyricFile($"lyric.{format}")` with
    /// the format as the controller passed it, and both parsers compare
    /// `Path.GetExtension` of that name with `.lrc`/`.elrc`/`.txt` untrimmed,
    /// so a padded format, or one with a line break, matches neither: null,
    /// the controller's `400`, and nothing written. A format that differs only
    /// in case is read (`OrdinalIgnoreCase`) and saved under `TrySaveLyric`'s
    /// `format.ReplaceLineEndings("").ToLowerInvariant()`, which keeps a
    /// leading dot (`song..lrc`).
    #[rstest::rstest]
    #[case::trailing_space("lrc ", None)]
    #[case::leading_space(" lrc", None)]
    #[case::trailing_tab("txt\t", None)]
    #[case::trailing_line_feed("lrc\n", None)]
    #[case::trailing_crlf("lrc\r\n", None)]
    #[case::trailing_next_line("lrc\u{0085}", None)]
    #[case::upper_case("LRC", Some("lrc"))]
    #[case::mixed_case_txt("TxT", Some("txt"))]
    #[case::leading_dot(".lrc", Some(".lrc"))]
    #[case::another_track("/../other.lrc", None)]
    #[tokio::test]
    async fn save_lyric_reads_the_format_as_given(
        #[case] format: &str,
        #[case] saved_as: Option<&str>,
    ) {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        let mgr = manager_over(&db, Vec::new()).with_metadata_path(meta.path());

        let parsed = mgr
            .save_lyric(item_id, format, b"[00:01.00]hi")
            .await
            .expect("runs");
        assert_eq!(parsed.is_some(), saved_as.is_some(), "{format:?}");
        let folder = metadata_sidecar(meta.path(), item_id, "song", "lrc")
            .parent()
            .expect("folder")
            .to_path_buf();
        let mut written: Vec<String> = std::fs::read_dir(&folder).map_or_default(|entries| {
            entries
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .collect()
        });
        written.sort();
        let expected: Vec<String> = saved_as
            .map(|ext| format!("song.{ext}"))
            .into_iter()
            .collect();
        assert_eq!(written, expected, "{format:?}");
    }

    /// `SaveLyricAsync(Audio, string, Stream)`: the parse reads the upload
    /// with a `StreamReader` (a byte-order mark picks the encoding and is
    /// dropped), and `TrySaveLyric` writes the uploaded bytes unchanged.
    #[rstest::rstest]
    #[case::utf8_bom(b"\xEF\xBB\xBF[00:02.00]bom".to_vec(), "bom")]
    #[case::utf16le_bom(
        [&[0xFF, 0xFE][..], &"[00:03.00]é".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()].concat(),
        "é"
    )]
    #[tokio::test]
    async fn save_lyric_decodes_the_upload_and_keeps_its_bytes(
        #[case] upload: Vec<u8>,
        #[case] text: &str,
    ) {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        let mgr = manager_over(&db, Vec::new()).with_metadata_path(meta.path());

        let dto = mgr
            .save_lyric(item_id, "lrc", &upload)
            .await
            .expect("save")
            .expect("parsed");
        assert_eq!(dto.lyrics[0].text, text);
        let saved = metadata_sidecar(meta.path(), item_id, "song", "lrc");
        assert_eq!(std::fs::read(saved).expect("saved"), upload);
    }

    /// `DeleteLyricsAsync` brackets each lyric file it deletes
    /// (`LyricManager.cs:243-256`).
    #[tokio::test]
    async fn a_lyric_delete_brackets_each_file() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let sidecar = media.with_extension("lrc");
        std::fs::write(&sidecar, "[00:01.00]hi").expect("write sidecar");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        record_lyric_streams(&db, item_id, &[&sidecar]).await;
        let recording = Arc::new(Recording::default());
        let mgr = manager_over(&db, Vec::new()).with_self_writes(recording.clone());
        mgr.delete_lyrics(item_id).await.expect("delete");
        assert!(!sidecar.exists());
        let shown = sidecar.display();
        assert_eq!(
            recording.calls(),
            [format!("begin {shown}"), format!("complete {shown} false")]
        );
    }

    #[tokio::test]
    async fn delete_reports_a_failed_unlink() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let sidecar = media.with_extension("lrc");
        std::fs::write(&sidecar, "[00:01.00]hi").expect("write sidecar");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;
        record_lyric_streams(&db, item_id, &[&sidecar]).await;
        let mgr = manager_over(&db, Vec::new()).with_metadata_path(meta.path());

        // A read-only parent makes the unlink fail. Upstream
        // `DeleteLyricsAsync` has no `catch`, so this must surface as an error
        // rather than the silent `204` that used to leave the lyric in place.
        let mut perms = std::fs::metadata(dir.path()).expect("stat").permissions();
        let restore = perms.clone();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        std::fs::set_permissions(dir.path(), perms).expect("chmod");
        // Running as root ignores the mode bits (CAP_DAC_OVERRIDE), so the
        // unlink cannot be made to fail this way and the branch is unprovokable
        // for this uid — probe whether the permission actually bites before
        // asserting on it. CI runs as root and this assertion failed there while
        // passing for every unprivileged developer.
        let bites = std::fs::File::create(dir.path().join(".probe")).is_err();
        let denied = mgr.delete_lyrics(item_id).await;
        std::fs::set_permissions(dir.path(), restore).expect("restore");
        if bites {
            assert!(denied.is_err(), "a failed unlink must not report success");
            assert!(sidecar.is_file(), "the lyric is still there");
        }

        // With the file gone there is nothing to delete, and that IS a success.
        // As root the delete above already removed it.
        if sidecar.exists() {
            std::fs::remove_file(&sidecar).expect("rm");
        }
        mgr.delete_lyrics(item_id).await.expect("no-op delete");
    }

    #[tokio::test]
    async fn download_saves_plain_sidecar_as_txt() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let meta = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.mp3");
        std::fs::write(&media, b"mp3").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;

        let mut fake = FakeLyricProvider::new("Fake");
        fake.fetch_response = Some(LyricResponse {
            format: "txt".to_owned(),
            text: "I want to live\nSomewhere I belong".to_owned(),
        });
        let mgr = manager_over(&db, vec![Arc::new(fake) as Arc<dyn LyricProvider>])
            .with_metadata_path(meta.path());

        let lyric_id = format!("{}_42_plain", provider_id("Fake"));
        let dto = mgr
            .download_lyrics(item_id, &lyric_id)
            .await
            .expect("download")
            .expect("lyric saved");

        assert!(metadata_sidecar(meta.path(), item_id, "song", "txt").is_file());
        assert!(!metadata_sidecar(meta.path(), item_id, "song", "lrc").exists());
        assert_eq!(dto.metadata, LyricMetadata::default());
        assert_eq!(dto.lyrics.len(), 2);
    }

    #[tokio::test]
    async fn download_unknown_provider_id_returns_none() {
        let db = test_support::test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let media = dir.path().join("song.flac");
        std::fs::write(&media, b"flac").expect("write media");
        let item_id = seed_audio(&db, &media.to_string_lossy()).await;

        let mgr = manager_over(
            &db,
            vec![Arc::new(FakeLyricProvider::new("Fake")) as Arc<dyn LyricProvider>],
        );

        let dto = mgr
            .download_lyrics(item_id, "deadbeef_42_synced")
            .await
            .expect("download runs");
        assert!(dto.is_none());
        // No providers at all is the same miss (`GetProvider` → null → 404),
        // not an error.
        assert!(
            manager_over(&db, Vec::new())
                .download_lyrics(item_id, "deadbeef_42_synced")
                .await
                .expect("runs")
                .is_none()
        );
    }

    #[tokio::test]
    async fn get_remote_lyrics_parses_without_item_or_sidecar() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut fake = FakeLyricProvider::new("Fake");
        fake.fetch_response = Some(LyricResponse {
            format: "lrc".to_owned(),
            text: "[ar:Borislav Slavov]\n[00:17.12]I want to live".to_owned(),
        });
        let fake = Arc::new(fake);
        // No item store at all: the route needs none.
        let mgr = FerrofinLyricManager::new()
            .with_providers(vec![Arc::clone(&fake) as Arc<dyn LyricProvider>]);

        let lyric_id = format!("{}_42_synced", provider_id("Fake"));
        let dto = mgr
            .get_remote_lyrics(&lyric_id)
            .await
            .expect("fetch")
            .expect("lyric found");
        assert_eq!(
            fake.last_fetch_id.lock().expect("lock").as_deref(),
            Some("42_synced")
        );
        // The `[ar:]` tag is consumed but never surfaces as metadata.
        assert_eq!(dto.metadata, LyricMetadata::default());
        assert_eq!(dto.lyrics.len(), 1);
        assert_eq!(dto.lyrics[0].text, "I want to live");
        assert_eq!(dto.lyrics[0].start, Some(17_120 * 10_000));
        // Nothing was written anywhere.
        assert!(std::fs::read_dir(dir.path()).expect("dir").next().is_none());

        // Unknown provider prefix → `None` (not an error).
        assert!(
            mgr.get_remote_lyrics("deadbeef_42_synced")
                .await
                .expect("runs")
                .is_none()
        );
        // No providers at all → `None` as well (C# `GetProvider` miss).
        assert!(
            FerrofinLyricManager::new()
                .get_remote_lyrics(&lyric_id)
                .await
                .expect("runs")
                .is_none()
        );
    }

    #[tokio::test]
    async fn supported_providers_only_for_audio() {
        let db = test_support::test_db().await;
        let audio_id = seed_audio(&db, "/music/song.flac").await;
        let movie_id = Uuid::new_v4();
        test_support::seed_item(&db, movie_id, BaseItemKind::Movie).await;
        let audiobook_id = Uuid::new_v4();
        test_support::seed_item(&db, audiobook_id, BaseItemKind::AudioBook).await;

        let mgr = manager_over(
            &db,
            vec![Arc::new(FakeLyricProvider::new("LrcLib Lyrics")) as Arc<dyn LyricProvider>],
        );

        let infos = mgr.get_supported_providers(audio_id).await.expect("audio");
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].name, "LrcLib Lyrics");
        assert_eq!(infos[0].id, provider_id("LrcLib Lyrics"));

        // `GetItemById<Audio>` also matches the `AudioBook` subclass…
        assert_eq!(
            mgr.get_supported_providers(audiobook_id)
                .await
                .expect("audiobook")
                .len(),
            1
        );
        // …but nothing else.
        let supported_providers = mgr.get_supported_providers(movie_id).await.expect("movie");
        assert!(supported_providers.is_empty(), "{supported_providers:?}");
    }

    /// A [`SelfWriteGuard`] recording each call, in order.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<String>>);

    impl ferrofin_traits::library::SelfWriteGuard for Recording {
        fn begin(&self, path: &str) {
            self.0.lock().unwrap().push(format!("begin {path}"));
        }
        fn complete(&self, path: &str, refresh_path: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("complete {path} {refresh_path}"));
        }
    }

    impl Recording {
        fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    /// `TrySaveToFiles` brackets each path it tries (`LyricManager.cs:440-465`),
    /// the one that fails as well as the one it writes.
    #[test]
    fn a_lyric_save_brackets_each_path_it_tries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("a file");
        std::fs::write(&file, b"x").expect("file");
        let blocked = file.join("Song.lrc");
        let open = tmp.path().join("Song.lrc");
        let recording = Arc::new(Recording::default());
        let guard: Arc<dyn ferrofin_traits::library::SelfWriteGuard> = recording.clone();
        let targets = [blocked.clone(), open.clone()];
        let saved = super::try_save_to_files(&targets, "[00:01.00]hi", Some(&guard))
            .expect("saved")
            .expect("a path");
        assert_eq!(saved, open.as_path());
        let (blocked, open) = (blocked.display(), open.display());
        assert_eq!(
            recording.calls(),
            [
                format!("begin {blocked}"),
                format!("complete {blocked} false"),
                format!("begin {open}"),
                format!("complete {open} false"),
            ]
        );
    }

    #[test]
    fn save_targets_drop_paths_that_leave_their_folder() {
        // `TrySaveLyric` keeps a target only while `PathHelper.IsContainedIn`
        // holds for its folder (`LyricManager.cs:407,416`).
        let media = std::path::Path::new("/music/album/song.flac");
        let meta = std::path::Path::new("/meta/library/ab/abcd");
        assert_eq!(
            save_targets(media, true, Some(meta), "lrc"),
            [
                PathBuf::from("/music/album/song.lrc"),
                PathBuf::from("/meta/library/ab/abcd/song.lrc"),
            ]
        );
        assert_eq!(
            save_targets(media, false, Some(meta), "lrc"),
            [PathBuf::from("/meta/library/ab/abcd/song.lrc")]
        );
        let found = save_targets(media, true, Some(meta), "x/../../../evil");
        assert!(found.is_empty(), "{found:?}");
        // Each target is checked against its own folder: `..` stops at the
        // root, so the same name stays inside `/` but leaves the metadata folder.
        assert_eq!(
            save_targets(
                std::path::Path::new("/song.flac"),
                true,
                Some(meta),
                "x/../../evil"
            ),
            [PathBuf::from("/song.x/../../evil")]
        );
        // A folder-less media path has no media-folder target to check.
        assert_eq!(
            save_targets(std::path::Path::new("song.flac"), true, Some(meta), "lrc"),
            [PathBuf::from("/meta/library/ab/abcd/song.lrc")]
        );
        // No target left: `TrySaveLyric` logs and saves nothing, without failing.
        assert_eq!(
            super::try_save_to_files(&[], "x", None).expect("no error"),
            None
        );
    }

    // ---------------------------------------------------------------- parsers

    #[test]
    fn lrc_never_reports_metadata_and_always_carries_cues() {
        // Measured against Jellyfin 10.11.8: three metadata tags in, `{}` out,
        // and every LRC line serialises `"Cues": []`.
        let lrc = "[ar:Beatles]\n[ti:Hey Jude]\n[al:X]\n[00:12.34]First line\n[01:05.00]Second\n";
        let dto = parse_lrc(lrc).expect("timed lines");
        assert_eq!(dto.metadata, LyricMetadata::default());
        assert_eq!(dto.lyrics.len(), 2);
        assert_eq!(dto.lyrics[0].text, "First line");
        assert_eq!(dto.lyrics[0].start, Some(12_340 * 10_000));
        assert_eq!(dto.lyrics[0].cues.as_deref(), Some(&[][..]));
        assert_eq!(dto.lyrics[1].start, Some(65_000 * 10_000));
    }

    #[test]
    fn lrc_timestamp_grammar_matches_upstream() {
        // Only `mm:ss.ff` and `mm:ss.fff` are timestamps; everything else is
        // dropped as a non-timed line (measured on Jellyfin 10.11.8).
        let dto = parse_lrc(
            "[00:12.345]three\n[00:12.3]one\n[00:12]none\n[00:12.34]two\n[1:2]bare\n\
             [00:05.1234]four\n[-00:05.00]neg\n[aa:bb.cc]junk\n",
        )
        .expect("some timed lines");
        assert_eq!(
            dto.lyrics
                .iter()
                .map(|l| (l.text.as_str(), l.start))
                .collect::<Vec<_>>(),
            [("two", Some(123_400_000)), ("three", Some(123_450_000)),]
        );
        // Minutes may be 1..n digits and seconds may reach 60; both are upstream.
        let wide = parse_lrc("[100:05.00]big\n[00:60.00]sixty\n").expect("timed");
        assert_eq!(
            wide.lyrics
                .iter()
                .map(|l| (l.text.as_str(), l.start))
                .collect::<Vec<_>>(),
            [("sixty", Some(600_000_000)), ("big", Some(60_050_000_000))]
        );
    }

    #[test]
    fn lrc_keeps_repeated_timestamps_and_non_timestamp_brackets() {
        let dto =
            parse_lrc("[00:01.00][00:05.00]dup text\n[ti:T][00:08.00]tagthents\n").expect("timed");
        assert_eq!(
            dto.lyrics
                .iter()
                .map(|l| (l.text.as_str(), l.start))
                .collect::<Vec<_>>(),
            [
                ("dup text", Some(10_000_000)),
                ("dup text", Some(50_000_000)),
                ("[ti:T]tagthents", Some(80_000_000)),
            ]
        );
        // A plain line keeps its interior whitespace and is trimmed at the ends.
        let plain = parse_lrc("[00:10.00]   a    b\tc   \n").expect("timed");
        assert_eq!(plain.lyrics[0].text, "a    b\tc");
    }

    #[test]
    fn elrc_word_cues_match_the_measured_oracle() {
        // Oracle: Jellyfin 10.11.8's own response to this exact input.
        let dto =
            parse_lrc("[00:10.00]<00:10.00>Hello <00:10.50>world <00:11.00>again").expect("timed");
        let line = &dto.lyrics[0];
        assert_eq!(line.text, "Hello world again");
        assert_eq!(line.start, Some(100_000_000));
        let cues = line.cues.as_ref().expect("cues");
        assert_eq!(
            cues.iter()
                .map(|c| (c.position, c.end_position, c.start, c.end))
                .collect::<Vec<_>>(),
            [
                (0, 6, 100_000_000, Some(105_000_000)),
                (6, 12, 105_000_000, Some(110_000_000)),
                (12, 17, 110_000_000, None),
            ]
        );

        // The last cue of a non-final line ends at the NEXT line's start.
        let two = parse_lrc("[00:10.00]<00:10.00>aa <00:10.50>bb\n[00:20.00]<00:20.00>cc")
            .expect("timed");
        let first = two.lyrics[0].cues.as_ref().expect("cues");
        assert_eq!(first[1].end, Some(200_000_000));
        assert_eq!(two.lyrics[1].cues.as_ref().expect("cues")[0].end, None);
    }

    #[test]
    fn elrc_whitespace_and_index_states_match_the_measured_oracle() {
        // Each case is a Jellyfin 10.11.8 response captured verbatim.
        /// One measured oracle: the raw line, its rendered text, and the
        /// `(position, end_position)` of every cue Jellyfin emitted for it.
        type Case = (&'static str, &'static str, &'static [(i32, i32)]);
        let cases: [Case; 7] = [
            // whitespace touching a tag boundary collapses to one space…
            (
                "[00:10.00]<00:10.00>aa  <00:10.50>bb",
                "aa bb",
                &[(0, 3), (3, 5)],
            ),
            // …whitespace inside a segment does not.
            (
                "[00:05.00]<00:05.00>a    b  <00:06.00>  c    d",
                "a    b c    d",
                &[(0, 7), (7, 13)],
            ),
            // no whitespace at the boundary → no space is invented.
            (
                "[00:10.00]<00:10.00>aa<00:11.00>bb",
                "aabb",
                &[(0, 2), (2, 4)],
            ),
            // a whitespace-only segment leaves the tag at the END of the word
            // before it, and the next tag at the start of the word after.
            (
                "[00:10.00]<00:10.00>aa<00:10.50>  <00:11.00>bb",
                "aa bb",
                &[(0, 2), (3, 5)],
            ),
            // a tag with nothing after it sits just past the last word.
            ("[00:10.00]<00:10.00>abc<00:11.00>", "abc", &[(0, 3)]),
            // trailing whitespace before a final tag is trimmed away entirely.
            ("[00:05.00]<00:05.00>a <00:06.00>", "a", &[(0, 1)]),
            // positions are UTF-16 code units, as in the C#.
            (
                "[00:10.00]<00:10.00>日本 <00:11.00>語",
                "日本 語",
                &[(0, 3), (3, 4)],
            ),
        ];
        for (input, text, spans) in cases {
            let dto = parse_lrc(input).expect("timed");
            assert_eq!(dto.lyrics[0].text, text, "text for {input:?}");
            assert_eq!(
                dto.lyrics[0]
                    .cues
                    .as_ref()
                    .expect("cues")
                    .iter()
                    .map(|c| (c.position, c.end_position))
                    .collect::<Vec<_>>(),
                spans,
                "cue spans for {input:?}"
            );
        }
        // An all-whitespace line yields empty text and no cues at all.
        let blank = parse_lrc("[00:10.00]  <00:10.50>   ").expect("timed");
        assert_eq!(blank.lyrics[0].text, "");
        assert_eq!(blank.lyrics[0].cues.as_deref(), Some(&[][..]));
        // An invalid word tag stays in the text verbatim.
        let kept = parse_lrc("[00:05.00]<0:05.00>a<00:6.00>b<00:07.000>c<00:08>d").expect("timed");
        assert_eq!(kept.lyrics[0].text, "a<00:6.00>bc<00:08>d");
        assert_eq!(
            kept.lyrics[0].cues.as_ref().expect("cues")[0].end_position,
            11
        );
    }

    /// A measured oracle line: its text, its start in ticks, and one
    /// `(position, end_position, start, end)` per cue.
    type Line = (&'static str, i64, &'static [(i32, i32, i64, Option<i64>)]);

    /// Parses each document and asserts the whole line/cue shape against the
    /// captured Jellyfin response.
    fn assert_lrc(cases: &[(&str, &[Line])]) {
        for (input, expected) in cases {
            let dto = parse_lrc(input).expect("timed");
            let got: Vec<_> = dto
                .lyrics
                .iter()
                .map(|l| {
                    (
                        l.text.clone(),
                        l.start.expect("start"),
                        l.cues
                            .as_ref()
                            .expect("cues")
                            .iter()
                            .map(|c| (c.position, c.end_position, c.start, c.end))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect();
            let want: Vec<_> = expected
                .iter()
                .map(|(t, s, c)| ((*t).to_owned(), *s, c.to_vec()))
                .collect();
            assert_eq!(got, want, "for {input:?}");
        }
    }

    /// The class of enhanced-LRC line that a corpus of "every line starts with
    /// a word tag" cannot expose: `LrcTimedTextUtils.TimedTextToObject` seeds
    /// `lastTimeTag` with the LINE's start time, so text sitting before the
    /// first `<mm:ss.xx>` tag gets a cue of its own at position 0. Ferrofin
    /// used to drop it. Every expectation here is Jellyfin 10.11.8's own
    /// response to that exact input, captured from the lab pair.
    #[test]
    fn leading_text_before_the_first_word_tag_keeps_its_cue() {
        let cases: [(&str, &[Line]); 4] = [
            // text, then a word tag: TWO cues, the first carrying the line start.
            (
                "[00:01.00]hello <00:02.00>there\n[00:03.00]end\n",
                &[
                    (
                        "hello there",
                        10_000_000,
                        &[
                            (0, 6, 10_000_000, Some(20_000_000)),
                            (6, 11, 20_000_000, Some(30_000_000)),
                        ],
                    ),
                    ("end", 30_000_000, &[]),
                ],
            ),
            // the split can fall mid-word.
            (
                "[00:01.00]he<00:01.50>llo\n[00:03.00]end\n",
                &[
                    (
                        "hello",
                        10_000_000,
                        &[
                            (0, 2, 10_000_000, Some(15_000_000)),
                            (2, 5, 15_000_000, Some(30_000_000)),
                        ],
                    ),
                    ("end", 30_000_000, &[]),
                ],
            ),
            // a word tag AT index 0 wins over the line start (`TryAdd` keeps the
            // first value written at a key, and the blank leading segment never
            // writes one).
            (
                "[00:01.00]<00:05.00>hello <00:06.00>there\n[00:09.00]end\n",
                &[
                    (
                        "hello there",
                        10_000_000,
                        &[
                            (0, 6, 50_000_000, Some(60_000_000)),
                            (6, 11, 60_000_000, Some(90_000_000)),
                        ],
                    ),
                    ("end", 90_000_000, &[]),
                ],
            ),
            // leading WHITESPACE is not leading text: still one cue.
            (
                "[00:01.00]   <00:02.00>there\n[00:09.00]end\n",
                &[
                    ("there", 10_000_000, &[(0, 5, 20_000_000, Some(90_000_000))]),
                    ("end", 90_000_000, &[]),
                ],
            ),
        ];
        assert_lrc(&cases);
    }

    /// The rest of the measured `TimedTextToObject` oracle: what the LINE start
    /// tag does when the line's last segment is empty or blank (it becomes an
    /// `IndexState.End` index, whose own trailing slice emits nothing), that
    /// tags sort by index and not by time, and that a line with no word tags
    /// gets no cue at all despite having a start. Jellyfin 10.11.8's own
    /// responses, captured from the lab pair.
    #[test]
    fn line_start_tags_close_and_sort_the_way_upstream_does() {
        let cases: [(&str, &[Line]); 4] = [
            // a tag with nothing after it closes the leading run as an End
            // index, so the ONE cue spans the whole line.
            (
                "[00:01.00]hello<00:02.00>\n[00:09.00]end\n",
                &[
                    ("hello", 10_000_000, &[(0, 5, 10_000_000, Some(20_000_000))]),
                    ("end", 90_000_000, &[]),
                ],
            ),
            // …and the same when the trailing segment is whitespace only.
            (
                "[00:01.00]hello <00:02.00>   <00:03.00>   \n[00:09.00]end\n",
                &[
                    ("hello", 10_000_000, &[(0, 5, 10_000_000, Some(20_000_000))]),
                    ("end", 90_000_000, &[]),
                ],
            ),
            // keys sort by INDEX, not by time: a word tag earlier than the line
            // start produces a cue whose end precedes its start. Jellyfin does
            // this; so do we.
            (
                "[00:05.00]hello <00:02.00>there\n[00:09.00]end\n",
                &[
                    (
                        "hello there",
                        50_000_000,
                        &[
                            (0, 6, 50_000_000, Some(20_000_000)),
                            (6, 11, 20_000_000, Some(90_000_000)),
                        ],
                    ),
                    ("end", 90_000_000, &[]),
                ],
            ),
            // no word tags at all ⇒ no cues, even though the line has a start.
            (
                "[00:01.00]just text\n[00:09.00]end\n",
                &[("just text", 10_000_000, &[]), ("end", 90_000_000, &[])],
            ),
        ];
        assert_lrc(&cases);
    }

    /// Whoever writes a lyrics file (a plugin, an upload, a downloaded album)
    /// must not keep the server busy with it: the brackets took minutes when
    /// each one read the rest of the line, the word tags when each one was
    /// compared with all before it.
    #[test]
    fn a_crafted_line_is_parsed_in_no_time() {
        let started = std::time::Instant::now();
        let brackets = format!("{}]", "[".repeat(2 << 20));
        assert!(parse_lrc(&brackets).is_none());
        let words = format!("[00:01.00]{}", "<00:02.00>a".repeat(200_000));
        let lyrics = parse_lrc(&words).expect("one line");
        assert_eq!(lyrics.lyrics[0].text.len(), 200_000);
        assert_eq!(lyrics.lyrics[0].cues.as_ref().map(Vec::len), Some(200_000));
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    /// Each start time of a line repeats its text, so a small file can stand
    /// for more text than the server has memory. It is shown as it is written.
    #[test]
    fn a_line_repeated_beyond_reason_is_plain_text() {
        let long = format!("{}{}", "[00:01.00]".repeat(1_000), "a".repeat(100_000));
        assert!(parse_lrc(&long).is_none());
        let shown = parse_by_name("lyric.lrc", &long).expect("plain text");
        assert_eq!(shown.lyrics.len(), 1);
        assert_eq!(shown.lyrics[0].text, long);
        // A time beyond what the answer can say is the last one it can.
        let late = parse_lrc("[100000000000000:00.00]x").expect("a line");
        assert_eq!(late.lyrics[0].start, Some(i64::MAX));
        // A chorus is no such line.
        let chorus = format!("{}La la la", "[00:01.00]".repeat(1_000));
        assert_eq!(parse_lrc(&chorus).expect("lines").lyrics.len(), 1_000);
    }

    /// `LrcLyricParser.Decode` refuses to attribute word time tags when the
    /// line does not have exactly ONE start time — the library returns the line
    /// as-is, word tags and all, because `<00:10.00>` cannot belong to both
    /// `[00:01.00]` and `[00:05.00]`. Measured against Jellyfin 10.11.8, which
    /// answers `Text = "hello <00:10.00>there"` with no cues.
    #[test]
    fn a_line_with_two_start_times_keeps_its_word_tags_verbatim() {
        let dto =
            parse_lrc("[00:01.00][00:05.00]hello <00:10.00>there\n[00:20.00]end\n").expect("timed");
        let lines: Vec<_> = dto
            .lyrics
            .iter()
            .map(|l| (l.text.as_str(), l.start, l.cues.as_deref().map(<[_]>::len)))
            .collect();
        assert_eq!(
            lines,
            [
                ("hello <00:10.00>there", Some(10_000_000), Some(0)),
                ("hello <00:10.00>there", Some(50_000_000), Some(0)),
                ("end", Some(200_000_000), Some(0)),
            ]
        );

        // Line time tags are collected wherever they occur, not just at the
        // start — `SplitLyricAndTimeTag` runs the regex over the whole line —
        // so a second, mid-line `[..]` disables word parsing the same way.
        let mid = parse_lrc("[00:01.00]hello [00:05.00]world <00:10.00>x\n").expect("timed");
        assert_eq!(mid.lyrics[0].text, "hello world <00:10.00>x");
        assert_eq!(mid.lyrics.len(), 2);

        // With exactly one such tag the word tags ARE parsed, and the text is
        // the tag-stripped remainder.
        let single = parse_lrc("hello [00:01.00]world <00:10.00>x\n").expect("timed");
        assert_eq!(single.lyrics[0].text, "hello world x");
        assert_eq!(
            single.lyrics[0].cues.as_ref().expect("cues")[0],
            LyricLineCue {
                position: 0,
                end_position: 12,
                start: 10_000_000,
                end: Some(100_000_000),
            }
        );
    }

    /// Transliteration of upstream
    /// `Jellyfin.Providers.Tests/Lyrics/LrcLyricParserTests.ParseElrcCues`, over
    /// the same `Fleetwood Mac - Rumors.elrc` fixture — the C# asserts are the
    /// oracle, reproduced value for value.
    #[test]
    fn parse_elrc_cues() {
        let parsed = parse_lrc(RUMORS_ELRC).expect("parsed");
        assert_eq!(parsed.lyrics.len(), 31);

        let line1 = &parsed.lyrics[0];
        assert_eq!(line1.text, "Every night that goes between");
        let cues1 = line1.cues.as_ref().expect("cues");
        assert_eq!(cues1.len(), 5);
        assert_eq!(cues1[0].start, 68_400_000);
        assert_eq!(cues1[0].end, Some(72_000_000));
        assert_eq!(cues1[0].position, 0);
        assert_eq!(cues1[0].end_position, 5);
        assert_eq!(cues1[1].position, 6);
        assert_eq!(cues1[1].end_position, 11);
        assert_eq!(cues1[2].position, 12);

        let line5 = &parsed.lyrics[4];
        assert_eq!(line5.text, "Every night you do not come");
        let cues5 = line5.cues.as_ref().expect("cues");
        assert_eq!(cues5.len(), 6);
        assert_eq!(cues5[2].start, 375_200_000);
        assert_eq!(cues5[2].end, Some(377_300_000));

        let last = parsed.lyrics.last().expect("last line");
        assert_eq!(last.text, "I have always been a storm");
        let last_cues = last.cues.as_ref().expect("cues");
        assert_eq!(last_cues.len(), 6);
        assert_eq!(last_cues[last_cues.len() - 1].start, 2_358_000_000);
        assert_eq!(last_cues[last_cues.len() - 1].end_position, 26);
        assert_eq!(last_cues[last_cues.len() - 1].end, None);
    }

    #[test]
    fn txt_keeps_every_line_including_the_trailing_empty_one() {
        // Oracle: Jellyfin 10.11.8's response to this exact upload.
        let dto = parse_txt("Plain line one\n\n   indented line\nlast\n");
        assert_eq!(dto.metadata, LyricMetadata::default());
        assert_eq!(
            dto.lyrics
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["Plain line one", "", "indented line", "last", ""]
        );
        assert!(
            dto.lyrics
                .iter()
                .all(|l| l.start.is_none() && l.cues.is_none())
        );
        // `\r\n` and a bare `\r` are line breaks too.
        assert_eq!(split_lines("line1\r\nline2\r\n").len(), 3);
        assert_eq!(split_lines("a\rb"), ["a", "b"]);
    }

    #[test]
    fn untimed_lrc_falls_through_to_the_text_parser() {
        // `LrcLyricParser` returns null on zero timed lines, so `TxtLyricParser`
        // — which also accepts `.lrc`/`.elrc` — answers instead.
        assert!(parse_lrc("no timestamps here\nsecond untimed\n").is_none());
        let dto = parse_by_name("x.lrc", "no timestamps here\nsecond untimed\n").expect("parsed");
        assert_eq!(
            dto.lyrics
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["no timestamps here", "second untimed", ""]
        );
        // A metadata-only `.lrc` is untimed too.
        let meta_only = parse_by_name("x.lrc", "[ar:Artist]\n[ti:Title]\n").expect("parsed");
        assert_eq!(
            meta_only
                .lyrics
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>(),
            ["[ar:Artist]", "[ti:Title]", ""]
        );
        // `.txt` never runs the LRC parser…
        let txt = parse_by_name("x.txt", "[00:05.00]still text").expect("parsed");
        assert_eq!(txt.lyrics[0].text, "[00:05.00]still text");
        assert!(txt.lyrics[0].start.is_none());
        // …and an extension no parser claims yields nothing at all (→ 400).
        assert!(parse_by_name("x.foo", "hello").is_none());
        assert!(parse_by_name("noextension", "hello").is_none());
    }

    #[tokio::test]
    async fn no_item_store_reads_empty() {
        let mgr = FerrofinLyricManager::new();
        assert!(mgr.get_lyrics(Uuid::new_v4()).await.expect("get").is_none());
        let lyrics = mgr.search_lyrics(Uuid::new_v4()).await.expect("search");
        assert!(lyrics.is_empty(), "{lyrics:?}");
        // A pathless item cannot be written to or deleted from.
        assert!(
            mgr.save_lyric(Uuid::new_v4(), "lrc", "x".as_bytes())
                .await
                .is_err()
        );
        mgr.delete_lyrics(Uuid::new_v4()).await.expect("no-op");
    }
}
