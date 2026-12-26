//! Real ported handlers for the contract routes.
//!
//! Each submodule mirrors one `Jellyfin.Api` controller and holds axum handlers
//! that call the [`AppState`] manager traits, project
//! results through [`DtoService`](ferrofin_traits::dto::DtoService), and return
//! the wire DTOs from `ferrofin-model`. Every operation in the vendored contract
//! is served by a real handler, listed in [`REAL_ROUTES`], and [`register`]
//! mounts them. A contract route missing from that list would get the shared
//! `not_implemented` `501` stub, never a `404`.
//!
//! Handlers behind Jellyfin's `[Authorize]` policy take the
//! [`RequireAuth`](crate::auth::RequireAuth) extractor (a missing/invalid token
//! becomes `401`); public routes read the (possibly anonymous)
//! [`AuthorizationInfo`](ferrofin_traits::options::AuthorizationInfo) extension set
//! by the auth-context middleware.

use axum::Router;
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// Queues a default high-priority metadata refresh for an item.
///
/// Ports the `_providerManager.QueueRefresh(item.Id, new MetadataRefreshOptions(…),
/// RefreshPriority.High)` call the subtitle/lyric upload+download handlers make
/// after mutating an item's sidecar files, so the freshly added stream is picked
/// up. Uses [`MetadataRefreshOptions::default`] (the C# constructor with only a
/// directory service: `Default` modes, nothing replaced), and refreshes as
/// [`LibraryManager::queue_item_refresh`] says: a file item through the
/// library scan of its path, whose probe re-runs because its sidecar set
/// changed (`ProbeProvider.HasChanged`). An item no longer stored is not
/// refreshed, as the refresh queue skips it.
///
/// [`MetadataRefreshOptions::default`]: ferrofin_traits::providers::MetadataRefreshOptions::default
/// [`LibraryManager::queue_item_refresh`]: ferrofin_traits::library::LibraryManager::queue_item_refresh
pub(crate) async fn queue_high_priority_refresh(
    state: &AppState,
    item_id: Uuid,
) -> Result<(), ApiError> {
    use ferrofin_traits::providers::MetadataRefreshOptions;
    let Some(item) = state.library.get_item_by_id(item_id).await? else {
        return Ok(());
    };
    state
        .library
        .queue_item_refresh(&item, &MetadataRefreshOptions::default())
        .await?;
    Ok(())
}

/// Runs an item's default metadata refresh and returns once it has run —
/// `item.RefreshMetadata(CancellationToken.None)`, which a handler awaits
/// rather than queues ([`LibraryManager::refresh_item_metadata`]), on a task
/// of its own so a client that hangs up does not withdraw it. An item no
/// longer stored is not refreshed.
///
/// [`LibraryManager::refresh_item_metadata`]: ferrofin_traits::library::LibraryManager::refresh_item_metadata
pub(crate) async fn run_item_refresh(state: &AppState, item_id: Uuid) -> Result<(), ApiError> {
    use ferrofin_traits::providers::MetadataRefreshOptions;
    let Some(item) = state.library.get_item_by_id(item_id).await? else {
        return Ok(());
    };
    let library = std::sync::Arc::clone(&state.library);
    let ran = run_detached(async move {
        library
            .refresh_item_metadata(&item, &MetadataRefreshOptions::default())
            .await
    })
    .await?;
    if !ran {
        return Err(ApiError::ServiceUnavailable(format!(
            "the refresh of item {item_id} was stopped before it finished"
        )));
    }
    Ok(())
}

/// Runs work a handler awaits on a task of its own, so a client that hangs up
/// does not stop it: upstream passes `CancellationToken.None`, or no token,
/// and never reads `RequestAborted`. The task keeps the request's span (the
/// request awaits it, LOGGING.md §4), its culture, which a spawned task
/// does not inherit (.NET's `ExecutionContext` flows it), and the clock of the
/// time it uses the database. Once the client has gone, no answer carries the
/// work's error, so the task logs it as the error boundary would have
/// (LOGGING.md §2).
pub(crate) async fn run_detached<T, E>(
    work: impl std::future::Future<Output = Result<T, E>> + Send + 'static,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    E: Into<ApiError> + Send + 'static,
{
    let (answer, answered) = tokio::sync::oneshot::channel();
    let culture = ferrofin_util::current_culture::capture();
    let work = ferrofin_util::current_culture::scope(culture, async move {
        if let Err(Err(error)) = answer.send(work.await.map_err(Into::into)) {
            // The client has gone: building its answer logs a 5xx once, as
            // the error boundary does for a client still connected.
            drop(axum::response::IntoResponse::into_response(error));
        }
    });
    tokio::spawn(tracing::Instrument::in_current_span(
        ferrofin_db::request_time::inherited(work),
    ));
    // No answer: the work panicked, which the panic hook logged (LOGGING.md §7),
    // or the shutdown dropped it.
    answered.await.unwrap_or_else(|_| {
        Err(ApiError::Service(
            ferrofin_traits::error::ServiceError::backend(
                "the request's task stopped before it answered",
            ),
        ))
    })
}

pub mod activity_log;
pub mod api_key;
pub mod artists;
pub mod audio;
pub mod backup;
pub mod branding;
pub mod by_name;
pub mod channels;
pub mod client_log;
pub mod collection;
pub mod config;
pub mod dashboard;
pub mod devices;
pub mod display_preferences;
pub mod environment;
pub mod ferrofin_settings;
pub mod filter;
pub mod genres;
pub mod hls;
pub(crate) mod image_upload;
pub mod images;
pub mod instant_mix;
pub mod intro_skipper;
pub mod item_lookup;
pub mod item_update;
pub mod items;
pub mod javascript_injector;
pub mod ldap;
pub mod library;
pub mod library_structure;
pub mod live_tv;
pub mod localization;
pub mod lyrics;
pub mod media_info;
pub mod media_segments;
pub mod merge_versions;
pub mod movies;
pub mod music_genres;
pub mod persons;
pub mod playlists;
pub mod playstate;
pub mod plugins;
mod query_date_time;
pub(crate) mod query_parse;
pub mod quick_connect;
pub mod remote_images;
pub mod scheduled_tasks;
pub mod search;
pub mod session;
pub(crate) mod session_ctx;
pub mod similar;
pub mod sso;
pub mod startup;
pub(crate) mod streaming;
pub mod studios;
pub mod subtitles;
pub mod suggestions;
pub mod sync_play;
pub mod system;
pub mod time_sync;
pub mod tmdb;
pub mod trailers;
pub mod trickplay;
pub mod tv_shows;
pub mod user_library;
pub mod user_views;
pub mod users;
pub mod videos;
pub mod websocket;
pub mod years;

/// The `(method, axum_path)` pairs served by a real handler in this unit.
///
/// [`create_router`](crate::router::create_router) skips the shared `501` stub
/// for each of these so the real handler is the sole route for that
/// `(method, path)` (axum panics on two handlers for the same method+path). The
/// paths are the axum-normalized forms (they already use axum's `{param}`
/// capture syntax and match the vendored-contract normalization).
pub const REAL_ROUTES: &[(&str, &str)] = &[
    ("get", "/System/Info"),
    ("get", "/System/Info/Public"),
    ("post", "/Users/AuthenticateByName"),
    ("get", "/Users/Me"),
    ("get", "/UserViews"),
    ("get", "/Items"),
    ("delete", "/Items"),
    ("get", "/Items/Counts"),
    ("get", "/Items/{itemId}"),
    ("post", "/Items/{itemId}"),
    ("delete", "/Items/{itemId}"),
    ("get", "/Items/{itemId}/Ancestors"),
    ("post", "/Items/{itemId}/ContentType"),
    ("post", "/Items/{itemId}/Refresh"),
    ("get", "/Items/{itemId}/PlaybackInfo"),
    ("post", "/Items/{itemId}/PlaybackInfo"),
    ("get", "/Videos/{itemId}/stream"),
    ("head", "/Videos/{itemId}/stream"),
    ("get", "/Items/{itemId}/Images/{imageType}"),
    ("head", "/Items/{itemId}/Images/{imageType}"),
    // Batch 1 — by-name browse foundation.
    ("get", "/Genres"),
    ("get", "/Genres/{genreName}"),
    ("get", "/MusicGenres"),
    ("get", "/MusicGenres/{genreName}"),
    ("get", "/Studios"),
    ("get", "/Studios/{name}"),
    ("get", "/Persons"),
    ("get", "/Persons/{name}"),
    ("get", "/Artists"),
    ("get", "/Artists/AlbumArtists"),
    // The vendored `/Artists/{name}` normalizes to `{itemId}` — the position's
    // first-seen param name across the table (see `routes::normalize_contract_path`).
    ("get", "/Artists/{itemId}"),
    ("get", "/Years"),
    ("get", "/Years/{year}"),
    // Batch 3 — filters, suggestions, instant-mix, similar/recommendations.
    ("get", "/Items/Filters"),
    ("get", "/Items/Filters2"),
    ("get", "/Items/Suggestions"),
    ("get", "/Songs/{itemId}/InstantMix"),
    ("get", "/Albums/{itemId}/InstantMix"),
    ("get", "/Playlists/{itemId}/InstantMix"),
    ("get", "/Artists/InstantMix"),
    ("get", "/Artists/{itemId}/InstantMix"),
    ("get", "/Items/{itemId}/InstantMix"),
    ("get", "/MusicGenres/InstantMix"),
    // The vendored `/MusicGenres/{name}/InstantMix` normalizes to `{genreName}`
    // (the position's first-seen param name, from Batch 1's `/MusicGenres/{genreName}`).
    ("get", "/MusicGenres/{genreName}/InstantMix"),
    ("get", "/Movies/Recommendations"),
    ("get", "/Trailers"),
    ("get", "/Search/Hints"),
    // Batch 4 — user library + user items + play-state flags.
    ("post", "/UserFavoriteItems/{itemId}"),
    ("delete", "/UserFavoriteItems/{itemId}"),
    ("post", "/UserItems/{itemId}/Rating"),
    ("delete", "/UserItems/{itemId}/Rating"),
    ("get", "/UserItems/{itemId}/UserData"),
    ("post", "/UserItems/{itemId}/UserData"),
    ("get", "/UserItems/Resume"),
    ("get", "/Items/Root"),
    ("get", "/Items/Latest"),
    ("get", "/Items/{itemId}/LocalTrailers"),
    ("get", "/Items/{itemId}/SpecialFeatures"),
    ("get", "/Items/{itemId}/Intros"),
    ("get", "/Items/{itemId}/CriticReviews"),
    // Batch 5 — Playstate + Session playback reporting.
    ("post", "/UserPlayedItems/{itemId}"),
    ("delete", "/UserPlayedItems/{itemId}"),
    ("post", "/Sessions/Playing"),
    ("post", "/Sessions/Playing/Progress"),
    ("post", "/Sessions/Playing/Ping"),
    ("post", "/Sessions/Playing/Stopped"),
    ("post", "/PlayingItems/{itemId}"),
    ("delete", "/PlayingItems/{itemId}"),
    ("post", "/PlayingItems/{itemId}/Progress"),
    ("get", "/Sessions"),
    ("post", "/Sessions/{sessionId}/Viewing"),
    ("post", "/Sessions/{sessionId}/Playing"),
    ("post", "/Sessions/{sessionId}/Playing/{command}"),
    ("post", "/Sessions/{sessionId}/System/{command}"),
    ("post", "/Sessions/{sessionId}/Command/{command}"),
    ("post", "/Sessions/{sessionId}/Command"),
    ("post", "/Sessions/{sessionId}/Message"),
    ("post", "/Sessions/{sessionId}/User/{userId}"),
    ("delete", "/Sessions/{sessionId}/User/{userId}"),
    ("post", "/Sessions/Capabilities"),
    ("post", "/Sessions/Capabilities/Full"),
    ("post", "/Sessions/Viewing"),
    ("post", "/Sessions/Logout"),
    ("get", "/Auth/Providers"),
    ("get", "/Auth/PasswordResetProviders"),
    // Batch 6 — Users admin + Startup + QuickConnect.
    ("get", "/Users"),
    ("post", "/Users"),
    ("get", "/Users/Public"),
    ("get", "/Users/{userId}"),
    ("delete", "/Users/{userId}"),
    ("post", "/Users/New"),
    ("post", "/Users/{userId}/Policy"),
    ("post", "/Users/Configuration"),
    ("post", "/Users/Password"),
    ("post", "/Users/AuthenticateWithQuickConnect"),
    ("post", "/Users/ForgotPassword"),
    ("post", "/Users/ForgotPassword/Pin"),
    ("post", "/Startup/Complete"),
    ("get", "/Startup/Configuration"),
    ("post", "/Startup/Configuration"),
    ("post", "/Startup/RemoteAccess"),
    ("get", "/Startup/User"),
    ("post", "/Startup/User"),
    ("get", "/Startup/FirstUser"),
    ("get", "/QuickConnect/Enabled"),
    ("post", "/QuickConnect/Initiate"),
    ("get", "/QuickConnect/Connect"),
    ("post", "/QuickConnect/Authorize"),
    // Batch 7 — Playlists + Collections.
    ("post", "/Playlists"),
    // The vendored `/Playlists/{playlistId}` normalizes to `{itemId}` — the
    // position's first-seen param name (from Batch 3's `/Playlists/{itemId}/InstantMix`).
    ("get", "/Playlists/{itemId}"),
    ("post", "/Playlists/{itemId}"),
    ("get", "/Playlists/{itemId}/Items"),
    ("post", "/Playlists/{itemId}/Items"),
    ("delete", "/Playlists/{itemId}/Items"),
    // The move route's `{playlistId}` + `{itemId}` both normalize to `{itemId}`.
    ("post", "/Playlists/{itemId}/Items/{itemId}/Move/{newIndex}"),
    ("get", "/Playlists/{itemId}/Users"),
    ("get", "/Playlists/{itemId}/Users/{userId}"),
    ("post", "/Playlists/{itemId}/Users/{userId}"),
    ("delete", "/Playlists/{itemId}/Users/{userId}"),
    ("post", "/Collections"),
    ("post", "/Collections/{collectionId}/Items"),
    ("delete", "/Collections/{collectionId}/Items"),
    // Batch 8 — TV shows: next-up, upcoming, seasons/episodes, similar.
    ("get", "/Shows/NextUp"),
    ("get", "/Shows/Upcoming"),
    // The vendored `/Shows/{seriesId}/…` paths normalize to `{itemId}` — the
    // position's first-seen param name (from `/Shows/{itemId}/Similar`).
    ("get", "/Shows/{itemId}/Similar"),
    ("get", "/Shows/{itemId}/Episodes"),
    ("get", "/Shows/{itemId}/Seasons"),
    // Batch 9 — image variants (item / by-name / user / remote), read side.
    // Item image infos + serving (the two base item-image entries live above in
    // First-Light; these add the indexed, long-parametrized, and infos routes).
    ("get", "/Items/{itemId}/Images"),
    ("get", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    ("head", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    (
        "get",
        "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
    ),
    (
        "head",
        "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
    ),
    // By-name images. The `{name}` segment normalizes per the vendored table's
    // first-seen name at that position: Genres/MusicGenres → `{genreName}`,
    // Studios/Persons → `{name}`, Artists → `{itemId}`.
    ("get", "/Genres/{genreName}/Images/{imageType}"),
    ("head", "/Genres/{genreName}/Images/{imageType}"),
    ("get", "/Genres/{genreName}/Images/{imageType}/{imageIndex}"),
    (
        "head",
        "/Genres/{genreName}/Images/{imageType}/{imageIndex}",
    ),
    ("get", "/MusicGenres/{genreName}/Images/{imageType}"),
    ("head", "/MusicGenres/{genreName}/Images/{imageType}"),
    (
        "get",
        "/MusicGenres/{genreName}/Images/{imageType}/{imageIndex}",
    ),
    (
        "head",
        "/MusicGenres/{genreName}/Images/{imageType}/{imageIndex}",
    ),
    ("get", "/Studios/{name}/Images/{imageType}"),
    ("head", "/Studios/{name}/Images/{imageType}"),
    ("get", "/Studios/{name}/Images/{imageType}/{imageIndex}"),
    ("head", "/Studios/{name}/Images/{imageType}/{imageIndex}"),
    ("get", "/Persons/{name}/Images/{imageType}"),
    ("head", "/Persons/{name}/Images/{imageType}"),
    ("get", "/Persons/{name}/Images/{imageType}/{imageIndex}"),
    ("head", "/Persons/{name}/Images/{imageType}/{imageIndex}"),
    ("get", "/Artists/{itemId}/Images/{imageType}/{imageIndex}"),
    ("head", "/Artists/{itemId}/Images/{imageType}/{imageIndex}"),
    // User profile image (serve + clear).
    ("get", "/UserImage"),
    ("head", "/UserImage"),
    ("delete", "/UserImage"),
    // Remote (provider) images.
    ("get", "/Items/{itemId}/RemoteImages"),
    ("get", "/Items/{itemId}/RemoteImages/Providers"),
    ("post", "/Items/{itemId}/RemoteImages/Download"),
    // Batch 10 — Videos + Audio direct streaming, Universal, MediaInfo.
    // Progressive streams: `Static=true` is served from the source it names;
    // anything else, and a disc folder, is transcoded
    // (`streaming::static_or_transcode`). The HLS routes follow.
    // The vendored `stream.{container}` segment normalizes to `{container}` — a
    // single param capture at that position (see `routes::normalize_contract_path`).
    ("get", "/Videos/{itemId}/{container}"),
    ("head", "/Videos/{itemId}/{container}"),
    ("get", "/Audio/{itemId}/stream"),
    ("head", "/Audio/{itemId}/stream"),
    ("get", "/Audio/{itemId}/{container}"),
    ("head", "/Audio/{itemId}/{container}"),
    ("get", "/Audio/{itemId}/universal"),
    ("head", "/Audio/{itemId}/universal"),
    // Media download (LibraryController.GetDownload).
    ("get", "/Items/{itemId}/Download"),
    // Version-group management + additional parts.
    ("get", "/Videos/{itemId}/AdditionalParts"),
    ("post", "/Videos/MergeVersions"),
    ("delete", "/Videos/{itemId}/AlternateSources"),
    // HLS / dynamic-transcode streaming (DynamicHlsController +
    // HlsSegmentController + VideoAttachmentsController). Playlists, dynamic
    // segments, the legacy segment/playlist serve, stop-encoding, and attachment
    // serve — wired to the real transcode runtime + ferrofin-hls generator via the
    // `HlsStreamManager` seam. Normalized axum paths (the `.container`/`.m3u8`
    // literals are dropped from multi-param segments; `stream.m3u8` /
    // `stream.{aac,mp3}` keep their literal trailing segment). The
    // `stream.{container}` transcode branch reuses the already-real
    // `/Videos|Audio/{itemId}/{container}` + `/Audio/{itemId}/universal` routes.
    ("get", "/Videos/{itemId}/master.m3u8"),
    ("head", "/Videos/{itemId}/master.m3u8"),
    ("get", "/Videos/{itemId}/main.m3u8"),
    ("get", "/Videos/{itemId}/live.m3u8"),
    ("get", "/Videos/{itemId}/hls1/{playlistId}/{segmentId}"),
    ("get", "/Videos/{itemId}/hls/{playlistId}/{segmentId}"),
    ("get", "/Videos/{itemId}/hls/{playlistId}/stream.m3u8"),
    ("get", "/Audio/{itemId}/master.m3u8"),
    ("head", "/Audio/{itemId}/master.m3u8"),
    ("get", "/Audio/{itemId}/main.m3u8"),
    ("get", "/Audio/{itemId}/hls1/{playlistId}/{segmentId}"),
    ("get", "/Audio/{itemId}/hls/{segmentId}/stream.aac"),
    ("get", "/Audio/{itemId}/hls/{segmentId}/stream.mp3"),
    ("delete", "/Videos/ActiveEncodings"),
    // Attachment serve normalizes `{videoId}/{mediaSourceId}` → `{itemId}/{container}`.
    ("get", "/Videos/{itemId}/{container}/Attachments/{index}"),
    // Live streams + bitrate test (MediaInfoController).
    ("post", "/LiveStreams/Open"),
    ("post", "/LiveStreams/Close"),
    ("get", "/Playback/BitrateTest"),
    // Backup: list/inspect/create/restore DB + config archives.
    ("get", "/Backup"),
    ("get", "/Backup/Manifest"),
    ("post", "/Backup/Create"),
    ("post", "/Backup/Restore"),
    // Channels (empty — no channel providers exist without plugins).
    ("get", "/Channels"),
    ("get", "/Channels/Features"),
    ("get", "/Channels/{channelId}/Features"),
    ("get", "/Channels/{channelId}/Items"),
    ("get", "/Channels/Items/Latest"),
    // Batch 11 — Subtitles + Lyrics + MediaSegments + Trickplay.
    // Media segments (read). The `SegmentEditor` plugin's `/MediaSegmentsApi/*`
    // write routes are served by the intro-skipper extension (listed below).
    ("get", "/MediaSegments/{itemId}"),
    // Trickplay playlist + tile. The `{index}.jpg` segment normalizes to a bare
    // `{index}` capture (the `.jpg` literal is dropped).
    ("get", "/Videos/{itemId}/Trickplay/{width}/tiles.m3u8"),
    ("get", "/Videos/{itemId}/Trickplay/{width}/{index}"),
    // Lyrics (get/upload/delete + remote search/download/fetch).
    ("get", "/Audio/{itemId}/Lyrics"),
    ("post", "/Audio/{itemId}/Lyrics"),
    ("delete", "/Audio/{itemId}/Lyrics"),
    ("get", "/Audio/{itemId}/RemoteSearch/Lyrics"),
    ("post", "/Audio/{itemId}/RemoteSearch/Lyrics/{lyricId}"),
    ("get", "/Providers/Lyrics/{lyricId}"),
    // Subtitles (delete stored / upload / remote search+download / fetch). The
    // two `/Items/{itemId}/RemoteSearch/Subtitles/{X}` routes normalize to the
    // same `{language}` path but differ by method (GET search vs POST download).
    ("post", "/Videos/{itemId}/Subtitles"),
    ("delete", "/Videos/{itemId}/Subtitles/{index}"),
    ("get", "/Items/{itemId}/RemoteSearch/Subtitles/{language}"),
    ("post", "/Items/{itemId}/RemoteSearch/Subtitles/{language}"),
    ("get", "/Providers/Subtitles/Subtitles/{subtitleId}"),
    ("post", "/Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo"),
    // On-the-fly subtitle conversion (SubtitleEncoder seam) + FallbackFont
    // (encoding-options config seam + FileSystem). The `Stream.{format}` routes
    // normalize to a `{routeFormat}` capture; the ticks route adds a second one.
    (
        "get",
        "/Videos/{itemId}/{container}/Subtitles/{index}/subtitles.m3u8",
    ),
    (
        "get",
        "/Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}",
    ),
    (
        "get",
        "/Videos/{itemId}/{container}/Subtitles/{index}/{routeFormat}/{routeFormat}",
    ),
    ("get", "/FallbackFont/Fonts"),
    ("get", "/FallbackFont/Fonts/{name}"),
    // Batch 12 — Devices + ApiKeys + ClientLog.
    ("get", "/Devices"),
    ("delete", "/Devices"),
    ("get", "/Devices/Info"),
    ("get", "/Devices/Options"),
    ("post", "/Devices/Options"),
    ("get", "/Auth/Keys"),
    ("post", "/Auth/Keys"),
    ("delete", "/Auth/Keys/{key}"),
    ("post", "/ClientLog/Document"),
    // Batch 13 — System admin + Configuration + Branding + Localization +
    // DisplayPreferences + ActivityLog + Dashboard + Environment + TimeSync.
    // System info/lifecycle/logs/endpoint (Info + Info/Public are First-Light).
    ("get", "/System/Info/Storage"),
    ("get", "/System/Ping"),
    ("post", "/System/Ping"),
    ("post", "/System/Restart"),
    ("post", "/System/Shutdown"),
    ("get", "/System/Logs"),
    ("get", "/System/Logs/Log"),
    ("get", "/System/Endpoint"),
    // Configuration (read/write + named + metadata defaults + branding write).
    ("get", "/System/Configuration"),
    ("post", "/System/Configuration"),
    ("get", "/System/Configuration/MetadataOptions/Default"),
    ("post", "/System/Configuration/Branding"),
    ("get", "/System/Configuration/{key}"),
    ("post", "/System/Configuration/{key}"),
    // Activity log.
    ("get", "/System/ActivityLog/Entries"),
    // Branding reads (the Splashscreen GET/POST/DELETE rows are further down).
    ("get", "/Branding/Configuration"),
    ("get", "/Branding/Css"),
    ("get", "/Branding/Css.css"),
    // Localization.
    ("get", "/Localization/Cultures"),
    ("get", "/Localization/Countries"),
    ("get", "/Localization/ParentalRatings"),
    ("get", "/Localization/Options"),
    // Display preferences.
    ("get", "/DisplayPreferences/{displayPreferencesId}"),
    ("post", "/DisplayPreferences/{displayPreferencesId}"),
    // Dashboard configuration pages.
    ("get", "/web/ConfigurationPages"),
    ("get", "/web/ConfigurationPage"),
    // Environment filesystem browse.
    ("get", "/Environment/DirectoryContents"),
    ("post", "/Environment/ValidatePath"),
    ("get", "/Environment/Drives"),
    ("get", "/Environment/NetworkShares"),
    ("get", "/Environment/ParentPath"),
    ("get", "/Environment/DefaultDirectoryBrowser"),
    // Time sync.
    ("get", "/GetUtcTime"),
    // Batch 14 — Library reads/serve/scan + item external-id descriptors.
    // Theme media (songs/videos/combined), the original-file serve, and the
    // library-scan trigger. See `handlers::library` / `handlers::item_lookup`.
    ("get", "/Items/{itemId}/ThemeSongs"),
    ("get", "/Items/{itemId}/ThemeVideos"),
    ("get", "/Items/{itemId}/ThemeMedia"),
    ("get", "/Items/{itemId}/File"),
    ("post", "/Library/Refresh"),
    ("get", "/Items/{itemId}/ExternalIdInfos"),
    // Batch 4 — remote metadata search + apply (`ItemLookupController`). Each
    // typed search route collapses its `RemoteSearchQuery<XInfo>` into the
    // object-safe `ProviderManager::remote_search` seam, which fans out over
    // the registered fetchers (TMDB/TVDB/OMDb/MusicBrainz/TheAudioDb). Apply
    // replaces the item's ids with the chosen result's and refreshes it: a
    // file item or folder through the library scan of its path, anything
    // else through `refresh_full_item`.
    ("post", "/Items/RemoteSearch/Movie"),
    ("post", "/Items/RemoteSearch/Trailer"),
    ("post", "/Items/RemoteSearch/MusicVideo"),
    ("post", "/Items/RemoteSearch/Series"),
    ("post", "/Items/RemoteSearch/BoxSet"),
    ("post", "/Items/RemoteSearch/MusicArtist"),
    ("post", "/Items/RemoteSearch/MusicAlbum"),
    ("post", "/Items/RemoteSearch/Person"),
    ("post", "/Items/RemoteSearch/Book"),
    ("post", "/Items/RemoteSearch/Apply/{itemId}"),
    // Batch 2 (this unit) — filesystem-monitor change-report webhooks
    // (`LibraryController.PostUpdated{Series,Movies,Media}`). Each selects the
    // affected items (Series by TVDB id; Movies by IMDb/TMDb id; Media by the
    // supplied update paths) and reports every path to the `LibraryMonitor` seam
    // on `AppState`. See `handlers::library`.
    ("post", "/Library/Series/Added"),
    ("post", "/Library/Series/Updated"),
    ("post", "/Library/Movies/Added"),
    ("post", "/Library/Movies/Updated"),
    ("post", "/Library/Media/Updated"),
    // Batch 15 — ScheduledTasks read/run.
    // List, fetch-by-id, and manual run-now. Cancel and the trigger config are
    // listed further down.
    ("get", "/ScheduledTasks"),
    ("get", "/ScheduledTasks/{taskId}"),
    ("post", "/ScheduledTasks/Running/{taskId}"),
    // Batch 16 — similar items, image writes, task cancel and triggers, the
    // metadata editor and view grouping options.
    // Similar-items aliases (`LibraryController.GetSimilarItems`); the
    // `Shows/…/Similar` row sits in Batch 8, though `handlers::similar` serves it.
    ("get", "/Albums/{itemId}/Similar"),
    ("get", "/Artists/{itemId}/Similar"),
    ("get", "/Items/{itemId}/Similar"),
    ("get", "/Movies/{itemId}/Similar"),
    ("get", "/Trailers/{itemId}/Similar"),
    // Image write side (`ImageController` upload/delete). The indexed HEAD-Genres
    // and GET-MusicGenres by-name *read* variants are already listed above in the
    // by-name image block; do not re-add them here or REAL_ROUTES gains duplicate
    // rows (they are harmless to the router, which mounts by handler membership,
    // but they inflate the route count and mislead the contract accounting).
    ("post", "/Items/{itemId}/Images/{imageType}"),
    ("delete", "/Items/{itemId}/Images/{imageType}"),
    ("post", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    ("delete", "/Items/{itemId}/Images/{imageType}/{imageIndex}"),
    (
        "post",
        "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index",
    ),
    ("post", "/UserImage"),
    // Scheduler cancel + trigger-config (`ScheduledTasksController`).
    ("delete", "/ScheduledTasks/Running/{taskId}"),
    ("post", "/ScheduledTasks/{taskId}/Triggers"),
    // Metadata-editor descriptor + user-view grouping options.
    ("get", "/Items/{itemId}/MetadataEditor"),
    ("get", "/UserViews/GroupingOptions"),
    // Batch 6 — portable extras: TMDb client image configuration
    // (`TmdbController`), TMDb's live `/configuration`.
    // TODO(parity, gl-1962): open work item, not an accepted divergence: the
    // TMDb lookups' own `EnsureClientConfigAsync`, the fetched `SecureBaseUrl`
    // and the settings page reading back the reset size.
    ("get", "/Tmdb/ClientConfiguration"),
    // MergeVersions plugin — bulk merge/split of duplicate versions across the
    // whole library, ported onto the core `PrimaryVersionId` version-group seam
    // (the same `LibraryManager` merge/split logic that backs the in-tree
    // `POST /Videos/MergeVersions`); no dynamic plugin host required. The
    // parameterless routes each scan the library. See `handlers::merge_versions`.
    ("post", "/MergeVersions/MergeMovies"),
    ("post", "/MergeVersions/SplitMovies"),
    ("post", "/MergeVersions/MergeEpisodes"),
    ("post", "/MergeVersions/SplitEpisodes"),
    // The third-party PLUGIN routes with no core-Jellyfin controller
    // (`/Episode/{Id}/Timestamps`, `/MediaSegmentsApi/*`) are served by the
    // compiled-in intro-skipper extension — see `EXTENSION_ROUTES` below.
    // Library structure — the media-folder listing (`LibraryController`).
    ("get", "/Library/MediaFolders"),
    // Batch 1 (this unit) — Library admin / virtual folders. The
    // filesystem-backed `LibraryStructureController` CRUD + the two
    // `LibraryController` structure reads, over the `VirtualFolderManager` seam
    // (see `handlers::library_structure` / `handlers::library`).
    // `AvailableOptions` lists the registered metadata, image, subtitle, lyric
    // and media-segment providers.
    ("get", "/Library/VirtualFolders"),
    ("post", "/Library/VirtualFolders"),
    ("delete", "/Library/VirtualFolders"),
    ("post", "/Library/VirtualFolders/Name"),
    ("post", "/Library/VirtualFolders/LibraryOptions"),
    ("post", "/Library/VirtualFolders/Paths"),
    ("post", "/Library/VirtualFolders/Paths/Update"),
    ("delete", "/Library/VirtualFolders/Paths"),
    ("get", "/Library/PhysicalPaths"),
    ("get", "/Libraries/AvailableOptions"),
    // Branding splashscreen (`ImageController`).
    ("get", "/Branding/Splashscreen"),
    ("post", "/Branding/Splashscreen"),
    ("delete", "/Branding/Splashscreen"),
    // Plugins — the plugin-manager surface (`PluginsController` +
    // `PackageController`) over the plugin registry: compiled-in (Tier 1a)
    // plugins and the WASM (Tier 1b) plugins the host loaded. Reads,
    // enable/disable, config, the repository list, and WASM install and
    // uninstall are real; a compiled-in plugin refuses both. See
    // `handlers::plugins`.
    ("get", "/Plugins"),
    ("get", "/Plugins/{pluginId}/Configuration"),
    ("post", "/Plugins/{pluginId}/Configuration"),
    ("post", "/Plugins/{pluginId}/{version}/Enable"),
    ("post", "/Plugins/{pluginId}/{version}/Disable"),
    ("delete", "/Plugins/{pluginId}"),
    ("delete", "/Plugins/{pluginId}/{version}"),
    ("get", "/Plugins/{pluginId}/{version}/Image"),
    ("post", "/Plugins/{pluginId}/Manifest"),
    ("get", "/Repositories"),
    ("post", "/Repositories"),
    ("get", "/Packages"),
    ("get", "/Packages/{name}"),
    ("post", "/Packages/Installed/{name}"),
    ("delete", "/Packages/Installing/{packageId}"),
    // Live TV (`LiveTvController`): reads, tuner and listing-provider
    // configuration, and the DVR timers, over the `LiveTvManager` (see
    // `handlers::live_tv`).
    ("get", "/LiveTv/Info"),
    ("get", "/LiveTv/GuideInfo"),
    ("get", "/LiveTv/Channels"),
    ("get", "/LiveTv/Channels/{channelId}"),
    ("get", "/LiveTv/Programs"),
    ("post", "/LiveTv/Programs"),
    ("get", "/LiveTv/Programs/{programId}"),
    ("get", "/LiveTv/Programs/Recommended"),
    ("get", "/LiveTv/Recordings"),
    ("get", "/LiveTv/Recordings/{recordingId}"),
    ("delete", "/LiveTv/Recordings/{recordingId}"),
    ("get", "/LiveTv/Recordings/Folders"),
    ("get", "/LiveTv/Recordings/Groups"),
    ("get", "/LiveTv/Recordings/Groups/{groupId}"),
    ("get", "/LiveTv/Recordings/Series"),
    ("get", "/LiveTv/LiveRecordings/{recordingId}/stream"),
    ("get", "/LiveTv/LiveStreamFiles/{streamId}/{container}"),
    ("get", "/LiveTv/Timers"),
    ("post", "/LiveTv/Timers"),
    ("get", "/LiveTv/Timers/{timerId}"),
    ("post", "/LiveTv/Timers/{timerId}"),
    ("delete", "/LiveTv/Timers/{timerId}"),
    ("get", "/LiveTv/Timers/Defaults"),
    ("get", "/LiveTv/SeriesTimers"),
    ("post", "/LiveTv/SeriesTimers"),
    ("get", "/LiveTv/SeriesTimers/{timerId}"),
    ("post", "/LiveTv/SeriesTimers/{timerId}"),
    ("delete", "/LiveTv/SeriesTimers/{timerId}"),
    ("get", "/LiveTv/ChannelMappingOptions"),
    ("post", "/LiveTv/ChannelMappings"),
    ("post", "/LiveTv/ListingProviders"),
    ("delete", "/LiveTv/ListingProviders"),
    ("get", "/LiveTv/ListingProviders/Default"),
    ("get", "/LiveTv/ListingProviders/SchedulesDirect/Countries"),
    ("get", "/LiveTv/ListingProviders/Lineups"),
    ("post", "/LiveTv/TunerHosts"),
    ("delete", "/LiveTv/TunerHosts"),
    ("get", "/LiveTv/TunerHosts/Types"),
    ("get", "/LiveTv/Tuners/Discover"),
    ("get", "/LiveTv/Tuners/Discvover"),
    ("post", "/LiveTv/Tuners/{tunerId}/Reset"),
    // SyncPlay — synchronized group playback.
    ("post", "/SyncPlay/New"),
    ("post", "/SyncPlay/Join"),
    ("post", "/SyncPlay/Leave"),
    ("get", "/SyncPlay/List"),
    ("get", "/SyncPlay/{id}"),
    ("post", "/SyncPlay/SetNewQueue"),
    ("post", "/SyncPlay/SetPlaylistItem"),
    ("post", "/SyncPlay/RemoveFromPlaylist"),
    ("post", "/SyncPlay/MovePlaylistItem"),
    ("post", "/SyncPlay/Queue"),
    ("post", "/SyncPlay/Unpause"),
    ("post", "/SyncPlay/Pause"),
    ("post", "/SyncPlay/Stop"),
    ("post", "/SyncPlay/Seek"),
    ("post", "/SyncPlay/Buffering"),
    ("post", "/SyncPlay/Ready"),
    ("post", "/SyncPlay/SetIgnoreWait"),
    ("post", "/SyncPlay/NextItem"),
    ("post", "/SyncPlay/PreviousItem"),
    ("post", "/SyncPlay/SetRepeatMode"),
    ("post", "/SyncPlay/SetShuffleMode"),
    ("post", "/SyncPlay/Ping"),
    // Intro Skipper extension — the plugin's five controllers plus the
    // FileTransformation registration hook it depends on. See
    // `handlers::intro_skipper`. Paths are the contract-canonical forms
    // (`/MediaSegmentsApi/{segmentId}` canonicalizes to `{itemId}`).
    ("get", "/Episode/{Id}/Timestamps"),
    ("post", "/Episode/{Id}/Timestamps"),
    ("get", "/Episode/{Id}/IntroSkipperSegments"),
    ("post", "/Intros/EraseTimestamps"),
    ("post", "/Intros/RebuildDatabase"),
    ("get", "/MediaSegmentsApi"),
    ("post", "/MediaSegmentsApi/{itemId}"),
    ("delete", "/MediaSegmentsApi/{itemId}"),
    ("post", "/SkipButtonCss/InjectCss"),
    ("post", "/SkipButtonCss/UpdateSkipDuration"),
    ("get", "/IntroSkipper"),
    ("get", "/IntroSkipper/SupportBundle"),
    // NOTE: the runtime plugins' URL space `/Plugins/{pluginId}/web/{*path}`
    // is registered by handlers::plugins but deliberately NOT listed here —
    // REAL_ROUTES rows must be vendored-contract operations, and that route
    // is a Ferrofin extension (like /health), outside the Jellyfin spec.
    ("get", "/Intros/AnalyzerActions/{SeasonId}"),
    ("post", "/Intros/AnalyzerActions/UpdateSeason"),
    ("get", "/Intros/Show/{SeriesId}/{SeasonId}"),
    ("delete", "/Intros/Show/{SeriesId}/{SeasonId}"),
    ("post", "/Intros/ScanSeason/{SeriesId}/{SeasonId}"),
    ("get", "/Intros/ScanStatus"),
    ("post", "/FileTransformation/RegisterTransformation"),
];

/// `(method, path, extension-id)` for every route a compiled-in extension
/// registers that is **not a contract operation**: a ported plugin's own
/// controller, which the vendored spec does not describe.
///
/// They are in neither [`REAL_ROUTES`] nor [`EXTENSION_ROUTES`] (contract
/// operations only) and carry no [`VERIFIED`] row; each ported plugin's
/// comparison with its upstream is recorded in `docs/PLUGINS_UPSTREAM.md`, and
/// Ferrofin's own Single Sign-On plugin has none to compare with. Like every
/// ASP.NET route they are matched ignoring case
/// ([`canonicalize_path`](crate::routes::canonicalize_path) reads this list):
/// a plugin's settings page calls them as it spells them.
pub const PLUGIN_ROUTES: &[(&str, &str, &str)] = &[
    // LDAP-Auth plugin (see handlers::ldap).
    ("post", "/Ldap/TestServerBind", "ldap-auth"),
    ("post", "/Ldap/TestLdapFilters", "ldap-auth"),
    ("post", "/Ldap/LdapUserSearch", "ldap-auth"),
    // JavaScript Injector plugin (see handlers::javascript_injector).
    (
        "get",
        "/JavaScriptInjector/vendor/{fileName}",
        "javascript-injector",
    ),
    (
        "get",
        "/JavaScriptInjector/Configuration/configPage.css",
        "javascript-injector",
    ),
    (
        "get",
        "/JavaScriptInjector/public.js",
        "javascript-injector",
    ),
    (
        "get",
        "/JavaScriptInjector/private.js",
        "javascript-injector",
    ),
    // Intro Skipper 12.0's routes outside the contract (see
    // handlers::intro_skipper). Upstream's `DisabledItems` GET names the
    // segment `{SeasonId}`; the router binds one name per path.
    ("get", "/Intros/DisabledItems/{ItemId}", "intro-skipper"),
    ("put", "/Intros/DisabledItems/{ItemId}", "intro-skipper"),
    ("delete", "/Intros/DisabledItems/{ItemId}", "intro-skipper"),
    ("get", "/IntroSkipper/SupportBundle/Json", "intro-skipper"),
    ("post", "/IntroSkipper/Configuration/Reset", "intro-skipper"),
    ("post", "/Intros/RecheckAnalysis", "intro-skipper"),
    ("get", "/Intros/ScanStatus/{SeasonId}", "intro-skipper"),
    (
        "get",
        "/Intros/AnalysisOverrides/{SeasonId}",
        "intro-skipper",
    ),
    (
        "post",
        "/Intros/AnalysisOverrides/UpdateSeason",
        "intro-skipper",
    ),
    // 12.0's segment editor: the plural segments API (`SegmentsController`)
    // and the editor image of `SegmentEditorController`, whose path the
    // contract's `/MediaSegmentsApi/{segmentId}` rows share.
    ("get", "/Episode/{itemId}/Segments", "intro-skipper"),
    ("post", "/Episode/{itemId}/Segments", "intro-skipper"),
    (
        "put",
        "/Episode/{itemId}/Segments/{segmentId}",
        "intro-skipper",
    ),
    (
        "delete",
        "/Episode/{itemId}/Segments/{segmentId}",
        "intro-skipper",
    ),
    (
        "post",
        "/Episode/{itemId}/Segments/{segmentId}/Restore",
        "intro-skipper",
    ),
    ("get", "/MediaSegmentsApi/{itemId}", "intro-skipper"),
    ("put", "/MediaSegmentsApi/{itemId}", "intro-skipper"),
    // Single Sign-On plugin (see handlers::sso): Ferrofin's own, with no
    // upstream to compare with (D15).
    ("get", "/sso/admin/oidc/providers", "sso"),
    ("put", "/sso/admin/oidc/providers/{provider}", "sso"),
    ("delete", "/sso/admin/oidc/providers/{provider}", "sso"),
    ("get", "/sso/oidc/{provider}/start", "sso"),
    ("get", "/sso/oidc/{provider}/callback", "sso"),
    ("post", "/sso/oidc/exchange", "sso"),
    ("get", "/sso/quickconnect", "sso"),
    ("post", "/sso/quickconnect", "sso"),
    ("get", "/sso/link", "sso"),
    ("get", "/sso/links", "sso"),
    ("delete", "/sso/links/{provider}", "sso"),
    ("post", "/sso/oidc/{provider}/link", "sso"),
    ("get", "/sso/admin/links", "sso"),
    ("post", "/sso/admin/links", "sso"),
    ("delete", "/sso/admin/links", "sso"),
];

/// Every path a handler registers that is neither a contract route nor in
/// [`PLUGIN_ROUTES`]: the obsolete routes upstream leaves out of its OpenAPI
/// document (`/Users/{userId}/Items`, …), extension extras, and Ferrofin's own.
///
/// ASP.NET matches every route ignoring case, so
/// [`canonicalize_path`](crate::routes::canonicalize_path) reads this list
/// too; a test in `routes.rs` keeps it in step with the handlers' route calls.
pub const UNLISTED_ROUTES: &[&str] = &[
    "/Ferrofin/Settings",
    "/Intros/DisabledEpisodes/Update",
    "/Intros/DisabledEpisodes/{SeasonId}",
    "/Intros/ExcludedTimestamps/Clear",
    "/Intros/Show/{MovieId}",
    "/Items/{itemId}/Collections",
    "/MediaSegments/Provider/{providerId}",
    "/Plugins/{pluginId}/web/{*path}",
    "/Users/{userId}/Authenticate",
    "/Users/{userId}/Configuration",
    "/Users/{userId}/FavoriteItems/{itemId}",
    "/Users/{userId}/GroupingOptions",
    "/Users/{userId}/Images/{imageType}",
    "/Users/{userId}/Images/{imageType}/{imageIndex}",
    "/Users/{userId}/Items",
    "/Users/{userId}/Items/Latest",
    "/Users/{userId}/Items/Resume",
    "/Users/{userId}/Items/Root",
    "/Users/{userId}/Items/{itemId}",
    "/Users/{userId}/Items/{itemId}/Intros",
    "/Users/{userId}/Items/{itemId}/LocalTrailers",
    "/Users/{userId}/Items/{itemId}/Rating",
    "/Users/{userId}/Items/{itemId}/SpecialFeatures",
    "/Users/{userId}/Items/{itemId}/UserData",
    "/Users/{userId}/Password",
    "/Users/{userId}/PlayedItems/{itemId}",
    "/Users/{userId}/PlayingItems/{itemId}",
    "/Users/{userId}/PlayingItems/{itemId}/Progress",
    "/Users/{userId}/Suggestions",
    "/Users/{userId}/Views",
    "/embywebsocket",
    "/socket",
];

/// `(method, path, extension-id)` for every route owned by a **compiled-in
/// extension** (`ferrofin-extensions`); core routes are everything in
/// [`REAL_ROUTES`] not listed here.
///
/// This is the machine-readable ownership manifest, so "how complete is core
/// Ferrofin" is separable from "how complete is each extension" (the parity
/// printout in `tests/contract_superset.rs` reads it). Extension authors
/// update ONE place: add the route here and to `REAL_ROUTES`; the compile-time
/// assertion below catches an entry that drifts from (or never lands in)
/// `REAL_ROUTES`.
///
/// Paths are the contract-canonical forms, verbatim from `REAL_ROUTES`
/// (e.g. `/MediaSegmentsApi/{segmentId}` canonicalizes to `{itemId}`).
pub const EXTENSION_ROUTES: &[(&str, &str, &str)] = &[
    // MergeVersions plugin (see handlers::merge_versions).
    ("post", "/MergeVersions/MergeMovies", "merge-versions"),
    ("post", "/MergeVersions/SplitMovies", "merge-versions"),
    ("post", "/MergeVersions/MergeEpisodes", "merge-versions"),
    ("post", "/MergeVersions/SplitEpisodes", "merge-versions"),
    // Intro Skipper extension (see handlers::intro_skipper).
    ("get", "/Episode/{Id}/Timestamps", "intro-skipper"),
    ("post", "/Episode/{Id}/Timestamps", "intro-skipper"),
    ("get", "/Episode/{Id}/IntroSkipperSegments", "intro-skipper"),
    ("post", "/Intros/EraseTimestamps", "intro-skipper"),
    ("post", "/Intros/RebuildDatabase", "intro-skipper"),
    ("get", "/MediaSegmentsApi", "intro-skipper"),
    ("post", "/MediaSegmentsApi/{itemId}", "intro-skipper"),
    ("delete", "/MediaSegmentsApi/{itemId}", "intro-skipper"),
    ("post", "/SkipButtonCss/InjectCss", "intro-skipper"),
    ("post", "/SkipButtonCss/UpdateSkipDuration", "intro-skipper"),
    ("get", "/IntroSkipper", "intro-skipper"),
    ("get", "/IntroSkipper/SupportBundle", "intro-skipper"),
    ("get", "/Intros/AnalyzerActions/{SeasonId}", "intro-skipper"),
    (
        "post",
        "/Intros/AnalyzerActions/UpdateSeason",
        "intro-skipper",
    ),
    ("get", "/Intros/Show/{SeriesId}/{SeasonId}", "intro-skipper"),
    (
        "delete",
        "/Intros/Show/{SeriesId}/{SeasonId}",
        "intro-skipper",
    ),
    (
        "post",
        "/Intros/ScanSeason/{SeriesId}/{SeasonId}",
        "intro-skipper",
    ),
    ("get", "/Intros/ScanStatus", "intro-skipper"),
    // FileTransformation registration hook (lives in handlers::intro_skipper).
    (
        "post",
        "/FileTransformation/RegisterTransformation",
        "file-transformation",
    ),
];

/// The upstream Jellyfin release behaviour is ported from and every [`VERIFIED`]
/// row is compared against, except the rows in [`VERIFIED_AGAINST_EARLIER_PIN`].
/// It is one fact for the whole record, so no row can carry a wrong tag or commit.
/// Owner decisions: Jellyfin 12 (10.12 in all but name) is the source of truth,
/// and where 10.11.8 differs from it, 10.11.8 is the one that is wrong
/// (2026-09-02). The pin is the **latest Jellyfin release when a release branch
/// is cut**, never a release candidate (2026-10-16); the branch keeps it until
/// its release, and the next release branch moves to the newest release
/// (2026-10-25). To move it, move this tag and the commit, set
/// [`UPSTREAM_PIN_DATE`] to that day, and list every row not already listed in
/// [`VERIFIED_AGAINST_EARLIER_PIN`] (or, for a subsystem row,
/// [`VERIFIED_SUBSYSTEMS_AGAINST_EARLIER_PIN`]) under the old tag.
/// The vendored OpenAPI contract stays 10.11.8: that is the API clients speak,
/// even though Jellyfin 12 dropped operations from it.
pub const UPSTREAM_TAG: &str = "v12.4";
/// The commit `UPSTREAM_TAG` resolves to in `github.com/jellyfin/jellyfin`.
pub const UPSTREAM_COMMIT: &str = "83d0d0e7f7";
/// The day [`UPSTREAM_TAG`] became the pin, `YYYY-MM-DD`; move it with the tag.
/// A row dated on or after it was compared against [`UPSTREAM_TAG`], so it can
/// never be listed in [`VERIFIED_AGAINST_EARLIER_PIN`] or
/// [`VERIFIED_SUBSYSTEMS_AGAINST_EARLIER_PIN`]; a row dated before it was
/// compared against an earlier release, so it must be listed there.
pub const UPSTREAM_PIN_DATE: &str = "2026-10-28";

/// [`VERIFIED`] rows last compared against an earlier pin, as
/// `(method, path, tag compared against)`. They are completed verification work,
/// but not against [`UPSTREAM_TAG`], and the parity line counts them apart.
/// Re-compare the row against [`UPSTREAM_TAG`], update its `date`, and remove it
/// from this list. `v12.2` is commit `ca0f16eb7c`.
pub const VERIFIED_AGAINST_EARLIER_PIN: &[(&str, &str, &str)] = &[
    // The v12.4 re-check found a gap that v12.2 has too (the C# under these
    // rows is unchanged); each leaves the list with its fix.
    // gl-884: a malformed genreIds/studioIds token is a 400, not dropped.
    ("get", "/Artists", "v12.2"),
    ("get", "/Artists/AlbumArtists", "v12.2"),
];

/// [`VERIFIED_SUBSYSTEMS`] rows last compared against an earlier pin, as
/// `(key, tag compared against)` — the same rules as
/// [`VERIFIED_AGAINST_EARLIER_PIN`].
pub const VERIFIED_SUBSYSTEMS_AGAINST_EARLIER_PIN: &[(&str, &str)] = &[];

/// The subsystems a [`VERIFIED_SUBSYSTEMS`] row may cover, by key. Every
/// operation crosses several of them, so one row states their divergences once
/// and operation rows name it in [`Verified::refs`]. `static-file-ranges` is
/// how a file served with range processing on answers `Range` and `If-Range`,
/// shared by direct play, the download and file routes, the HLS segments and
/// a graphical subtitle's file, most of whose operations have no row of their
/// own yet.
/// `escape-charsets` is which 7-bit escape encodings a text subtitle sidecar
/// or a playlist file is read in, the tables its legacy Chinese and Korean
/// text is decoded with, and what is written for bytes with no character in
/// their charset, which the subtitle stream operations and the playlist scan
/// share; how an XML document that declares a legacy encoding is read
/// with the same decoder, a book's `ComicInfo.xml` or OPF and an XMLTV guide;
/// and which line ends the text of an XML metadata file is read and saved
/// with (a book's, an NFO, a `collection.xml` or a `playlist.xml`).
/// `subtitle-cache` is when the extracted or converted copy of a subtitle
/// track is served and when it is made again, which the subtitle stream
/// operations, whose rows do not exist yet, and a burned-in track share.
/// `subtitle-conversion` is the text those operations send when a subtitle is
/// asked for in a format other than its own.
/// `websocket-streams` is
/// the `/socket` dashboard streams, which no contract operation describes;
/// `trickplay-extraction` is the ffmpeg run that writes a video's trickplay
/// frames, which the tile operations serve but no response shows;
/// `image-extraction` is the ffmpeg run that writes one image (a chapter
/// image, a screen-grabbed Primary, audio cover art or an embedded image
/// stream), which no response shows either;
/// `trickplay` is which sets of trickplay images are made, kept and replaced,
/// shared by the item refresh, the library scan and the Generate Trickplay
/// Images task, and the order a media source's widths are listed in
/// `BaseItemDto.Trickplay`;
/// `scan-failure-isolation` is what the library scan does about a row or a
/// write that fails, which no operation's response shows;
/// `progressive-transcode` is who may reach ffmpeg through the stream routes,
/// whose operations have no row of their own yet, when the progressive body
/// they answer with ends, and how many jobs ffmpeg may run for them and the
/// HLS routes;
/// `stream-media-source` is which media source a request on the stream, HLS
/// and universal audio routes reads, whose operations have no row of their own
/// yet; `media-source-container` is the container a media source names in an
/// item, in `PlaybackInfo` and to those routes;
/// `stream-parameter-patterns` is which container, codec and level values the
/// HLS and stream routes refuse before their action runs, whose operations
/// have no row of their own yet;
/// `stream-params-key` is what the legacy `params` key of those routes sets;
/// `transcode-arguments` is the ffmpeg command line of a job on the stream
/// routes and the HLS routes, in the parts its row names;
/// `video-stream-copy` is whether a transcode job copies the source video and
/// what dynamic HDR metadata the copy strips, which the HLS and stream routes
/// share; `recording-postprocessing` is the executable run after a retained
/// DVR capture, which no HTTP response describes; `recording-images` is the
/// guide artwork a starting capture copies beside its recording, which none
/// describes either; `recording-keep-up-to` is
/// which of a series timer's recordings a starting capture deletes past its
/// "Keep up to", and `direct-recording` how the DVR copies an unshared tuner
/// URL and how that copy's end settles the timer (completed, or failed and
/// retried), which no HTTP response describes either. `live-stream-probe` is
/// what an opened Live TV stream's probe writes onto its media source and how
/// long it is kept, and what closes a stream whose open no client saw through,
/// which the operations that open one share and whose rows do
/// not exist yet. `outbound-http` is what the requests Ferrofin sends where
/// upstream sends them through `NamedClient.Default` carry (their headers) and
/// which redirects they follow, which shows only where a response carries what
/// such a request got back: the remote static stream, and the Live TV source
/// operations' errors.
/// `metadata-refresh` is
/// which metadata and image providers an item's refresh runs, in which order
/// and with what lookup, the Identify case first, shared by Identify → Apply,
/// the item refresh and the library scan, and `metadata-providers` what
/// TheMovieDb's movie, series, season and episode providers write onto an item
/// from TMDb's answer. `guide-refresh-progress` is the progress a running
/// Refresh Guide reports, which the two scheduled-task reads and the socket's
/// task frames show. `guide-programme-items` is what the guide refresh
/// stores on each programme item and its external ids, which every programme
/// operation reads. `guide-channel-items` is where the guide refresh puts each
/// channel item in the item tree (its parent, top parent and ancestors), which
/// the recursive queries and folder filters read. `guide-listings` is which
/// tuner a channel two tuners list belongs to, and which listings provider a
/// channel's airings and logo come from, which the channel and programme
/// operations read. `music-artwork` is what a
/// library scan stores as a music album's and a track's Primary, which the
/// item and image operations serve. `photo-provider` is what a refresh reads
/// off a photo's file onto the item, and which stored values it clears, which
/// the item operations serve. `route-matching` is which request paths
/// find a route when one holds an empty segment, which every operation shares.
/// `sync-play-groups` is the SyncPlay groups, their state machine and play
/// queue, which every `/SyncPlay` operation drives and whose WebSocket pushes
/// no HTTP response shows.
/// `task-queue` is when a scheduled-task request queued behind a busy task
/// starts, which the operations that queue a library scan, a guide refresh or
/// a task run share. `query-binding` is how a query string binds and the 400
/// one that does not bind answers, which every operation with a query
/// parameter shares. `body-limits` is how large, how deep and of how many
/// values a request body may be, and what one past a limit answers, which
/// every operation with a body shares.
pub const SUBSYSTEM_KEYS: &[&str] = &[
    "query-translation",
    "dto-fields",
    "user-data",
    "access-filtering",
    "images",
    "static-file-ranges",
    "escape-charsets",
    "subtitle-cache",
    "subtitle-conversion",
    "paging-sort",
    "websocket-streams",
    "scan-failure-isolation",
    "progressive-transcode",
    "stream-media-source",
    "media-source-container",
    "stream-parameter-patterns",
    "stream-params-key",
    "transcode-arguments",
    "trickplay-extraction",
    "image-extraction",
    "trickplay",
    "video-stream-copy",
    "recording-postprocessing",
    "recording-images",
    "recording-keep-up-to",
    "direct-recording",
    "live-stream-probe",
    "outbound-http",
    "metadata-refresh",
    "metadata-providers",
    "guide-refresh-progress",
    "guide-programme-items",
    "guide-channel-items",
    "guide-listings",
    "music-artwork",
    "photo-provider",
    "route-matching",
    "sync-play-groups",
    "task-queue",
    "query-binding",
    "body-limits",
];

/// One shared subsystem whose Ferrofin implementation was compared against the
/// upstream Jellyfin C# — see [`VERIFIED_SUBSYSTEMS`].
#[derive(Debug)]
pub struct VerifiedSubsystem {
    /// One of [`SUBSYSTEM_KEYS`], unique in [`VERIFIED_SUBSYSTEMS`].
    pub key: &'static str,
    /// The C# file compared, relative to the upstream repository root —
    /// `"Jellyfin.Server.Implementations/Item/BaseItemRepository.cs"`.
    pub upstream_file: &'static str,
    /// The method in that file the comparison centres on — `"TranslateQuery"`.
    pub upstream_method: &'static str,
    /// The Ferrofin code path compared, for the next reader.
    pub ferrofin: &'static str,
    /// Date of the comparison, `YYYY-MM-DD`.
    pub date: &'static str,
    /// Accepted divergences, one sentence each, under the same rules as
    /// [`Verified::divergences`].
    pub divergences: &'static [&'static str],
}

/// **Per-subsystem parity rows.** A row exists only once its subsystem was
/// compared against the upstream C# at [`UPSTREAM_TAG`] (or the earlier tag
/// [`VERIFIED_SUBSYSTEMS_AGAINST_EARLIER_PIN`] names), under the rules of
/// [`VERIFIED`]. Subsystem rows never count towards the operation parity line.
pub const VERIFIED_SUBSYSTEMS: &[VerifiedSubsystem] = &[
    VerifiedSubsystem {
        key: "body-limits",
        upstream_file: "Jellyfin.Server/Extensions/WebHostBuilderExtensions.cs",
        upstream_method: "ConfigureWebHostBuilder",
        ferrofin: "How large a request body may be, how deep and of how many values a JSON one \
                   may be, and what one past a limit answers. extract.rs upload_body_limit, \
                   anonymous_body_limit and axum's 2 MiB default elsewhere, read_required, \
                   read_optional and unreadable_body (ConfigureWebHostBuilder and \
                   SetupJellyfinWebServer set no Limits, so Kestrel's MaxRequestBodySize of \
                   30,000,000 bytes holds; the only [RequestSizeLimit] is \
                   ClientLogController's); extract/doc.rs max_depth and MAX_BODY_NODES, \
                   with extract.rs bind_document for UpdateNamedConfiguration's [FromBody] \
                   JsonDocument (AddJellyfinApi's AddJsonOptions sets no MaxDepth, so MVC's 32 \
                   holds, and the binder answers a deeper body, that JsonDocument too, with its \
                   400). Compared at the pinned v12.4 tag, and live against Jellyfin 12.4 with \
                   bodies of 64 KiB and 3 MiB, of 300,000 values and of 31 to 65 levels on \
                   POST /Startup/Configuration, /Users/AuthenticateByName, \
                   /Library/Media/Updated and /System/Configuration/metadata.",
        date: "2026-12-23",
        divergences: &[
            "A JSON body of more than 262,144 values is a 400 (MAX_BODY_NODES). Upstream binds \
             from the stream, builds no tree and has no such limit. Owner decision (gl-1488, \
             2026-12-23).",
            "Seven JSON routes that serve a caller who has not signed in (AuthenticateByName, \
             AuthenticateWithQuickConnect, ForgotPassword and ForgotPassword/Pin under /Users; \
             Configuration, RemoteAccess and User under /Startup) read at most 64 KiB \
             (MAX_ANONYMOUS_BODY_BYTES), where upstream reads 30,000,000 bytes. Owner decision \
             (gl-1488, 2026-12-23).",
            "Every other Jellyfin route but the uploads, the plugin configuration save and \
             /ClientLog/Document (1,000,000 bytes on both sides) reads at most 2 MiB, axum's \
             default, where upstream reads 30,000,000 bytes (gl-24).",
            "A body past its route's size limit is a 413; upstream's ExceptionMiddleware maps no \
             BadHttpRequestException, so Kestrel's \"request body too large\" reaches the client \
             as a plain-text 500. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "query-binding",
        upstream_file: "Jellyfin.Server/Extensions/ApiServiceCollectionExtensions.cs",
        upstream_method: "AddJellyfinApi",
        ferrofin: "How every route binds its query string, and the 400 a query that does not \
                   bind answers. query.rs Query and value.rs: keys matched ignoring case, a \
                   scalar's first value bound, each value converted as SimpleTypeModelBinder's \
                   TypeConverter converts it (ConvertEmptyStringToNull, bool.TryParse, \
                   BaseNumberConverter's hex, DoubleModelBinder, Enum.Parse with \
                   EnumTypeModelBinder's undefined-value check, which a wire enum, keeping any \
                   number as System.Text.Json does, takes through query_parse::defined_enum on \
                   each non-nullable enum member upstream declares (RemoteImages/Download's \
                   type, Sessions/{sessionId}/Viewing's itemType, Intro Skipper's EraseTimestamps \
                   mode), and the NullableEnumModelBinderProvider AddJellyfinApi registers); \
                   query.rs bind_route_enum, the same conversion and check for a [FromRoute] \
                   enum (Sessions/{sessionId}/Command|System|Playing/{command}); the generated \
                   non_nullable and required tables (contracts/gen_query_nullability.py, from \
                   every action's C# signature, Jellyfin's and the ported plugins'), for \
                   CheckModel's \"The value '' is invalid.\" on a blank non-nullable value type \
                   and [Required]'s \"The X field is required.\" on an absent member or a blank \
                   reference type; and QueryRejection, the answer of the ModelStateInvalidFilter \
                   that BaseJellyfinApiController's [ApiController] installs (AddJellyfinApi sets \
                   no ApiBehaviorOptions): one 400 ValidationProblemDetails, application/json \
                   as [Produces] makes it, naming every failing member under the C# parameter's \
                   name, \"The value 'x' is not valid.\" for a value that does not convert \
                   (TryAddModelError on a FormatException or OverflowException) quoting every \
                   non-empty value of the key, its keys in ModelStateDictionary order and its \
                   strings escaped as System.Text.Json's default encoder escapes them \
                   (extract.rs ProblemDetails::to_json), with a traceId. Compared with \
                   AddJellyfinApi and BaseJellyfinApiController at the pinned v12.4 tag, and \
                   live against Jellyfin 12.4 with Intro Skipper 12.0.8.0: /Items, /Search/Hints, \
                   /Library/VirtualFolders, the image index and remote image download routes, \
                   the session Viewing, Command, System and Playing routes, and Intro Skipper's \
                   editor delete and erase routes.",
        date: "2026-12-18",
        divergences: &[
            "Failures in different extractors (route values, the body, the query) are not \
             merged into one body: the first extractor to fail answers alone. Fix path: \
             gl-1672.",
            "A query value a handler checks itself after binding (the activity log's \
             sortBy and sortOrder, the bitrate test's [Range] size) answers Ferrofin's error \
             shape, where upstream's model state files it in the same ValidationProblemDetails. \
             Fix path: gl-666.",
            "The traceId is the request span's OpenTelemetry context while export is on \
             (sampled or not, as its flags say), or a new random id while it is off; an \
             incoming traceparent header does not parent it, as it parents upstream's request \
             Activity: inbound trace-context extraction is out of scope \
             (docs/conventions/TRACING.md, section 8).",
        ],
    },
    VerifiedSubsystem {
        key: "task-queue",
        upstream_file: "Emby.Server.Implementations/ScheduledTasks/TaskManager.cs",
        upstream_method: "ExecuteQueuedTasks",
        ferrofin: "When a scheduled-task request queued behind a busy task starts. \
                   scheduled_tasks.rs queue_scheduled (QueueScheduledTask: under the \
                   queue's lock, an Idle task starts now and a busy one's request is \
                   queued) and drain_busy_queue, which record_result and stop_run call once \
                   a run has gone Idle (OnTaskCompleted, ExecuteQueuedTasks: every request \
                   taken, the first for each task kept, and each Idle task started). A \
                   library change's request, Ferrofin's own trigger where upstream's \
                   QueueLibraryScan queues the whole task, gives way to another trigger's. \
                   Compared with \
                   QueueScheduledTask, OnTaskCompleted and ExecuteQueuedTasks at the pinned \
                   v12.4 tag.",
        date: "2026-11-28",
        divergences: &[
            "A request whose task is still busy when the queue is drained stays queued for \
             the end of that task's run; upstream's ExecuteQueuedTasks drops it, so the \
             request never starts when another task's run ends first, or when a newer run \
             takes the task between the last one going Idle and its drain (a Live TV \
             write's guide refresh, a library change's scan). Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "route-matching",
        upstream_file: "Jellyfin.Server/Startup.cs",
        upstream_method: "Configure",
        ferrofin: "Which request paths find a route, for a path with an empty segment \
                   (gl-1675). routes.rs segments reads a path as ASP.NET Core 10's \
                   FastPathTokenizer, which Configure's UseRouting reaches through the \
                   DfaMatcher: each / after the leading one starts a segment, an empty one \
                   included, and a single trailing / adds none. fits matches no literal and \
                   no parameter to an empty segment, as the DFA's jump tables send one to \
                   the exit state, so canonicalize_path passes such a path on as sent and \
                   axum finds no route; refuse_empty_route_values, a route layer on the API \
                   router, answers 404 where axum bound a parameter followed by / to an \
                   empty value. Either 404 has an empty body and passes through the API \
                   router's layers, as an unmatched path's does. Measured on Jellyfin 12.4: a leading //, one inside \
                   the path, at a literal or a parameter, and a doubled trailing / are 404 \
                   on every routed path, a single trailing / matches, and the static web \
                   files (UseStaticFiles, before UseRouting) are not routed.",
        date: "2026-11-26",
        divergences: &[
            "The tail of Ferrofin's own catch-all, /Plugins/{pluginId}/web/{*path}, is the \
             WASM plugin's to read, empty segments included; Jellyfin has no such route.",
            "A 404 refuse_empty_route_values answers is counted on /metrics and traced under \
             the route axum matched, where Jellyfin's request matched no endpoint and has an \
             empty controller, action and endpoint; refusing it before the match would take \
             a second walk of the route table on every request.",
        ],
    },
    VerifiedSubsystem {
        key: "guide-programme-items",
        upstream_file: "src/Jellyfin.LiveTv/Guide/GuideManager.cs",
        upstream_method: "GetProgram",
        ferrofin: "What the guide refresh stores on each programme item and its external \
                   ids. ferrofin-livetv manager.rs insert_programs and \
                   insert_schedules_direct_programs keep the listing's Etag (xmltv_etag over \
                   xmltv_etag.rs xmltv_program_etag, a port of XmlTvProgramEtag.TryCreate; \
                   Schedules Direct's md5), Audio, IsHD, OriginalAirDate and Zap2It series id \
                   in FerrofinLiveTvPrograms; sync_channel_program_items saves the items \
                   (projection.rs program_entity for a new airing, program_item_update for a \
                   stored one) and replaces their ids (program_provider_ids, \
                   program_provider_ids_replaced, replace_provider_ids_for_items). Compared \
                   with GuideManager.GetProgram, XmlTvListingsProvider.GetProgramInfo and \
                   GetProgramInfoWithEtag and src/Jellyfin.LiveTv/Listings/XmlTvProgramEtag.cs \
                   at the pinned v12.4 tag, and the etag bytes with those a Jellyfin 12.4 \
                   server stored for the same guide. The XMLTV reader keeps a guide's text \
                   as Jellyfin.XmlTv reads it (xmltv.rs apply_end, end_programme_run, \
                   push_text; gl-1631), checked against that server on padded, empty, blank, \
                   CRLF and date text, and its times and dates through one port of \
                   XmlTvReader.ParseDate (parse_xmltv_time, copyright_year; gl-1646) that \
                   upstream's XmlTvReaderDateTimeTests pin, with PopulateHeader's \
                   MinValue for a missing time in the guide window (manager.rs \
                   in_guide_window) and the previously-shown check. The guide reads (GET and \
                   POST /LiveTv/Programs, /LiveTv/Programs/Recommended, \
                   /LiveTv/Programs/{programId}, a channel's CurrentProgram and a timer's \
                   ProgramInfo) project those stored items, and GET /LiveTv/Timers/Defaults \
                   takes their Name, Overview and EndDate: manager.rs program_dtos reads the \
                   page's programme items in one ItemRepository retrieve_items call \
                   (program_items_by_id), and program_entity projects only an airing \
                   with none, compared with LiveTvManager.GetPrograms, GetProgram, \
                   GetRecommendedProgramsInternal, AddChannelInfo and GetNewTimerDefaults and \
                   LiveTvDtoService.GetTimerInfoDto on 2026-11-26 (gl-1690).",
        date: "2026-11-11",
        divergences: &[
            "Jellyfin.XmlTv drops the element right after an <image> or <url> when no \
             whitespace separates them: ProcessImageNode reads past the end tag and its caller \
             skips one more node. Ferrofin reads that element, so on such a compact guide the \
             airing's rating, artwork or other field, and its etag, differ from Jellyfin's. \
             Jellyfin bug not ported.",
            "An airing whose start is missing or does not parse (and whose stop is in the \
             guide window) is kept with no start date and one id per channel and title; \
             upstream's PopulateHeader takes DateTimeOffset.MinValue, year 1, which gives \
             every such airing of a channel the same programme id. Jellyfin bug not ported.",
            "A programme's image URL padded with whitespace is stored trimmed, so the \
             artwork loads; upstream's UpdateImage stores the padded path, which does not. \
             Jellyfin bug not ported.",
            "A programme is saved only when a field GetProgram assigns changed. Upstream skips \
             only an XMLTV airing whose etag equals the stored one; every other airing is \
             saved on every refresh, which moves its DateLastSaved and the DTO Etag derived \
             from it: each Schedules Direct one, because GetProgram overwrites the stored \
             provider ids before it compares the md5, and an XMLTV one with no etag, which \
             counts as updated. No known client reads either, and keeping the save to a \
             changed programme avoids one full-row write per airing per refresh (owner \
             decision 2026-11-20, gl-1628).",
            "The guide reads' (and the /Items seam's) IsNews, IsKids, IsSports, IsLive and \
             IsPremiere flags and ChannelName, and the IsLive the Recommended ranking scores, \
             come from the guide \
             and lineup tables, not the stored items, so a programme's tags or a channel's \
             name changed through POST /Items/{itemId} does not change them; upstream's \
             AddInfoToProgramDto and GetRecommendationScore read the stored items. Fix path: \
             gl-1997.",
        ],
    },
    VerifiedSubsystem {
        key: "guide-refresh-progress",
        upstream_file: "src/Jellyfin.LiveTv/Guide/GuideManager.cs",
        upstream_method: "RefreshGuide",
        ferrofin: "What a running Refresh Guide reports as its progress. ferrofin-core \
                   scheduled_tasks/live_tv.rs RefreshGuideTask::execute hands its run, the \
                   progress handle with the token, to ferrofin-livetv manager.rs \
                   refresh_guide_until (RefreshGuideScheduledTask.ExecuteAsync, \
                   RefreshGuide(progress, cancellationToken)), which reports 10 after its \
                   first stop check and before it reads a tuner (RefreshChannelsInternal's \
                   Report(10) ahead of GetChannelsAsync), 15 once sync_channel_items has \
                   stored the channel items (Report(15)), and 100 after sync_program_items \
                   (RefreshChannelsInternal's closing Report(100), then RefreshGuide's 100 * \
                   services done / services); sync_program_items reports (85 * channels done \
                   / channels) + 15 after each channel's programme items, a channel with no \
                   airing included (Report((85 * percent) + 15)). A stock server has one \
                   service, so RefreshGuide's innerProgress passes each report on times 1; a \
                   second ILiveTvService is a plugin's. The task then reports RefreshGuide's \
                   closing 100, and adds none for a refresh its stop ended (one stopped in \
                   the image pre-cache already reads 100). A Live TV configuration write \
                   queues a run of the task (handlers/live_tv.rs queue_guide_refresh, \
                   CancelIfRunningAndQueue<RefreshGuideScheduledTask>), so its refresh \
                   reports the same values: a run the write stops records Cancelled, and \
                   the queued run starts again at 10. \
                   Compared with RefreshGuide, RefreshChannelsInternal and CleanDatabase at \
                   the pinned v12.4 tag. Live on a scratch server (gl-2021), GET \
                   /ScheduledTasks/{taskId} polled through a run over 300 channels and a \
                   tuner answering in 4 s: 10 from the first poll, then 15, each of the 300 \
                   per-channel values in order up to 100, and no value once Idle. Live \
                   again for the queued runs (gl-54), a tuner answering in 2 s: a tuner save \
                   then a guide save left the first run Cancelled and the second Running \
                   from 10 through the per-channel values to Completed; five channel \
                   mappings 0.4 s apart, then eight at the same moment, each ran one \
                   refresh at a time, the stopped ones Cancelled and their tuner requests \
                   dropped, and the guide came to rest on the mapping stored last",
        date: "2026-11-27",
        divergences: &[
            "The clean-ups report nothing, so the value never starts again: upstream runs \
             CleanDatabase over the stored channel items and then the stored programme \
             items on the task's own progress, after its 100, and reports 100 * items \
             looked at / items after each. Ferrofin deletes the stale rows as sets, in \
             clean_guide and sync_channel_items before the 15 and at the end of \
             sync_program_items. Open: owner decision pending, tracked in gl-2027.",
            "None of the values between 10 and 15 is reported: upstream reports (5 * \
             percent) + 10 after each channel item, and Ferrofin stores the channel items \
             as one batch. Open: owner decision pending, tracked in gl-2027.",
            "The run reads 10 while the listings are fetched and written to the guide's \
             own tables, as it does for the tuners, and 100 while programme images are \
             pre-cached: upstream reads a channel's listings (GetProgramsAsync) and \
             pre-caches its images (PreCacheImages) inside that channel's turn of the span \
             from 15 to 100, which here covers only the mirror into items. Ferrofin fetches \
             every listings provider and writes its airings (insert_programs) before the \
             15, and pre-caches after the 100; the fetches and the pre-cache run outside \
             the guide's write lock. Open: owner decision pending, tracked in gl-2027.",
            "Ahead of the pin (gl-2135): the pre-cache (pre_cache_images) takes an image \
             Schedules Direct must not be asked for off its programmes (drop_images: the row \
             deleted, then update_to_repository with ImageUpdate), as PreCacheImages does in \
             jellyfin/jellyfin#18048 (85fa90cb75, merged after v12.4). v12.4 leaves it on the \
             programme. Also from #18048: an image refused with 5000 is not offered again, the \
             next best one is (chosen_artwork); 1004 and 1010 renew the token as 4006 does; and \
             5004 stops images for the day as 5002 does.",
        ],
    },
    VerifiedSubsystem {
        key: "guide-channel-items",
        upstream_file: "src/Jellyfin.LiveTv/Guide/GuideManager.cs",
        upstream_method: "GetChannel",
        ferrofin: "Where the guide refresh puts each channel item in the item tree, and only \
                   that: ferrofin-livetv projection.rs channel_entity sets ParentId and \
                   TopParentId to the Live TV view (manager.rs live_tv_view_id over \
                   get_internal_live_tv_folder_id), channel_item_update carries both onto a \
                   stored row, and manager.rs sync_channel_items writes every channel's \
                   AncestorIds on each refresh through ferrofin-core \
                   item_persistence_service.rs set_parent_ancestors (the stored ParentId \
                   chain, missing rows added and the rest removed, a parent with no row \
                   skipped; gl-1638). Compared with GuideManager.GetChannel's ParentId \
                   assignment and save, BaseItem.GetAncestorIds, GetTopParent and IsTopParent \
                   (a livetv view is a top parent), LibraryManager.GetCollectionFolders (the \
                   parentless view matches no library) and \
                   ItemPersistenceService.UpdateOrInsertItems (ancestors written on each \
                   save, the existence filter, stale rows removed) at the pinned v12.4 tag. \
                   Upstream writes the row only when it saves a channel (new, re-parented or \
                   changed); every refresh writing it gives the same rows, and fills a \
                   channel an earlier Ferrofin stored without one. Also the channel item's \
                   Data, where Jellyfin alone keeps a channel's number and type: \
                   projection.rs channel_entity writes the serialised LiveTvChannel \
                   (channel_data: Number, left out when null, ChannelType as the enum's \
                   name, then BaseItem's IsHD, IsShortcut, Width, Height and RemoteTrailers \
                   at their defaults, in the serialiser's order), and channel_item_update \
                   merges Number and ChannelType into a stored Data and keeps its other keys \
                   (merged_channel_data; a row stored with none takes the whole at the next \
                   refresh). Compared with GetChannel's Number and ChannelType assignments, \
                   LiveTvChannel's and BaseItem's serialised properties, BaseItemMapper.Map \
                   (Serialize with JsonDefaults.Options: nulls left out, enums by name) and \
                   its read (DateLastSaved, Width and Height from their columns), and a \
                   stock 12.4's own channel rows. The rest of GetChannel (names, tags, \
                   external ids, the logo) is not part of this row.",
        date: "2026-11-26",
        divergences: &[
            "A channel's Data leaves out DateLastSaved, which Jellyfin serialises with the \
             save time and reads back from its column instead (BaseItemMapper.cs:120); \
             Ferrofin stamps that column in the save's SQL. A Data merged into stored keys \
             is written in serde_json's key order, not the serialiser's. The rest of the \
             serialised item's shape is gl-1630's.",
        ],
    },
    VerifiedSubsystem {
        key: "guide-listings",
        upstream_file: "src/Jellyfin.LiveTv/Listings/ListingsManager.cs",
        upstream_method: "GetProgramsAsync",
        ferrofin: "Which tuner a channel belongs to and which listings provider fills it, in \
                   the guide refresh. ferrofin-livetv manager.rs get_tuner_hosts and \
                   get_listing_providers read the rows in the order they were added (rowid, \
                   which the save's upsert and the id rename keep); refresh_guide fetches the \
                   tuners in that order and keeps a channel an earlier tuner of its type \
                   listed for that tuner (new_channels, which channels_for_listings_provider \
                   shares), and writes the providers in that order: bind_guide_channels leaves \
                   out a channel an earlier provider filled, so insert_programs and \
                   insert_schedules_direct_programs neither write nor clean it, and \
                   GuideWrite::finish records the channels each provider wrote an airing on. \
                   fetch_schedules_direct_guide asks for no station whose every channel an \
                   earlier provider will fill (bind_lineups, GuideSource::has_airings), as \
                   GetProgramsAsync returns before it asks the next provider; \
                   add_provider_metadata lets each later provider's logo replace an earlier \
                   one's. Compared with ListingsManager.GetProgramsAsync, AddProviderMetadata, \
                   GetListingProviders and SaveListingProvider, TunerHostManager.SaveTunerHost, \
                   BaseTunerHost.GetChannels and DefaultLiveTvService.GetChannelsAsync at the \
                   pinned v12.4 tag, and live against a Jellyfin 12.4 server holding three \
                   tuners and three XMLTV guides (gl-762).",
        date: "2026-12-23",
        divergences: &[
            "A listings provider that cannot be read (no copy of its guide cached), or a \
             Schedules Direct station it cannot read, writes nothing, and the next provider \
             fills the channels it would have come first for. Upstream's GetProgramsAsync \
             throws for each such channel before it asks a later provider, and the channel \
             keeps the airings it had until the provider can be read again (a first provider \
             enabled for every tuner that cannot be read stops the whole guide updating). \
             Jellyfin quirk not ported.",
            "A tuner that cannot be read keeps its channels and their airings. Upstream's \
             refresh leaves its channels out and deletes them with their airings, a Jellyfin bug \
             not ported. While one is missing, Schedules Direct is asked for every station the \
             other tuners' channels bind, a filled channel's included, because a kept channel may \
             share it.",
            "A refusal Schedules Direct sends inside an HTTP 200 keeps the stored airings and \
             the timers on them: a code or a null for the lineup fails the provider, and for \
             the schedules, one day of them or a programme, the station. v12.4 reads a \
             refused lineup or day, and a null, as no airings and deletes the stored ones. A \
             day Schedules Direct will never have (7020, 7030, 2200, 2201) has no airings and \
             fails nothing. Follows jellyfin/jellyfin#18048, merged after v12.4 and in no \
             release yet. A null lineup fails the provider here only: #18048 still reads \
             it as no channels. #18048 learns of a day it will never have only from the md5 \
             reply; one that only the schedules reply names has no airings here, where #18048 \
             serves the cached copy or, without one, fails the station. Re-check against the \
             release that ships it.",
            "Schedules Direct is asked what changed before anything is downloaded, as \
             jellyfin/jellyfin#18048 does, merged after v12.4 and in no release yet: a day \
             whose /schedules/md5 hash is the cached one is read from the cache, a day it will \
             never have is not asked for, a day it is still building (7100) is not asked for \
             before its retryTime, the cached copy stands in for a day or programme it did not \
             send (without one the station keeps its stored airings), programmes are asked for \
             5,000 at a time, artwork only for airings that end within two days, and a lineup \
             only when /status gives it another modified date (or the last one was empty, which \
             #18048 caches). v12.4 downloads the lineup, every day and every programme at every \
             refresh. Ferrofin caches a station in one \
             gzipped file, without the cast and crew the guide does not read, where #18048 \
             writes one JSON file per day; and takes the token of an image URL after the \
             artwork request, where #18048 keeps one that request may have replaced. Re-check \
             against the release that ships it.",
            "Schedules Direct is left alone as jellyfin/jellyfin#18048 leaves it, merged after \
             v12.4 and in no release yet: /status is asked before any guide data, at most \
             every 10 minutes, and an offline service (there, or code 3000) for an hour; too \
             many logins (4009) for 24 hours; and too many addresses (4010) until the provider \
             is saved again. As there, these pauses leave an image alone, which has its own rule \
             (the images row); 4009 and 4010 also set the day's image limit, which stops it; and \
             the code of a refused image goes through the same table. v12.4 has no status \
             check, waits 30 minutes for 3000, sets only the daily limits for 4009 and 4010 (it \
             logs in again 30 minutes after a login \
             refused with a 4xx, and at once after one refused inside a 200), takes a 403 with an \
             unknown code for an expired token, and reads 4100 (a limit on lineup changes) as one \
             on guide data. Ferrofin alone also waits 30 minutes after a login refused inside a \
             200 with a code that has no rule of its own, sends one login for callers that \
             wait for it together, and drops only the token that was rejected, by a request or \
             in an image's URL, where #18048 drops every token. Re-check against the release \
             that ships it.",
        ],
    },
    VerifiedSubsystem {
        key: "paging-sort",
        upstream_file: "Jellyfin.Api/Helpers/RequestHelpers.cs",
        upstream_method: "GetOrderBy",
        ferrofin: "How sortBy and sortOrder pair into an order: handlers/query_parse.rs \
                   get_order_by (no keys, no pairs; a key takes the order at its index, the \
                   keys past the last order the first order, else Ascending) and \
                   parse_order_by (CommaDelimitedCollectionModelBinder's single-value arm, \
                   parse_csv_enums_lenient: split on commas with empty entries dropped, each \
                   trimmed, a name in any case or a C# value, a token that does not convert \
                   dropped), for /Items, /Trailers, /Years, /Artists, /Artists/AlbumArtists, \
                   /Genres, /MusicGenres, /Items/{itemId}/ThemeSongs, ThemeVideos and \
                   ThemeMedia and GET /LiveTv/Programs; get_order_by alone after POST \
                   /LiveTv/Programs' JSON body and after activity_log.rs's strict binder for \
                   /System/ActivityLog/Entries, whose plain arrays take the repeated or the \
                   indexed keys, or with neither the same under the empty name, through query.rs \
                   collection_values (CollectionModelBinder, measured on 12.4), an index named \
                   without a value the enum's default. Compared with GetOrderBy, \
                   RequestHelpersTests.GetOrderBy_Success, CommaDelimitedCollectionModelBinder \
                   and the GetOrderBy calls in ItemsController (TrailersController through it), \
                   YearsController, ArtistsController, GenresController, \
                   MusicGenresController, LibraryController, LiveTvController and \
                   ActivityLogController at the pinned v12.4 tag. ChannelsController's call has \
                   no counterpart: with no channel provider ported, GET \
                   /Channels/{channelId}/Items answers 400 whatever the sort, as upstream does \
                   after pairing. On the other routes a key repeated in the query is the \
                   shared query extractor's (crate::query), and paging (startIndex, limit) is \
                   not part of this row. Of what each key sorts by, only DatePlayed is part of \
                   it; the other keys (PlayCount, IsPlayed, IsUnplayed and IsFavoriteOrLiked \
                   among them) are not. DatePlayed sorts by the newest LastPlayedDate of the \
                   item and its alternate versions over the query's user's UserData rows, or \
                   every user's when there is no user, for \
                   /Items and the other item queries (ferrofin-core translate_query.rs \
                   push_order_expression), and GET /LiveTv/Channels and the guide \
                   (ferrofin-livetv manager.rs push_item_sort_key, over the channel's or \
                   programme's stored item, gl-1681). A channel and a programme \
                   have no alternate versions, so their key is their own rows' alone. \
                   Compared with OrderMapper.MapOrderByField's DatePlayed arm at the pinned \
                   v12.4 tag.",
        date: "2026-12-23",
        divergences: &[
            "A sortOrder with more entries than a non-empty sortBy has keys has the extra \
             entries ignored; upstream's GetOrderBy indexes past the sortBy array, which \
             throws ArgumentOutOfRangeException, and answers 400. Jellyfin bug not ported.",
            "One /System/ActivityLog/Entries value Name,Type is the two keys upstream documents; \
             its EnumTypeModelBinder ORs them into Type alone.",
            "An index that /System/ActivityLog/Entries' sortBy.index or sortOrder.index names twice \
             counts once; upstream repeats its value. Repeating it would let a short query \
             multiply a long value.",
        ],
    },
    VerifiedSubsystem {
        key: "static-file-ranges",
        upstream_file: "Jellyfin.Api/Helpers/FileStreamResponseHelpers.cs",
        upstream_method: "GetStaticFileResult",
        ferrofin: "Which bytes, status and Content-Range a Range and an If-Range get from a \
                   file served with range processing on: handlers/streaming.rs \
                   serve_static_file (one_byte_range, if_range_valid, complete_length, then \
                   tower-http's ServeFile through serve_file), behind direct play (the /Videos \
                   and /Audio stream routes and universal audio), /Items/{itemId}/Download and \
                   /File, the HLS segment routes and a graphical subtitle's file. Compared with \
                   GetStaticFileResult (VideosController, AudioHelper, HlsSegmentController, \
                   DynamicHlsController) and the PhysicalFile(..., true) calls in \
                   LibraryController (GetFile, GetDownload) and SubtitleController at the \
                   pinned v12.4 tag, and the ASP.NET Core 10 code they reach: \
                   FileResultHelper.SetHeadersAndLog, IfRangeValid and SetRangeHeaders, \
                   RangeHelper.ParseRange and NormalizeRange, and the RangeHeaderValue, \
                   RangeItemHeaderValue and RangeConditionHeaderValue parsers. Several ranges \
                   (a second Range value or any comma) and a value that does not parse (a \
                   reversed range, a part that is not digits, has more than 19 digits or is \
                   past i64::MAX) are ignored and the whole file served; one range takes \
                   spaces and tabs around its parts and leading zeros; an end past the file is \
                   cut to it, a suffix longer than the file is the whole file, a start at or \
                   past the end and a zero suffix are 416 with bytes */length, and no range of \
                   an empty file is satisfiable. If-Range is read only beside a Range that \
                   stands: a date fails once the file's Last-Modified (whole seconds) is later, \
                   a tag fails unless strongly equal to the ETag of the answer (upstream's \
                   answer has none, so it passes every tag; this holds until gl-1823 drops \
                   ServeFile's ETag), a value that parses as neither passes, and a failed one \
                   serves the whole file even where the range would be 416; HEAD answers the \
                   same with no body. The other validators and preconditions (the ETag itself, \
                   If-Match, If-None-Match, If-Modified-Since, If-Unmodified-Since), the date \
                   forms .NET's TryStringToDate reads beyond httpdate's IMF-fixdate, RFC 850 \
                   and asctime (If-Range's included) and a 416's Content-Type are gl-1823's, \
                   and each answer's Content-Type is its route's; they are not part of this \
                   row.",
        date: "2026-11-14",
        divergences: &[
            "A Range in a unit other than bytes is ignored and the whole file served, as RFC \
             9110 section 14.2 requires of a unit the server does not understand; ASP.NET's \
             RangeHelper never checks the unit and serves any as a byte range. ASP.NET bug \
             not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "recording-keep-up-to",
        upstream_file: "src/Jellyfin.LiveTv/Recordings/RecordingsManager.cs",
        upstream_method: "EnforceKeepUpTo",
        ferrofin: "ferrofin-livetv manager.rs start_capture (OnStarted: spawned, as its async \
                   void does not hold the recorder up) -> enforce_keep_up_to: no series timer \
                   id, series folder or stored series timer, or KeepUpTo <= 0, does nothing; \
                   under one lock (_recordingDeleteSemaphore) the series timer's Completed \
                   timers whose file (TimerInfo.RecordingPath, kept on the timer's recording \
                   row) is a file (File.Exists, so not a folder), \
                   OrderByDescending(EndDate).Skip(KeepUpTo - 1), each through \
                   delete_library_item_for_timer (DeleteLibraryItemForTimer: FindByPath(path, \
                   false) and DeleteItem with DeleteFileLocation, else the file; then the \
                   timer, disarmed), errors logged per timer; then FindByPath(seriesPath, \
                   true) and its recursive non-folder, non-virtual files by DateCreated \
                   descending (RecordingLibrary::files_under, IsFileProtocol) that are files, \
                   Skip(KeepUpTo - 1), each DeleteItem with DeleteFileLocation, errors \
                   logged per item. FindByPath matches the stored %AppDataPath% form \
                   (TranslateQuery's GetPathToSave), then the path as given, for a row \
                   Ferrofin stored resolved. A deleted file's recording rows go with it, as a \
                   library delete's forget_recordings. Compared with EnforceKeepUpTo, \
                   DeleteLibraryItemsForTimers, DeleteLibraryItemForTimer, RecordStream's \
                   OnStarted and LibraryManager.FindByPath at the pinned v12.4 tag.",
        date: "2026-11-11",
        divergences: &[
            "A file being recorded is never selected; upstream's pass over the series \
             folder selects any library item past the limit, so another capture of the \
             series still running can be one. The library's delete of a non-episode \
             video that is not in a mixed folder leaves that folder, and takes the video's own \
             file and sidecars, while a capture is written in or below it; upstream's \
             Video.GetDeletePaths removes the folder, capture included. Accepted divergence \
             (owner decision 2026-12-23, gl-1693).",
            "Where the library refuses a delete (a protected folder, or a library this \
             version has not fully scanned yet), the recording and its timer stay and the \
             error is logged; upstream's DeleteItem has no such refusal.",
        ],
    },
    VerifiedSubsystem {
        key: "recording-images",
        upstream_file: "src/Jellyfin.LiveTv/Recordings/RecordingsMetadataManager.cs",
        upstream_method: "SaveRecordingImages",
        ferrofin: "ferrofin-livetv manager.rs start_capture -> save_recording_metadata \
                   (OnStarted's SaveRecordingMetadata: on a spawned task, as its async void \
                   does not hold the recorder up, ahead of CreateRecordingFolders and \
                   TriggerRefresh; the NFO when SaveRecordingNFO is on, then the images when \
                   SaveRecordingImages is on, a failed NFO ending it as the catch-all does) -> \
                   save_recording_images: \
                   the guide programme item the timer's facts came from \
                   (TimerRecordingInfo.program_item_id, set by apply_program_to_recording_info; \
                   none, like upstream's stand-in programme, saves nothing), its image rows -> \
                   recording_metadata.rs recording_images (a series programme: Thumb ?? \
                   Primary; otherwise Primary ?? Thumb, Backdrop, Thumb, Logo, each by \
                   GetImageInfo(type, 0); named by the chosen image's type: Primary and Thumb \
                   {recording stem}-thumb for a series, else poster and landscape, Backdrop \
                   fanart, Logo logo, in the recording's folder) -> a remote image made local \
                   through ProviderManager::cached_remote_image (ConvertImageToLocal's \
                   download), a local one only from the internal metadata directory \
                   (LiveTvPaths.metadata_dir) -> copy_recording_image (File.Copy with overwrite, the local \
                   file's extension); each image's failure logged and the next one tried. \
                   Compared with SaveRecordingMetadata, SaveRecordingImages, \
                   SaveRecordingImage, RecordingsManager.RecordStream's OnStarted and \
                   LibraryManager.ConvertImageToLocal at the pinned v12.4 tag.",
        date: "2026-11-15",
        divergences: &[
            "The image's extension is appended to the saved name; upstream's \
             Path.ChangeExtension cuts the name at its last dot, so an episode recorded as \
             Dr. Who S01E01 saved its thumb as Dr.jpg, and an image file without an \
             extension was saved with a trailing dot. Jellyfin bug not ported.",
            "A remote image is copied from the remote-image cache and its row keeps the URL, \
             where upstream's ConvertImageToLocal rewrites the programme's row to the \
             downloaded file (the cache's reason is on ProviderManager::cached_remote_image); \
             a row none of whose URLs gave an image stays, where removeOnFailure removes it, \
             as the images row records (owner decision 2026-10-31, gl-1095).",
            "Ahead of the pin (gl-2135): an image Schedules Direct must not be asked for is \
             skipped, logged at debug, as in jellyfin/jellyfin#18048 (85fa90cb75, merged after \
             v12.4); the images row has the rule. v12.4 asks for it.",
            "A programme's local image row is copied only when its file is in the internal \
             metadata directory (live_tv_image_is_internal), the rule every other read of a \
             Live TV image row follows, since a guide supplied it; upstream copies any local \
             file. The row is skipped and logged, and the next image tried.",
        ],
    },
    VerifiedSubsystem {
        key: "recording-postprocessing",
        upstream_file: "src/Jellyfin.LiveTv/Recordings/RecordingsManager.cs",
        upstream_method: "PostProcessRecording",
        ferrofin: "ferrofin-livetv manager.rs settle_timer (RecordStream: only the retained \
                   capture branch, after persisting Completed, including a failed capture \
                   whose retry window is exhausted) -> recording_postprocess.rs run: read \
                   current LiveTvOptions, skip a blank executable, expand {path} ignoring \
                   case, launch without a shell, await exit, log spawn/argument errors \
                   without changing recording success. Compared with RecordStream and \
                   PostProcessRecording at the pinned v12.4 tag.",
        date: "2026-11-08",
        divergences: &[
            "Arguments use POSIX shell-word quoting without shell execution; the template \
             is split before replacing {path}, so spaces, quotes and metacharacters in \
             recording names remain literal argument contents instead of changing parsing.",
            "Argument values are not logged because a configured template can contain secrets.",
            "After a configured processor exits, refresh the recording again so changed codecs \
             and duration are discovered even when its library has no filesystem watcher.",
        ],
    },
    VerifiedSubsystem {
        key: "direct-recording",
        upstream_file: "src/Jellyfin.LiveTv/IO/DirectRecorder.cs",
        upstream_method: "RecordFromMediaSource",
        ferrofin: "ferrofin-livetv dvr.rs record_direct, the RecordingInput::Url arm only (the \
                   buffer arm, RecordFromDirectStreamProvider, is not covered): copy the tuner \
                   body until the duration or the cancel, which also interrupts a pending read \
                   (StreamHelper.CopyUntilCancelled), wait out a clean end of stream in \
                   CANCEL_POLL_MS steps, flush and return a transport error -> manager.rs \
                   record_stream and settle_timer \
                   (RecordingsManager.RecordStream: a stop settles Completed; any other failure \
                   retries in RETRY_INTERVAL_SECONDS while UtcNow < EndDate and RetryCount < \
                   MAX_RETRY_COUNT, unless the timer was cancelled meanwhile (the divergence on \
                   DELETE /LiveTv/Timers/{timerId}), and a non-empty partial file stays). Compared with \
                   RecordFromMediaSource, CopyUntilCancelled and RecordStream at the pinned v12.4 \
                   tag.",
        date: "2026-11-11",
        divergences: &[
            "The tuner gets 30 s to connect, to answer and between two chunks of the body \
             (TUNER_RESPONSE_TIMEOUT_SECONDS): a tuner silent that long fails the attempt, which \
             retries into a new file. Upstream waits HttpClient's 100 s for the answer and has no \
             timeout on the body, so a stalled connection records nothing more until the \
             programme ends. Jellyfin bug not ported.",
            "The tuner URL is opened with the source's RequiredHttpHeaders (an M3U tuner's \
             User-Agent), as playback opens it; upstream's recorder sends none of them, so a provider \
             that needs them refuses its recordings. Jellyfin bug not ported.",
            "A tuner answering an error status fails the attempt, which retries; upstream never \
             checks the status, records the error body as the programme and settles it \
             Completed. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "live-stream-probe",
        upstream_file: "Emby.Server.Implementations/Library/LiveStreamHelper.cs",
        upstream_method: "AddMediaInfoWithProbe",
        ferrofin: "ferrofin-core media_source_manager.rs add_media_info_with_probe, as \
                   open_live_stream calls it (OpenLiveStreamInternal: the open token for a cache \
                   key, the probe delay on): the probe kept in \
                   {cache}/mediainfo/{md5 of the open token}.json is used without a wait or a \
                   probe, else the stream is given max(3000 ms, its AnalyzeDurationMs) to fill, \
                   probed with a 3000 ms analyze duration and the result written to that file -> \
                   apply_probed_media_info (the first video and the first audio stream, each \
                   with index -1 and no language, the nine probed members, no default subtitle, \
                   no runtime for a source that had none, the width's bitrate for a video \
                   without one, IsAVC cleared, InferTotalBitrate forced) -> add_media_info when \
                   the probe fails (OpenLiveStreamInternal's catch). Checked live against a stock \
                   12.4 container on one synthetic M3U tuner: the same file name for the same \
                   channel, each server reading the other's file, and the tune after a restart \
                   without the wait on both. The open around the probe \
                   (Jellyfin.Api/Helpers/MediaInfoHelper.cs \
                   OpenMediaSource) is compared for what closes a stream nobody took: \
                   open_live_stream and handlers/media_info.rs open_media_source hold it in a \
                   ferrofin-traits HeldLiveStream until hold_until_sent's body is read.",
        date: "2026-12-24",
        divergences: &[
            "The file holds the nine members that are read back (Bitrate, Container, Formats, \
             MediaStreams, RunTimeTicks, Size, Timestamp, Video3DFormat, VideoType) and defaults \
             for the rest. Upstream writes the whole MediaInfo, whose Path is the tuner's URL, and \
             so often the provider's credentials, for a stream that is not shared.",
            "A file last written more than 30 days ago is not read. Upstream reads it until \
             \"Clean Cache Directory\", which deletes it at that age, has run.",
            "A probe that names a container and neither video nor audio is not kept, nor read \
             from a file, so the next open probes again. Upstream keeps it for the 30 days. \
             Jellyfin bug not ported.",
            "The file is replaced whole (a temporary file renamed over it), also one that does \
             not parse. Upstream writes over it in place without truncating it, so one longer \
             than the new probe stays unreadable. Jellyfin bug not ported.",
            "When the file cannot be written, the open keeps what the probe found and logs a \
             warning. Upstream's write throws, and the open falls back to the tuner's own info. \
             Jellyfin bug not ported.",
            "An open whose client hangs up closes the stream, in the connect, the wait or the \
             probe (open_live_stream) and up to the answer being sent (handlers/media_info.rs \
             hold_until_sent), and so does one that fails once the tuner has answered. \
             Upstream's MediaInfoHelper.OpenMediaSource opens with CancellationToken.None and \
             closes neither: nobody has the stream's id, so the tuner stays taken until the \
             server stops. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "outbound-http",
        upstream_file: "Jellyfin.Server/Startup.cs",
        upstream_method: "ConfigureServices",
        ferrofin: "The defaults of the requests upstream sends through NamedClient.Default. \
                   ferrofin-util http_client.rs builder names the server in the User-Agent, \
                   sends DEFAULT_ACCEPT (application/json; q=1.0, application/xml; q=0.9, \
                   */*; q=0.8, as .NET writes the three MediaTypeWithQualityHeaderValues), \
                   either of which a request's own header replaces, as \
                   HttpHeaders.AddHeaders keeps a request's own header, decodes gzip, deflate \
                   and brotli (AutomaticDecompression = All), and answers a redirect from \
                   https to http, or past MAX_REDIRECTS, with the 3xx, unfollowed, as \
                   SocketsHttpHandler returns it: the Live TV fetcher and the subtitle read \
                   fail on it, as EnsureSuccessStatusCode does, the tuner source fails on it \
                   as on an error status (below), the remote static stream relays its \
                   status, as GetStaticRemoteStreamResult copies response.StatusCode, and a \
                   plugin repository is skipped. Built on \
                   by ferrofin-providers \
                   http_client.rs builder (every provider client and the guarded downloads, \
                   for ProviderManager.SaveImage and the AudioDb, OMDb, Studio Images, \
                   ListenBrainz and TheMovieDb providers; a redirect it does not follow is an \
                   error there, which a provider reads as it reads the 3xx), ferrofin-livetv \
                   fetch.rs ReqwestFetcher (M3uParser.GetListingsStream, HdHomerunHost, \
                   SchedulesDirect and XmlTvListingsProvider) and stream.rs \
                   ReqwestTunerSource (SharedHttpStream.Open, M3UTunerHost.GetChannelStream's \
                   HEAD and DirectRecorder.RecordFromMediaSource), ferrofin-core \
                   plugin_manager.rs list_packages and download_and_verify \
                   (InstallationManager.GetPackages and PerformPackageInstallation; the \
                   download keeps its own redirect rule, below), \
                   handlers/streaming.rs serve_remote_static \
                   (FileStreamResponseHelpers.GetStaticRemoteStreamResult, for \
                   VideosController and AudioHelper) and ferrofin-server media_encoding.rs \
                   http_get_bytes (SubtitleEncoder.GetSubtitleStream). Compared with \
                   ConfigureServices' AddHttpClient(NamedClient.Default) and those callers at \
                   the pinned v12.4 tag, and with the headers Jellyfin 12.4 sent a local \
                   listener for a plugin repository's manifest, an M3U tuner's playlist and \
                   shared stream, and a .strm movie's static stream. The WASM plugin host and \
                   the File Transformation and Single Sign-On clients, which upstream does not \
                   build from the factory, are not part of this row.",
        date: "2026-11-27",
        divergences: &[
            "The User-Agent names Ferrofin (Ferrofin/<version>, ferrofin-health USER_AGENT), \
             where upstream's product header is Jellyfin-Server/<version>.",
            "A request follows at most 10 redirects (MAX_REDIRECTS, reqwest's default), \
             where .NET's handler follows 50.",
            "A plugin download refuses a source and any redirect that is not https, except \
             from a loopback repository (the transport is its trust root, as \
             docs/EXTENSIONS.md's repository install says), and \
             fails, rather than answering the 3xx, past MAX_REDIRECTS; \
             PerformPackageInstallation follows NamedClient.Default's rule.",
            "A tuner stream or recording whose tuner answers a 3xx (one the client does not \
             follow) fails, as one answering an error status does; upstream's SharedHttpStream \
             and DirectRecorder never check the status. Jellyfin bug not ported.",
            "No traceparent header is sent: outbound trace-context injection is out of scope \
             (docs/conventions/TRACING.md, section 8), where .NET adds one to every request.",
            "A tuner's stream and its HEAD probe send the source's RequiredHttpHeaders (an \
             M3U tuner's configured User-Agent, else its browser-shaped default), as the \
             recorder does (the direct-recording row): upstream's SharedHttpStream and \
             M3UTunerHost send only the client's own, so a provider that needs the \
             configured agent refuses a shared stream. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "scan-failure-isolation",
        upstream_file: "MediaBrowser.Controller/Entities/TV/Episode.cs",
        upstream_method: "FindSeriesName",
        ferrofin: "What a child's refresh in the library scan does when its parent row cannot \
                   be read, and what the walk does when an item fails. ferrofin-core \
                   library_scan.rs run_scan (the item's error is counted in \
                   ScanOutcome::skipped, the walk goes on, a saved row loses its \
                   DateLastRefreshed, a new item with no row takes its descendants along, a \
                   refresh of an item or folder ends with that item's own failure) and \
                   scan_item (the row is saved unstamped, and its stamp written after what \
                   hangs off it, unless a cancel cut that short; a stored album records the \
                   children-derived tags its save owes, FerrofinPendingChildMetadata, before \
                   the first write, and the music pass, refresh_music, clears the record once \
                   it has derived them, so a scan stopped between the two leaves the next scan \
                   to derive them) \
                   ← parent_row (a failed read counts as \
                   no row, once per pass) ← sync_series_name (FindSeriesName), \
                   sync_season_name, remember_series_folder, locale_parent (GetParents, \
                   GetCollectionFolders, read by resolve_metadata_locale), \
                   update_season_premiere_date (GetEpisodes, whose null series lists no \
                   episodes, and UpdatePremiereDate, which changes nothing without them); \
                   apply_parental_rating_score and \
                   inherit_stored_rating; keep_stored_series_key; series_display_order \
                   (an unread series skips the TheTVDB lookups of its children with no \
                   TheTVDB id of their own, and its episodes' TheMovieDb lookups, counting \
                   no failure). Compared with \
                   MediaBrowser.Controller/Entities/TV/Episode.cs (GetLookupInfo), \
                   MediaBrowser.Controller/LibraryTaskScheduler/\
                   LimitedConcurrencyLibraryScheduler.cs (ProcessItem), \
                   MediaBrowser.Controller/Entities/Folder.cs (RunTasks, \
                   RefreshChildMetadata), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (RefreshMetadata, \
                   GetPreferredMetadataLanguage, GetPreferredMetadataCountryCode, GetParents), \
                   MediaBrowser.Providers/Manager/ProviderManager.cs (RefreshItem), \
                   MediaBrowser.Providers/Manager/MetadataService.cs (RefreshMetadata, \
                   BeforeSave, UpdateMetadataFromChildren, UpdatePremiereDate), \
                   MediaBrowser.Controller/Entities/Audio/MusicAlbum.cs \
                   (RefreshAllMetadataInternal), \
                   MediaBrowser.Providers/Music/AlbumMetadataService.cs \
                   (UpdateMetadataFromChildren), \
                   MediaBrowser.Controller/Entities/TV/Season.cs (FindSeriesName, GetLookupInfo, \
                   Series, GetEpisodes), \
                   MediaBrowser.Providers/TV/SeasonMetadataService.cs \
                   (EnableUpdatingPremiereDateFromChildren, GetChildrenForMetadataUpdates), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (GetParentalRatingScore) and \
                   MediaBrowser.Providers/TV/EpisodeMetadataService.cs (BeforeSaveInternal)",
        date: "2026-11-27",
        divergences: &[
            "An item whose parent chain cannot be read is scored from its own rating and \
             country, an ancestor's custom rating not counting, else takes the score stored on \
             its parent, and the children of an undecodable series keep the series key stored \
             on its row. Upstream has no such row to fall back from: the read would throw into \
             the per-child catch and the item would not refresh.",
            "A child whose parent row cannot be read takes its metadata language and country \
             as if its parents ended there, from the collection folder, the library or the \
             server, and one whose collection folder row cannot be read from the library or \
             the server, so an override on the unreadable row or above it goes unused and the \
             child is fetched, and stamped, in that locale, where upstream's read of such a \
             row would throw into the per-child catch and the item would not refresh.",
            "An episode, or a season whose refresh reaches its TheTVDB lookups, whose series \
             row cannot be read is refreshed and stamped as upstream treats a child with no \
             series: GetLookupInfo sets no SeriesProviderIds, so jellyfin-plugin-tvdb v24 \
             answers only by the child's own Tvdb id (an episode as in aired order) and \
             returns an empty result without one; upstream's read of such a row would \
             instead throw into the per-child catch and the item would not refresh.",
            "A season whose series row cannot be read keeps its premiere date and year where \
             its refresh would take them from its episodes, and is stamped, as upstream treats \
             a season with no series (GetEpisodes lists none, and UpdatePremiereDate changes \
             nothing without children), where upstream's read of such a row would throw into \
             the per-child catch and the season would not refresh.",
            "A stored item whose refresh stops after its row was saved (a failed write, a \
             cancel, a crash) is left with no DateLastRefreshed, which the scan clears for the \
             save and writes back last, so the next scan retries it as a first refresh where \
             upstream, which saves the row after the providers and the probe, retries it \
             because the row kept its old DateModified; the rows a save hangs off it by \
             foreign key are why Ferrofin saves first, and the retry is the same but runs \
             every provider.",
            "A new item that fails before its first save has no row until the next scan, \
             where upstream's CreateItems and first-refresh save keep one, so a new folder \
             that fails takes its descendants with it for this scan.",
            "A stored album the walk saved for a change of its own (a new local image) shows \
             that change with its old children-derived tags until its music pass derives \
             them, and until the next scan's music pass when the scan stops first, where \
             upstream validates the image and derives the tags in one RefreshMetadata: its \
             stopped scan has saved neither, and its next scan saves both. Fix path: refresh \
             an album after its tracks in the walk, as MusicAlbum.RefreshAllMetadata does, so \
             its save and its derivation are one write (the walk plans an album before its \
             tracks, which is why the music pass derives it today).",
            "A track whose refresh changed something does not make its album's refresh a full \
             one, as MusicAlbum.RefreshAllMetadataInternal does (childUpdateType > None), so \
             a retagged or added track leaves its album's children-derived tags as they were \
             until the album's own save or full refresh. Fix path: gl-2002.",
            "A stored folder that fails leaves its children to refresh, where \
             RefreshChildMetadata does not recurse into a folder that threw, because the \
             flat walk has already planned them and a persistent failure on a season must \
             not hide its new episodes for good.",
            "An episode whose season row is absent or unreadable keeps the season name it has, \
             the planner's localized one, where FindSeasonName answers a literal \"Season N\" or \
             \"Season Unknown\". Fix path: port that branch to sync_season_name for a row that \
             is truly absent, leaving a row that fails to read out of it.",
        ],
    },
    VerifiedSubsystem {
        key: "trickplay-extraction",
        upstream_file: "MediaBrowser.MediaEncoding/Encoder/MediaEncoder.cs",
        upstream_method: "ExtractVideoImagesOnIntervalAccelerated",
        ferrofin: "The ffmpeg run that writes a video's trickplay frames, which the trickplay \
                   tiles are packed from: ferrofin-mediaencoding encoder/trickplay_extractor.rs \
                   extract_trickplay_frames, plan, build_trickplay_args, SwTonemap and run on the \
                   software path, and build_accelerated_trickplay_args with \
                   supports_keyframe_only_decode, display_corrected_height, frame_matrix and \
                   mjpeg_quality on the hardware one, and extract_trickplay_frame_sets, \
                   extract_together and combined_args for several widths of one video, \
                   compared with \
                   ExtractVideoImagesOnIntervalAccelerated and \
                   ExtractVideoImagesOnIntervalInternal and, in \
                   MediaBrowser.Controller/MediaEncoding/EncodingHelper.cs, \
                   GetVideoProcessingFilterParam, GetSwVidFilterChain, IsSwTonemapAvailable, \
                   the software fallbacks of GetNvidiaVidFilterChain, GetVaapiVidFilterChain, \
                   GetIntelVidFilterChain and GetAppleVidFilterChain, and GetInputArgument, \
                   GetInputVideoHwaccelArgs and GetMjpegEncoder as the trickplay job calls them. \
                   The VAAPI device's driver and \
                   Vulkan interop those read come from the device probe the transcode planner \
                   shares (apps/ferrofin-server vaapi_probe.rs VaapiProber, through \
                   DeviceCapabilities and device_caps), compared with the VAAPI vendor block of \
                   MediaEncoder.SetFFmpegPath. The vendor filter chains \
                   themselves are the transcode ports in encoding_helper/hw and are not part of \
                   this row",
        date: "2026-12-19",
        divergences: &[
            "The fps= sampler is emitted for every stream, where upstream's GetFramerateParam \
             emits none for a stream ffprobe read no frame rate for, or one whose rate is not \
             above the sampling rate, and then writes a frame per keyframe or throws (12.0-rc3, \
             PR 17304); a stream with no frame rate is sampled on its container timestamps \
             with no setpts. A Jellyfin bug, deliberately not ported. The rate is printed as \
             the exact 1000/interval, not upstream's float widened to double.",
            "An interlaced source is deinterlaced at frame rate whatever \"Double the frame \
             rate when deinterlacing\" says, because upstream's setpts would number the \
             doubled frames at the source's rate and stretch the timeline twofold. A Jellyfin \
             bug, deliberately not ported.",
            "On the software path the graph is built in upstream's order but with the \
             dar-aware software scale rather than GetSwScaleFilter, and with no setparams \
             re-tag of an SDR frame and no closing format=yuv420p, so a 4:2:2 or 4:4:4 source \
             keeps its chroma.",
            "On the software path, on an ffmpeg without tonemapx, an HDR frame is not \
             re-tagged BT.709 either: from ffmpeg 5.1 the scale converts its BT.2020 matrix \
             to BT.601, and the frame stays un-tone-mapped, as upstream's does.",
            "On the software path, on ffmpeg 5.1 or later, the frame is converted to the \
             BT.601 matrix a JPEG decoder reads, in the scale, or behind tonemapx for an HDR \
             source, whose output is BT.709. Upstream converts none, so its BT.709 previews \
             shift colour (gl-1129): a Jellyfin bug, deliberately not ported.",
            "With TrickplayOptions full_chroma, a Ferrofin setting that is off by default, the \
             software path's frame is held at 4:4:4 from the scale on, and an HDR source is \
             tone-mapped ahead of the scale, because tonemapx writes 4:2:0 only.",
            "A run that exits cleanly with no frames counts as failed, so a keyframe-only run \
             that writes none retries the standard way. Upstream retries only after a non-zero \
             exit or a hang, and its TrickplayManager then refuses the empty directory.",
            "With trickplay hardware acceleration on, a job with nothing on the GPU, a source \
             it cannot decode and a software MJPEG encoder, takes the software path with its \
             divergences, where upstream runs the same GetSwVidFilterChain through the vendor \
             chain. Neither initialises a device, except upstream with VAAPI, QSV or \
             VideoToolbox when the server's hardware encoding is on, its MJPEG encoder is \
             available (iHD for VAAPI) and trickplay's switch is off: GetInputVideoHwaccelArgs \
             re-derives the encoder from the server's switch and starts a device nothing uses. \
             With VideoToolbox, when ffmpeg accepted the flag, MediaEncoder also gives every \
             such job -hwaccel_flags +low_priority, which nothing uses without a hardware \
             decoder.",
            "On ffmpeg 5.1 or later, frames a hardware decoder hands the software MJPEG encoder \
             are converted to BT.601 at the end of the graph, from the matrix they hold (BT.709 \
             when tone-mapped, else the probed colour space; a BT.601 or untagged source is not \
             converted), where upstream converts none (gl-1157): a Jellyfin bug, deliberately \
             not ported. Measured on NVENC and on VideoToolbox's nv12 download (an M2 Pro); \
             the VAAPI and QSV downloads were measured with CPU scalers in their formats, not \
             on Intel or AMD hardware.",
            "Frames for VideoToolbox's MJPEG encoder are converted to BT.601 on the GPU by a \
             last scale_vt=color_matrix=bt470bg, from the matrix the frame holds, whenever the \
             software path would convert, or in software when the Apple chain fell back to \
             system memory. Upstream converts none, and mjpeg_videotoolbox writes the matrix \
             it is handed into the BT.601 JPEG, up to 40/255 off on a BT.709 source and 30/255 \
             on a tone-mapped HDR10 one (an M2 Pro): a Jellyfin bug, deliberately not ported \
             (gl-1169). Frames for the VAAPI and QSV MJPEG encoders are not converted yet, as \
             upstream's are not: open work (gl-1169), which needs that hardware to verify.",
            "A stream whose aspect ratio is 0:1 or does not parse keeps its stored height, \
             where upstream's height correction, which runs for every job, throws and the item \
             gets no trickplay. For 1:0, which upstream turns into a height of 0 that only a \
             fixed-size hardware scaler reads, and which then throws there too, the hardware \
             path keeps the stored height. Jellyfin bugs, deliberately not ported.",
            "The caller owns the frame directory, which the extractor clears before a retry, \
             where upstream extracts each run into a fresh temporary directory.",
            "Several widths of one video are made by one ffmpeg run, which decodes the video \
             once, where RefreshTrickplayDataAsync calls ExtractVideoImagesOnIntervalAccelerated \
             once per width (gl-1228): the filters every width's graph starts with run once and \
             are split, and each width's remaining filters, encoder and image sequence follow on \
             a branch of its own, so each width's frames are those its own run makes (compared \
             byte for byte on the software path and on NVENC). A shared run that fails, after \
             its standard-way retry when it was keyframe-only, falls back to one run per width, \
             and one width is always its own run. VAAPI and QSV keep one run per width, as their \
             split would share hardware frames ahead of the GPU scaler, which is not verified on \
             Intel or AMD hardware: open work (gl-1237). VideoToolbox keeps one run per \
             width too, until the split is checked on a Mac (gl-2195).",
            "The argument line is logged at debug, not information, because it is logged once \
             per video and width (docs/conventions/LOGGING.md), and a run stopped for writing \
             no new frame logs no lines of its own: its reason is in the error the caller \
             logs.",
            "AMF, RKMPP and V4L2M2M have no ported filter chain, so a job configured for one \
             takes the software path. That is the owner's hardware scope decision (CLAUDE.md, \
             Current scope).",
            "A git build (ffmpeg version N-…) is read as the release its libavutil names \
             (encoder_validator.rs get_ffmpeg_version_internal) and gets -fps_mode from 5.1 \
             on, where upstream's GetFFmpegVersionInternal reads every such build as 4.4 and \
             passes -vsync, which ffmpeg 9 rejects, so no frame is made. Jellyfin bug not \
             ported (gl-1796).",
            "The VAAPI device is probed when a job first uses it and cached per render node, \
             where upstream's SetFFmpegPath probes it once at startup, so a device path changed \
             from the dashboard takes effect without a restart (vaapi_probe.rs).",
        ],
    },
    VerifiedSubsystem {
        key: "image-extraction",
        upstream_file: "MediaBrowser.MediaEncoding/Encoder/MediaEncoder.cs",
        upstream_method: "ExtractImageInternal",
        ferrofin: "The ffmpeg run that writes one image (a chapter image, a video's \
                   screen-grabbed Primary, an audio file's cover art, an embedded image \
                   stream): ferrofin-mediaencoding encoder/media_encoder.rs \
                   extract_video_image, extract_image_stream and extract_audio_image \
                   (ExtractVideoImage's two overloads and ExtractAudioImage, through \
                   ExtractImage: the I-frame attempt, then the standard one, for a video \
                   frame or an image stream, the standard one alone for audio; a video \
                   frame maps no stream, and an image stream is mapped and passed as the \
                   video stream), \
                   extract_image_arguments and hdr_tone_map (ExtractImageInternal's \
                   bwdif, 3D or plain scaler, thumbnail=n=24 and tone-map chain, the \
                   -map, -fps_mode or -vsync from video_sync_option (GetVideoSyncOption \
                   \"-1\"), -ss from format_time_parameter (GetTimeParameter), -skip_frame \
                   nokey, and the outermost -f from encoding_helper/helper.rs input_format \
                   (EncodingHelper.GetInputFormat)), image_resolution_parameter \
                   (GetImageResolutionParameter, never for audio), and run_image_extraction \
                   with image_extraction_timeout (ImageExtractionTimeoutMs, else \
                   DefaultHdrImageExtractionTimeout when the frame is tone-mapped and \
                   DefaultSdrImageExtractionTimeout otherwise), compared with ExtractImage, \
                   ExtractVideoImage, ExtractAudioImage, ExtractImageInternal, \
                   GetImageResolutionParameter, GetTimeParameter and GetInputPathArgument (disc.rs \
                   input_path_argument) and, in MediaBrowser.Controller/MediaEncoding/ \
                   EncodingHelper.cs, GetInputFormat and GetVideoSyncOption, at the pinned v12.4 \
                   tag. \
                   Which stream, offset and 3D format the callers pass (the chapter image \
                   extractor, the library scan's screen grab and its audio and embedded image \
                   providers) is not part of this row.",
        date: "2026-11-16",
        divergences: &[
            "ffmpeg runs with -v error, not upstream's -v quiet, so a failed extraction's \
             error quotes the end of ffmpeg's output, where upstream's says only that \
             extraction failed for the input; a run that succeeds is not reported either way.",
            "The -vf graph is passed quoted, where upstream passes it bare, so the 3D scalers' \
             spaces split it into stray ffmpeg arguments and a 3D video gets no image. A \
             Jellyfin bug, deliberately not ported.",
            "On ffmpeg 5.1 or later the kept frame is converted to the BT.601 matrix a JPEG \
             decoder reads (scale=out_color_matrix=bt601, last in the graph, for audio cover \
             art and image streams too), where upstream converts none, so its BT.709 and \
             tone-mapped frames shift colour (gl-1158): a Jellyfin bug, deliberately not \
             ported.",
            "An offset of a day or more seeks to its full hour count, where GetTimeParameter's \
             hh format drops the days and seeks into the first 24 hours. A Jellyfin bug, \
             deliberately not ported.",
            "One thumbnail-pool slot covers both attempts of a video frame or an image stream, \
             where upstream takes the pool again for the standard attempt, so a fallback does \
             not queue behind other extractions.",
            "A failed I-frame attempt is logged at warning only when ffmpeg timed out or could \
             not start; one that wrote no image, the routine case, falls back quietly, where \
             upstream logs every failed attempt at warning: a warning per chapter would scale \
             with library size (docs/conventions/LOGGING.md).",
            "The temp directory is checked to be writable before ffmpeg runs, and the error \
             names it, where upstream creates it and lets ffmpeg fail to write the image; a \
             failed attempt's partial or empty file is deleted, where upstream leaves it there.",
            "A git build (ffmpeg version N-…) is read as the release its libavutil names \
             (encoder_validator.rs get_ffmpeg_version_internal) and gets -fps_mode from 5.1 \
             on, where upstream's GetFFmpegVersionInternal reads every such build as 4.4 and \
             passes -vsync, which ffmpeg 9 rejects, so no image is made. Jellyfin bug not \
             ported (gl-1796).",
        ],
    },
    VerifiedSubsystem {
        key: "websocket-streams",
        upstream_file: "MediaBrowser.Controller/Net/BasePeriodicWebSocketListener.cs",
        upstream_method: "HandleMessages",
        ferrofin: "handlers/websocket.rs websocket_upgrade runs handle_socket under the upgrade \
                   request's culture and UI culture (WebSocketManager's RequestUICulture, \
                   applied by ApplyRequestCulture before each inbound message and, in \
                   SendDataForConnectionAsync, before each GetDataToSendForConnection), and \
                   task_transition_message re-shows a captured snapshot \
                   in it through TaskManager::localize_tasks (ferrofin-core scheduled_tasks.rs \
                   show_text, sort_by_name); handle_socket → Streams::apply, event_stream, wake_due \
                   (drain, should_send); sessions_wake (session_event_forces), sessions_message → \
                   ferrofin-core session_manager.rs SessionEvent raises, with upsert_session's \
                   SessionActivity past SESSION_ACTIVITY_INTERVAL (LogSessionActivity, a new \
                   session included) and report_capabilities' CapabilitiesChanged \
                   (ReportCapabilities); activity_wake → ferrofin-core activity_manager.rs \
                   create_entry's entry-created raise (ActivityManager.CreateAsync EntryCreated); \
                   update_task_subscription, subscribe_tasks, task_transition_message, \
                   task_progress_wake → ferrofin-core scheduled_tasks.rs subscribe_task_updates, \
                   publish_snapshot from claim (TaskExecuting), record_result and stop_run \
                   (TaskCompleted), and \
                   TaskProgress::report's progress raise \
                   (ScheduledTaskWorker.OnProgressChanged TaskProgress). Compared with the \
                   Sessions listener \
                   (Jellyfin.Api/WebSocketListeners/SessionInfoWebSocketListener.cs), the \
                   ActivityLog listener \
                   (Jellyfin.Api/WebSocketListeners/ActivityLogWebSocketListener.cs) and the \
                   ScheduledTasks listener \
                   (Jellyfin.Api/WebSocketListeners/ScheduledTasksWebSocketListener.cs); \
                   envelope serializes each frame's DTOs directly, in declaration order, as \
                   WebSocketConnection.SendAsync's SerializeToUtf8Bytes does (property order \
                   compared with MediaBrowser.Model/Dto/SessionInfoDto.cs, \
                   Session/PlayerStateInfo.cs and Tasks/TaskInfo.cs); the size of an inbound \
                   message (websocket_upgrade), compared on 2026-12-23 (gl-1489) with \
                   WebSocketConnection.ReceiveAsync, and live against Jellyfin 12.4",
        date: "2026-11-05",
        divergences: &[
            "An inbound message over 1 MiB (MAX_MESSAGE_BYTES) closes the socket: owner decision \
             (gl-1489, 2026-12-23). Upstream sets no limit, but never answers a message of \
             64 KiB or more, nor anything after it on that socket: ReceiveAsync flushes it into \
             a Pipe that pauses at 64 KiB and is read only at the end of the message. Jellyfin \
             bug not ported.",
            "Events already queued for a socket are drained and answered with one Sessions or \
             ActivityLogEntry frame, where upstream sends one per forced event: a burst yields \
             fewer frames with the same final state.",
            "A non-administrator's Sessions frames carry the hardware accelerator blanked, as \
             GET /Sessions does; upstream's stream sends it as is.",
            "A second SessionsStart, ActivityLogEntryStart or ScheduledTasksInfoStart on a \
             socket replaces its subscription; upstream adds a second one and sends each frame \
             twice.",
            "ScheduledTasksInfoStart sends the current task list at once, where upstream's Start \
             sends nothing until a task event, because jellyfin-web's scan button has no HTTP \
             fallback; it costs one registry snapshot per subscribe and none per period, and counts \
             as the stream's last send, so progress inside the first period is held back.",
            "A task start or completion is sent with the task list captured at the transition \
             (its names, descriptions and categories shown again in the socket's culture), \
             where upstream reads the list when it sends, so a start frame never carries the \
             run's first progress report, which upstream's can; a progress frame due while one \
             is still queued is dropped, so a short run never shows out of order, and a later \
             report sends once the period has passed.",
            "A socket's task list is ordered in its own upgrade request's culture. Upstream's one \
             send loop per listener orders every socket's list in the CurrentCulture it inherited \
             when the listener was built, on the first request after boot to reach the WebSocket \
             middleware (any request, not only a /socket upgrade); no client shows the order as \
             sent, since jellyfin-web sorts the tasks itself (owner decision 2026-11-05, gl-428).",
            "A session list that cannot be built is logged and skipped and the subscription stays; \
             upstream logs it and drops the connection's subscription.",
            "A session's NowPlayingItem map members (ImageTags, ProviderIds, ImageBlurHashes, \
             RequiredHttpHeaders, and Trickplay's media source ids) are written in hash order, \
             as on every item endpoint, not upstream's insertion order; Trickplay lists each \
             source's widths largest first, as the trickplay row says.",
            "A *Start whose Data is missing, has no second field or holds a field that does not \
             parse as a whole number still subscribes, at jellyfin-web's 1500 ms when the period \
             is at fault, where upstream's Start throws and makes no subscription.",
            NOW_PLAYING_ITEM_BUILT_ON_READ,
        ],
    },
    VerifiedSubsystem {
        key: "images",
        upstream_file: "src/Jellyfin.Drawing/ImageProcessor.cs",
        upstream_method: "GetImageCacheTag",
        ferrofin: "The image cache tags (ImageTags, BackdropImageTags, the Parent*, Series*, \
                   Album* and People[] tags, ImageBlurHashes' keys, Chapters[].ImageTag, \
                   search hints, GET /Items/{itemId}/Images, ChannelPrimaryImageTag, a user's \
                   PrimaryImageTag); image serving and processing are compared per \
                   operation, apart from the Live TV artwork rule below (ferrofin-livetv \
                   projection.rs is_artwork_url, channel_images_update, \
                   program_images_update and remote_image, whose URL row is dated \
                   DateTime.MinValue as UpdateImage's and SetImagePath's new ItemImageInfo \
                   leaves it, manager.rs add_provider_metadata; ferrofin-traits \
                   item_image_info.rs live_tv_image_is_internal, read by handlers/images.rs \
                   live_tv_image_is_servable, ferrofin-providers provider_manager.rs \
                   delete_image and ferrofin-core dto_service.rs primary_image_aspect_ratio, \
                   dynamic_images.rs local_images and item_repository.rs \
                   swap_item_images). ferrofin-drawing processor.rs \
                   get_image_cache_tag (the owning \
                   item's path, null as empty) and get_image_cache_tag_for_path (md5 of the \
                   UTF-16 path + DateModified ticks, as a .NET Guid \"N\") ← ferrofin-core \
                   dto_service.rs image_tag, tag_and_fill_blur_hash (attach_images, \
                   add_inherited_images, parent_primary_tag, attach_people with \
                   person_paths) over the page's one image read, load_images_batch, which \
                   lists each stored image once (ferrofin-db padded_in_chunks binds each id \
                   once), the chapter tags (the stored item path, \
                   virtual_paths reverse); search_manager.rs fill_artwork; \
                   handlers/images.rs image_info_dto; ferrofin-livetv manager.rs \
                   channel_image_tags (a channel has no path); user_manager.rs get_user_dto \
                   (the profile image's own path). Item paths as item_repository.rs mapped \
                   reads them (BaseItemMapper.Map's ExpandVirtualPath), and every stored \
                   image row through item_repository.rs image_info_from_row (the DTO page \
                   read, GET /Items/{itemId}/Images and the scan's change detection; \
                   BaseItemMapper.MapImageFromEntity: the path expanded, the type cast as \
                   stored, a missing date read as DateTime.MinValue). Compared with \
                   Jellyfin.Server.Implementations/Item/BaseItemMapper.cs \
                   (MapImageFromEntity), \
                   Emby.Server.Implementations/Dto/DtoService.cs (GetImageCacheTag, \
                   GetPrimaryImageAspectRatio, \
                   GetTagAndFillBlurhash, GetTagsAndFillBlurhashes, AddInheritedImages, \
                   AttachPeople), \
                   Jellyfin.Server.Implementations/Item/ChapterRepository.cs (Map), \
                   Jellyfin.Api/Controllers/ImageController.cs (GetItemImageInfos), \
                   Jellyfin.Api/Controllers/SearchController.cs (GetSearchHintResult), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (DeleteImageAsync, \
                   SwapImagesAsync), \
                   Emby.Server.Implementations/Images/BaseDynamicImageProvider.cs \
                   (GetStripCollageImagePaths), \
                   src/Jellyfin.LiveTv/LiveTvDtoService.cs (GetImageTag), \
                   src/Jellyfin.LiveTv/Guide/GuideManager.cs (GetChannel, UpdateImage), \
                   MediaBrowser.Controller/Entities/BaseItemExtensions.cs (SetImagePath) and \
                   Jellyfin.Server.Implementations/Users/UserManager.cs (GetUserDto). Also the \
                   download of a remote image: ferrofin-providers image_download.rs \
                   open_image (guarded_http.rs GuardedHttp::send, which follows and vets each \
                   redirect; destination.rs ImageDestinations), provider_manager.rs \
                   cached_remote_image, and the scan's downloads of a credited person's \
                   profile photo (the credit's URL from TheMovieDb, TheTVDB, or an NFO \
                   actor's <thumb> through library_scan.rs person_to_entity; a local file an \
                   NFO actor's <thumb> names is stored where it is, enrich_people) and a studio's \
                   thumb (ferrofin-core library_scan.rs \
                   download_image and studio_thumb, named from the resolved type through \
                   tmdb.rs TmdbClient::download and studios.rs StudiosClient::download; \
                   enrich_people and enrich_studio_images hand the file to ferrofin-providers \
                   image_save.rs ImageFileSaver through finish_artwork, which puts a person's \
                   or a studio's new art beside its own folder while that is in the server's \
                   own directories, and otherwise follows the library's opt-in; rows stored \
                   before keep their art-folder files), and the artwork an \
                   NFO names, an item's <thumb> and <fanart><thumb>, an album's and an \
                   artist's included (library_scan.rs fetch_local_nfo's LocalNfo.artwork, taken \
                   in collect_artwork before the image providers run): by URL, saved by \
                   save_nfo_images for each \
                   type the item has no image of, whatever the library's image fetchers and \
                   per-type limits, as upstream (downloaded through tmdb.rs \
                   TmdbClient::download, written by artwork.rs write_acquired_image and \
                   published by finish_artwork's image saver; music.rs music_images leaves the \
                   types saved for an album or an artist alone); and by local file, artwork.rs \
                   merge_nfo_files (MergeImages, over local_images/merge.rs \
                   merge_local_images), kept on later scans by keep_stored_images while the \
                   file is there (ValidateImages), \
                   and where every image the server keeps is saved: the item's \
                   GetInternalMetadataPath, {metadata}/library/{idN[..2]}/{idN}, under \
                   GetStandardSavePath's name for a save that is not local (ferrofin-db \
                   art.rs own_art_dir and internal_image_stem, re-exported by \
                   ferrofin-providers local_images/merge.rs; used by \
                   provider_manager.rs write_image_file and write_acquired_image for an \
                   upload, a chosen remote image, a refresh's downloads and a plugin's \
                   images; ferrofin-core dynamic_images.rs refresh_item for a collage or a \
                   copy, and library_scan.rs refresh_library_image, art_dir_for, \
                   own_art_dir_of and art_stem for the library tiles and the scan's \
                   downloads, extractions and grabbed frames), with the replaced file \
                   deleted (provider_manager.rs remove_replaced_internal_file, \
                   dynamic_images.rs replaced_primary), \
                   and what a save through the provider manager records of its images: \
                   ferrofin-providers provider_manager.rs update_images, run by \
                   update_to_repository (an upload, a chosen image, a delete, a reorder, \
                   a collection's edit, the metadata editor's save of the item and of each \
                   child its lock, rating or tag cascade saves, handlers/item_update.rs), \
                   by a refresh's save and, not forced, by GET /Items/{itemId}/Images \
                   (update_outdated_images): it measures each local \
                   image that image_metadata.rs image_needs_refresh flags, or every one for \
                   a save from ImageUpdate up in upstream's order (an image, download or \
                   edit save), with image_metadata.rs fill_image_metadata (the scan's too: \
                   0x0 when the size cannot be read, an empty blurhash when it cannot be \
                   computed), dating it by its file and dropping one whose file is gone, \
                   the rows written only while they are the ones it read, else read and \
                   changed again (edit_stored_images over \
                   ItemPersistenceService::save_item_images_if_unchanged), since \
                   SaveImagesAsync writes the item's one list as it is at the save, \
                   and what a symbolic link counts as where the local image providers list a \
                   folder (ferrofin-providers local_images/directory_service.rs \
                   FsDirectoryService, for a library's own folder and media locations and a \
                   season without a folder; ferrofin-core directory_cache.rs DirectoryCache, \
                   for every item a scan walks; both over ferrofin-util file_helper.rs \
                   link_target): its target, a directory or a file of the target's length, \
                   and one that dangles a file that does not exist, compared with \
                   Emby.Server.Implementations/IO/ManagedFileSystem.cs \
                   (GetFileSystemMetadata), \
                   MediaBrowser.LocalMetadata/Images/LocalImageProvider.cs (GetImage, \
                   PopulateBackdropsFromExtraFanart), \
                   MediaBrowser.LocalMetadata/Images/EpisodeLocalImageProvider.cs \
                   (GetImageFilesFromFolder), \
                   MediaBrowser.Providers/Manager/ProviderManager.cs (SaveImage), \
                   MediaBrowser.Providers/Manager/ItemImageProvider.cs (EnableImageStub, \
                   SaveImageStub: a Person and a Studio are IItemByName, so their remote \
                   images reach SaveImage through a stub; MergeImages, UpdateReplaceImages and \
                   RefreshImages), \
                   MediaBrowser.Providers/Manager/ImageSaver.cs (SaveImage, \
                   GetStandardSavePath), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (GetInternalMetadataPath), \
                   Jellyfin.Server/Startup.cs (the NamedClient.Default handler), \
                   MediaBrowser.Controller/Extensions/XmlReaderExtensions.cs \
                   (GetPersonFromXmlNode), \
                   MediaBrowser.XbmcMetadata/Parsers/BaseNfoParser.cs (FetchThumbNode), \
                   MediaBrowser.Providers/Manager/MetadataService.cs (RefreshWithProviders' \
                   local-provider loop, MergePeople) and \
                   Jellyfin.Server.Implementations/Item/ItemPersistenceService.cs \
                   (SaveImagesAsync), \
                   Emby.Server.Implementations/Library/LibraryManager.cs \
                   (SavePeopleMetadataAsync, UpdateImagesAsync, ImageNeedsRefresh, \
                   RunMetadataSavers, UpdateItemsAsync, ConvertImageToLocal), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (ValidateImages, \
                   UpdateToRepositoryAsync), MediaBrowser.Controller/Entities/Video.cs \
                   (UpdateToRepositoryAsync), Jellyfin.Api/Controllers/ItemUpdateController.cs \
                   (UpdateItem and its cascades' UpdateToRepositoryAsync(MetadataEdit)) and \
                   src/Jellyfin.Drawing/ImageProcessor.cs (GetImageBlurHash)",
        date: "2026-12-24",
        divergences: &[
            "A remote image row is not downloaded into a local file when its item is saved \
             (UpdateImagesAsync's ConvertImageToLocal): it stays a URL, downloaded when it is \
             served (cached_remote_image). Upstream's rows of that kind are a Live TV \
             channel's logo, which gl-1560 proposes as an accepted divergence (its P8), \
             pending the owner's decision.",
            "An image uploaded while the item is refreshed stays (owner decision \
             2026-12-24, gl-2277): \"Replace all images\" replaces the images the item had when \
             its refresh started, told by the stored rows (local_images/merge.rs same_image), and \
             a downloaded image that meets an uploaded one of its type is dropped. Upstream's \
             RefreshImages does the same while it fills missing images, as SaveImage sets each on \
             the one item, but under ReplaceAllImages replaces an upload that lands before its \
             type's download. library_scan/uploads.rs for an item with a file, \
             provider_manager.rs persist_acquired_images for one without. Not yet for a drawn \
             collage or library tile, a studio's first thumb or a person's photo (gl-2317).",
            "Ahead of the pin (gl-2135): a Schedules Direct image is asked for only while \
             Schedules Direct allows it, as jellyfin/jellyfin#18048 does (85fa90cb75, merged \
             after v12.4 and in no release yet). cached_remote_image asks ferrofin-livetv \
             schedules_direct.rs (SchedulesDirectImages: CanDownloadImage, \
             ReportImageDownloadSuccess, ReportImageDownloadFailure) before each download and \
             hands it a refused response's body, whatever the status: 5002, 5003 and 5004, or \
             ten failures in a row with no code, stop image downloads until 00:00 UTC, and an \
             image refused with 5000 is not asked for again for at least 30 days (the list \
             stops growing at 10,000). Where #18048's ImageController answers 404, so does the \
             image route. v12.4 reads no image response and checks only the limit its metadata \
             requests met, only in PreCacheImages. Unlike #18048, any image refused on a view \
             is left alone for the negative cache's time (#18048 takes the row off on a 403 or \
             404, and on another status asks again on every view), one image is asked for at a \
             time, so that those waiting learn of the limit, and a cooldown that sent nothing \
             does not count as a failure.",
            "Art an earlier build saved in the item's {metadata}/library/{ID} folder (and an \
             older scan's lower-cased {id} one), under Ferrofin's own names, stays there: the \
             scan finds it and its rows keep naming it, until a new image of its type replaces it \
             (an upload, a chosen or downloaded image, a redrawn collage or tile, or a \
             \"Replace existing images\" refresh) and its file is deleted, while Jellyfin counts \
             only GetInternalMetadataPath as the item's. Fix path: gl-1916, an owner decision.",
            "A channel's, a Live TV channel's or programme's and a channel-supplied item's art is \
             saved in the library layout, where GetInternalMetadataPath's overrides use \
             channels/ and livetv/ (Channel.cs, LiveTvChannel.cs, LiveTvProgram.cs). Fix path: \
             gl-1917.",
            "A stored blurhash that is not UTF-8 reads as none, and the scan computes it \
             again, where MapImageFromEntity's Encoding.UTF8.GetString replaces the \
             invalid bytes with U+FFFD and sends the garbled hash. An empty one reads as \
             none too: \
             GetTagAndFillBlurhash drops it as well, so only GET /Items/{itemId}/Images \
             differs, its BlurHash absent instead of \"\". Jellyfin bug not ported.",
            "Decoding and resizing run under limits upstream does not have (owner decision \
             2026-10-31, gl-1097), the settings image_decode_max_megapixels, \
             image_decode_max_memory_mb and image_resize_budget_mb, because a failed allocation, \
             which Skia reports as an exception, ends a Rust process. An image past one is \
             served as its original file, as ImageProcessor.ProcessImage's catch-all does with \
             any failed encode, and one too large to decode has no blur hash and is left out of \
             a collage or the splashscreen.",
            "A remote image is downloaded under a limit upstream does not have (owner decision \
             2026-10-31, gl-1095), the setting image_download_max_mb: ProviderManager.SaveImage \
             reads any body into memory. Past the limit it is refused and the read stops. \
             cached_remote_image streams to a file, so it holds no body in memory. As upstream, \
             one request at a time downloads a URL (_imageSaveLock, around cached_remote_image \
             and save_image_from_url), but its 10 s memory cache of the bytes is not ported: an \
             image request has the file instead, and a second save of a URL downloads it again.",
            "A remote image's first bytes must be an image whatever the response declares \
             (owner decision 2026-10-31, gl-1095), where SaveImage trusts any image/* type: the \
             first file stored for a URL or an item stays there. The formats are listed in \
             image_download.rs is_image, with SVG and tvheadend's untyped /imagecache/ URLs \
             allowed.",
            "A person's profile photo or a studio's thumb that the scan downloads is named \
             from its type only when that is JPEG, PNG, WebP or GIF, the formats the scan's \
             art-folder readers know (library_scan.rs ART_FILE_EXTENSIONS), and any other \
             image is stored as .jpg. ImageSaver.GetStandardSavePath names every type from \
             MimeTypes.ToExtension and throws for one it has no extension for.",
            "A credited person's profile-photo URL that gave the scan no photo, whatever the \
             failure, is not asked again by a later credit until a restart (gl-1477, decided at \
             triage; it counts a 404, a 403 and a non-image as answers, as gl-1095 does for a \
             remote image): the person's own refresh and the people task's missing-image \
             refresh still ask. Upstream's SavePeopleMetadataAsync stores the URL as a remote \
             Primary, which ConvertImageToLocal removes after a 404, a 403 or a non-image, so \
             the next crediting save asks again, and keeps after any other HTTP or I/O \
             failure, so no later credit asks.",
            "An NFO names as artwork only an existing file whose extension is in \
             BaseItem.SupportedImageExtensions, and for a symbolic link the file it ends at too \
             (owner decision 2026-12-23, gl-1818): local_images/directory_service.rs \
             nfo_image_file, asked where the parser resolves an item's <thumb>, by \
             person_to_entity for an actor's, and by enrich_people again before a person's \
             Primary is stored. Upstream's FetchThumbNode takes any existing file and \
             SavePeopleMetadataAsync any text, and GET /Items/{itemId}/Images/{imageType}, which \
             asks for no sign-in, then serves it. A path refused for an actor leaves the credit to \
             a remote provider's photo URL (merge_people), where upstream's MergePeople keeps the \
             path.",
            "A save beside the item, and \"Replace all metadata\" with \"Replace existing images\", \
             delete the image they replace only in the item's own metadata folder or where its art \
             is saved or found beside it (image_save.rs deletable, BesideArt and policy.rs \
             in_art_folder; for a library its own folder, not its media locations, where one of \
             its images can be found too), so a file an NFO named elsewhere stays, and so does \
             one in an extrafanart, extrathumbs or metadata folder that is a symbolic link \
             (gl-1828): its files are elsewhere on the disk. A backdrop saved into a linked \
             extrafanart takes the next name free there, and its copy in a linked extrathumbs \
             is not written over a file. For an item whose art is saved beside it, upstream's \
             SaveImage and RemoveImages delete the replaced image wherever it is, and SaveImage \
             writes over a file of the name it chose.",
            "A symbolic link back to a directory on its own path is not followed (gl-1828, \
             file_helper.rs link_target): GetFileSystemMetadata has no such guard, and a v12.4 \
             scan of a folder with one had not ended after three minutes. Jellyfin bug not \
             ported.",
            "A dangling symbolic link named as an episode's image is passed over (gl-1828, \
             episode_image_provider.rs), as every other item's is. EpisodeLocalImageProvider \
             checks neither Exists nor Length, so v12.4 stores it as the Primary and answers its \
             image route with 404. Jellyfin bug not ported.",
            "A person's photo outside the metadata directory whose file is gone (an NFO named it) is \
             dropped by the next refresh of an item that credits them with another photo, before \
             that one is fetched (library_scan.rs people_with_primary). SavePeopleMetadataAsync \
             sees the row and leaves it broken until the person's own refresh validates their \
             images, which also drops it here when no credit has another photo.",
            "The artwork an artist.nfo names is not saved for an artist known only by name, whose \
             NFO music.rs music_fold_start reads for its metadata alone, and only when a remote \
             provider runs. Fix path: gl-2264.",
            "Under \"Replace existing images\", an NFO's fanart saved as a Backdrop is kept and \
             the item's earlier downloaded backdrops are replaced, as for any replaced type, \
             while the image providers only fill the backdrops the limit has left. Upstream \
             takes Backdrop out of the replace set once the NFO saved one, so it keeps the \
             earlier backdrops and adds another copy of the NFO's to them on every such \
             refresh. Jellyfin bug not ported.",
            "A remote image download refuses loopback, private, link-local, CGNAT and reserved \
             addresses, on its first request and on every redirect it follows (owner decision \
             2026-10-31, gl-1096), unless image_private_http_allow lists the host, its address \
             or its network, or the host is a configured Live TV tuner's; upstream's \
             NamedClient.Default (Startup.cs) has no destination policy and follows redirects \
             anywhere. A refusal counts as an answer, as a 404 does. A download follows at \
             most 10 redirects, reqwest's default, where .NET's handler follows 50. After a \
             redirect, SaveImage's fallback to the URL's suffix is not taken: a response with no \
             type, or application/octet-stream, is refused, but for the tvheadend \
             /imagecache/ workaround, which still names PNG.",
            "A row whose URLs all gave no image stays, and each URL is left alone for \
             image_negative_cache_ttl_secs (owner decision 2026-10-31, gl-1095), where \
             LibraryManager.ConvertImageToLocal's removeOnFailure removes the row, for the same \
             reason, so that a refresh must bring it back. The same answers count: a 404, a 403 \
             and a non-image, plus a body past the limit or failing the content check. Any \
             other failure throws there and moves on to the next URL here, and neither removes \
             the row or remembers the URL.",
            "A timer with a blank name (the new-timer defaults without a programId, or a \
             series timer, a series timer's timer or a programme whose name is blank) runs no \
             lookup by name: ferrofin-livetv manager.rs fill_images finds artwork only by a \
             listings series id then, where LiveTvDtoService.FillImages filters on nothing and \
             takes the library's first series' Thumb and Backdrop, and the first series' Primary \
             (a series timer's) or the guide's first programme's (a programme's). Fix path: \
             gl-1790, an owner decision.",
            "A tuner's or guide's artwork is kept only as an absolute http or https URL, and a \
             channel's or programme's stored row that is neither a URL nor a file in the \
             internal metadata directory is neither served nor listed. Upstream's SetImagePath \
             also accepts a local file path there. Jellyfin bug not ported.",
            "The other uses of such a stored row stop at the same directory. DELETE removes the \
             row and leaves the file, where DeleteImageAsync deletes any local file. A Primary \
             with no stored size reports the kind's default PrimaryImageAspectRatio, as a file \
             that cannot be read does, where GetPrimaryImageAspectRatio opens it. A collage \
             skips it, where GetStripCollageImagePaths draws any local file. A reorder \
             exchanges two rows' files only when both are in that directory, and otherwise does \
             nothing, where SwapImagesAsync swaps any local files. Same Jellyfin bug as the \
             entry above, not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "user-data",
        upstream_file: "Emby.Server.Implementations/Library/UserDataManager.cs",
        upstream_method: "SaveUserData",
        ferrofin: "The write path, plus the read path only where a page's version groups get \
                   their user data and where a page lists an item twice (get_user_data_dtos_for_rows \
                   resolves each item once, so every occurrence gets its stored row, as \
                   GetUserDataBatch's TryGetValue on the grouped rows does). ferrofin-core \
                   user_data_manager.rs mutate_row \
                   (SaveUserData with its retired-key update, GetUserData, ResolveUserDataRow), \
                   with the item's keys from user_data_key_repository.rs load_identities and \
                   KEY_ROWS_SQL (GetUserDataKeys, from the series a Season or an Episode \
                   names in SeriesId, else its nearest Series parent, read in the same \
                   statement as the item), save_user_data_with_reason (the \
                   UpdateUserItemDataDto SaveUserData), \
                   save_play_state and apply_play_report (UpdatePlayState), \
                   reset_playback_stream_selections (ResetPlaybackStreamSelections), \
                   record_playback_start, set_likes, mark_item_played, mark_item_unplayed, \
                   mark_container with mutate_rows (a container's members, a chunk per write \
                   transaction), clear_own_play_state and propagate_played_state. Compared with \
                   Emby.Server.Implementations/Session/SessionManager.cs (OnPlaybackStart, \
                   OnPlaybackProgress, UpdatePlaybackSettings, OnPlaybackStopped), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (MarkPlayed, MarkUnplayed), \
                   MediaBrowser.Controller/Entities/Folder.cs and \
                   MediaBrowser.Controller/Entities/Movies/BoxSet.cs (MarkPlayed, MarkUnplayed), \
                   MediaBrowser.Controller/Entities/TV/Episode.cs and \
                   MediaBrowser.Controller/Entities/TV/Season.cs (Series, FindSeriesId, \
                   GetUserDataKeys), MediaBrowser.Controller/Entities/Audio/Audio.cs \
                   (GetUserDataKeys; the keys themselves from user_data_keys.rs \
                   user_data_keys), \
                   MediaBrowser.Controller/Entities/Video.cs (PropagatePlayedState) and \
                   Jellyfin.Api/Controllers/UserLibraryController.cs (MarkFavorite, \
                   UpdateUserItemRatingInternal). Also the answer of the rating writes and of \
                   the played marks on an item that is no container: set_likes, \
                   mark_item_played and mark_item_unplayed answer get_user_data_dto read after \
                   the write (after propagate_played_state for the marks), compared with \
                   Emby.Server.Implementations/Library/UserDataManager.cs (GetUserDataDto), \
                   Jellyfin.Api/Controllers/UserLibraryController.cs \
                   (UpdateUserItemRatingInternal) and Jellyfin.Api/Controllers/\
                   PlaystateController.cs (UpdatePlayedStatus). The version groups: \
                   dto_service.rs prefetch's \
                   version user data (a page item's from the page's own read, a version off \
                   the page from user_data_manager.rs get_stored_user_data_batch), compared \
                   with Emby.Server.Implementations/Library/UserDataManager.cs \
                   (GetUserDataBatch, whose cache answers the page's items, and \
                   GetResumeUserDataBatch), Emby.Server.Implementations/Dto/DtoService.cs \
                   (GetBaseItemDtos) and Emby.Server.Implementations/Library/\
                   MediaSourceManager.cs (SetAlternateVersionResumeStates). After a scan or \
                   boot-repair fold, item_persistence_service.rs agree_user_data (the \
                   retired-key update of SaveUserData, from the row ResolveUserDataRow reads), \
                   compared with Jellyfin.Server.Implementations/Item/\
                   ItemPersistenceService.cs (ReattachUserDataAsync, ReconcileUserDataAsync). \
                   Also the read path of the folder played test: item_repository.rs \
                   get_is_played with translate_query.rs build_is_played_query \
                   (resolve_descendant_query's \
                   closure and links, each item through push_leaf_is_played_per_row), compared \
                   with Jellyfin.Server.Implementations/Item/BaseItemRepository.Querying.cs \
                   (GetIsPlayed), BaseItemRepository.TranslateQuery.cs \
                   (BuildLeafIsPlayedFilter), src/Jellyfin.Database/\
                   Jellyfin.Database.Implementations/DescendantQueryHelper.cs \
                   (GetAllDescendantIds) and MediaBrowser.Controller/Entities/Folder.cs \
                   (IsPlayed). And the played state of a folder's played/total counts \
                   (UnplayedItemCount, PlayedPercentage, Played): item_count_service.rs \
                   get_played_and_total_count_batch (folder_leaf_counts_query, and \
                   WHOLE_SERVER_PLAYED_COUNT_SQL for the AggregateFolder), \
                   get_played_and_total_count and \
                   get_played_and_total_count_from_linked_children (translate_query.rs \
                   build_leaf_played_and_total_query), each leaf through push_is_played_by, \
                   compared with Jellyfin.Server.Implementations/Item/ItemCountService.cs \
                   (GetPlayedAndTotalCountBatch, GetPlayedAndTotalCountFromQuery) and \
                   DescendantQueryHelper.cs (IsPlayedBy, PlayedStateBy); which leaves are \
                   counted is not part of this row. And the row that answers for an item whose \
                   rows are all under keys it no longer has: user_data_manager.rs preferred_row, \
                   compared with Emby.Server.Implementations/Library/UserDataManager.cs \
                   (ResolveUserDataRow) and with what a running 12.4 shows; the row a folder \
                   listing's user-data filters read (item_repository.rs folder_own_user_data, \
                   MediaBrowser.Controller/Entities/UserViewBuilder.cs Filter) is the same one",
        date: "2026-12-24",
        divergences: &[
            "After a scan or boot-repair fold, which upstream does not have (it deletes the \
             duplicate, and ReconcileUserDataAsync gives the user's rows the most recent play when \
             its detached history reattaches), each user's rows of the kept item take the values \
             of the row under the first current key the user holds, else of the most recent \
             play, so an explicit unplay under that key stands against an older row's later \
             play.",
            "Each change reads the row inside its write transaction, so two overlapping saves of \
             one item both land; upstream's GetUserData hands each caller a copy and SaveUserData \
             writes every column back, so there the later save undoes the earlier one.",
            "Marking a series, season, box set, playlist, album or folder unplayed also resets \
             the play state on the container's own rows, where upstream's MarkUnplayed only walks \
             the members, so a Played set on a container through the UserData API survives it \
             there. The clear resets the play state versions before 1.4.0 wrote on containers, which \
             would otherwise show an album or a library as played for good. Deliberate divergence \
             (owner decision 2026-11-20, gl-1064).",
            "A container's members are saved a chunk at a time, each chunk in one write \
             transaction, where upstream's Folder.MarkPlayed commits each member's SaveUserData \
             alone and stops at the first that fails: here a member's write that fails also rolls \
             back the members of its chunk saved before it, and a version's save that fails \
             leaves the chunk's later members saved (gl-1321).",
            "A folder listing without Recursive filters by IsPlayed on the item's own row, where \
             UserViewBuilder.Filter also counts a movie as played once another of its versions is \
             (gl-2297).",
        ],
    },
    VerifiedSubsystem {
        key: "access-filtering",
        upstream_file: "MediaBrowser.Controller/Entities/BaseItem.cs",
        upstream_method: "IsVisibleStandaloneInternal",
        ferrofin: "The library half of access filtering: which libraries a user may open, and \
                   what a request naming an item may reach; the rating and tag rules are \
                   compared per operation. ferrofin-core item_visibility.rs visible, \
                   standalone, folder_allowed (BaseItem.IsVisibleStandalone, Folder.IsVisible, \
                   CollectionFolder.IsVisible, BoxSet.IsVisibleStandalone, \
                   Playlist.IsVisibleStandalone) and user_view_manager.rs \
                   get_user_root_children (Folder.GetChildren, \
                   UserRootFolder.GetEligibleChildrenForRecursiveChildren); item_repository.rs \
                   visible_view_rows → library_enabled under scope_to_user_libraries, \
                   root_folder_top_parents and grouped_libraries (GetChildren(user, true) in \
                   AddUserToQuery's GetUserViews, UserViewManager.HasVisibleItem and \
                   GetTopParentIdsForQuery's grouping arm), and UserViewMaterialisation, the \
                   scope's get_user_views_with_query call that writes the user's views as \
                   AddUserToQuery's GetUserViews call writes them (LibraryManager.AddUserToQuery, \
                   UserViewManager.GetUserViews, compared 2026-11-10), with \
                   user_view_manager.rs view_refresh_due, stamp_view_refresh and \
                   save_view_refresh dating and refreshing the views it writes: \
                   ensure_user_playlists_view the Playlists \
                   view (LibraryManager.GetNamedView, compared 2026-11-11), grouped_view a \
                   grouped view and shadow_view a shadow view (GetNamedView's user overload, \
                   GetShadowView), folders_view and provision_live_tv_view the Folders and \
                   Live TV views (GetNamedView(name, viewType, sortName), \
                   MetadataService.RefreshMetadata; compared 2026-11-26), and queue_view_image \
                   drawing a grouped or Playlists view's collage in the background through \
                   dynamic_images.rs DynamicImageKind::UserView, user_view_sources and \
                   strip_collage_path (DynamicImageProvider: Supports, GetItemsWithImages, \
                   CreateImage; BaseDynamicImageProvider: FetchAsync, HasChanged, \
                   GetStripCollageImagePaths, CreateThumbCollage; MetadataService.GetProviders' \
                   runAllProviders; StripCollageBuilder.BuildThumbCollageBitmap; compared \
                   2026-11-27, and live against Jellyfin 12.4), reading a library's \
                   options at its \
                   Path expanded as BaseItemMapper.Map expands it \
                   (CollectionFolder.GetLibraryOptions, compared 2026-11-05); handlers/items.rs \
                   require_scope_visible, require_scope_id_visible, retain_visible_ids at the \
                   routes that take a scope (ItemsController.GetItems, \
                   LibraryManager.AddUserToQuery); handlers/streaming.rs \
                   require_streamable_item at the stream, HLS, universal audio, subtitle and \
                   attachment routes (StreamingHelpers.GetStreamingState, \
                   SubtitleController.GetSubtitle, VideoAttachmentsController.GetAttachment); \
                   handlers/media_info.rs playback_info (MediaInfoController.GetPlaybackInfo, \
                   GetPostedPlaybackInfo); item_repository.rs \
                   resolve_views_with_parent and item_visibility.rs hidden_playlists on \
                   listings that can hold a playlist (Folder.QueryRecursive, \
                   Folder.QueryWithPostFiltering, Playlist.IsVisible), and through \
                   without_hidden_playlists on the providers' candidates of a GET \
                   /Search/Hints or GET /Items search (compared 2026-12-23); dto_service.rs \
                   get_base_item_dtos' IsVisible pass (DtoService.GetBaseItemDtos), which of \
                   the handlers GET /Items/Suggestions and the six /{kind}/{itemId}/Similar \
                   routes ask for, as their controllers do, and GET /Movies/Recommendations \
                   runs through filter_visible_items before its one projection; \
                   handlers/items.rs ProviderSearch::page, which runs \
                   filter_visible_items_standalone over a GET /Items search's rows before ranking \
                   them (ItemsController.GetItems' GetBaseItemDtos(orderedItems, dtoOptions, \
                   user)); translate_query.rs build_search_provider_query over \
                   item_repository.rs search_access' scope_to_user_libraries (a parent that is \
                   one of the user's libraries narrows it to that library's top parents, which \
                   the parent filter's rows carry) \
                   (SqlSearchProvider.ApplyUserAccessFilter: SearchQueryAccessFilter.Build, \
                   ConfigureUserAccess, ApplyAccessFiltering), append_ancestor_predicates for \
                   the library scope, the by-name exemption and the by-name access \
                   (ApplyTopParentFiltering, GetExemptedItemByNameTypes, \
                   ApplyItemByNameAccessFiltering) and push_access_filter for the parental, \
                   alternate-version and owner rules (compared 2026-12-21); \
                   handlers/live_tv.rs query_programs_inner \
                   (LiveTvController.GetLiveTvPrograms, GetPrograms); and the country an \
                   item's rating is scored by, metadata_country over the libraries in the order \
                   of item_visibility_repository.rs LIBRARIES_SQL \
                   (BaseItem.GetPreferredMetadataCountryCode, LibraryManager.GetCollectionFolders, \
                   GetLibraryOptions, and BaseItemRepository.ApplyOrder's SortName, which \
                   orders the user root's children; compared 2026-12-24)",
        date: "2026-11-01",
        divergences: &[
            "A listing with a user leaves out the playlists that fail \
             Playlist.IsVisibleStandalone, so its paging and TotalRecordCount stay right: GET \
             /Items and the facet routes over the same query by id in its SQL, GET \
             /Search/Hints and a GET /Items search from the providers' candidates before they \
             are cut to the window (gl-2251). Upstream checks only a recursive query limited \
             to BoxSet and Playlist, so a mixed one lists every user's private playlists. GET \
             /Items/Suggestions hides them upstream too, through IsVisible on the page; here \
             they leave the SQL as well, so these rows no longer shorten a non-administrator's \
             page or count in its total. An administrator keeps upstream's answer on every \
             one of these routes, except the total of a GET /Items search (below). Jellyfin \
             bug not ported (owner decision 2026-10-31, gl-831). TODO(gl-1127): box sets \
             hidden by BoxSet.IsVisible are still listed, as upstream, except by a GET /Items \
             search (below).",
            "A GET /Items search with a user (an API key's named user too) leaves out the rows \
             that fail IsVisibleStandalone (another user's private playlist, a playlist or box \
             set the user may not see, a row whose parent or library the user may not open) \
             before it ranks, counts and pages them. Upstream counts every row and only its \
             page drops the ones that fail IsVisible, which is less strict, as for ids below, \
             and has no administrator arm: for an administrator the rows match and the total \
             differs. \
             Jellyfin bug not ported (gl-831, gl-2223).",
            "A request naming an item as its scope (parentId, ids, seriesId, appearsInItemId) \
             stops at the libraries the user may open, on every route that takes one: a \
             library or view must pass IsVisible and anything else IsVisibleStandalone, or \
             the request answers 403, a BoxSet or Playlist browse included, and ids are \
             reduced to those that pass IsVisibleStandalone. Upstream applies IsVisible \
             alone, on GET /Items and GET /Trailers, and answers 401. Jellyfin bug not ported \
             (owner decisions 2026-10-31 and 2026-11-01, gl-1091, gl-1136).",
            "A request naming a user is held to that user on the stream, HLS, universal audio, \
             subtitle Stream.{format} and attachment routes: the default policy runs (a disabled \
             account 401, remote access and the access schedule 403), and the item, and the \
             version a mediaSourceId names, must pass IsVisibleStandalone or the route answers \
             404. Upstream's GetStreamingState reads the item with no user, and its stream and \
             Stream.{format} actions are anonymous; only its attachment action already checks \
             the item for a user, and neither the policy nor the version. A channel takes the \
             same check, as PlaybackInfo does, and so does a DVR recording, which is the \
             library item of its file (Live TV access does not gate it, as upstream). On the \
             routes upstream \
             leaves anonymous, no credential, a token that names nobody and an API key \
             stay so, which binds a client that sends its token. The legacy /hls/ \
             routes are outside this: they serve a transcode's file by its random name, and \
             the item id selects nothing, as upstream. Deliberate divergence (owner decision \
             2026-10-31, gl-1090).",
            "An unscoped query for a user writes the user's views (the Playlists view, a \
             grouped view, the Folders view, the Live TV view), where upstream's \
             AddUserToQuery calls GetUserViews on every such query: for the life of the \
             process, once per user and per set of root folders the user may see. Those \
             writes create a missing row or rename a Playlists, grouped, Folders or Live TV \
             view whose name changed, so the rows end the same, except that a change while the set \
             stays the same (for example a view row deleted, the Folders view enabled, a new \
             server culture, a changed grouped-folders preference, or Live TV becoming \
             available to the user), or a write that failed, is written by the next GET \
             /UserViews rather than the next query; a write its query was cancelled in is \
             retried. The query \
             that writes them is scoped by the rows read before the write (gl-1584). \
             The refresh GetNamedView and GetShadowView queue for a view is the view's save, \
             made at once rather than queued: the Playlists, grouped and shadow views' when \
             the view is new, was never refreshed or was last refreshed 24 hours ago, and \
             the Playlists and shadow views' also once their display parent was saved since \
             (gl-1625, gl-1655); the Folders and Live TV views' when the view is new, and \
             when one is stored without a refresh, as an earlier Ferrofin left them, which \
             upstream leaves alone (it refreshes those two only when new or renamed, and \
             renaming one already refreshed saves only its name here, as upstream's refresh \
             then has nothing to save). That refresh's collage on a Playlists or grouped \
             view (DynamicImageProvider) is drawn in the background after the save, with \
             every provider on the view's first refresh and otherwise behind HasChanged; \
             its paths are the first window of 500 random items with a local image, where \
             upstream reads on past a window whose every file fails to decode. A season or \
             episode the user sees under a series they may not see does not draw that \
             series, which upstream does (a Jellyfin bug not ported). A TV shows view's \
             collage is drawn from its series alone, so a season or episode with no series, \
             which upstream can draw itself, never is. Fix path: gl-2007, a repository \
             filter for the view's seasons and episodes that have no series. The refresh \
             falls due only where the views are read: on every GET /UserViews (a shadow \
             view only on one naming presetViews), and on the query path when that writes \
             them, so a refresh due while the set stays the same waits for the next GET \
             /UserViews.",
            "A movies or TV shows shadow view's refresh stamps its DateLastRefreshed. \
             Upstream's fails in DynamicImageProvider, whose query for the collage reaches \
             UserViewBuilder.GetMovieFolders or GetTvView with no user (a shadow view has \
             none) and throws in SetUser, so the stamp is never saved and every GET \
             /UserViews that lists the view refreshes and saves it again (seen on a 12.4 \
             server, 2026-11-26). Jellyfin bug not ported (gl-1655).",
            "GET and POST /LiveTv/Programs read librarySeriesId's row as the request's user, or \
             as the signed-in caller when a POST body names no user, so a series that user \
             cannot open (library, rating or tag rules) answers like an id that is no series: \
             IsSeries stays forced and its title is not searched for. Upstream's \
             GetItemById<Series> reads it with no user. A POST body naming no user keeps the \
             query without one, as upstream, so its DTOs carry no user data and no user's \
             parental restrictions filter its airings (gl-1475 asks whether to diverge); only \
             a request with no user at all (an API key naming none) still reads the row as \
             upstream does. Jellyfin bug not ported (owner decision 2026-10-31, gl-1091; gl-1113, \
             gl-1130).",
        ],
    },
    VerifiedSubsystem {
        key: "progressive-transcode",
        upstream_file: "Jellyfin.Api/Controllers/VideosController.cs",
        upstream_method: "GetVideoStream",
        ferrofin: "Which GET and HEAD requests on the /Videos and /Audio stream routes reach \
                   ffmpeg, who may send them, and when the progressive body they answer with \
                   ends; the query parameters of those operations are not part of this row. \
                   handlers/streaming.rs stream_route_container (the stream.{container} \
                   literal, in any case, as ASP.NET matches it), static_or_transcode and \
                   serve_static_source (the static branches of VideosController.GetVideoStream \
                   and AudioHelper.GetAudioStream: open live stream, remote source, other \
                   protocol, file, and for video alone the disc-folder exception), with \
                   static_content_type, the type a file answers with (GetMimeType(\".\" + \
                   OutputContainer, false) ?? GetMimeType(MediaPath), the container as \
                   StreamingHelpers.GetStreamingState sets it, compared 2026-11-13; with \
                   the MimeTypes package's whole table and GetMimeType(MediaPath)'s \
                   application/octet-stream when neither names a type, compared \
                   2026-11-14) and \
                   handlers/hls.rs transcode_stream_fallback \
                   (FileStreamResponseHelpers.GetTranscodedFile, which answers a HEAD before \
                   ffmpeg), which the transcode branch of /Audio/{itemId}/universal also \
                   reaches (UniversalAudioController, [Authorize]), with the body it answers \
                   with, streaming.rs serve_growing_transcode \
                   (MediaBrowser.Controller/Streaming/ProgressiveFileStream.cs StopReading, \
                   compared 2026-11-05); the default policy is auth.rs RequireAuth \
                   (DefaultAuthorizationHandler). Also the admission of a \
                   job on those routes and the HLS ones: ferrofin-mediaencoding \
                   transcoding/manager.rs start_ffmpeg, compared with \
                   MediaBrowser.MediaEncoding/Transcoding/TranscodeManager.cs (StartFfMpeg, \
                   PingTimer, KillTranscodingJobs; a start whose ffmpeg exits non-zero, with \
                   OnTranscodeBeginRequest, compared 2026-11-11; the ffmpeg log's name, \
                   ffmpeg_log_file_name, with the request's MediaSourceId as sent, compared \
                   2026-11-14; a start whose ffmpeg never runs, with OnTranscodeFailedToStart, \
                   and supersede, the stop of an HLS output's job before its restart or \
                   before a start on another output of its play session, with \
                   KillTranscodingJob and DynamicHlsController.cs GetDynamicSegment's \
                   KillTranscodingJobs(.., p => false), compared 2026-11-26) and \
                   Emby.Server.Implementations/Session/SessionManager.cs (MaxActiveSessions)",
        date: "2026-11-02",
        divergences: &[
            "A GET that would start a transcode on /Videos/{itemId}/stream, \
             /Videos/{itemId}/stream.{container}, /Audio/{itemId}/stream or \
             /Audio/{itemId}/stream.{container} needs a caller, and so does a static video \
             request for a Blu-ray or DVD folder, which only ffmpeg reads: with no user and no \
             API key it answers 401, and the default policy runs (a disabled account 401, \
             remote access and the access schedule 403). Upstream's actions are anonymous \
             and start ffmpeg for such a request. A HEAD and a static read stay anonymous as \
             upstream, and a TranscodingUrl carries ApiKey. The lowercase api_key counts only \
             with EnableLegacyAuthorization on, so it is no caller by default. Deliberate \
             divergence (owner decision 2026-10-31, gl-1089).",
            "Jobs re-encoding any stream run under caps upstream does not have (owner decisions \
             2026-10-31 and 2026-11-01, gl-1098), the settings max_transcodes and \
             max_transcodes_per_user, both 0, off, by default, which leaves StartFfMpeg's \
             behaviour as upstream's: it starts whatever it is asked to, and MaxActiveSessions \
             applies only at login. Past a cap a start ends the longest-idle job (no active \
             request) of the same user on the same device, the teardown the ping timeout \
             would have brought, and with none idle answers 503 with Retry-After: 10 before \
             anything is created. The device is the request's DeviceId, compared ignoring \
             ASCII case (KillTranscodingJobs uses OrdinalIgnoreCase), and a start without one \
             ends nothing: an HLS player between two segment requests is idle too, so \
             another device's job is never ended (gl-1140). A job copying every stream is \
             free. The user is the authorization's, as upstream's StartFfMpeg userId is; an \
             API key has none, so it is outside the per-user cap and inside the server-wide \
             one.",
            "A job whose ffmpeg exits non-zero during its start stays registered, as upstream, \
             so a retry serves its output and ends at once and a stop report deletes it, but \
             the idle reaper also takes it with its output once nothing has read or pinged it \
             for its ping timeout: upstream's StartFfMpeg throws before a stream holds the job, \
             so its ActiveRequestCount stays 1 (a retried HLS segment's \
             WaitForActiveTranscodingRequests then waits until the request is cancelled) and \
             only KillTranscodingJobs removes it. A later start of the same output replaces \
             the exited job, where upstream adds the new one beside it and \
             OnTranscodeBeginRequest still finds the exited one first. Jellyfin bugs not \
             ported (gl-1373).",
            "A restart of an HLS output stops its job's ffmpeg and leaves the job registered, \
             the owner of the segments it keeps for the restart's job, until that job \
             registers on the output and replaces it, and a start whose ffmpeg never runs \
             (its log or output directory cannot be created, or the spawn fails) puts the job \
             it replaced back. A restart refused by a cap, stopped by the restart breaker or \
             failing to start so leaves those segments to a stop or the idle reaper, and a \
             Transcode progress report stays one while that job is registered. Upstream's \
             KillTranscodingJobs(.., p => false) removes the job before StartFfMpeg and \
             OnTranscodeFailedToStart removes the new one, so the files of a restart that \
             fails to start wait for a later job of that output or the daily cleanup. \
             Jellyfin bug not ported (gl-1947).",
            "A segment or init start stops the other unfinished jobs of its play session, or \
             of its device when it names none, or the jobs without a device when it names \
             neither, as GetDynamicSegment's \
             KillTranscodingJobs(.., p => false) does, but each shape of a play session has \
             its own output here (gl-860), where upstream's share one. A job so stopped on \
             another output stays registered, the owner of the segments it keeps (all but the \
             one its exit cut short): they are served from disk when the player returns to \
             that shape, and deleted with the play session's jobs at its stop or with the job \
             once it sits idle past its ping timeout. Upstream's kept files pass to the job \
             it starts on the same output (gl-1942).",
        ],
    },
    VerifiedSubsystem {
        key: "stream-media-source",
        upstream_file: "Jellyfin.Api/Helpers/StreamingHelpers.cs",
        upstream_method: "GetStreamingState",
        ferrofin: "Which media source a request on the /Videos and /Audio stream routes, the \
                   HLS routes and /Audio/{itemId}/universal reads, and the opening and closing of \
                   a live stream for a transcode (TranscodeManager.cs, StreamState.cs); the rest \
                   of the streaming state is not part of this row. ferrofin-traits library.rs \
                   MediaSourceManager::get_stream_media_source (GetStreamingState's selection: \
                   with a LiveStreamId the open live stream, \
                   GetLiveStreamWithDirectStreamProvider; otherwise the source of the job \
                   TranscodeManager.GetTranscodingJob(PlaySessionId) finds, \
                   TranscodingJobHandle::media_source_for; otherwise \
                   GetPlaybackMediaSources(item, null, false, false) and the source \
                   MediaSourceId names, the first when none is named or it names the item \
                   itself), reached from apps/ferrofin-server planner.rs resolve_media_source, \
                   whose job comes from ferrofin-mediaencoding transcoding/manager.rs \
                   get_transcoding_job_by_session (GetTranscodingJob(string playSessionId), \
                   ignoring case) over the source start_ffmpeg records (OnTranscodeBeginning, \
                   MediaSource = state.MediaSource), and from handlers/streaming.rs \
                   static_source through HlsStreamManager::get_transcoding_job; ferrofin-core \
                   media_source_manager.rs playback_sources for the nil user \
                   (MediaSourceManager.GetPlaybackMediaSources with a null User: \
                   GetStaticMediaSources without its per-user tail, ResolveSymlinkPaths, the \
                   sources GetDynamicMediaSources adds through LiveTvMediaSourceProvider: a \
                   channel's tuner sources, or the capture of a video being recorded \
                   (active_recording_sources, Video.IsActiveRecording), SortMediaSources). Before \
                   a transcode starts, TranscodeManager.AcquireResources: ferrofin-hls \
                   hls_stream_manager.rs acquire_resources, called by the four start paths, opens \
                   a source that RequiresOpening when no LiveStreamId is named (OpenLiveStream \
                   with the source's OpenToken), plans again over the opened stream \
                   (AttachMediaSourceInfo and TryStreamCopy) and waits out BufferMs, which an \
                   opened Live TV source has only when its tuner gives one \
                   (GetMediaSourcesInternal's 1500 ms default is for listed sources); \
                   the job (ferrofin-mediaencoding transcoding/manager.rs, holding a \
                   ferrofin-traits HeldLiveStream) closes the stream once its ffmpeg has exited \
                   (StreamState.Dispose). Checked live with a synthetic M3U \
                   tuner.",
        date: "2026-12-24",
        divergences: &[
            "A mediaSourceId that names no source, or a playable item left with no source, \
             answers 404. Upstream's answer comes from an exception, not a check: a GUID naming \
             no source is a 400 (AttachMediaSourceInfo's ArgumentNullException), a non-GUID a \
             500 (Guid.Parse) and an empty source list a 500 (mediaSources[0]). Jellyfin bug \
             not ported, kept from the gl-8 fix. An item that is not IHasMediaSources is a \
             400, as upstream (GetStaticMediaSources' ArgumentException).",
            "A mediaSourceId selects its source in any GUID spelling; upstream compares the \
             string exactly (StringComparison.Ordinal). Clients echo the id they were given, \
             and an adopted database may hold the hyphenated form.",
            "A request naming a user reads a running job's source only when the job was \
             started for that user; with another user's job it reads the sources as if no \
             job ran. Upstream reads any job's, but here the stream routes hold a request \
             naming a user to the item and version that user may open (access-filtering, \
             owner decision 2026-10-31, gl-1090), and another user's job could be for an \
             item this one may not. A request naming no user reads any job's, as upstream.",
            "ffmpeg reads the live stream AcquireResources opened. Upstream passes StartFfMpeg \
             the command line it built before the open, so its ffmpeg reads the tuner's own \
             URL, a second connection the tuner count does not include, and nothing reads the \
             opened stream. Jellyfin bug not ported.",
            "The live stream AcquireResources opened closes once, as the last ffmpeg reading it \
             exits. Upstream's StreamState.Dispose closes it and so can KillTranscodingJob \
             (CloseLiveStreamIfNeededAsync), the second time for another viewer of the \
             channel. Jellyfin bug not ported.",
            "A seek restart of a transcode that opened its live stream keeps the stream. \
             Upstream closes it with the stopped job, resolves that job's source, which still \
             RequiresOpening and has no OpenToken, and fails to open it (GetProvider's \
             ArgumentException). Jellyfin bug not ported.",
            "A job forgets the source of the live stream AcquireResources opened for it when \
             that closes, so a later start opens the channel again. Upstream's exited job \
             still hands out the closed stream's source, whose file is gone. Jellyfin bug not \
             ported.",
        ],
    },
    VerifiedSubsystem {
        key: "media-source-container",
        upstream_file: "MediaBrowser.Controller/Entities/BaseItem.cs",
        upstream_method: "GetVersionInfo",
        ferrofin: "The Container of a library item's media source, everywhere one is sent or \
                   read; the rest of the source, and the container a tuner's or an opened live \
                   stream's source starts from, are not part of this row. ferrofin-core \
                   media_source_manager.rs static_source (Container = item.Container, the one the probe stored, a comma \
                   list as it is, read by item_data.rs stored_container; the path's extension as \
                   written only when none was stored). ferrofin-core dto_service.rs \
                   normalize_media_source_container \
                   (Emby.Server.Implementations/Dto/DtoService.cs \
                   NormalizeMediaSourceContainers: an item's MediaSources name the file's \
                   extension when the list holds it, else its first entry). \
                   handlers/media_info.rs apply_stream_decision, for every source PlaybackInfo \
                   decides on, an opened live stream's included: the container \
                   MediaBrowser.Model/Dlna/StreamBuilder.cs BuildVideoItem writes back on the \
                   source (NormalizeMediaSourceFormatIntoSingleContainer in ferrofin-model \
                   dlna/stream_builder.rs: the direct play profile's, else the first any video \
                   profile names, else the list), where BuildAudioItem and a request with no \
                   profile leave the list. Read back as the static stream's type \
                   (progressive-transcode), as the job's InputContainer (transcode-arguments) \
                   and, its first entry, as the output container of a progressive stream that \
                   names no container and no codec that infers one \
                   (Jellyfin.Api/Helpers/StreamingHelpers.cs GetOutputFileExtension in \
                   apps/ferrofin-server planner.rs progressive_container). Compared with those \
                   methods at the pinned v12.4 tag, and over HTTP with a stock 12.4 on the same \
                   files: MP4, M4V, MOV, Matroska, WebM, MPEG-TS, M2TS, Ogg, a Matroska file \
                   named .mp4, a file no probe can read, M4A, MP3, Opus and WMA",
        date: "2026-12-23",
        divergences: &[
            "A progressive video stream written as QuickTime, what an MP4 file gets when the \
             request names no container and no codec, is fragmented as an .mp4 one is. \
             Upstream's GetProgressiveVideoFullCommandLine passes -movflags for .mp4 alone, so \
             that .mov ends with its index and cannot be played while it is written. Jellyfin \
             bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "stream-parameter-patterns",
        upstream_file: "Jellyfin.Api/Controllers/DynamicHlsController.cs",
        upstream_method: "GetMasterHlsVideoPlaylist",
        ferrofin: "Which values of the HLS and stream routes' [RegularExpression] parameters are \
                   refused, and the 400 they answer with. extract.rs StreamPattern \
                   (EncodingHelper.ContainerValidationRegexStr and LevelValidationRegexStr, matched \
                   over the whole value as RegularExpressionAttribute matches them, with an empty \
                   value passing), pattern_complaint and validation_failure (the [ApiController] \
                   model-state ValidationProblemDetails: one body naming every failing parameter by \
                   its declared name, whatever case the query spelled it in), each answered after \
                   authorization (RequireAuth on the HLS and universal routes; the stream routes \
                   are anonymous upstream) and before the item is looked up. handlers/hls.rs \
                   stream_pattern_failures, route_container_failures and segment_pattern_failures \
                   in the seven DynamicHlsController actions (GetMasterHlsVideoPlaylist, \
                   GetVariantHlsVideoPlaylist, GetLiveHlsStream, GetMasterHlsAudioPlaylist, \
                   GetVariantHlsAudioPlaylist, GetHlsVideoSegment, GetHlsAudioSegment): \
                   segmentContainer, audioCodec, level, videoCodec and subtitleCodec on each, and \
                   container on GetLiveHlsStream's query and on a segment's route {container} (the \
                   text after the last dot of {segmentId}.{container}); the playlists declare no \
                   container, so their container query is not read. A route container is \
                   [Required] too: extract.rs route_container_complaint answers a blank one with \
                   [Required]'s complaint alone (the pattern passes the null the binder makes of \
                   it), filed beside the others. The same stream_pattern_failures in \
                   handlers/videos.rs and audio.rs get_video_stream and get_audio_stream, and \
                   route_container_failures in get_video_stream_by_container and \
                   get_audio_stream_by_container (VideosController.GetVideoStream and \
                   GetVideoStreamByContainer, AudioController.GetAudioStream and \
                   GetAudioStreamByContainer), with container the query's or the \
                   stream.{container} route's, for anonymous and Static=true requests too, and \
                   again in transcode_stream_fallback; live_tv.rs get_live_stream_file \
                   (LiveTvController.GetLiveStreamFile, anonymous: its route container, beside a \
                   blank streamId in one body, and a segment without the stream. literal no match, \
                   a 404); and audio.rs \
                   get_universal_audio_stream (UniversalAudioController.GetUniversalAudioStream: \
                   audioCodec and transcodingContainer only). Compared with those actions' parameter \
                   attributes at the pinned v12.4 tag, and settled against a stock 12.4 container \
                   (2026-11-14): bodies and keys for each parameter, an encoded line break, a leading \
                   space, 41 and 40 characters, a blank value, a later repeat of the key, the \
                   undeclared container query of the playlists and of universal, the segment route \
                   {container} blank (alone and beside a failing segmentContainer) and outside the \
                   pattern, level spellings (4.1, -41, abc, 1e1, a leading space, 41., 4.1.2), a \
                   HEAD of the master playlist, an anonymous stream request, Static=true, and the 401 \
                   of an HLS request with no token coming first; and (2026-11-15) a \
                   stream.{container} blank (space, tab, beside a failing audioCodec, anonymous, an \
                   anonymous HEAD), outside the pattern (a$b, a leading space) and empty, the \
                   Stream. literal in another case, and a live stream file's container blank and \
                   outside the pattern (anonymous too), each beside a blank streamId, and its \
                   segment without the literal or empty after it. Not part of this \
                   row: merging these complaints with another \
                   parameter's binding failure into one body (gl-1672), the segments' {segmentId} \
                   binding, and the rest of each operation",
        date: "2026-11-15",
        divergences: &[],
    },
    VerifiedSubsystem {
        key: "stream-params-key",
        upstream_file: "Jellyfin.Api/Helpers/StreamingHelpers.cs",
        upstream_method: "ParseParams",
        ferrofin: "The legacy params query key of the 17 stream operations that declare it, whose \
                   ;-separated positions overwrite the parameters they stand for. handlers/hls.rs \
                   apply_params, called where GetStreamingState calls ParseParams, first of all, \
                   by the seven DynamicHlsController actions and by get_video_stream, \
                   get_video_stream_by_container, get_audio_stream and \
                   get_audio_stream_by_container: after authorization and the \
                   [RegularExpression] complaints, which read the parameters as sent, and before \
                   the item and version check. A blank position leaves its field; an audio request \
                   neither applies nor parses the video-only positions; a codec (4, 5), profile \
                   (18) or subtitle codec (30) outside ContainerValidationRegex and a level (15) \
                   outside LevelValidationRegex are dropped; the numbers are int.Parse, long.Parse \
                   and float.Parse with the invariant culture; Static (3) decides between the file \
                   and the encoder for audio (AudioHelper.GetAudioStream) and not for video \
                   (GetVideoStream branches on its own parameter), where it names the output after \
                   the source's container (planner.rs progressive_container). The key stays in \
                   the query the playlists forward, so the media playlist and the segments apply \
                   it from their own URLs, and planner.rs output_id reads the subtitle fields it sets. \
                   /Audio/{itemId}/universal declares no params and reads none. Compared at the \
                   pinned v12.4 tag and against a stock 12.4 container (2026-12-24), by the ffmpeg \
                   command lines of the same request made with params and with the named \
                   parameters. Positions 0, 19, 21, 23 and 28 (DeviceProfileId, cabac, api_key, the \
                   item id, Tag) change nothing on either side. CopyTimestamps (24), \
                   RequireAvc (29) and RequireNonAnamorphic (31) apply to a video request \
                   alone, as ParseParams applies them, and their parameters are bound now \
                   (gl-1040)",
        date: "2026-12-24",
        divergences: &[
            "A number that does not parse answers 400 with nothing looked up or started. \
             Upstream's FormatException or OverflowException is an unhandled 500. Jellyfin bug \
             not ported.",
            "A level is held to the whole-value match its own parameter has. Upstream's \
             IsMatch is unanchored here alone: \" 31 \" is level 31, and 41abc is taken and \
             then read as no level (NormalizeTranscodingLevel). Here both leave the named \
             level standing. The codec, profile and subtitle codec patterns are held the same \
             way, so a value ending in a line break is dropped too.",
            "A SubtitleMethod (25) that is a comma list or a number naming no member is \
             ignored. Enum.TryParse takes both, as a value that burns nothing in.",
            "TranscodeReasons (33) is read as a comma list of names; other text is ignored.",
            "A video transcode that Static (3) names after its source's container takes the first \
             name of a list. Upstream takes the whole list (an mp4's mov,mp4,m4a,…), which no \
             muxer knows, and answers 500. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "transcode-arguments",
        upstream_file: "MediaBrowser.Controller/MediaEncoding/EncodingHelper.cs",
        upstream_method: "GetInputArgument",
        ferrofin: "The input and map arguments of a transcode job's ffmpeg command line, for \
                   the HLS and the progressive stream routes alike: every input option but the \
                   hardware device and decoder ones, and the -map arguments. \
                   apps/ferrofin-server planner.rs build_arguments' input and map blocks: \
                   fast_seek_ticks with the \
                   encoder's get_time_parameter (GetFastSeekCommandLineParameter and \
                   MediaEncoder.GetTimeParameter: the request's start, half a second later \
                   for an HLS remux of a video stream, clamped to [0, runtime - 5 s] when the \
                   runtime is known), the source's User-Agent and Referer headers \
                   (GetUserAgentParam, GetRefererParam), ferrofin-mediaencoding \
                   encoder/media_encoder.rs InputAnalysis::input_args \
                   (GetFfmpegAnalyzeDurationArg and GetFfmpegProbesizeArg: the source's own \
                   AnalyzeDurationMs, else the configured analyze duration, and the \
                   configured probe size, defaults 200M and 1G as upstream's), \
                   transcoding/segment_cleaner.rs \
                   input_sync_arguments, input_rate_arguments and input_source_arguments \
                   (GetInputModifier's -async and -vsync from AttachMediaSourceInfo's \
                   InputAudioSync and InputVideoSync, a wma, asf or local wtv container's \
                   among them, -re, -readrate and -readrate_catchup, an RTSP input's \
                   -rtsp_transport tcp+udp -rtsp_flags prefer_tcp, one -fflags joining \
                   +igndts, +ignidx and +genpts (GenPtsInput or a copied video), a video \
                   request's -f with its container's input format from \
                   encoding_helper/helper.rs input_format (GetInputFormat) while any \
                   hardware acceleration type but none is configured, the container for \
                   both being the source's own (AttachMediaSourceInfo's InputContainer = \
                   MediaSource.Container; media-source-container is what it names), \
                   upstream's \
                   never-assigned EncodingJobInfo.VideoType reading VideoFile for every job \
                   (a disc rip's -f concat comes later and wins), and the \
                   looping reconnect options) over \
                   transcoding/throttler.rs effective_input_protocol (AttachMediaSourceInfo's \
                   EncoderPath and EncoderProtocol), encoding_helper/hw/input_args.rs \
                   graphical_sub_canvas_size (GetGraphicalSubCanvasSize), concat_input with \
                   disc.rs concat_file_path and ensure_concat_config (GetInputArgument's DVD \
                   and Blu-ray branch, MediaEncoder.GenerateConcatConfig), media_encoder.rs \
                   source_input_argument and encoder/encoding_utils.rs get_input_argument \
                   (MediaEncoder.GetInputPathArgument and GetInputArgument, EncodingUtils: \
                   file: or bluray: before a path, a URL bare), encoding_helper/helper.rs \
                   external_stream_input_arguments and needs_external_subtitle_muxing (the \
                   rest of GetInputArgument: the external subtitle, read through the .idx \
                   beside a VobSub .sub, then the external audio; NeedsExternalSubtitleMuxing), \
                   then GetInputArgument's last rule, -noautoscale after the inputs whenever \
                   encoding_helper/hw/decoder.rs hardware_video_decoder names a decoder \
                   (GetHardwareVideoDecoder non-empty, a hardware decode feeding a software \
                   encoder included), \
                   and EncodingHelper::map_args with subtitle_map_args, \
                   negative_map_args_by_filters and find_index (GetMapArgs, \
                   GetNegativeMapArgsByFilters, FindIndex), over planner.rs plan's subtitle \
                   selection by SubtitleStreamIndex, for a video request alone \
                   (AttachMediaSourceInfo). Compared with those methods at the pinned v12.4 \
                   tag, and with DynamicHlsController.GetCommandLineArguments and \
                   EncodingHelper.GetProgressiveVideoFullCommandLine and \
                   GetProgressiveAudioFullCommandLine for where they go. The input options \
                   come in another order, which ffmpeg does not mind: each applies to the next \
                   -i. The software graphical-subtitle overlay maps its own graph's output, \
                   labelled [v], where upstream maps the raw video, cancels it with \
                   GetNegativeMapArgsByFilters and leaves the graph unlabelled; ffmpeg muxes \
                   the same streams in the same order either way. Not part of this row: the \
                   hardware device and decoder arguments (GetInputVideoHwaccelArgs, \
                   GetHardwareVideoDecoder) and the video filter graph, gl-1766; the video \
                   encoder and its arguments, gl-1765; the audio arguments, gl-1767; and the \
                   output and HLS muxer arguments, gl-1768 — of which gl-1040 ports the \
                   progressive output's -copyts, -start_at_zero and -mpegts_m2ts_mode, the \
                   HLS command line's -copyts still gl-1768's",
        date: "2026-11-17",
        divergences: &[
            "The -f input format reads IsVideoRequest as is_input_video, the item's media \
             type, as the hardware device arguments do, so an audio-route request for a video \
             item with an accelerator configured passes it, where upstream's audio routes are \
             never video requests, and a video-route request for an audio item does not; \
             ffmpeg reads the file's own demuxer either way. Fix path: gl-1831.",
            "An AMF or RKMPP job passes no -noautoscale where its accelerator names a \
             decoder: it decodes in software here, so ffmpeg keeps its scaler. That is the \
             owner's hardware scope decision (CLAUDE.md, Current scope).",
            "A seeked HLS job copying the video passes -noaccurate_seek (not for a wtv \
             input), which upstream does not: Ferrofin's HLS output carries -output_ts_offset \
             in place of upstream's -copyts, and without it a re-encoded audio track would \
             start at the seek target while the copied video starts at the keyframe before \
             it, measured 3 s apart (gl-406). Deliberate divergence; the timing model it \
             rests on is to be recorded by gl-1768.",
            "Each external input of a job that counts from the media file's start is synced \
             to its clock with -isync 0 from ffmpeg 5.1, which upstream does not pass: \
             without -copyts each input's timeline would start at its own first packet. A \
             progressive job that copies timestamps keeps the file's absolute clock instead \
             (-copyts without -start_at_zero), so -isync, -seek_timestamp and -itsoffset are \
             dropped and a trimmed bitmap copy takes -itsoffset <ss>; a copied video that \
             embeds a bitmap sidecar then keeps absolute timestamps on an ffmpeg without \
             -isync (before 5.1), as upstream's does on every version (gl-1040). Deliberate \
             divergence; the timing model it rests on is to be recorded by gl-1768.",
            "A bitmap sidecar (.sup, VobSub), embedded or burned in, is read from its start \
             rather than seeked like the media file (gl-1200), and on an ffmpeg before 5.1 \
             (or of a version that cannot be read) with -seek_timestamp 1 and -itsoffset \
             -<seek> in place of -isync (gl-929); helper.rs external_stream_input_arguments \
             records the measurements. Still open there: one clock on every ffmpeg, an owner \
             decision (gl-1214), a bitmap on screen at a seeked embed's start (gl-1215), and \
             a converted bitmap sidecar before ffmpeg 5.0 (gl-1221).",
            "A seeked progressive stream that embeds an external text sidecar, on an ffmpeg \
             before 5.1 (or of a version that cannot be read), reads a copy the server's \
             subtitle encoder cut to the start (FilterEvents), neither seeked nor synced and \
             mapped as 1:0, since that ffmpeg's output trim cannot cut the sidecar as \
             upstream's server-side cut does (gl-1199). Deliberate divergence.",
            "A sidecar whose path is a URL is read from the URL; upstream's muxing writes \
             -i file: before the URL, which ffmpeg cannot open. Jellyfin bug not ported \
             (gl-1722).",
            "An audio request maps the audio stream its job planned on (-vn, -map 0:<index> \
             and -map -0:s). Upstream's HLS and progressive audio command lines carry \
             no -map, so ffmpeg picks its default audio stream, which in a file with several \
             can be another one than the copy, bitrate and channel decisions read. Jellyfin \
             bug not ported.",
            "A video request for a file without a video stream seeks to its start, not half \
             a second later: upstream's IsVideoRequest gate also offsets such a request when \
             it asks for VideoCodec=copy, though the half second exists to land on a video \
             keyframe. Jellyfin bug not ported.",
            "A seek of 24 hours or more is written in total hours; upstream's TimeSpan format \
             hh:mm:ss.fff drops the whole days, so it seeks to that time of the first day. \
             Jellyfin bug not ported.",
            "A git build (ffmpeg version N-…) is read as the newest release whose libavutil \
             version its own has reached (encoder_validator.rs get_ffmpeg_version_internal), \
             where upstream's GetFFmpegVersionInternal reads every such build as 4.4, so \
             upstream passes -vsync -1 for a native-rate or wtv source on a current one, which \
             ffmpeg 9 rejects, and never -readrate (5.0) or -readrate_catchup (8.0). Jellyfin \
             bug not ported (gl-1796).",
            "The analyze duration and probe size are Ferrofin settings (ffmpeg_analyze_duration, \
             ffmpeg_probe_size) with upstream's defaults, clamped to 1M-600M and 1M-4G, and a \
             blank value is the default, so the flags are always passed; Jellyfin drops a flag \
             whose FFmpeg: value is empty and takes any value. Deliberate divergence (owner \
             decision 2026-11-12, gl-734).",
            "Header values, URLs and paths each reach ffmpeg as one argv element; upstream \
             puts a User-Agent, a Referer or a URL raw between quotes in its command string, \
             where a quote inside ends the value. A disc-rip playlist file whose path holds a \
             line break is refused, since the concat demuxer would read the rest as \
             directives; upstream writes it. Jellyfin bugs not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "trickplay",
        upstream_file: "Jellyfin.Server.Implementations/Trickplay/TrickplayManager.cs",
        upstream_method: "RefreshTrickplayDataAsync",
        ferrofin: "Which trickplay sets a refresh discovers, imports, keeps, generates, replaces \
                   and prunes, for an item refresh (Replace included), the library scan and \
                   the Generate Trickplay Images task. ferrofin-core trickplay_manager.rs \
                   refresh_media (RefreshTrickplayDataAsync, with CanGenerateTrickplay and \
                   DiscoverExistingTrickplayAsync), refresh_widths, prepare_width, \
                   generate_sets and tile_and_save (RefreshTrickplayDataInternal), \
                   create_tiles and move_dir (CreateTiles), \
                   and scheduled_tasks/library.rs TrickplayImagesTask, compared with \
                   MediaBrowser.Providers/Trickplay/TrickplayImagesTask.cs (ExecuteAsync): \
                   each video gets its page's row, as upstream hands over the page's Video, \
                   and its stored streams from one read per page, where upstream's \
                   GetMediaStreams reads them at the video's turn. \
                   Also when the library scan refreshes a video: library_scan/trickplay.rs \
                   ScanTrickplay and library_scan.rs scan_item, compared with \
                   MediaBrowser.Providers/Trickplay/TrickplayProvider.cs (FetchInternal). \
                   Also the sets a changed video loses before its refresh: library_scan.rs \
                   scan_item and file_changed, item_data_cleanup.rs prune_extracted_data, \
                   external_data_manager.rs delete_external_item_data and \
                   trickplay_manager.rs prune_trickplay_data and delete_trickplay_data, \
                   compared with \
                   MediaBrowser.Providers/Manager/MetadataService.cs (BeforeSaveInternal), \
                   Emby.Server.Implementations/Library/ExternalDataManager.cs \
                   (DeleteExternalItemDataAsync) and TrickplayManager.cs \
                   (DeleteTrickplayDataAsync). \
                   How ffmpeg extracts the frames, on either path, is the \
                   trickplay-extraction row's; how many generations run at once is not part \
                   of this row. Also BaseItemDto.Trickplay: which media sources it lists \
                   and in what order, and the order of each source's widths. \
                   trickplay_manager.rs resolutions_for and \
                   get_trickplay_resolutions_batch (GetTrickplayResolutions), \
                   dto_service.rs trickplay_manifests and to_trickplay_manifest \
                   (GetTrickplayManifest: every source of GetMediaSources(false) but the \
                   IsRemote ones, through video_versions.rs local_media_source_ids over \
                   items_for_media_sources, GetAllItemsForMediaSources, in \
                   order_media_sources' order, and unfiltered by the user, as upstream), \
                   media_source_manager.rs is_remote_shortcut (GetVersionInfo's shortcut \
                   arm) and ferrofin-model dto/base_item.rs TrickplayManifest and \
                   serialize_trickplay_largest_first, compared with \
                   Emby.Server.Implementations/Dto/DtoService.cs (the Trickplay field), \
                   MediaBrowser.Controller/Entities/BaseItem.cs (GetMediaSources) and \
                   MediaBrowser.Controller/Entities/Video.cs (GetAllItemsForMediaSources)",
        date: "2026-11-14",
        divergences: &[
            "An explicit Replace does not delete the item's trickplay folder and rows first: \
             each selected width is generated in the work directory and swapped in, so the old \
             images serve until then and a failed Replace keeps them, and the rows and folders \
             of other widths go once every selected width has its row (with no width \
             selected, nothing is removed, where upstream's Replace empties the folder); with \
             extraction disabled it prunes first as upstream. A video narrower than two selected \
             widths generates their one set once. When the row save fails after the swap, the \
             new tiles stay if the width's stored row names their folder (upstream deletes them, \
             which would now leave the video without its old set). Deliberate divergence \
             (owner decision 2026-11-01, D7 of the Trickplay quality milestone, gl-1138).",
            "After WidthResolutions or FullChroma change since the last Generate Trickplay \
             Images run that finished (recorded in FerrofinMeta, and on the first boot after \
             upgrading), the next run checks every video: a set whose first tile's chroma \
             differs from the setting is regenerated and swapped in the same way, and a width \
             Ferrofin made sets at and the current settings do not select is removed once the \
             selected widths exist: one an earlier run selected, or one a library scan or an \
             item refresh made under settings other than those recorded (recorded before it is \
             made, which also checks again after a change back). A user-placed grid stays. The \
             run is recorded only when every video's sets match, so an interrupted run, or one \
             that could not replace a set, checks again. A run with no width selected is no \
             checking pass and records nothing (in a library with extraction on it makes and \
             removes nothing), so the next change still removes the \
             widths recorded before it. Upstream never replaces images unasked. Deliberate \
             divergence (owner decisions 2026-11-01, D3 and D5, gl-1138; gl-1178).",
            "A refresh or move of an item that a changed video's prune lands in removes its \
             trickplay folders and rows again once done; upstream's DeleteExternalItemDataAsync \
             does nothing about one in flight, so a generation from the old file that is still \
             running saves its set after the prune, and tiles it leaves without a row are \
             imported by the next refresh. Jellyfin bug not ported (gl-1694).",
            "Importing a width's folder that has no row counts only its .jpg tiles; upstream \
             counts every file in it, so a stray file there makes the import fail on its image \
             size. Jellyfin bug not ported.",
            "Importing a width's folder that has no row saves the row at the width the folder \
             was made at (the selected width, or the video's own when it is narrower, rounded \
             down to even), as a generated set's row is; upstream saves the selected width, \
             so when the two differ the row names a folder that does not exist (its tiles 404) \
             and gives the tiles the wrong aspect. Jellyfin bug not ported (gl-1246).",
            "TrickplayOptions has a Ferrofin-only FullChroma member, off by default and absent \
             from the JSON while off, which writes 4:4:4 tiles, from 4:4:4 frames on the \
             software path (see the trickplay-extraction row), instead of 4:2:0 (owner \
             decision 2026-11-01, D6, gl-1128).",
            "BaseItemDto.Trickplay lists each media source's widths largest first, every \
             time; upstream lists them in the order SQLite returns the rows, smallest first in \
             practice. Clients that show the first width listed (Wholphin, the Android TV and \
             Android apps) then get the sharpest set; jellyfin-web picks by screen size. \
             Deliberate divergence (owner decision 2026-11-03, gl-1226).",
            "A video holds one generation slot from its first width that generates until its \
             last width is done, so videos queued for a slot (a library scan's backlog) get each \
             video's sets together; upstream takes _resourcePool per width, under which a queued \
             video's first width would go before an earlier video's second. Order only: the \
             widths made, and the checks before each, are unchanged (gl-1227).",
            "A video's widths are each checked first (skipped, imported, or to generate, \
             with the write-access probe and the set recorded as made), and then the widths \
             to generate are extracted by one extract_trickplay_frame_sets call, which the \
             ffmpeg extractor makes from one decode (see the trickplay-extraction row), and \
             tiled and saved one by one; upstream checks, extracts, tiles and saves each width \
             before it checks the next. A width that fails, in its checks or in the run, is \
             logged and leaves the other widths as upstream's catch does. Order and the \
             number of decodes only: the widths made, and each width's checks, frames and \
             tiles, are unchanged (gl-1228).",
            "With the NonBlocking scan behaviour, the library scan detaches a video's refresh \
             once the item's save has written its row and its probe's streams, by id, so the \
             refresh reads both back as it starts instead of carrying the scan's copies; \
             upstream's TrickplayProvider starts it among the custom providers, from the \
             in-memory Video, before RefreshMetadata's final SaveItemAsync. Timing only: it \
             reads what the save and the subtitle downloads wrote, and Blocking is unchanged. \
             Owner decision (gl-233, option A).",
            "A set wider than 320 is made at a smaller tile grid than TileWidth x TileHeight \
             (options_at_width): each is multiplied by 320 / width, rounded down, at least 1, \
             so 640 gets 5 x 5 at the default 10 x 10 and a tile holds no more pixels than a \
             320 tile until an axis is down to 1. The grid names the set's folder and is \
             stored in its row, as upstream's configured grid is (RefreshTrickplayDataInternal, \
             CreateTiles), so a set at another grid is regenerated without a Replace, as \
             after a tile size change upstream. Upstream packs every width at the configured \
             grid. Deliberate \
             divergence (owner decision 2026-11-05, gl-1400): clients decode a whole tile to \
             show one preview, and Wholphin was seen decoding a 6400 x 3600 tile again on \
             every scrub. jellyfin-web and Wholphin read each width's own grid.",
        ],
    },
    VerifiedSubsystem {
        key: "video-stream-copy",
        upstream_file: "MediaBrowser.Controller/MediaEncoding/EncodingHelper.cs",
        upstream_method: "CanStreamCopyVideo",
        ferrofin: "Whether a transcode job copies the source video rather than re-encoding it, \
                   and what dynamic HDR metadata the copy strips. ferrofin-mediaencoding \
                   encoding_helper/helper.rs can_stream_copy_video (CanStreamCopyVideo) and \
                   its range block range_type_copy_ok, over EncodingJobInfo \
                   requested_range_types (GetRequestedRangeTypes); encoding_helper/bitstream.rs \
                   should_remove_dynamic_hdr_metadata, can_remove_dynamic_hdr_metadata (over \
                   the EncoderCapabilities seam's supports_bsf_with_option, \
                   IMediaEncoder.SupportsBitStreamFilterWithOption), is_dovi_removed, \
                   is_hdr10_plus_removed and the video arms of bit_stream_args \
                   (ShouldRemoveDynamicHdrMetadata, CanEncoderRemoveDynamicHdrMetadata, \
                   IsDoviRemoved, IsHdr10PlusRemoved, GetBitStreamArgs), the last three \
                   over the job's plan, dynamic_hdr_metadata_removal (upstream's, with the \
                   divergence below, strips_dovi_for_a_client_without_dovi); and the copy's -bsf:v \
                   gates, video_bit_stream_filters_apply, which apps/ferrofin-server \
                   planner.rs build_arguments reads (Jellyfin.Api/Controllers/\
                   DynamicHlsController.cs GetVideoArguments, \
                   EncodingHelper.GetProgressiveVideoArguments). Which client request leads \
                   to a transcode job, and the audio copy, are not part of this row",
        date: "2026-11-03",
        divergences: &[
            "Once a client has declared range types, a Dolby Vision stream with a base layer \
             (every Dolby Vision range type but profile 5's DOVI) copied to a client that \
             listed neither DOVI nor the stream's own range type has its RPU stripped \
             (bitstream.rs strips_dovi_for_a_client_without_dovi), where upstream plans no \
             removal for the base-layer fallbacks (DOVIWithHDR10 to an HDR10 client, \
             DOVIWithHLG to HLG, DOVIWithSDR to SDR), for HDR10+ beside Dolby Vision, for an \
             invalid configuration and for profile 7 to a client without HDR10, and copies the \
             RPU through (a Dolby Vision profile 8.1 AV1 title copied that way did not render \
             in jellyfin-web); an enhancement-layer player keeps upstream's HDR10+ removal. \
             Such a copy is refused, and the video transcoded, when ffmpeg has no Dolby Vision \
             strip filter for the stream's codec or the job's output takes no -bsf:v (a \
             progressive copy into anything \
             but MPEG-TS, a source already in Annex B form), and a copy that cannot be refused \
             (VideoCodec=copy, a user who may not transcode) on an ffmpeg without the filters \
             gets upstream's arguments. Deliberate divergence (owner decision 2026-10-31, \
             gl-737).",
        ],
    },
    VerifiedSubsystem {
        key: "photo-provider",
        upstream_file: "Emby.Photos/PhotoProvider.cs",
        upstream_method: "FetchAsync",
        ferrofin: "What a refresh reads off a photo's file onto the item, and which stored \
                   values it clears. ferrofin-drawing photo_provider.rs fetch, read_exif, \
                   primary_tiff (TagLibSharp 2.3.0 IFDReader, which reads on past a damaged \
                   IFD or entry, for the EXIF block of every format; container.rs finds a \
                   WebP's and an AVIF's) and apply_exif (the image.ImageTag reads) and \
                   ferrofin-core library_scan.rs enrich_photo, photo_exif_written and \
                   overlay_photo: a custom provider runs after the merge, straight on the item, \
                   so the camera, software, orientation, exposure time, focal length, ISO, \
                   position, comment and rating are assigned whether the file holds them or \
                   not, the aperture and shutter speed only from a tag, and the name and the \
                   dates only when there is one. Of a file TagLib# finds no size in, only the \
                   camera, aperture and shutter speed are. A locked item, and a file TagLib# \
                   does not open, keep every value. Open work: of an XMP packet only the comment is \
                   read, where TagLib# takes the camera, software, orientation, exposure time, \
                   focal length, ISO, rating, title, date, Genres and Tags from it first, and \
                   the rating and title are read from IFD0's Rating and XPTitle, which it \
                   ignores (gl-1975; a stored field the packet names is kept, \
                   PhotoItem::kept_fields); an aperture or shutter speed is read from an \
                   SRATIONAL too (gl-1984).",
        date: "2026-12-24",
        divergences: &[
            "A locked overview is kept, where upstream overwrites it on every read of the file, \
             as it checks the name's lock alone. Jellyfin bug not ported.",
            "The EXIF of a WebP, an AVIF and a PNG's eXIf chunk is read, where TagLib# opens \
             neither of the first two and skips the third (owner decision, gl-1614); so the \
             camera, position and the rest go once a WebP or an AVIF has lost them, too.",
            "A comment TagLib# garbles by its character set reads as its text (owner decision, \
             gl-1613).",
            "The rating of a WebP or an AVIF without one is kept, as TagLib# opens neither.",
            "In a damaged EXIF block a number cut short by the end is none and a text stops \
             there, where TagLib# makes the number up and reads the text on into the next JPEG \
             segment; a big-endian SHORT Exif or GPS pointer is followed, where TagLib# misreads \
             it; an entry of a type and count TagLib# does not implement (a DOUBLE) is no value, \
             where it throws and the photo is left alone; a PNG cut short after its eXIf chunk, \
             or lacking only its IEND, is read (gl-1973 is whether it should be).",
        ],
    },
    VerifiedSubsystem {
        key: "metadata-refresh",
        upstream_file: "MediaBrowser.Providers/Manager/MetadataService.cs",
        upstream_method: "RefreshMetadata",
        ferrofin: "Which metadata and image providers an item's refresh runs, in which order \
                   and with what lookup, the Identify case first. A file-backed item: \
                   ferrofin-core library_scan.rs scan_item after ferrofin-providers \
                   refresh_plan.rs plan_item_refresh (GetProviders: every provider under \
                   ReplaceAllMetadata, a FullRefresh, or a first or required refresh at Default \
                   or above, else the change-monitored ones; for a locked item \
                   CanRefreshMetadata keeps the forced providers and RefreshWithProviders \
                   returns after them, so only the probe runs, and the Data keys it owns, \
                   item_data.rs PROBE_OWNED_KEYS, are saved whatever the lock through \
                   item_persistence_service.rs locked_data_sql), scan_item's run_local gate \
                   (RefreshWithProviders runs \
                   no local reader when SearchResult is set (the NFO, and a book's embedded \
                   readers in enrich_from_file), nor under ReplaceAllMetadata for an item a \
                   saver rewrites (the NFO, a playlist folder's playlist.xml through \
                   container_xml.rs saves_metadata); a photo's PhotoProvider is a custom provider and \
                   runs whatever the options), ApplySearchResult \
                   (ResolverGuesses::pin_search's name and year and search_result_ids for the \
                   lookup; a season or an episode keeps none of its own ids, \
                   RefreshContext::identified, and its providers resolve the series by the \
                   chosen ids alone, ResolverGuesses::identified_series_ids: TheMovieDb's \
                   season and episode, TheTVDB's season and episode and OMDb's episode \
                   lookups, as SeriesProviderIds; its image providers read the ids the \
                   pass leaves it, TheTVDB's own Tvdb id first, else the series itself), \
                   remote_sources and provider_order \
                   (GetMetadataProvidersInternal: MetadataFetcherOrder, then IHasOrder, then \
                   registration, the plugins' sources among them; the chosen result's provider \
                   first, a stable OrderBy) and the artwork chain by FetcherPolicy::image_order \
                   (GetImageProvidersInternal's ImageFetcherOrder, GetNonLocalImageProviders' \
                   chosen provider first, every provider on an image FullRefresh or a first \
                   refresh, each filling what an earlier one left as RefreshImages' provider \
                   loop does). An album or an artist: library_scan/music.rs music_sources and \
                   music_images on the refresh's options, so the albums below an identified \
                   artist run the chosen provider first as well (MetadataRefreshOptions' copy \
                   keeps SearchResult through ValidateChildren), and music_fold_start's local \
                   reader skip. An item the provider manager refreshes (a box set, a playlist, \
                   a person, genre or studio, a virtual season or episode): ferrofin-providers \
                   provider_manager.rs \
                   refresh_item (metadata_sources and fetch_remote_metadata run the built-in \
                   and the plugins' sources by the scan's own provider_order and fold, \
                   remote_fold.rs, a named plugin only for the kinds it declares, as \
                   IRemoteMetadataProvider is typed by the item's, and one without \
                   provider-info only for a box set, person, season or episode; an item in no library \
                   takes the server-wide MetadataOptions, as GetLibraryOptions gives it a new \
                   LibraryOptions; the chosen ids stored first, RemoveImages under \
                   RemoveOldMetadata with ReplaceAllImages by local_images/merge.rs \
                   remove_images over the item's metadata folders and, when \
                   image_save.rs ImageFileSaver::beside_art says its art is saved beside it \
                   (IsSaveLocalMetadataEnabled), BesideArt::removes, as the scan's \
                   remove_item_images does too, a season's and an episode's \
                   providers given the chosen ids as their series' and the item's own ids \
                   cleared (ApplySearchResult runs whenever the item has a provider: an \
                   episode always, its forced ProbeProvider and TrickplayProvider, a \
                   path-less season only when a remote one runs), refresh_ordered_images \
                   with the chosen provider first; a season's SaveIsVirtualItem past \
                   isFullRefresh or an image RemoveImages removed or ValidateImages \
                   registered, whatever the lock: season.rs save_is_virtual_item over its \
                   season_episodes.rs season_episode_rows, GetEpisodes with \
                   DisplaySpecialsWithinSeasons). A series' children \
                   (Series.RefreshAllMetadataInternal, which library validation and the \
                   series' own refresh run for every series they reach): the walk \
                   refreshes those it plans; library_scan/series_children.rs \
                   refresh_pathless_series_children refreshes the rest after the TMDb \
                   missing-episode provider and RemoveObsoleteEpisodes (a library's \
                   post_scan_passes, a series' own touched_passes), as the series' own \
                   refresh runs them first upstream: every path-less season the walk did \
                   not plan, then every missing episode but one aired over 30 days ago \
                   outside a FullRefresh or ReplaceAllMetadata (skipItem), each by \
                   refresh_single_item with the refresh's options, an Identify's result \
                   included. refresh_item takes that result as the item's own ids only \
                   from refresh_full_item (the controller's SetProviderIds is the \
                   identified item's); a child's lookup gets it as its series' ids \
                   (ApplySearchResult). A box set's or playlist folder's \
                   local XML file: ferrofin-providers container_xml.rs (BoxSetXmlProvider and \
                   PlaylistXmlProvider, HasChanged as LocalMetadataFormat::Xml; the saver gate \
                   IsSaverEnabledForItem) read in provider_manager.rs refresh_item and, for a \
                   playlist folder a scan reaches, library_scan/playlists.rs read_folder_xml; \
                   PlaylistMetadataService.MergeData's PlaylistMediaType, its LinkedChildren \
                   only outside the data directory, and its Shares by item_data.rs \
                   merge_playlist_shares_in through sync_scanned_playlists (replace on \
                   replaceData or none stored, else the file's first, DistinctBy UserId), \
                   written with the playlist's row and before its stamp (read_playlist), the \
                   walk coming to the playlists last, so that in a scan of every library \
                   each entry finds its item as it does after ValidateSubFolders (an entry \
                   whose item is in a library or folder no scan has stored yet is dropped, as \
                   by TryResolvePlaylistItem, and not added later: gl-2290); \
                   OwnerUserId is read and merged nowhere, as upstream. The credits a refresh \
                   settles are saved only for a kind that supports people (SaveItemAsync's \
                   SupportsPeople check, repeated by LibraryManager.UpdatePeopleAsync): kinds.rs \
                   supports_people in scan_item and library_manager.rs update_people, \
                   ferrofin-providers metadata_merge.rs supports_people in provider_manager.rs \
                   refresh_item, so an artist.nfo's or a playlist.xml's credits are read and \
                   dropped (credits an earlier build stored for such a kind stay: gl-1955); \
                   and the NFO and XML savers write the credits LibraryManager.GetPeople(item) \
                   reads, none for such a kind (metadata_merge.rs stored_people from nfo_save.rs \
                   and container_xml.rs). A file item's own refresh (ScanTarget::Items; \
                   the playback probe's forced FullRefresh included, as \
                   GetPlaybackMediaSources' RefreshMetadata) runs BaseItem.RefreshMetadata's \
                   RefreshedOwnedItems with it: library_scan.rs PlanScope::extras keeps the \
                   extras the full plan gives a video at the refreshed path and its local \
                   versions (GetOwnedVersionIds; a version refreshed on its own finds none, \
                   Video.RefreshedOwnedItems, nor does a stacked part, which the planner gives \
                   no extras), beside it and in the extras folders of the \
                   folder it owns (FindExtras; a multi-disc set's, from its first disc, \
                   PlanCtx::refinds_extras_in), and those of an episode owning videos in a \
                   folder of its own (plan_episode_folder_extras). refreshes_extras is \
                   RefreshExtras' early return: they refresh with its options \
                   (RefreshMetadataForOwnedItem; PathScope::refreshes_extra, by owner) only \
                   when the found set differs from the stored one (by path, which a stored id \
                   an older scan derived differently keeps), FindExtras renames one (its \
                   locked fields read), or the refresh is a FullRefresh or ReplaceAllMetadata, \
                   and the item itself then saves with ForceSave (RefreshMetadata's \
                   requiresSave: PathScope::forces_save), and otherwise take only its dates \
                   (InheritDatesFromOwner); the stored ones it did not find (removedExtraIds, \
                   ExtraType set: gone_extras) are removed through prune_deleted on their \
                   paths alone, and a set found smaller gives the rest the title metadata \
                   (copy_to_owned_videos' found). An extra a scan or an item's refresh \
                   gives the title metadata takes it before its own refresh, as \
                   RefreshMetadataForOwnedItem copies it onto the extra and then refreshes the \
                   extra: scan_item copies the owner's row as the walk saved it \
                   (extras_title_source) onto the extra's stored row, or merges it under a new \
                   extra's own result, before the probe and the readers, so the extra's NFO \
                   merges on by the pass's shouldReplace (on a scan or under \
                   ReplaceAllMetadata its values win, on a FullRefresh without it the owner's), \
                   and copy_owner_metadata_to_extras leaves those extras \
                   (OwnerExtrasRefresh::titled) as they were saved. \
                   The generated Primary of a row a scan \
                   refreshes (a music or photo album, a folder, a playlist file) is drawn in \
                   its closing passes as the last of its providers (ferrofin-core \
                   dynamic_images.rs refresh_rows_between), which writes the \
                   DateLastRefreshed stamp the walk (library_scan.rs ItemPass::draw_pending) \
                   or an album's music pass (library_scan/music.rs MusicRefresh::draw) left \
                   it, withheld when the draw failed (RunCustomProvider's Failures), and \
                   on an ImageUpdate makes the row's repository save (SaveInternal's \
                   updateType > None: touch_item_updated moves DateLastSaved and announces \
                   ItemUpdated) and runs its metadata savers (SaveItemAsync's \
                   SaveMetadataAsync, library_scan.rs draw_refreshed_rows). Compared with \
                   RefreshMetadata, RunCustomProvider, BaseDynamicImageProvider.FetchAsync, \
                   BaseItem.RefreshMetadata, RefreshedOwnedItems, RefreshExtras, \
                   RefreshMetadataForOwnedItem, \
                   Video.RefreshedOwnedItems, MediaSourceManager.GetPlaybackMediaSources, \
                   EnableUpdateMetadataFromChildren, \
                   SeasonMetadataService.UpdateMetadataFromChildren and SaveIsVirtualItem, \
                   Series.RefreshAllMetadataInternal and Folder.RefreshAllMetadataForContainer, \
                   SaveItemAsync, LibraryManager.UpdatePeopleAsync, LibraryManager.GetPeople, \
                   BaseNfoSaver.AddCommonNodes, BaseXmlSaver.AddCommonNodesAsync, \
                   ApplySearchResult, \
                   GetProviders, RefreshWithProviders, \
                   GetNonLocalImageProviders, ProviderManager.RefreshItem, \
                   GetMetadataProvidersInternal and GetImageProvidersInternal, \
                   LibraryManager.GetLibraryOptions, \
                   BaseItemManager.IsMetadataFetcherEnabled, and \
                   ItemImageProvider.RemoveImages and RefreshImages at the pinned v12.4 tag. What TheMovieDb's \
                   movie, series, season and episode providers answer is the \
                   metadata-providers row's; what the other providers answer (gl-1815) and how \
                   the answers merge field by field (gl-1813) are not part of this row.",
        date: "2026-12-24",
        divergences: &[
            "A full refresh that changes nothing saves a row with a generated Primary for its \
             DateLastRefreshed stamp before the closing pass draws it, so a draw that then \
             fails leaves the row saved (DateLastSaved and Etag moved) without the stamp; \
             upstream's failed provider drops the stamp-only save too. Fix path: gl-1993.",
            "A child of an identified item but a season or an episode (an album below an \
             identified artist, a box set the scan refreshes through the provider \
             manager) is looked up by its own ids, name and year; upstream's \
             ApplySearchResult gives it the identified item's result, its ids replacing \
             the child's and its name and year the child's, so an album is searched under \
             the artist's name. Jellyfin bug not ported.",
            "A Default scan also runs the remote providers of an item the backfill \
             heuristics pick, merging their answers fill-only; upstream runs no remote \
             provider on an unchanged Default refresh. Kept by owner decision 2026-09-24 \
             until the effect of removing the heuristics is understood.",
            "A stored local TS/M2TS video whose Data has no Timestamp, probed by Ferrofin \
             before its probe stored one, is re-probed once by the next scan, a failed probe \
             again at the scan after (refresh_plan.rs probe_changed, RefreshReason::Timestamp); upstream's \
             ProbeProvider.HasChanged has no such arm, as its probe always stored the value. \
             Owner decision 2026-11-28 (gl-2040).",
            "The scan asks a named plugin about every kind its library does not turn it off \
             for, not only the kinds it declares; upstream's providers are typed by kind. Fix \
             path: gl-2273.",
            "An item the provider manager refreshes runs no local image provider \
             (ValidateImages), except for a virtual season, whose refresh registers new \
             files but does not count a stored image whose file is gone (the save drops \
             it later) toward SaveIsVirtualItem's gate. Fix path: gl-1053.",
            "A virtual season's refresh takes no premiere date or year from its episodes; \
             upstream's SeasonMetadataService.UpdateMetadataFromChildren does \
             (EnableUpdatingPremiereDateFromChildren) past the gate SaveIsVirtualItem \
             runs behind. Fix path: gl-1838.",
            "A series' refresh runs the series' own refresh once, before its path-less \
             children; upstream's RefreshAllMetadataInternal ends with \
             RefreshSingleItem of the series after them, rerunning its custom providers \
             (TmdbMissingEpisodeProvider's UpdateVirtualEpisode) and AfterMetadataRefresh \
             (RemoveObsoleteEpisodes and the season passes) over what the children's \
             refresh changed, which here waits for the next refresh. Fix path: gl-1964.",
            "Replacing all images under RemoveOldMetadata, for an item whose art is saved \
             beside it, deletes a file outside its metadata folders only where \
             ImageFileSaver writes that item's art (the folder of its destinations, a \
             season's series folder), never its own file or a shared album cover, never \
             for a kind or image type the saver publishes nothing beside the media for \
             (a track, a photo, an extra, an episode's backdrop), and never in a \
             home-video library with photos enabled, where an image beside an album can \
             be one of its photos; upstream deletes every such image wherever it is stored. \
             Kept by gl-1741's data-safety rule (delete only where Ferrofin's saver \
             writes, nothing else in a media folder), which extends the owner decision \
             of 2026-10-17 on media-library writes to deletes; the owner has not yet \
             ruled on the narrower deletes.",
            "An item edited over the API after the library scan read its row, while the \
             scan refreshes it, is left as the edit wrote it: library_scan.rs scan_item \
             checks PriorityLane::edited_since before the row's save, under \
             ProviderManager::lock_item_metadata, which the port of \
             ItemUpdateController.UpdateItem holds too, so neither saves over the other (a \
             change of a playlist or collection holds it as well); an item refresh the scan \
             serves checks the same. It saves only the artwork its pass \
             changed on disk and keeps the stored DateLastRefreshed, so the providers' \
             answers wait for the item's next due refresh (an album's or artist's music \
             pass still refreshes and stamps it, from its own read). Upstream's edit and \
             refresh change the one cached BaseItem (LibraryManager.GetItemById): an edit \
             made after RefreshWithProviders' MergeData is saved with what the refresh \
             merged, and one made before it is merged by that rule, so an unlocked field \
             the providers answer can replace it. Fix path: gl-1968.",
            "A refresh the provider manager runs (provider_manager.rs refresh_item) takes \
             ProviderManager::lock_item_metadata only after its metadata and image \
             providers (and before that while it removes or saves images), reads the row, its LockedFields and its ids again, and when an \
             edit, an edit's cascade (item_update.rs rewrite_child, under each child's \
             lock) or any other writer changed them since its first read, merges again \
             onto them with the answers it has (RefreshReplay), fetching nothing; a row \
             deleted meanwhile is not saved back, and two refreshes of one item run one \
             after the other (upstream's Identify refresh can run beside the queue's). \
             Upstream merges onto the cached item \
             when RefreshWithProviders' fetches return, so an edit made while its image \
             providers run is saved as the edit wrote it there, and merged by the \
             refresh's rule here, where an unlocked field the providers answer can \
             replace it under a replacing mode.",
            "An edit, and a change of a playlist's or collection's name, shares, access or \
             members, holds that lock until the item's playlist.xml or collection.xml is \
             written, so no refresh or scan merges a file from before the change over it. \
             Upstream's \
             refresh reads the file, runs its other providers and then assigns the file's \
             Shares to the cached playlist, or joins them when it does not replace \
             (PlaylistMetadataService.MergeData), so a share taken away in between comes back \
             and, when it replaces, one granted is lost, in the database and in the file. \
             Jellyfin bug not ported.",
            "A playlist.xml or collection.xml that a failed write or a stopped server left \
             older than the last change is written again from the database by the next \
             refresh, scan or start, and not read (FerrofinStaleContainerFiles, set in the \
             change's transaction; container_xml.rs ContainerXmlSaver::is_stale), as long as \
             the server may write the file; an edit made in it by hand meanwhile is written \
             over. Upstream reads it, so a share taken away comes \
             back at the next full refresh. Jellyfin bug not ported (owner decision \
             2026-12-25, gl-2318).",
            "In a library with no metadata saver list and SaveLocalMetadata off, \
             ReplaceAllMetadata reads an item's existing NFO, a box set's existing \
             collection.xml or a playlist folder's existing playlist.xml; upstream's \
             IsSaverEnabledForItem counts the saver enabled in that library \
             (isSavingMetadata) for an existing NFO, and always for a box set or a \
             playlist, so it skips the file and rewrites it, where Ferrofin reads it and \
             never rewrites it (owner decision 2026-11-19).",
            "Under ReplaceAllMetadata with RemoveOldMetadata (Identify, the item refresh \
             route's \"Replace all metadata\"), an episode's IndexNumber and IndexNumberEnd \
             that nothing answered with stay as BeforeMetadataRefresh left them: read again \
             from its file name, or the stored ones where the name reads as no episode \
             (library_scan.rs merge_onto_stored). Upstream's temp starts with the \
             ParentIndexNumber, not the IndexNumber, so when only the probe or an NFO without \
             a number answered, its merge erases them. Jellyfin bug not ported (owner decision \
             2026-12-24, gl-2295). A season's IndexNumber, which upstream erases in the same \
             way, stays by the same code. The PremiereDate and ProductionYear of an episode \
             named by its date, which FillMissingEpisodeNumbersFromPath fills before the \
             providers run and upstream's merge then erases, come from the file name again \
             when nothing answered with them, not from the stored row (owner decision \
             2026-12-25, gl-2315).",
            "An NFO's ratings (<criticrating>, <rating>, <communityrating> and the values \
             of <ratings>) are trimmed before they are parsed, as BaseNfoParser's other texts \
             are (ReadNormalizedString), so one with a space or a line break around the \
             number is read. Upstream reads them with ReadElementContentAsString: Jellyfin \
             12.4 stores no rating for a space or a line break in the last three, nor for a \
             Unicode space in any. Jellyfin bug not ported (owner decision 2026-12-24).",
            "A playlist folder's playlist.xml already there at the playlist's first \
             refresh is read; upstream's first refresh saves the new item before its local \
             providers run (SaveItemAsync(MetadataImport) on isFirstRefresh), and \
             PlaylistXmlSaver writes a playlist's name with no members or shares over the \
             file it then reads. And the playlist.xml written lists every stored member by \
             its path, where upstream's AddLinkedChildren writes only links carrying an \
             item id, an empty <PlaylistItems /> right after a refresh read the members by \
             path. Both measured on Jellyfin 12.4.0; Jellyfin bugs not ported.",
            "A playlist FILE's <name>.xml sidecar (PlaylistXmlSaver.GetSavePath) is neither \
             written nor read: upstream writes it with no members and then reads it before \
             the playlist file, which empties the playlist. Jellyfin bug not ported, and \
             Ferrofin writes no such file into a media folder for a Jellyfin to read back \
             (owner decision 2026-11-24, gl-1915).",
            "While a scan runs, a playlist that names something the scan has not stored yet \
             is refreshed at the end of its walk (leaves_playlist), and a scan that ends \
             early leaves the playlists it did not reach to the next scan, which also \
             creates the rows of new ones. Upstream creates every row first \
             (ValidateSubFolders), so it shows a new playlist sooner and refreshes one at \
             once.",
            "A stored extra a file item's refresh does not find again stays while its file \
             is still on disk and no listing excludes it (prune_deleted's backstop against a \
             listing that came back short, which a folder validation applies too); \
             upstream's RefreshExtras deletes every stored extra FindExtras did not hand \
             back. Fix path: gl-1982 (owner decision pending).",
            "An extra named after an alternate version takes its primary's title metadata \
             after the walk, over what its own NFO set, where RefreshMetadataForOwnedItem \
             copies it before the extra's refresh merges the NFO on: the walk settles the \
             version links only after it. Fix path: gl-1988.",
            "An extra whose own NFO changes in the scan that adds or removes a sibling \
             extra takes the title metadata after the walk, over that NFO: the walk gives the \
             copy before an extra's own readers only to the extra it creates, re-owns or \
             renames, or refreshes in full, and learns that the set changed after it, where \
             RefreshExtras refreshes every extra of a changed set after the copy. Fix path: \
             gl-1989.",
            "An extra takes its owner's title metadata as this scan read it (the walk saves \
             the owner before its extras), where upstream's RefreshExtras runs before the \
             owner's own refresh and gives the values stored before it, so a first scan leaves \
             upstream's extras without them. Kept by owner decision 2026-11-20 (gl-1595).",
            "Under ReplaceAllMetadata with RemoveOldMetadata (the item refresh route's \
             \"Replace all metadata\"), upstream's merge replaces an extra with only what its \
             own readers supplied, so the owner's genres, studios, overview, ratings and dates \
             the copy just gave it are erased (RefreshWithProviders skips the fill under \
             RemoveOldMetadata); Ferrofin fills what its readers left empty from the owner \
             (video_versions.rs fill_title_metadata), as InheritDatesFromOwner's 'the owner's \
             is authoritative' intends. Jellyfin bug not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "metadata-providers",
        upstream_file: "MediaBrowser.Providers/Plugins/Tmdb/Movies/TmdbMovieProvider.cs",
        upstream_method: "GetMetadata",
        ferrofin: "What TheMovieDb's metadata providers write for a movie, a series, a season \
                   and an episode. ferrofin-providers tmdb.rs details_for_locale \
                   (TmdbClientManager.GetMovieAsync and GetSeriesAsync: the language, the \
                   image languages and the append_to_response) and details_from_response (the \
                   names, overview, a movie's tagline and production countries, genres, \
                   studios by resolve_studios, release, air and end dates, status, vote \
                   average, certification by country, tags from keywords, trailers by \
                   youtube_trailers, the series \
                   runtime, home page, collection id and name, external ids and original \
                   language), credits_to_people with billed_cast, map_cast, \
                   map_aggregate_cast, crew_people and crew_person_type (MapCrewToPersonType, \
                   the MaxCastMembers and MaxCrewMembers caps, HideMissingCastMembers and \
                   HideMissingCrewMembers), series_people (the creators, outside the caps), \
                   season_details_for_language and season_details_from, \
                   episode_extras_for_language and episode_people_from (guest stars), and \
                   people_entities, which folds every credit in order through \
                   container_types.rs add_person, as each provider's MetadataResult.AddPerson \
                   runs PeopleHelper.AddPerson (gl-1651); \
                   ferrofin-core library_scan.rs fetch_tmdb_metadata (a pinned TMDb id, else \
                   find_tmdb_id's /find by an IMDb id, a series also by its TVDB id, else the \
                   parsed-name search and find_best_match, for a movie only without an IMDb \
                   id; a /find request that fails, not a 404, ends the lookup with no TVDB \
                   /find, no search and the failure counted, as FindByExternalIdAsync throws \
                   out of GetMetadata), apply_details (a movie's overview \
                   with its blank lines collapsed), fetch_tmdb_season \
                   with ferrofin-providers season.rs tmdb_answer (ImportSeasonName), and \
                   fetch_tmdb_episode with apply_tmdb_episode; for an episode the provider \
                   manager refreshes that has a path, episode.rs tmdb_answer (a path-less one \
                   is not asked, as TmdbEpisodeProvider returns nothing for \
                   IsMissingEpisode). Both look an episode up in its series' display order \
                   (EpisodeInfo.SeriesDisplayOrder) through tmdb.rs episode_group_type and \
                   episode_group (GetSeriesGroupAsync: the order's TvGroupType compared \
                   ordinally, the first group of that type the series lists, from \
                   /tv/{id}/episode_groups where upstream reads the list GetSeriesAsync \
                   appends, then /tv/episode_group/{id} in the lookup's language; a 404 is no \
                   group, any other failure no answer, as TMDbLib throws out of \
                   GetEpisodeAsync) and episode.rs TmdbEpisodeLookup with \
                   EpisodeGroup::aired_numbers_in (GetEpisodeAsync's mapping, per number of a \
                   multi-episode file's IndexNumberEnd range: the first group whose Order is \
                   the season, its first episode whose Order is the number less one, a \
                   number it does not list kept as numbered; a failed season request no \
                   answer), and the episode's own request under the first one's aired \
                   numbers; the scan keeps each group, and a series' miss or failed request, \
                   for the pass and at most TmdbClientManager's hour, by series, order and \
                   language (library_scan.rs episode_group_cached). In the scan, an episode \
                   whose series row cannot be read is not looked up: upstream's lookup has \
                   no series ids then. The scan's lookup has its stored \
                   row's range end, else its file name's (under Replace all metadata the file \
                   name's first), never its NFO's (MergeNewData passes ids only). The same \
                   mapping serves TheMovieDb's episode image provider in the scan's image \
                   pass (fetch_tv_still_images, tmdb_episode_image_numbers, \
                   cached_image_numbers for the next episode's early request) and in \
                   provider_manager.rs tmdb_images, with no language \
                   (TmdbEpisodeImageProvider.cs:76). Compared \
                   with TmdbMovieProvider, TmdbSeriesProvider (MapTvShowToSeries), \
                   TmdbSeasonProvider and TmdbEpisodeProvider \
                   GetMetadata, TmdbEpisodeImageProvider's GetEpisodeAsync call, \
                   TmdbClientManager and TmdbUtils at the pinned v12.4 tag. \
                   TheMovieDb's box-set, person, missing-episode and similar-items providers \
                   and its image providers' other candidates (which images, their ranking \
                   and sizes), the other providers (TheTVDB, OMDb, \
                   MusicBrainz, TheAudioDB; gl-1815) and the merge onto the item (gl-1813) \
                   are not part of this row.",
        date: "2026-11-27",
        divergences: &[
            "A movie, series, season or episode TMDb has no overview for answers the \
             refresh no Overview, so Identify → Apply and a Replace all metadata refresh \
             store none; upstream's provider answers TMDb's \"\", which those refreshes \
             store (RemoveOldMetadata skips the refill from the item). Fix path: gl-1843.",
            "A TMDb video with no key is dropped where upstream stores the dead link \
             https://www.youtube.com/watch?v=, and an episode's trailer URL already added is \
             compared exactly where upstream's AddTrailerUrl ignores case (YouTube keys are \
             case-sensitive). Jellyfin bugs not ported.",
            "A blank content rating is skipped; upstream takes a blank own-country series \
             rating (storing a bare country prefix such as GB-) and lets a blank US one \
             block its first-entry fallback. Jellyfin bug not ported.",
            "TheMovieDb's responses are kept only within one scan pass (its seasons and the \
             series' episode groups), where upstream's TmdbClientManager keeps every response \
             for an hour across the process: an episode refresh outside the scan (one with \
             a remote path or no TopParentId), GET /Items/{itemId}/RemoteImages and a scan \
             within the hour of another ask TMDb again. Fix path: gl-2034.",
            "An episode with no season number is not looked up; upstream looks it up in \
             season 1 (TmdbEpisodeProvider.cs:99), with its resolver's season-1 default for \
             a loose episode, which Ferrofin's planner lacks too. Fix path: gl-1846.",
            "A date-only value (premiere, end and air dates) is stored as midnight UTC; \
             upstream stores the server's local midnight. Pending an owner decision \
             (gl-490).",
            "A season's or an episode's series TMDb id, and a path-less item's TMDb id, \
             are read with surrounding whitespace or a sign; upstream's TryParseTmdbId \
             reads digits only. Fix path: gl-1774.",
            "A series whose stored TMDb id is not plain digits is looked up through /find \
             and the name search; upstream's series provider parses it as an integer \
             (pinning a padded or signed id) and returns no metadata when it is not one. \
             Fix path: gl-1774.",
            "A vote average of 0 is stored as no community rating, and a series whose \
             episode_run_time is empty as no runtime; upstream stores 0 for both, which \
             keeps a later provider (OMDb, TheTVDB) from filling them. Jellyfin bug not \
             ported.",
            "Under es-419 with no metadata country set, the scan asks for the image languages \
             es,null,en (GetImageLanguagesParam of jellyfin/jellyfin#18072, merged after \
             v12.4 and in no release yet); v12.4 asks for es-419,null,en, where es-419 matches \
             no image.",
        ],
    },
    VerifiedSubsystem {
        key: "music-artwork",
        upstream_file: "MediaBrowser.Providers/MediaInfo/AudioImageProvider.cs",
        upstream_method: "GetImage",
        ferrofin: "What a library scan stores as a track's and a music album's Primary \
                   (docs/MUSIC_ARTWORK.md). A track or an audiobook: ferrofin-core \
                   library_scan.rs \
                   embedded_primary → extract_embedded_cover (GetImage: no EmbeddedImage \
                   stream, no image; audio_cover_stream picks the stream whose comment names \
                   the front cover, then a cover, then the first; one extraction per \
                   album_cover_key, the plan's album with GetAudioImagePath's Album tag and \
                   first album artist (none when either is blank, nor for an audiobook), \
                   copied into each such track's own art folder as GetAudioImagePath shares \
                   it, and ItemImageProvider.RefreshFromProvider \
                   saves it as the track's own image, poster.jpg in its \
                   GetInternalMetadataPath as ImageSaver names it), with the stored pictures \
                   (StoredItemLinks.embedded_images, item_persistence_service.rs \
                   scan_stored_links; GetMediaStreams) when the pass probes nothing. An album: \
                   collect_artwork's local discovery (LocalImageProvider, which supports no \
                   song) and kept rows (ValidateImages), then dynamic_images.rs \
                   DynamicImageKind::MusicAlbum (MusicAlbumImageProvider: the first child \
                   that is no folder with a Primary, CreateSingleImage into the album's own \
                   folder as folder.<ext> whatever SaveLocalMetadata says, \
                   HasChangedByDate false, FetchAsync \
                   never replacing an image outside it), drawn by the closing dynamic image \
                   pass, whose windows read their rows' images in one statement; the next \
                   scan lists the copy in the album's art folder, and ferrofin-providers \
                   image_save.rs save_all publishes beside the media only an image the pass \
                   acquired, never one the item stores with the same file and time, as \
                   ImageSaver writes only what SaveImage is given. A row naming \
                   an earlier build's shared album-covers copy is not kept by validation, \
                   except on a locked item (see the divergences), so the next scan gives any \
                   other item the image above. Compared with \
                   AudioImageProvider.cs (GetImage, GetAudioImagePath, Supports), \
                   Emby.Server.Implementations/Images/MusicAlbumImageProvider.cs, \
                   BaseFolderImageProvider.cs (GetItemsWithImages, HasChangedByDate), \
                   BaseDynamicImageProvider.cs (FetchAsync, FetchToFileInternal, HasChanged, \
                   CreateSingleImage), MediaBrowser.LocalMetadata/Images/LocalImageProvider.cs \
                   (Supports, GetImages), MediaBrowser.Providers/Manager/ItemImageProvider.cs \
                   (RefreshFromProvider) and MetadataService.cs (RefreshMetadata's order), and \
                   live against Jellyfin 12.4 on the same music folder: an album with a \
                   folder.jpg and one without, each with a track that embeds a picture and \
                   one that does not.",
        date: "2026-11-20",
        divergences: &[
            "A locked album or track keeps a row naming an earlier build's shared \
             album-covers copy, as its lock keeps the stored row (and refuses an album's \
             copy), \
             so a returned Jellyfin keeps naming that file for it; upstream never stores \
             such a row. Whether a lock should keep it is the owner's question, raised \
             with gl-692.",
            "Tracks share one extraction within one scan, keyed by their album's id, Album \
             tag and first album artist; GetAudioImagePath keys a cache file by the last \
             two only, and it outlives the scan, so two albums sharing both share one \
             picture there (a Jellyfin bug not ported), and a track added to an album in \
             a later scan gets the cached picture there and its own here.",
            "An album's copy is drawn in the scan's closing passes, after the music pass \
             downloads TheAudioDB's and fanart.tv's images, where upstream's custom \
             provider runs before its remote image providers: an image full refresh below \
             a full metadata refresh keeps a downloaded Primary where upstream keeps the \
             copy, and Replace all images keeps the copy where upstream keeps the \
             download. Fix path: gl-1909.",
            "A child whose Primary names a file that is gone is no source for the copy, where \
             CreateSingleImage's File.Copy throws and the provider fails again on every refresh \
             (gl-1818). Neither draws an image.",
        ],
    },
    VerifiedSubsystem {
        key: "subtitle-cache",
        upstream_file: "MediaBrowser.MediaEncoding/Subtitles/SubtitleEncoder.cs",
        upstream_method: "IsCachedSubtitleFresh",
        ferrofin: "When the extracted or converted copy of a subtitle track is served and when \
                   it is made again: ferrofin-mediaencoding subtitles/encoder.rs \
                   get_readable_file, extract_all_extractable_subtitles, \
                   extract_all_extractable_subtitles_mks, convert_text_subtitle_to_srt, \
                   is_cached_subtitle_fresh, format_cache_meta, extract, write_cache_meta and \
                   validate_extraction, compared with GetReadableFile, \
                   ExtractAllExtractableSubtitles, ExtractAllExtractableSubtitlesInternal, \
                   ExtractAllExtractableSubtitlesMKS, ConvertTextSubtitleToSrt, FormatCacheMeta, \
                   WriteCacheMeta and ExtractSubtitlesForFile, and api handlers/subtitles.rs \
                   graphical_subtitle_path with SubtitleController.GetGraphicalSubtitlePath. \
                   ExtractTextSubtitle, which GetSubtitleFileCharacterSet calls for an .mks \
                   sidecar, has no counterpart: the planner reads no charset for one. \
                   Checked live on an embedded English and French track: a sidecar added, then \
                   removed, with a scan after each, for a file, a symlink and a .strm.",
        date: "2026-12-23",
        divergences: &[
            "A cache file's .meta records the track and the source's size, time and hashed \
             path, a missing or remote source is no longer always fresh, a cache still stale \
             after the extraction is a 404, and any failed ffmpeg run deletes its outputs: \
             upstream PR 18577 (805600b46a), ported ahead of its release. v12.4 records the \
             size and time alone, and once a sidecar is added or removed serves the track \
             that had the index before (gl-2143); it deletes the outputs only of a run it \
             killed. Re-check against the release that ships it.",
            "When ffmpeg writes nothing for one track of a run (one without a cue), or \
             leaves its file out, the others are recorded and served; upstream throws and \
             records none, so v12.4 extracts them again on every request and PR 18577 answers \
             them 404. A Jellyfin bug, deliberately not ported.",
            "A request for a track whose cache is current checks that track alone. Upstream \
             first goes through every track of the file, and extracts the ones that are not \
             current before it answers.",
            "The old .meta files go before a run starts, so one cut short leaves no new file \
             beside another track's record; upstream overwrites them after it.",
            "A track in an .mks sidecar is read from its own file; of two .mks files whose \
             names differ only in case, upstream extracts both files' tracks from the last \
             one. A Jellyfin bug, deliberately not ported.",
            "A failed run over the video does not keep the .mks sidecars from being \
             extracted, as upstream's throw does, except when a disc rip's playlist cannot \
             be read.",
            "A PGS or VobSub track's file is resolved from the playback sources, as every \
             other reader of the cache does; upstream reads the static ones, whose path of a \
             symlinked file is the link and not its target, so with PR 18577 each switch \
             between a graphical and a text track there extracts the file again.",
        ],
    },
    VerifiedSubsystem {
        key: "subtitle-conversion",
        upstream_file: "MediaBrowser.MediaEncoding/Subtitles/SubtitleEncoder.cs",
        upstream_method: "ConvertSubtitles",
        ferrofin: "What a text subtitle asked for in another format is answered with: \
                   ferrofin-mediaencoding subtitles/encoder.rs convert_subtitles, filter_events \
                   and Writer, compared with ConvertSubtitles, FilterEvents and TryGetWriter, and \
                   a WebVTT source asked for as ASS (gl-816), ssa.rs to_text_ass and \
                   webvtt_to_assa.rs, compared with AdvancedSubStationAlpha.ToText, \
                   WebVttToAssa.Convert, WebVttHelper.GetStyles and GetSsaStylesFromHeader of \
                   libse 4.0.12, the version Jellyfin 12.4 pins. The other loaders and writers \
                   are held to the output of that libse by the byte-for-byte cases of \
                   subtitle_libse_conversions.rs, not by a comparison of their code.",
        date: "2026-12-23",
        divergences: &[
            "An SSA or ASS script's Comment: events are left out of WebVTT, SubRip, TTML and \
             JSON, where Jellyfin shows them as subtitle lines. A Jellyfin bug, deliberately \
             not ported.",
            "One conversion writes at most 32 Mi UTF-16 units through the class tags of a \
             WebVTT source, and as many bytes of repeated style fields; past that a cue only \
             loses its tags and a style is the default one. libse has no limit, so a crafted \
             file of a few megabytes makes it write gigabytes.",
            "A WebVTT file asked for as ASS is converted whatever its NOTE says. libse looks \
             for [V4+ Styles], [V4 Styles] and the two TTML namespaces anywhere in the header \
             first, and a NOTE holding one leaves the class tags as text. A Jellyfin bug, \
             deliberately not ported.",
        ],
    },
    VerifiedSubsystem {
        key: "escape-charsets",
        upstream_file: "MediaBrowser.MediaEncoding/Subtitles/SubtitleEncoder.cs",
        upstream_method: "GetSubtitleStream",
        ferrofin: "Which 7-bit escape encodings a text subtitle sidecar and a playlist file \
                   are read in, and how (gl-1657), the tables their legacy Chinese and \
                   Korean text is decoded with (gl-2000), what is written for bytes with no \
                   character in their charset (gl-2010), and how an XML document that declares \
                   a legacy encoding is read (gl-2011). ferrofin-util escape_charset.rs detect \
                   ports UTF.Unknown 2.7.0, the version Jellyfin 12.4 pins: \
                   CharsetDetector.Feed and FindInputState (1024-byte chunks, a high byte but \
                   0xA0 dropping the escape prober, an ESC or a { after a ~ starting it) and \
                   EscCharsetProber over the HZ_GB_2312_SMModel, Iso_2022_JP_SMModel and \
                   Iso_2022_KR_SMModel tables, copied verbatim, the first machine to reach \
                   ITSME naming the charset. EscapeCharset::decode reads HZ-GB-2312 as GB 2312 \
                   (GBK) and ISO-2022-KR as EUC-KR with the high bit restored, as .NET's code \
                   pages 52936 and 50225 do for Jellyfin: ports of .NET 10's \
                   ISO2022Encoding.GetCharsCP52936 and GetCharsCP50225KR, their replacement ? \
                   and their quirks included. mediaencoding encoder.rs \
                   detect_charset serves the decoded text from get_subtitle_stream \
                   (GetSubtitleStream) and the names hz-gb-2312 and iso-2022-kr from \
                   get_subtitle_file_character_set (GetSubtitleFileCharacterSet, ffmpeg's \
                   -sub_charenc); providers playlist_file.rs decode_playlist decodes a \
                   playlist the same way (PlaylistItemsProvider.DetectEncoding). ISO-2022-JP \
                   only decides which designation comes first and stays chardetng's to decode \
                   (gl-1422). Iso_2022_CN_SMModel is left out: its 2.7.0 table gives $ class \
                   0, which the state after ESC errors on, so it never names ISO-2022-CN, and \
                   Jellyfin 12.4 serves such a file as it is, as Ferrofin does. Measured on \
                   Jellyfin 12.4: ISO-2022-KR, HZ (with ~~), ISO-2022-JP and ISO-2022-CN \
                   sidecars serve the same text as Ferrofin's. The tables behind the decoders \
                   were measured too (gl-2000): sidecars holding every byte pair of GBK, HZ, \
                   the KS X 1001 square, UHC and ISO-2022-KR, and every four-byte GB18030 \
                   sequence of the Basic Multilingual Plane, served by Jellyfin 12.4 and by \
                   Ferrofin and compared sequence by sequence. Jellyfin reads 8-bit Simplified \
                   Chinese with .NET's GB18030Encoding, HZ with code page 936, Korean with code \
                   page 949 (cp949, and under ISO-2022-KR) or 51949 (euc-kr), where \
                   encoding_rs's tables are WHATWG's. ferrofin-util code_page.rs holds what \
                   .NET has and encoding_rs lacks: code page 949's user-defined rows C9 and \
                   FE, which are U+E000 to U+E0BB (user_defined, read by the ISO-2022-KR \
                   decoder and by decode for 8-bit Korean text), and the GB18030 sequence 81 \
                   35 F4 37, which is U+1E3F (decode). get_subtitle_stream and decode_playlist \
                   decode 8-bit text through code_page decode. With them every ISO-2022-KR \
                   pair, every four-byte sequence of the Basic Multilingual Plane that has a \
                   character and a cp949 sidecar holding both user-defined rows serve the same \
                   text as Jellyfin's. Playlists were served too: an ISO-2022-KR, a cp949 and \
                   a GB18030 playlist whose entries name files called U+E000, U+E0BB and \
                   U+1E3F find the same tracks on both servers. Bytes with no character in \
                   their charset were measured next (gl-2010), in sidecars Jellyfin 12.4 named \
                   cp949, gb18030, big5, shift-jis and euc-jp: every high byte before every \
                   other byte, before a line feed, a CR LF and a NUL and at the end of the \
                   file, and GB18030's four-byte forms. It is what .NET 10's \
                   System.Text.Encoding.CodePages source says, read beside the measurement: \
                   the decoder fallback writes ? (InternalDecoderBestFitFallback), or the code \
                   page's default character, which LoadManagedCodePage sets: U+30FB for 932 \
                   (shift-jis) and for 51932 (euc-jp, EUCJPEncoding over 932's table). \
                   DBCSCodePageEncoding.GetChars (949, 950, 932, 51932) looks a lead byte up \
                   together with the byte after it, whatever that byte is, so one replacement \
                   takes both, a line feed included, and a lead byte the text ends in is one \
                   replacement; 51932 has no three-byte form, so 8F is no lead byte there. \
                   GB18030Encoding.GetChars writes ? for the first byte alone and reads on \
                   from the next, and one ? for a well-formed four-byte sequence that has no \
                   character. The code points themselves are in the code page data, so they \
                   are the measured ones. \
                   A byte that is no lead byte has a code point of its own: 80 is U+0080 in \
                   949, 950 and 51932, FF is U+F8F7 in 949 and U+F8F8 in 950, A0 and FD to FF \
                   are U+F8F0 to U+F8F3 in 932, as A0 and FF are in 51932, and 81 to 8D and 8F \
                   to 9F are U+30FB in 51932. \
                   The single-byte code pages were read through a ComicInfo.xml declaring each \
                   of twenty encodings, since UTF.Unknown drops a single-byte charset at the \
                   first byte its model marks illegal (SingleByteCharSetProber.HandleData); \
                   seven code pages a sidecar was served in gave the same 128 bytes both ways. \
                   .NET has a Private Use Area code point for every byte the WHATWG index \
                   leaves out of windows-1253, -1255, -1257, -874 and ISO-8859-6, -7 and -8. \
                   code_page decode runs encoding_rs's decoder without replacement and, for \
                   each sequence it cannot decode, writes what dotnet_fallback and lone_bytes \
                   hold of the above, then reads on after the bytes .NET takes. With it \
                   decode writes the text Jellyfin serves for every swept line of cp949, \
                   shift-jis and euc-jp (97,320, and the 44,188 of the gl-2000 sweep but JIS X \
                   0212), and for gb18030's and big5's but for the differences below. chardetng \
                   keeps a charset beside few of these sequences (an unassigned pair in Big5, \
                   Shift_JIS and EUC-JP, the lone bytes, a Mac OS single byte before ASCII) and \
                   never names a single-byte charset for text with a byte it lacks, so a \
                   subtitle or a playlist reaches only those. Over HTTP, six sidecars holding \
                   two to four such sequences each, in the five charsets, are byte for byte \
                   what Jellyfin serves (one holding six in Shift_JIS is not: chardetng names \
                   windows-1251 for it), and a Shift_JIS playlist whose entry holds an \
                   unassigned pair finds the same track. Which charset 8-bit input is read in \
                   (the multi-byte and single-byte probers) is not part of this row: chardetng \
                   names it. \
                   An XML document names its encoding, and was measured last (gl-2011): 1,501 \
                   books (a ComicInfo.xml beside the comic and one in its archive, a sidecar \
                   OPF and an EPUB's OPF) and 105 XMLTV guides, scanned and listed by Jellyfin \
                   12.4 and by Ferrofin: every trail byte after every lead byte under seven \
                   names, one document for each of the 228 WHATWG labels, and UTF-8, UTF-16 \
                   and UTF-32 holding invalid input. ExternalComicInfoProvider.LoadXml, \
                   InternalComicInfoProvider, OpfProvider.ReadOpfData, EpubProvider and \
                   Jellyfin.XmlTv's XmlTvReader all read through .NET's XmlTextReaderImpl, \
                   whose CheckEncoding takes Encoding.GetEncoding's decoder for a declared \
                   name, which replaces what it cannot decode, and a throwing UTF8Encoding for \
                   utf-8, for a UTF-8 byte-order mark and for no declaration (.NET 10 source, \
                   read beside the measurement); UTF-16 goes through its own UTF16Decoder and \
                   the reader's character checks. So a document in a legacy encoding never \
                   fails to load for its bytes, and its text is the text of the code page a \
                   detected subtitle is read with: the book and the guide sweeps equal each \
                   other cell for cell, and the gl-2010 subtitle sweep of the same encoding \
                   in all 28,544 comparable cells of ks_c_5601-1987, euc-kr, gb18030, big5, \
                   shift_jis and euc-jp. gb2312, gbk, chinese, csgb2312, csiso58gb231280, \
                   gb_2312-80 and iso-ir-58 are code page 936 there and only gb18030 is \
                   GB18030Encoding: 936 is a DBCSCodePageEncoding, so one ? takes a lead byte \
                   and the byte after it, FF is U+F8F5 and there is no four-byte form. euc-kr \
                   and cseuckr are code page 51949 and the other seven Korean names 949. \
                   providers books.rs decode_xml (every book XML document) and livetv xmltv.rs \
                   Decoded read a declared legacy encoding through code_page Decoder::declared, \
                   a guide in pieces as it arrives, and keep UTF-8 and UTF-16 strict; \
                   lone_bytes got code page 936's FF and the unassigned bytes of ISO-8859-3 \
                   and ISO-8859-8-I from the same measurement. With it the guide sweeps of \
                   ks_c_5601-1987, shift_jis and euc-jp list what Jellyfin lists for all 28,800 \
                   sequences each, and those of gb18030, gb2312, euc-kr and big5 but for the \
                   differences below; the book sweeps are the same as the guide sweeps. Line \
                   ends were measured with them (gl-2029): XmlReader.Create, which loads a \
                   ComicInfo.xml beside the comic and, through XDocument.Load, the one in its \
                   archive, reads CR LF and a lone CR in the document as one line feed, in a \
                   CDATA section too and not in a character reference, where \
                   XmlDocument.Load, which loads an OPF, keeps them; books.rs xml_document \
                   takes the cursor by LineEnds accordingly (xbmc/xml_reader.rs XmlCursor::new \
                   normalises before tokenizing, XmlCursor::as_written does not), and with it \
                   the 237 sweep cells that kept a carriage return where Jellyfin reads a \
                   line feed are Jellyfin's. The NFO parsers and the local XML parser load \
                   through XmlReader.Create as well (gl-2033): BaseNfoParser.Fetch's stream \
                   reader and, where a URL may follow the document, its string reader, \
                   EpisodeNfoParser.ReadEpisodeDetailsFromXml for each <episodedetails> block, \
                   MovieNfoParser.ParseSetXml over the <set>'s ReadInnerXml, and \
                   BaseItemXmlParser.Fetch for a collection.xml and a playlist.xml; \
                   xbmc/base_parser.rs fetch, xbmc/parsers.rs read_details and parse_set_xml \
                   and local_xml.rs parse_container_xml read through XmlCursor::new and \
                   up_to_error. Measured on Jellyfin 12.4 and equal with it: the overview of \
                   a movie's, a series', a season's, an album's and an artist's NFO, of a \
                   single-block and a two-block episode NFO, of a collection.xml and of a \
                   playlist.xml holds a line feed for CR LF and for a lone CR, in a CDATA \
                   section too, and keeps a referenced carriage return; a <set>'s name holds \
                   a line feed for a referenced carriage return as well, which ReadInnerXml \
                   writes out raw for the second reader; and an attribute value (a \
                   <uniqueid>'s type) holds one space for a line end or a tab and keeps a \
                   referenced one, on both servers before and after. An OPF's attribute \
                   value is as the document holds it instead: XmlDocument.Load's reader has \
                   Normalization off for it too, Jellyfin 12.4 stores the line ends and the \
                   tab of a calibre:series attribute, and XmlCursor::as_written reads a value \
                   with its references resolved and nothing else changed. The savers write \
                   text as XmlWriter's default NewLineHandling.Replace does (BaseNfoSaver.Save, \
                   BaseXmlSaver.Save): xbmc/saver.rs escape_text writes CR LF and a lone CR as \
                   a line feed, the newline of every file written here, so an overview \
                   holding them is saved to an NFO's <plot> and to a collection.xml's and a \
                   playlist.xml's <Overview> with line feeds, as Jellyfin 12.4 saves it, and \
                   is read back with them on both servers. \
                   Behind an M3U tuner, the programme titles and overviews of \
                   guides in nine legacy encodings, each holding a sequence with no \
                   character, are the same on both servers after a guide refresh, where none \
                   of them was stored before. A lead byte right before markup takes its < in \
                   the double-byte code pages, on Jellyfin too, where that guide answers 500 \
                   and that book is not read; the guide is unreadable here as well.",
        date: "2026-11-27",
        divergences: &[
            "Two 7-bit ISO-2022-JP variants chardetng rejects, an ISO-2022-JP-2 JIS X 0212 \
             designation and a run left open across a newline, are served as they are, where \
             Jellyfin's escape prober detects ISO-2022-JP and .NET decodes the JIS X 0208 \
             runs (with the 0212 character wrong). Fix path: gl-1998.",
            "34 Simplified Chinese sequences decode to another code point than Jellyfin's: \
             in 8-bit text A3A0, A6D9 to A6DF, A6EC, A6ED, A6F3, A8BC, FE59, FE61, FE66, \
             FE67, FE6D, FE7E, FE90, FEA0 and a lone 80, and under HZ A2E3, the same ten A6 \
             pairs, A8BC and A8BF. encoding_rs answers U+3000, U+FE10 to U+FE19, U+1E3F, \
             U+01F9, U+9FB4 to U+9FBB and U+20AC, where .NET answers a Private Use Area code \
             point (U+E5E5, U+E76C, U+E78D to U+E796, U+E7C7, U+E7C8 and eight from U+E81E \
             to U+E864) and ? for the lone 80. Owner decision pending, tracked in gl-2008.",
            "B4D3 is U+B2D2, as code page 949 has it, where code page 51949, which Jellyfin \
             reads a file it names euc-kr with, answers U+B2D6. Owner decision pending, \
             tracked in gl-2008.",
            "Korean text is read as code page 949 reads it whichever of the two Jellyfin would \
             name, since chardetng answers EUC-KR for both. Code page 51949 reads the bytes \
             80 to A0, AD to AF, C9, FE and FF alone (U+0080 to U+009F, U+F8E6, U+F8E7 to \
             U+F8E9, ?, U+F8EA and U+F8EB), and the byte after each starts a new character, \
             where Ferrofin decodes a UHC syllable or a user-defined pair, writes one ? for \
             such a byte and the byte after it when the two make no pair, so that a line \
             feed or an ASCII character 51949 keeps is gone, and reads FF as U+F8F7. Owner \
             decision pending, tracked in gl-2008.",
            "Big5 text is decoded with encoding_rs's Big5, the WHATWG index with the Hong \
             Kong and ETEN extensions, where Jellyfin reads code page 950: 5,059 pairs \
             decode to another code point, 33 (A3C0 to A3E0) to a control picture where 950 \
             answers ?, and 1,159 pairs of 950's user-defined ranges stay U+FFFD, with an \
             ASCII trail byte read again, where 950 answers a Private Use Area code point. \
             Fix path: gl-2012, which waits on gl-2008.",
            "EUC-JP's three-byte form (8F and two bytes) is decoded as JIS X 0212 where it \
             has a character, 6,067 of the 8,836 sequences, where code page 51932 answers \
             U+30FB for the 8F and reads the two bytes after it as a pair. The other 2,769 \
             are read as 51932 reads them, so the form is read two ways until that is \
             decided. Owner decision pending, tracked in gl-2008 (question D).",
            "Eight bytes of two single-byte charsets decode to another code point than \
             .NET's code pages 28597 and 28598: ISO-8859-7's A1, A2, A4, A5 and AA are \
             U+2018, U+2019, U+20AC, U+20AF and U+037A where .NET answers U+02BD, U+02BC \
             and U+F7C2 to U+F7C4, and ISO-8859-8's AF, FD and FE are U+00AF, U+200E and \
             U+200F where .NET answers U+203E, U+F7BF and U+F7C0. Owner decision pending, \
             tracked in gl-2008 with its question A.",
            "7-bit ISO-2022-JP text holding a pair encoding_rs has no character for is not \
             named by chardetng and is served as it is, where Jellyfin detects ISO-2022-JP \
             and code page 50220 answers U+30FB for such a pair (1,437 of the 8,836) and the \
             half-width katakana for the 63 pairs of row 2A. Fix path: gl-1998.",
            "An XML document naming code page 936 (gb2312, gbk and their five other names) \
             is read with encoding_rs's GBK wherever that has a character: 101 pairs are a \
             character where 936 answers a Private Use Area code point (A2E3, A3A0, A6D9 to \
             A6DF, A6EC, A6ED, A6F3, A8BC, A8BF, A989 to A995 and 74 pairs from FE50 to \
             FEA0), and a four-byte GB18030 sequence that has a character keeps it (81 35 F4 \
             37 as U+E7C7) where 936, which has no such form, answers ??. Owner decision \
             pending, tracked in gl-2008 (questions A and E).",
            "An XML document naming euc-kr or cseuckr is read as code page 949 reads it, \
             where .NET takes code page 51949 for those two names, so the B4D3 and lone-byte \
             differences above apply to it though its name tells the two apart: a pair of \
             949's user-defined rows is U+E000 to U+E0BB where 51949 answers two characters, \
             and such a byte right before markup takes the < where 51949 leaves it: Jellyfin \
             lists that guide and it is unreadable here. Owner decision pending, tracked in \
             gl-2008 (questions B and C).",
            "A book's XML (not a guide's) reads the names .NET gives Latin1Encoding, \
             ASCIIEncoding and code page 28599 (iso-8859-1, us-ascii, iso-8859-9 and their \
             other names) as windows-1252 and windows-1254: 80 to 9F are those pages' \
             characters where .NET answers the C1 controls, and a high byte under us-ascii \
             is a character where .NET answers ?. Owner decision pending, tracked in gl-2008 \
             (question F).",
            "Five bytes of three Mac OS charsets an XML document can name decode to another \
             character than .NET's code pages: macintosh's BD is U+03A9 where 10000 answers \
             U+2126, x-mac-cyrillic's A2, B6 and FF are U+0490, U+0491 and U+20AC where \
             10007 answers U+00A2, U+2202 and U+00A4, and x-mac-ukrainian's FF is U+20AC \
             where 10017 answers U+00A4. Owner decision pending, tracked in gl-2008 with its \
             question A.",
            "An XML document naming iso-2022-jp or csiso2022jp is decoded by encoding_rs, \
             which writes U+FFFD for a byte or a shift code page 50220 answers U+30FB or the \
             half-width katakana for, and reads JIS-Roman's 5C and 7E as U+00A5 and U+203E \
             where 50220 answers \\ and ~. Fix path: gl-1998.",
            "A book's XML that is not well-formed once decoded is read for what the \
             tokenizer accepts, where upstream's XDocument.Load and XmlDocument.Load refuse \
             it: a lead byte of a double-byte code page right before a closing tag leaves \
             the tag's remains in the text. Owner decision pending, tracked in gl-2032.",
            "An XML document's encoding name is looked up in the WHATWG labels, not in .NET's \
             table: 73 labels .NET does not know are read where Jellyfin refuses the \
             document, hz-gb-2312, iso-2022-kr and csiso2022kr are refused where .NET \
             decodes them, asmo-708 is read as ISO-8859-6 where .NET has code page 708, and \
             unicode-1-1-utf-8 is strict UTF-8 where .NET's decoder for that name replaces. \
             A UTF-8 byte-order mark decides the encoding whatever the declaration then \
             names, where XmlReader switches to a declared 8-bit encoding. Fix path: gl-939, \
             which holds the measured lists for the book readers and the guide reader.",
            "A custom tag the NFO saver carries over from the file it rewrites is copied as \
             that file holds it, where upstream's AddCustomTags reads it through \
             XmlReader.Create and writes it through the XmlWriter: Jellyfin 12.4 writes its \
             text and a CDATA section with line feeds, a referenced carriage return as a \
             line feed and an attribute's line end as a space. Fix path: gl-2042.",
        ],
    },
    VerifiedSubsystem {
        key: "sync-play-groups",
        upstream_file: "Emby.Server.Implementations/SyncPlay/Group.cs",
        upstream_method: "HandleRequest",
        ferrofin: "The SyncPlay groups every /SyncPlay operation drives, and the messages \
                   they push, which no HTTP response shows. ferrofin-core \
                   sync_play_manager.rs FerrofinSyncPlayManager (SyncPlayManager: the \
                   registry of groups, the session to group map and active_users under one \
                   lock, the library access checks off it in rounds (has_access_to_queue, \
                   visible_subset and all_members_have_access for HasAccessToQueue and \
                   AllUsersHaveAccessToQueue, IsVisibleStandalone through \
                   get_visible_item_ids), session_ended for OnSessionEnded (called by \
                   apps/ferrofin-server state.rs's SessionEnded subscriber), and the \
                   group-wait sweep for _groupWaitTimer and OnGroupWaitTimerTick); Group \
                   (Group and IGroupStateContext: add_member with DefaultPing, info for \
                   GetInfo, command_env for NewSyncPlayCommand, play_queue_env for \
                   GetPlayQueueUpdate, sanitize_position_ticks, set_buffering, \
                   set_all_buffering, update_group_wait_deadline and \
                   handle_group_wait_timeout); Group::handle, one match over the state and \
                   the request for IdleGroupState, WaitingGroupState, PausedGroupState and \
                   PlayingGroupState over AbstractGroupState, with enter_waiting and \
                   set_state standing for the fresh state object each transition builds \
                   (InitialState, PositionJumped, IgnoreBuffering) and session_joined and \
                   session_leaving for SessionJoined and SessionLeaving; PlayQueue \
                   (PlayQueueManager: the sorted and shuffled lists, SetPlaylist, Queue, \
                   QueueNext, ClearPlaylist, RemoveFromPlaylist, MovePlaylistItem, Next, \
                   Previous, ShufflePlaylist, RestoreSortedPlaylist); deliver_to for \
                   FilterSessions. Compared with SyncPlayManager.cs, Group.cs, \
                   GroupStates/*.cs, Queue/PlayQueueManager.cs and PlaybackRequests/*.cs at \
                   the pinned v12.4 tag, arm by arm: each request's state change in each \
                   state, the messages it sends, to whom and in what order, and their \
                   fields.",
        date: "2026-11-27",
        divergences: &[
            "A PlayQueue update's LastUpdate is the time the update is built; upstream \
             sends PlayQueueManager.LastChange, the time the queue last changed. \
             jellyfin-web drops an update whose LastUpdate is not newer than the last one \
             it applied, so upstream's re-sent unchanged queue (the NewPlaylist of an \
             Unpause on an Idle group, the SetCurrentItem a Buffer or Ready on the wrong \
             item answers) is ignored by a member that already holds it, and a joiner, \
             which estimates its start position from LastUpdate, starts ahead by the time \
             since the queue last changed. Jellyfin bug not ported.",
            "A creator whose stored NowPlayingQueue does not hold its playing item \
             starts the group on that item alone; v12.4's CreateGroup sets the stale queue \
             (the session stores it only when playback stops, which the open \
             jellyfin/jellyfin#18198 changes) and SetPlayingItemById finds nothing in it, \
             so the group has nothing playing. Jellyfin bug not ported.",
            "When a member is an API key's session, a SetNewQueue or Queue that adds items \
             is the 400 upstream's AllUsersHaveAccessToQueue throws (GetUserById of the \
             empty user id); for a SetNewQueue upstream throws after an Idle, Playing or \
             Paused group has switched to Waiting and leaves it waiting, where Ferrofin \
             leaves the group's state alone. Jellyfin bug not ported (gl-1669).",
            "Each item's run time, the ceiling sanitize_position_ticks clamps a Seek or \
             Ready position to, is read once, when the item enters the queue (one query per \
             request); upstream reads Group.RunTimeTicks from the library each time the \
             playing item changes, so an item whose run time changes while it is queued is \
             clamped to the old one here; and a run-time query that fails is logged and \
             leaves the position floored at 0 only, where upstream's lookup would throw. \
             Fix path: gl-2026.",
            "An item deleted from the library while it is queued keeps the run time it \
             had, where upstream's GetItemById returns null when it becomes the playing \
             item and the request fails (500). Jellyfin bug not ported.",
            "After a RemoveFromPlaylist with ClearPlaylist and ClearPlayingItem, upstream's \
             ClearPlayQueue keeps the cleared item's run time as Group.RunTimeTicks, so \
             once an Unpause restarts the group with nothing playing a Seek or Ready \
             position is clamped to that run time; Ferrofin clamps it to 0, as for every \
             group with nothing playing. Likewise a PreviousItem naming no item while \
             nothing plays moves the queue to its first item but reports no move, and \
             upstream keeps the run time it had where Ferrofin clamps to that item's. \
             Jellyfin bug not ported.",
        ],
    },
];

/// One contract operation whose Ferrofin implementation was compared against
/// the upstream Jellyfin C# for behavioral equivalence — see [`VERIFIED`].
#[derive(Debug)]
pub struct Verified {
    /// Lower-case HTTP method, exactly as in [`REAL_ROUTES`].
    pub method: &'static str,
    /// Contract path, exactly as in [`REAL_ROUTES`].
    pub path: &'static str,
    /// The C# file compared, relative to the upstream repository root —
    /// `"Jellyfin.Api/Controllers/UserLibraryController.cs"`.
    pub upstream_file: &'static str,
    /// The controller method in that file — `"GetItem"`.
    pub upstream_method: &'static str,
    /// The Ferrofin code path compared (handler → core), for the next reader —
    /// `"handlers/user_library.rs get_item → ferrofin-core dto_service.rs"`.
    pub ferrofin: &'static str,
    /// Date of the comparison, `YYYY-MM-DD`.
    pub date: &'static str,
    /// Accepted divergences, one sentence each. Owner-scope items (native .NET
    /// plugin loading, SSDP) and Jellyfin bugs deliberately
    /// not ported belong here; anything else is a gap to fix before the row is
    /// written. An entry with divergences still counts as verified — the text
    /// is the published statement of what is *not* done.
    pub divergences: &'static [&'static str],
    /// Keys of the [`VERIFIED_SUBSYSTEMS`] rows this operation relies on, whose
    /// divergences apply here too and are not repeated in `divergences`.
    pub refs: &'static [&'static str],
}

/// The code path `POST /Library/Series/Added` and `/Updated` share: both
/// routes are `LibraryController.PostUpdatedSeries`.
const SERIES_UPDATED_FERROFIN: &str = "handlers/library.rs post_updated_series (RequireAuth: \
     [Authorize]; Query: tvdbId, absent, empty or blank bound as None, as ConvertEmptyStringToNull \
     binds null) → with no tvdbId, LibraryManager::get_item_list (IncludeItemTypes = [Series]) \
     and every series' path, as upstream's GetItemList with DtoOptions(false) loads no provider \
     ids, so GetProviderId(Tvdb) is null for each and equals the null tvdbId; with one, \
     paths_by_provider_id (any_provider_id_equals Tvdb = tvdbId) → report_paths → ferrofin-core \
     library_monitor.rs report_webhook_change for each path (ReportFileSystemChanged(item.Path): \
     ignore patterns, .ignore files, the server's own writes, then CreateRefresher's settle \
     window) → 204";

/// The divergences `POST /Library/Series/Added` and `/Updated` share.
const SERIES_UPDATED_DIVERGENCES: &[&str] = &[
    "A tvdbId reports the series whose TVDB id equals it, the provider key and the id both \
     compared ignoring case; upstream reports none, since its DtoOptions(false) query loads no \
     provider ids and no series' GetProviderId(Tvdb) can equal it. Ferrofin's match is kept: \
     parity never removes working behaviour (owner decision 2026-11-11).",
    "Each reported series folder is scanned as its own path; upstream's CreateRefresher rebases \
     a report beside an active refresher's path onto their shared parent folder and refreshes \
     that folder too, so a call with no tvdbId that reports two or more series in one folder \
     also refreshes that folder (the library root holding them). Open: owner decision pending, \
     tracked in gl-736.",
    "A series with no path, or an empty one, is skipped; upstream passes it to \
     ReportFileSystemChanged, whose ArgumentException fails the request with a 400 once the \
     series before it have been reported. Jellyfin bug not ported.",
    "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
];

/// The gate every elevated `PluginsController` row starts with.
macro_rules! plugins_elevation {
    () => {
        "RequireAdmin, and require_admin again in the handler (the class's \
         [Authorize(Policy = RequiresElevation)]: an administrator or an API key, with no \
         remote-access or access-schedule check)"
    };
}

/// The version gate the versioned `PluginsController` rows share: the
/// `[FromRoute, Required] Version version` binding and `GetPlugin(pluginId, version)`.
macro_rules! plugins_version_gate {
    () => {
        "version_rejection ([Required]'s 400 for a blank version and VersionConverter's 400 \
         for one that is no Version: parse_dotnet_version, two to four Int32 components, an \
         absent one -1; GetPlugin(pluginId, version)'s 404 unless all four equal the plugin's \
         own, so 12.4 does not address 12.4.0.0; a WASM plugin's version that is no Version, \
         a semantic version with a prerelease or build suffix, addresses only the plugin whose \
         version is that exact string, which no Jellyfin plugin reaches, as an upstream \
         manifest's version always parses)"
    };
}

/// How a server configuration save prepares the metadata and cache folders.
const SERVER_CONFIGURATION_FOLDERS: &str = "The metadata folder, and the folder of a CachePath \
     the save changes, are prepared (created, the cache folder with its .jellyfin-cache marker \
     and CACHEDIR.TAG) before system.json is written, so one that cannot be, or a changed \
     CachePath holding another kind's .jellyfin-* marker, fails the save with a 500 and \
     nothing is saved. The cache folder already in use is prepared after the write, and when it cannot be, \
     the save answers its 204 and one warning is logged. Upstream writes system.xml first and \
     then throws in UpdateMetadataPath or UpdateCachePath, so its 500 answers a save that \
     stays (measured on 12.4 with a cache folder it may not write to), and the \
     ConfigurationUpdated subscribers never run for it. Jellyfin bug not ported.";

/// How a server configuration save handles `IsPortAuthorized` while the saved
/// ports differ from the ports served.
const SERVER_CONFIGURATION_PORT_AUTHORIZED: &str = "While the saved ports differ from the \
     ports served, IsPortAuthorized is stored false in the same write whatever the document \
     says, where upstream saves it as it is and its ConfigurationUpdated handler \
     (ApplicationHost.OnConfigurationUpdated) clears it in a second save and flags a restart. \
     This save flags none itself: the network save that changed the ports did, and a raised \
     restart flag stays raised.";

/// When a server configuration save's listeners run.
const SERVER_CONFIGURATION_LISTENERS_FIRST: &str = "The counterparts of the \
     ConfigurationUpdated subscribers run before the save answers, where upstream queues its \
     subscribers (EventHelper.QueueEventIfNotNull's Task.Run), so a restart one of them flags \
     is already pending when the 204 arrives.";

/// The restart a server configuration save flags for settings read once.
const SERVER_CONFIGURATION_RESTART_PENDING: &str = "A save that leaves \
     ParallelImageEncodingLimit other than the value the server started with, or leaves \
     CachePath empty while the cache in use is not the one the server started with, marks a \
     restart pending (HasPendingRestart), as neither applies until one; upstream flags none, \
     so the old limit and the old cache folder stay in use with nothing to say so. Jellyfin \
     bug not ported.";

/// How the elevated `PluginsController` rows' error bodies differ.
const PLUGINS_ERROR_BODIES: &str = "The 401 (no or bad token), 403 (not an administrator) \
     and 404 bodies and the 400 for a pluginId that is no Guid are Ferrofin's error shape, \
     where upstream sends an empty 401 and 403, NotFound()'s ProblemDetails and the binder's \
     ValidationProblemDetails. Fix path: gl-666.";

/// The three `[HttpGet]` `PluginsController` rows on a `HEAD`.
const PLUGINS_HEAD: &str = "HEAD is answered as GET is, where the [HttpGet]-only action \
     answers 405. Fix path: gl-1840.";

/// The plugins a `PluginsController` row cannot address that upstream lists.
const PLUGINS_UNLISTED_ENTRIES: &str = "A plugin installed or updated since the boot, or one \
     that failed to load, is a 404, where upstream addresses its own Restart, Malfunctioned or \
     NotSupported entry. Fix path: gl-729.";

/// What the two configuration rows answer for a plugin disabled before the boot.
const PLUGINS_CONFIGURATION_DISABLED_AT_BOOT: &str = "A plugin disabled before the boot \
     answers here. Upstream's LoadAssemblies never loads a plugin that is not \
     IsEnabledAndSupported, so it has no Instance and the action answers 404 until a restart \
     after enabling it; Ferrofin loads every plugin, and a WASM plugin or an extension stops \
     its own work at run time when disabled, so a toggle needs no restart. Fix path: gl-729.";

/// The one Ferrofin plugin with nothing to configure, on the configuration rows.
const PLUGINS_CONFIGURATION_FERROFIN_SETTINGS: &str = "Ferrofin Settings, Ferrofin's own \
     plugin with nothing to configure, answers {} and takes a save, where upstream answers 404 \
     for a plugin that is not IHasPluginConfiguration. Every Jellyfin plugin Ferrofin has is \
     configurable, and every WASM plugin has a configuration through the WIT's default-config \
     as a BasePlugin<T> has, so none is answered differently.";

/// Where the configuration rows keep a plugin's configuration.
const PLUGINS_CONFIGURATION_STORAGE: &str = "The configuration is stored as JSON in \
     {config}/plugins/{id}/config.json, where BasePlugin<T> keeps it as XML in \
     plugins/configurations/<ConfigurationFileName> and a first read with no file saves the \
     defaults there. Response-invisible: adoption reads that XML (gl-1149, gl-1574, gl-1935) \
     and export-jellyfin writes it (gl-1556).";

/// What the two toggle rows answer that upstream reports as Restart.
const PLUGINS_TOGGLE_AT_ONCE: &str = "A toggle takes effect at once: a WASM plugin's or \
     compiled-in extension's tasks, events, lookups and pages and its place in the library \
     options, and OpenSubtitles' subtitle provider (its searches, downloads and place in the \
     subtitle fetchers and an item's provider list), follow it at once. GET /Plugins answers \
     Restart after an enable that turned the plugin on, until the next start, since \
     jellyfin-web's plugin page shows its switch on after an enable only for Restart (gl-2069); \
     LDAP-Auth's adoption import, which enables the plugin at the boot, counts as one. A disable \
     reports Disabled, and an enable that changes nothing leaves the status as it was. \
     Upstream's ProcessAlternative sets RestartRequired after every toggle, an unchanged one \
     included, so the plugin keeps running as it was until the restart and GET /Plugins \
     reports Restart, and enabling one installed version supersedes another. Fix path: \
     gl-729.";

/// The toggle rows on an in-tree provider.
const PLUGINS_TOGGLE_IN_TREE: &str = "A toggle that changes an in-tree provider's status \
     (TMDb, OMDb, MusicBrainz, AudioDB, Studio Images) answers 204 and keeps the state across \
     restarts. Upstream sets the status in memory, then SaveManifest writes meta.json under \
     the provider's DLL path, whose DirectoryNotFoundException ExceptionMiddleware answers 404, \
     and a restart reverts it (gl-840), with RestartRequired never set, so GET /Plugins reports \
     the new status there, where an enable that turns one on reports Restart here; one that \
     leaves the status as it is answers 204 there and reports Restart, as the toggle divergence \
     above says. Jellyfin bug not ported.";

/// The two uninstall rows on a compiled-in plugin.
const PLUGINS_UNINSTALL_COMPILED_IN: &str = "A compiled-in plugin other than the in-tree \
     providers (OpenSubtitles and the extensions, Ferrofin Settings and Single Sign-On among \
     them) answers 400: its code is part of the binary, so there is nothing to delete, and \
     disabling one stops it instead (the plugin tiers, docs/EXTENSIONS.md). On Jellyfin, \
     where those with a Jellyfin counterpart are repository plugins, the request deletes \
     them.";

/// What the two uninstall rows delete that upstream keeps.
const PLUGINS_UNINSTALL_CONFIGURATION: &str = "The uninstall deletes the plugin's \
     configuration with it; upstream's DeletePlugin removes only the plugin's folder, so its \
     XML under plugins/configurations survives and an install again reads it. Fix path: \
     gl-2022.";

/// What the two uninstall rows never announce.
const PLUGINS_UNINSTALL_EVENT: &str = "No PluginUninstalled event is published, so no \
     PluginUninstalledWithName activity entry is written and no PackageUninstalled message \
     reaches the administrators' sessions. Fix path: gl-430.";

/// The plugin code upstream runs at an uninstall.
const PLUGINS_UNINSTALL_NO_HOOK: &str = "No plugin code runs at the uninstall: the WIT has no \
     OnUninstalling export, and a sandboxed WASM guest has no files of its own to clean up, \
     as the host holds everything it stored and removes it (the WASM tier, \
     docs/EXTENSIONS.md). Response-invisible.";

/// What becomes of the plugin's own writes while it still runs.
const PLUGINS_UNINSTALL_RUNNING: &str = "The plugin's guest can still be running: a file write \
     it has started is waited for and deleted, and its later ones are refused until the \
     restart. Upstream's running plugin can write its folder back after DeletePlugin. \
     Response-invisible.";

/// What the two uninstall rows list for a plugin whose file could not be deleted.
const PLUGINS_UNINSTALL_MARKED_DELETED: &str = "A plugin whose file could not be deleted \
     leaves GET /Plugins and every lookup at once, as one whose file was deleted does, and \
     uninstalling it again is a 404 unless that file is the {id}.wasm an install staged. \
     Upstream keeps its Deleted entry: GET /Plugins reports it as Restart until the restart \
     and, after a start that still cannot delete the file, as Deleted, and uninstalling it \
     again answers 204. Fix path: gl-729.";

/// The code path the two scheduled-task read rows share after their handler:
/// `ScheduledTaskHelpers.GetTaskInfo` over the task's worker.
macro_rules! scheduled_task_info {
    () => {
        "Registration::to_info (ScheduledTaskHelpers.GetTaskInfo: Name, Description and \
         Category through GetLocalizedString, in the request's CurrentUICulture, where the task \
         localizes (every core task but RefreshGuide and TmdbRefreshUpcomingEpisodes, whose \
         upstream text is literal; an extension or WASM task shows its own text); State; \
         CurrentProgress only while a run is live, as ExecuteInternal nulls it after; Id, the \
         MD5 of the C# task type (a WASM plugin task's: of Ferrofin.ScheduledTasks.<key>); \
         IsHidden, which can be true only for RefreshGuide (no tuner host) and \
         RefreshInternetChannels (no channel), as GetTaskInfo reads it only from an \
         IConfigurableScheduledTask and no other configurable task hides; Key; \
         Triggers, the saved ones else the task's defaults, saved meaning Ferrofin's trigger \
         store, else an adopted Jellyfin's {ConfigurationDirectoryPath}/ScheduledTasks/\
         {new Guid(Id)}.js read as LoadTriggerSettings reads a file Jellyfin wrote, null \
         entries dropped; LastExecutionResult, the history store's, else an adopted Jellyfin's \
         {DataPath}/ScheduledTasks/{new Guid(Id)}.js read once at registration as the \
         LastExecutionResult getter reads a file Jellyfin wrote, a missing time or status as its \
         default, an empty or malformed file skipped). The registry also holds the compiled-in \
         extensions' tasks and any WASM plugin's (the plugin tiers, docs/EXTENSIONS.md), as \
         upstream lists an installed plugin's: a disabled plugin's stay listed, their runs \
         no-ops, and FERROFIN_DISABLE_EXTENSIONS leaves the compiled-in ones out"
    };
}

/// The code path the two item image delete rows share after their binding.
macro_rules! item_image_delete_tail {
    () => {
        "require_item, GetItemById(itemId, User.GetUserId()): a missing item, or one a \
         signed-in user cannot see, is a 404, and an API key's caller is not checked) → \
         images.rs delete_image_answer (the delete on handlers.rs run_detached's task, as \
         upstream finishes it for a client that hangs up; a failure is a throw, answered as \
         ExceptionMiddleware answers it, its status with text/plain \"Error processing \
         request.\", error.rs into_exception_response) → ferrofin-providers \
         provider_manager.rs delete_image (BaseItem.DeleteImageAsync over \
         GetImageInfo(type, index): a Chapter's image is the file its chapter row names, \
         ChapterRepository.GetChapter by ChapterIndex through ferrofin-core \
         chapter_repository.rs get_chapter; any other is GetImages(type) \
         .ElementAtOrDefault(index) over item_repository.rs get_image_infos_to_serve, the \
         path expanded as ExpandVirtualPath; a missing slot, a chapter without an image or a \
         negative index is nothing to do, with no save. A local file with a path not blank \
         (except the file of a Live TV row outside the metadata directory, recorded by the \
         images row, and an album cover, recorded below) is deleted first, as \
         FileSystem.DeleteFile on Linux (settle_image_unlink, the \
         subtitle delete's port: dotnet/runtime FileSystem.Unix DeleteFile and \
         Interop.GetExceptionForIoErrno, read, not measured): a file already gone is nothing \
         to do while its folder exists, and on a read-only mount when an lstat finds \
         nothing at the path; a missing folder, or a folder in the path that is a file, is \
         DirectoryNotFoundException's 404, and any other failure the 500, each with the \
         image kept and the item not saved. Then the image goes, RemoveImage(info): \
         item_persistence_service.rs delete_item_image removes, by its id, the first row of \
         the type naming the path read, wherever it sits by then; a chapter keeps its \
         ImagePath, as upstream's RemoveImage matches nothing for it, until \
         RefreshChapterImages extracts the image again or clears the path. The item is \
         saved with ItemUpdateType.ImageUpdate)"
    };
}

/// The divergences of the two item image delete rows.
const ITEM_IMAGE_DELETE_DIVERGENCES: &[&str] = &[
    "A file in the album-covers directory is kept: earlier builds stored there one copy of an \
     album's cover that the album and every one of its tracks named, and rows a library scan \
     has not yet replaced may still name it (docs/MUSIC_ARTWORK.md); DeleteImageAsync deletes \
     any local file. No build writes there any more (gl-692, gl-1633).",
    "The 400 bodies of the route's binder ({imageType}, and the index segment) and the 404 of a \
     missing item are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
];

/// The code path the item image rows share after their handler.
macro_rules! item_image_tail {
    () => {
        "authorize_image_item (GetItemById(itemId, User.GetUserId()): a signed-in user's \
         item must be visible to them, anonymous and API-key callers are not checked) → \
         serve_item_image (BaseItem.GetImageInfo: get_chapter_image for a Chapter, else \
         select_image's GetImages(type).ElementAtOrDefault(index), so a negative index is a \
         404) → serve_image_file (GetImageInternal, GetImageResult: local_image for \
         ConvertImageToLocal; ProcessImage on every request; the two DLNA headers; Age, \
         Vary and the disposition on every answer; is_fresh's 304 for an If-None-Match \
         naming the tag or an If-Modified-Since at or after ProcessImage's date, both \
         skipped under no-cache (a Cache-Control value that is exactly no-cache, as \
         StringValues.Contains), with the type and that date's Last-Modified; then \
         PhysicalFile's own If-Modified-Since (ignored when in the future) and \
         If-Unmodified-Since against the served file, with that file's Last-Modified, and \
         none of its range processing) → \
         ferrofin-drawing processor.rs process_image (ImageProcessor.ProcessImage) → \
         image_encoder.rs encode_image and composite (SkiaEncoder.EncodeImage: the blur, \
         backgroundColor and foregroundLayer steps) → limits.rs ImageMemory → \
         scaled_jpeg.rs for a JPEG (SkiaEncoder.Decode: libjpeg-turbo, the codec inside \
         Skia; a file cut short or with corrupt data is drawn as far as it decodes, as \
         SKBitmap.Decode and the unchecked codec.GetPixels take an incomplete one). Measured on \
         12.4 with a BMP and a transparent PNG primary: no transform, quality, Range, \
         If-None-Match, If-Modified-Since (past, the file's own date and future, with and \
         without no-cache), Cache-Control spellings, If-Unmodified-Since, \
         If-Match, backgroundColor (valid and not), foregroundLayer, blur from 1 to \
         2147483647, a hex imageIndex and a malformed percentPlayed; the images match in \
         format and size, and, unresized, in pixels within rounding and the blur's box approximation \
         of Skia's Gaussian (with its Decal edges and premultiplied JPEG), not in bytes \
         (resized by another library than Skia's, and every format but JPEG decoded by one; \
         a JPEG is read by libjpeg-turbo, the codec inside Skia, and written by it with \
         SkJpegEncoder's settings)"
    };
}

/// The divergences the six item image rows share (GET and HEAD, plain, indexed
/// and positional).
const ITEM_IMAGE_DIVERGENCES: &[&str] = &[
    "percentPlayed and unplayedCount are bound but not drawn, and not passed to the \
     processor: a request naming a percentPlayed between 0 and 100 or a positive \
     unplayedCount (the values GetImageInternal keeps) and nothing else serves the stored \
     file where upstream re-encodes it with the overlay. Fix path: gl-806.",
    "foregroundLayer is read as an invariant decimal; upstream's double.TryParse reads it \
     in the server's culture (in a comma-decimal culture, 0,5 is a half).",
    "If-Modified-Since is compared with ProcessImage's date in UTC; upstream's \
     DateTime.TryParse reads the header as the server's local time, so outside UTC its \
     own check is off by the offset (PhysicalFile's, against the file, is not). Jellyfin \
     bug not ported.",
    "A remote image that cannot be downloaded is a 404; upstream's ConvertImageToLocal \
     throws, a 500. Jellyfin bug not ported.",
    "A shrunk image is drawn with Lanczos3 and no sharpening (owner decisions \
     2026-11-05 and 2026-11-23, gl-1345), where SkiaEncoder.ResizeImage shrinks with \
     bilinear sampling over mipmaps and then runs SharpenInPlace's 3x3 kernel: measured \
     against 12.4's output it keeps the same detail without the aliasing and halos, so its \
     pixels differ from upstream's. These rows never enlarge (GetNewImageSize caps the size \
     at the source); where Ferrofin does, neither side shrinking (a collage cell or \
     splashscreen tile drawn from a smaller image), it uses upstream's Mitchell.",
    "A JPEG is decoded at a reduced DCT scale when one covers twice the output on both \
     sides, the smallest of 1/8, 1/4 and 1/2 of its size that does (gl-1015), where \
     SkiaEncoder.Decode reads every image in full: the full-size bitmap is never built, and \
     the resized pixels are close to a full decode's, not equal to them.",
    "An anonymous request serves an image of an item whose stored Type names no item \
     kind (a removed plugin's item); upstream's GetItemById is null for it, a 404. A \
     signed-in request is a 404 here too. Fix path: gl-1967.",
    "The 400 bodies of the route's binder ({imageType}, and the index segment) and of a format \
     number no ImageFormat member has (upstream's exception middleware text), and the 404 of \
     a missing item, are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
];

/// The code path the six `/{kind}/{itemId}/Similar` rows share: one handler
/// serves every alias, as `LibraryController.GetSimilarItems` does.
macro_rules! similar_items_path {
    () => {
        "handlers/similar.rs similar_items, one body for the six aliases (excludeArtistIds \
         through parse_csv_uuids, fields through parse_csv_enums_lenient, limit; userId \
         through resolve_user_opt: RequestHelpers.GetUserId, then GetUserById, so an id naming \
         no account runs with no user; require_visible_item's 404 for a non-nil itemId the \
         user cannot see, GetItemById(itemId, user); resolve_similar_seed's root folder for a \
         nil one, a kind no provider serves, so an empty page; DtoOptions { Fields = fields } \
         plus ProviderIds, which GetSimilarItemsAsync adds to the options the controller then \
         projects with) → ferrofin-core similar_items_manager.rs get_similar_items (the \
         Episode and by-name-but-not-MusicArtist short-circuit, kinds.rs \
         supports_similarity; limit ?? 50; similarity_plan: GetLibraryOptions(item) through \
         owning_library, the type's TypeOptions by class name, the remote providers it ticked \
         in SimilarItemProviders and the always-enabled local scorer ordered as one list by \
         SimilarItemProviderOrder, else SimilarItemProviders, an unlisted name last \
         (GetConfiguredSimilarProviderOrder); the provider loop's limit check, ExcludeItemIds, \
         the id-and-presentation-key claim and CalculateScore, and the loop's catch \
         (push_local_results warns with the provider name and item id when the local scorer \
         fails, and the remote providers still run); local_filter per kind: \
         MovieSimilarItemsProvider for Movie and Trailer, SeriesSimilarItemsProvider, \
         MusicAlbum-, MusicArtist- and AudioSimilarItemsProvider (AudioBook through Audio) \
         and LiveTvProgramSimilarItemsProvider by IsMovie and IsSeries; local_similar's score \
         pass, similar_items_repository.rs weighted_similar_items (genre 10, tag and studio 5, \
         director 50, actor and guest star 15, the seed's people distinct; no version of a \
         primary in its own library, ComputeBatchScoresAsync's hiddenVersionIds), its one \
         filter query, score_filter_query (Movie, plus Trailer and LiveTvProgram under \
         EnableExternalContentInSuggestions; IsMovie; IsPlayed = false; the user's access; \
         TranslateQuery without ApplyGroupingFilter, so never grouped by presentation key), \
         and phase 3, best_scoring_per_key (by score, the primary first on a tie, then \
         DistinctBy the raw PresentationUniqueKey, every keyless row one key); \
         flat_similar for the other kinds (the seed's Genres and Tags, both required when both \
         are set, Random order, ExcludeArtistIds for the music kinds, and for a movie-like \
         programme EnableGroupByMetadataKey, so item_repository.rs grouped_by_metadata_key \
         reads 4 more); remote_results (the \
         reference cache at {cache}/{provider}-similar-{type}/{id:N}.json, batches of 20, the \
         500-reference cap, the cache write) and resolve_remote_references (the best \
         reference per provider id, one user-scoped query of the seed's kind, the highest \
         score per presentation key); the stable score sort, then Take; no \
         FilterByLibraryAccessAsync pass, as every query is already user-scoped) → \
         ferrofin-providers similarity.rs (TmdbMovieSimilarProvider, \
         TmdbSeriesSimilarProvider, ListenBrainzSimilarArtistProvider) → dto_service.rs \
         get_base_item_dtos with its IsVisible pass for a user; QueryResult(0, the item count \
         before that pass, the DTOs)"
    };
}

/// What `GET /Trailers` does unlike upstream, beyond the subsystems its row
/// refs. Every entry but the first two is `GetItems`' own, so a `GET /Items`
/// row would carry them too.
const TRAILERS_DIVERGENCES: &[&str] = &[
    "Upstream answers 500 to every request: GetTrailers calls an ItemsController the service \
     container built, which has no HttpContext, so GetItems' User.GetIsApiKey() throws a \
     NullReferenceException (seen on 12.4). Jellyfin bug not ported: Ferrofin answers what that \
     GetItems call is written to, through GET /Items' own binding, so an indexNumber (a member \
     GetTrailers does not take) still binds and one that is no number answers 400.",
    "studios, artists and albums split on pipes, as GetItems binds them and as the published \
     OpenAPI documents them for this route; GetTrailers' own binder splits them on commas. \
     Jellyfin bug not ported.",
    "maxOfficialRating can lower a rating-limited user's ceiling but never raise it: the \
     stricter of the request's and the user's applies, where upstream's replaces the user's and \
     an unrecognized rating clears it. Jellyfin bug not ported (gl-809).",
    "An albums name no album has matches nothing, where upstream drops it, so a list of only \
     unknown names filters nothing there. Jellyfin bug not ported.",
    SEARCH_PROVIDER_ORIGINAL_TITLE_DIVERGENCE,
    SEARCH_TERM_ORIGINAL_TITLE_DIVERGENCE,
    "A search asks the search providers with the types and parent the user-view builder and \
     the playlists re-root have already rewritten; upstream asks with the request's, after its \
     BoxSet/Playlist redirect and collection-type defaults only, so a search under a UserView \
     or a playlists folder can be scoped differently. Fix path: gl-2238.",
    "An API key without a userId runs at the user root, so a non-recursive request lists every \
     trailer where upstream's parent is the root folder, whose direct children hold none; a \
     parentId naming an item that is not a folder stays the parent, where upstream answers at \
     the user root; and contradictory filters answer 400 before the parent's visibility is \
     checked. Fix path: gl-1851.",
    "With no user (an API key naming none), a movies or TV view's latest, resume, favourites, \
     movies, shows, collections or genre sub-view lists its items; upstream's builder calls \
     query.SetUser(null), which throws, and answers 500 (seen on 12.4). Jellyfin bug not \
     ported, as for the movies, shows and books views before. Its Next Up sub-view answers \
     400, as upstream's does (measured on 12.4).",
    "A TV view's Next Up sub-view under a grouped TV view takes its queue from every library \
     the user grouped into the view, an untyped one included, where GetTvNextUp's \
     GetMediaFolders takes only the grouped tvshows libraries; and its DTO's ChildCount is 0, \
     where upstream counts the queue. Fix path: gl-1995.",
];

/// The divergences the six `/{kind}/{itemId}/Similar` rows share.
const SIMILAR_ITEMS_DIVERGENCES: &[&str] = &[
    SIMILAR_SCORE_WINDOW_DIVERGENCE,
    "A reference-cache entry that exists but cannot be read (a directory at its path, an \
     entry or cache directory the server may not read) warns once with its path and is \
     fetched again from the provider. Upstream reads a directory, or an entry under a \
     directory it may not search, as a silent miss, and an unreadable entry file throws an \
     UnauthorizedAccessException, not an IOException, so the provider's catch warns and its \
     results drop out of the response. Jellyfin bug not ported: a silent miss hides a disk \
     problem while every request pays a provider call.",
    "A library adopted from Jellyfin 10.11, or saved before similarity providers were \
     configurable, keeps the empty SimilarItemProviders that Jellyfin 12's \
     EnableLocalSimilarityProviders routine fills with Local Genre/Tag, so a client that then \
     ticks a remote provider without writing SimilarItemProviderOrder ranks the local scorer \
     after it, where upstream ranks it first (jellyfin-web writes the order, which both \
     servers then follow). Fix path: gl-1670.",
    "A movie or trailer seed's page is refilled past the rows the id-and-key claim drops \
     (another version of the seed: a copy in another library, or an alternate seed's \
     primary; a key differing only in case), from the score pass's oversample; upstream's \
     movie provider hands over its limit rows, so the claim's drops leave those places \
     short, or to the next provider when one is ranked after it. Jellyfin bug not ported.",
    "A request with no user (an API key naming none, or an administrator naming a userId \
     with no account) scores a movie or trailer seed locally without the played filter; \
     upstream's movie provider throws on IsPlayed without a user (BuildIsPlayedFilter \
     dereferences it), which the manager logs as a provider failure, so it answers the \
     remote providers' matches alone. Jellyfin bug not ported.",
    "A limit above 715827882 overflows upstream's limit * 3 to a negative Take, so its movie \
     provider answers nothing; the oversample saturates here. Jellyfin bug not ported.",
    "A malformed id in excludeArtistIds is a 400; upstream's \
     CommaDelimitedCollectionModelBinder drops it. Fix path: gl-884.",
    "The 403 (another user's id without the administrator role) and 404 (an item the user cannot \
     see) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
];

/// How a movie or trailer seed's score pass differs from upstream's, for the
/// similar-items rows and the recommendations row (whose baselines all take it).
const SIMILAR_SCORE_WINDOW_DIVERGENCE: &str = "A movie or trailer seed's score pass (every \
     recommendation baseline's too) keeps its top limit * 3 among the result kinds without \
     the excluded ids, cuts a tie at that boundary by Id (the owner's tie rule, gl-710), and \
     matches genres, tags and studios by stored value; upstream's keeps the top limit * 3 of \
     every item it scored (an episode or series sharing an actor included) before it filters \
     kinds and excluded ids, cuts a tie in the order the scores were added, and matches clean \
     values, so its page can hold fewer or other movies. Fix path: gl-1786.";

/// The code path the four legacy `HlsSegmentController` rows share after their
/// handler, from the resolver to the response.
macro_rules! legacy_hls_tail {
    () => {
        "ferrofin-mediaencoding manager.rs request_progress_for_file on the job's file, the \
         playlist file found on the video segment and the served file otherwise \
         (GetFileResult's OnTranscodeBeginRequest(playlistPath), before the file is opened) \
         → the file's existence on the blocking pool (PhysicalFile's FileNotFoundException, \
         a 404, whose dropped observer still restamps the job as OnTranscodeEndRequest's \
         PingTimer does) → served_file_response (GetStaticFileResult, a PhysicalFile with \
         EnableRangeProcessing: serve_static_file's Range, with the type \
         MimeTypes.GetMimeType(file) through mime_for_extension) with the response body \
         holding the observer, so the end of the download, or a client hanging up, releases \
         it (Response.OnCompleted's OnTranscodeEndRequest)"
    };
}

/// What the `static-file-ranges` row leaves to gl-1823, for the item file rows
/// served by `serve_physical_file`.
const STATIC_FILE_CONDITIONAL_DIVERGENCE: &str = "Conditional requests are answered as \
     tower-http's ServeFile answers them: an ETag on every answer, If-Match and If-None-Match \
     honoured, an If-Modified-Since or If-Unmodified-Since after now counted, and a 416 with no \
     Content-Type; upstream's PhysicalFile sends no ETag, evaluates neither tag header nor a \
     future date, and types its 416. Fix path: gl-1823.";

/// How the four legacy `HlsSegmentController` rows' error bodies differ.
const LEGACY_HLS_BODIES: &str = "The 404 bodies are Ferrofin's error shape, where upstream \
     sends its exception middleware's text/plain \"Error processing request.\" for a missing \
     file and, on the video segment, the JSON string \"Hls segment not found.\". Fix path: \
     gl-666.";

/// The keep-alive the legacy audio segment rows take where upstream takes none.
const LEGACY_HLS_AUDIO_KEEP_ALIVE: &str = "The job whose playlist's file stem prefixes the \
     segment's is kept active for the download, which upstream's action never does. A \
     deliberate, response-invisible superset: it only stops the idle reaper from killing a \
     transcode a client is reading.";

/// The divergences of the two `RemoteImageController` read rows: which remote
/// image providers are offered, unlike upstream, then the row's own `$own`.
macro_rules! remote_image_provider_divergences {
    ($($own:expr),* $(,)?) => {
        &[
            "TheTVDB (series, seasons and episodes) and fanart.tv (movies, box sets, music \
             videos, series, seasons, artists and albums) are listed and asked too: Ferrofin \
             compiles its remote providers in (CLAUDE.md, Current scope), where stock v12.4 \
             lists them only with jellyfin-plugin-tvdb and jellyfin-plugin-fanart installed.",
            "TheTVDB's movie and person image providers (TvdbMovieImageProvider, \
             TvdbPersonImageProvider) are not ported, so a movie or a person lists no TheTVDB \
             where the plugin offers its artwork. Fix paths: gl-1405 (movies), gl-1124 \
             (people).",
            "fanart.tv's provider is named FanArt (in the provider list and each candidate's \
             ProviderName), where every provider of the Fanart plugin is named Fanart. Fix path: \
             gl-1990.",
            "A season's fanart.tv and TheMovieDb providers, which tie on IHasOrder (1), are \
             listed and asked TheMovieDb first when no image order is saved; Jellyfin registers \
             plugin assemblies first, so with the Fanart plugin it lists Fanart first (seen on \
             12.4 with Fanart 15). Fix path: gl-2001.",
            "A WASM plugin's remote-images candidates are neither listed nor asked (they serve \
             the refresh's automatic pick only), where upstream lists and asks every installed \
             plugin's IRemoteImageProvider. Fix path: gl-1992.",
            "A nil itemId is a 404; upstream's GetItemById(Guid.Empty) throws, a 400. Fix path: \
             gl-1695.",
            "The 401 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
            $($own),*
        ]
    };
}

/// The divergences of `GET /Items/{itemId}/RemoteImages/Providers`.
const REMOTE_IMAGE_PROVIDERS_DIVERGENCES: &[&str] = remote_image_provider_divergences!();

/// What `GET /Items/{itemId}/RemoteImages` does unlike upstream: which
/// providers are offered, then the providers' candidates.
const REMOTE_IMAGES_DIVERGENCES: &[&str] = remote_image_provider_divergences!(
    "TheMovieDb's image providers read a Tmdb id with a sign or surrounding whitespace, one of \
     0 or less and one past the 32-bit range as an id; v12.4's TryParseTmdbId takes digits \
     only, within an int and above 0. Anything else is no id there, so a movie goes on to its \
     Imdb id and the other providers offer nothing. A padded Imdb id is trimmed before \
     TMDb's /find, where v12.4 sends it as typed. Fix path: gl-1774.",
    "TheMovieDb's candidates still pass through 10.11's AdjustImageLanguage after \
     GetImageLanguage, so under a preferred language that is neither two letters nor two \
     parts (fil, zh-Hans-CN, set through the API) an image whose code is the tag's first two \
     letters is labelled with the tag and ranked first; v12.4 has no such step. Fix path: \
     gl-1716.",
    "Under es-419 a Spanish TheMovieDb image of any country but Spain, and under de-CH, \
     fr-CH or it-CH one in that language of any other country, is labelled with the preferred \
     language, so it is listed first, and a refresh or a scan takes it (IsRequestedRegion of \
     jellyfin/jellyfin#18072, merged after v12.4 and in no release yet); v12.4 labels each \
     with its own country (es-MX, es-AR, de-DE), leaves it out unless includeAllLanguages is \
     set, and takes the English one.",
    "TheTVDB's lookups differ from plugin v24 where a request fails or TheTVDB's data is \
     unusual: a series' artwork comes from /series/{id}/extended rather than \
     /series/{id}/artworks; a season whose request fails (by its own Tvdb id or not), or a \
     display-order season the series does not list, falls back to the aired one where the \
     plugin answers none; a season's type is matched ignoring case; an episode row must match \
     its numbers; and an artwork language TheTVDB's /languages does not list is kept. Fix \
     path: gl-2003.",
    "TheTVDB's image URLs are not validated as the plugin's are: one that is not an absolute \
     http(s) URL naming a file (such as TheTVDB's image base URL, answered for a record \
     without an image) is offered, and a thumbnail URL like it passed on, where the plugin \
     drops the image and nulls the thumbnail (b2996a3). Fix path: gl-2003.",
    "TheTVDB's series artwork carries its score as CommunityRating and keeps a missing width \
     or height unknown, so it is ordered by score within each language, where the plugin \
     sets no rating and 0 (owner decision 2026-11-19, gl-1873).",
    "fanart.tv's season artwork is read from the series' fanart.tv document by the series' \
     TVDb id; the plugin's SeasonProvider looks the season's own Tmdb or Tvdb id up, which \
     names no fanart.tv show, so it offers nothing (seen on 12.4 with Fanart 15). Jellyfin \
     bug not ported.",
    "fanart.tv's documents are fetched on every request, where the Fanart plugin keeps each \
     on disk for 2 days, so new artwork there is offered sooner. Fix path: gl-1987.",
    "TheAudioDB's answer is kept only when it is a success that parses as an artist or album \
     answer, and a kept file that does not parse is asked for again; \
     AudioDbArtistProvider.DownloadArtistInfo keeps any success and \
     AudioDbAlbumProvider.DownloadInfo any status, and either then fails on that file for 2 \
     days. Jellyfin bug not ported.",
    "TheAudioDB's answer to an id that is not only ASCII letters, digits and hyphens is not \
     kept, so a stored id never names a path outside the cache directory; upstream puts any \
     id in the path. Jellyfin bug not ported.",
);

/// How a SyncPlay route's `[Authorize(Policy = …)]` is enforced, for the
/// requirement named.
macro_rules! sync_play_auth {
    (@default $requirement:literal) => {
        concat!(
            "SyncPlayAuth<",
            $requirement,
            ">, before any body binds: RequireAuth for DefaultAuthorizationHandler, which \
             handles the DefaultAuthorizationRequirement SyncPlayAccessRequirement derives \
             from (remote access, which only an API key skips; the parental schedule, which \
             an administrator skips too), so an administrator or an API key satisfies the \
             requirement without SyncPlayAccessHandler's own check; then \
             SyncPlayAccessHandler's "
        )
    };
    ("HasAccess") => {
        concat!(sync_play_auth!(@default "HasAccess"), "HasAccess, the controller's")
    };
    ($requirement:literal) => {
        concat!(
            sync_play_auth!(@default $requirement),
            $requirement,
            ", which implies the controller's HasAccess"
        )
    };
}

/// The code path the SyncPlay playback requests share after their handler, with
/// the request's own arm of the group state machine.
macro_rules! sync_play_request_path {
    ($handler:literal, $arm:literal) => {
        concat!(
            "handlers/sync_play.rs ",
            $handler,
            " (",
            sync_play_auth!("IsInGroup"),
            ") → dispatch (sync_play_session for \
             RequestHelpers.GetSession) → ferrofin-core sync_play_manager.rs handle_request \
             (SyncPlayManager.HandleRequest: NotInGroup to a session in no group) → \
             Group::handle → ",
            $arm
        )
    };
}

/// The 401 and 403 every SyncPlay row shares.
const SYNC_PLAY_AUTH_BODIES: &str = "The 401 (no or bad token) and 403 (a SyncPlay policy \
     refuses the caller; upstream's ForbidResult is empty) bodies are Ferrofin's error shape. \
     Fix path: gl-666.";

/// The 400 of a SyncPlay operation whose `[FromBody, Required]` body does not bind.
const SYNC_PLAY_BODY_BINDING: &str = "The error text of the 400 for a body that does not \
     bind is Ferrofin's, not upstream's. Fix path: gl-666.";

/// The 400 `GetUserById` throws for an API key's session in `JoinGroup`,
/// `ListGroups` and `GetGroup`.
const SYNC_PLAY_NO_USER_BODY: &str = "The 400 for an API key's session (upstream's \
     GetUserById throws for its empty user id) carries Ferrofin's error body, not \
     ExceptionMiddleware's text/plain \"Error processing request.\". Fix path: gl-666.";

/// The 400s of the two SyncPlay requests that add items to the queue.
const SYNC_PLAY_QUEUE_BODIES: &str = "The error text of the 400 for a body that does not \
     bind, and the body of the 400 for a member that is an API key's session (upstream's \
     GetUserById throws for its empty user id; ExceptionMiddleware's text/plain \"Error \
     processing request.\"), are Ferrofin's. Fix path: gl-666.";

/// The divergences of the SyncPlay playback requests that carry a body.
const SYNC_PLAY_BODY_DIVERGENCES: &[&str] = &[SYNC_PLAY_AUTH_BODIES, SYNC_PLAY_BODY_BINDING];

/// The error bodies of the two `/UserItems/{itemId}/UserData` rows' shared checks.
const USER_ITEM_DATA_ERROR_BODIES: &str = "The 400 (no effective user, an API key naming no \
     userId, or a nil itemId: GetUserById and GetItemById throw ArgumentException, upstream's \
     text/plain), 403 (another user's userId without the administrator role, \
     RequestHelpers.GetUserId's SecurityException; or AssertCanUpdateUser refusing, upstream's \
     JSON string) and 404 (user or item; upstream's NotFound() ProblemDetails) bodies are \
     Ferrofin's error shape, not upstream's. Fix path: gl-666.";

/// The error bodies of the two `/UserPlayedItems/{itemId}` rows.
const USER_PLAYED_ITEMS_ERROR_BODIES: &str = "The 400 (no effective user, an API key naming \
     no userId, or a nil itemId; upstream's text/plain), 403 (another user's userId without the \
     administrator role, RequestHelpers.GetUserId's SecurityException) and 404 (user, item, or \
     an additional user that no longer exists; upstream's NotFound() ProblemDetails) bodies are \
     Ferrofin's error shape, not upstream's. Fix path: gl-666.";

/// The code path both item delete rows share after their handler.
macro_rules! item_delete_tail {
    () => {
        "delete_one (a 400 for a nil id, as GetItemById(Guid.Empty) throws; \
         get_item_by_id_for_user, GetItemById<BaseItem>(id, user): a missing or hidden item is \
         a 404; require_can_delete, CanDelete(user) through dto_service.rs can_delete → \
         item_deletion.rs can_delete (BaseItem.CanDelete() with its overrides, \
         IsAuthorizedToDelete with BoxSet's, Playlist.CanDelete(User)), a 401 \"Unauthorized \
         access\", not asked of an API key) → ferrofin-core library_manager.rs delete_item with \
         DeleteFileLocation = true, and allow_item_by_name for an API key (LibraryManager.\
         DeleteItem: under the item's refresh and metadata locks; the kinds::can_delete \
         backstop, which a by-name item passes only with allow_item_by_name, as upstream asks \
         an API key nothing; promote_alternate_version for a primary video's versions and \
         detach_alternate_version for a version, the promoted version and those under it, or \
         the deleted version's primary, stamped (DateLastSaved) and announced (ItemUpdated); \
         delete_row: the metadata folders \
         (GetMetadataPaths, failures logged), then delete_item_files over item_deletion.rs \
         delete_paths (GetDeletePaths with Video's and Episode's overrides; recording_beside \
         spares LiveTvManager::paths_being_recorded) and \
         delete_item_paths (DeleteItemPath: a missing path skipped, the first path's failure a \
         500 with every row kept), the extracted data (DeleteExternalItemFiles), the rows with \
         everything under the item, then ItemRemoved through library_changed_notifier.rs \
         record_removed_subtree); LiveTvManager::forget_recordings for the deleted path, the \
         recording being the item upstream"
    };
}

/// What the saves of the videos a delete regroups leave out.
const ITEM_DELETE_VERSION_SAVE_DIVERGENCE: &str = "Deleting a version only stamps and announces \
     its primary, and deleting a primary only the promoted version and those under it; upstream \
     saves them with UpdateToRepositoryAsync(MetadataEdit), which also runs the metadata savers \
     and measures every local image again. As POST /Videos/MergeVersions saves its videos (owner \
     decision 2026-12-23 for the merge and split).";

/// The divergences both item delete rows share.
const ITEM_DELETE_PROTECTED_DIVERGENCE: &str = "An item whose path is a library location, a \
     folder above one, or the server's collections or playlists folder is never deleted: a 401 \
     for every caller, an administrator and an API key included, and CanDelete false in its \
     DTO; upstream's Folder.CanDelete() is !IsRoot && IsFileProtocol, so the delete removes \
     that whole library, or every collection or playlist, from disk. Jellyfin bug not ported \
     (docs/UPGRADING.md).";
/// A protected folder named by the delete's paths is refused as the item's own would be.
const ITEM_DELETE_PROTECTED_TARGET_DIVERGENCE: &str = "A delete whose paths would take a \
     protected folder (a video at a library's root not counted as in a mixed folder names its \
     containing folder, the library) is refused the same way, a 401 before anything is \
     deleted, though its DTO's CanDelete, which reads the item's own path, says true; upstream \
     deletes the folder. Jellyfin bug not ported (docs/UPGRADING.md).";
/// Files are deleted only in a library this version has scanned in full.
const ITEM_DELETE_UNSCANNED_DIVERGENCE: &str = "A delete of an item with a file path in a \
     library this version has not finished a full scan of (an adopted Jellyfin database until \
     its first full scan, or rows an older Ferrofin stored) answers 409 and deletes nothing, an \
     API key's included; box sets, playlists and items outside every library are not held back. \
     Upstream has no such state and deletes. A safeguard kept so a row an older Ferrofin stored \
     (1.3.x's album at a music library's root) cannot take the library's folder with it \
     (docs/UPGRADING.md).";
/// A recording in progress is not deleted with the video beside it.
const ITEM_DELETE_RECORDING_DIVERGENCE: &str = "While Live TV records in or below the folder of a \
     video not counted as in a mixed folder, deleting that video (Keep up to's delete included) takes \
     its own file and the sidecars named after it; its other files stay. Upstream removes the \
     whole folder, the recording in progress with it. Accepted divergence (owner decision \
     2026-12-23, gl-1693). Deleting a series or a season still takes everything in it, as \
     upstream.";
/// The kind backstop for structural items, which only an API key reaches.
const ITEM_DELETE_API_KEY_ROOTS_DIVERGENCE: &str = "An API key's delete of the user root, the \
     aggregate root, a library's collection folder, a view or the playlists folder answers 401 \
     (kinds::can_delete); upstream asks an API key nothing and deletes it with its rows and its \
     folder, root/default holding every library's configuration for the user root. Jellyfin \
     bug not ported.";
/// An API key's by-name delete never takes its kind's shared folder.
const ITEM_DELETE_BY_NAME_FOLDER_DIVERGENCE: &str = "An API key's delete of a by-name item \
     stored at its kind's folder or above it (a name that leaves no folder name of its own, \
     such as \"...\", is stored at {metadata}/Genre) answers 401 (is_by_name_folder_root); \
     upstream deletes that folder, and with it every other item's of the kind (measured on \
     12.4). Jellyfin bug not ported.";

/// The code path the seven InstantMix rows share after their handler binds the seed id.
macro_rules! instant_mix_tail {
    () => {
        "instant_mix_from_item (resolve_user_opt: RequestHelpers.GetUserId's 403 for another \
         user's userId without the administrator role, then GetUserById, so an id naming no \
         account runs with no user; user_library.rs reject_nil_item_id, GetItemById's 400 for \
         Guid.Empty, after the user as upstream; get_item_by_id_for_user's 404 for a missing \
         seed or one the user cannot see, GetItemById<T>(itemId, user) and ItemIsVisible) → \
         InstantMixQuery::dto_options (by_name.rs additional_dto_options: new DtoOptions \
         { Fields = fields } and AddAdditionalDtoOptions, so no fields= is an empty field list; \
         fields and enableImageTypes through parse_csv_enums_lenient, a token that does not \
         convert dropped as CommaDelimitedCollectionModelBinder drops it) → ferrofin-core \
         music_manager.rs get_instant_mix_from_item (GetInstantMixFromItem's is chain on the \
         stored type: a MusicGenre filters on its own id; a Playlist, MusicAlbum or MusicArtist \
         on its own Genres; an Audio or AudioBook on its own Genres with the seed first and \
         removed from the tail, GetInstantMixFromSong; any other folder on the distinct names \
         of its Audio descendants' Genres and its own, GetInstantMixFromFolder, the descendants \
         through descendant_of_id (DescendantQueryHelper's AncestorIds closure and LinkedChildren, \
         iterated, so each level's linked children and their own descendants count, as \
         GetRecursiveChildren's AddChildren adds GetLinkedChildren(user) at every level; for a \
         user the songs kept to the user's libraries and rating and tag rules, BoxSet's and \
         Playlist's FilterLinkedChildrenPerUser and IsVisible, and the walk itself first kept to \
         the folders the user can see, AddChildrenFromCollection's visibleChildren: \
         item_visibility.rs descendant_roots takes each level's newly found folders through \
         reached_ids, a linked folder by IsVisible(user) with Playlist's owner, shares or open \
         access and a box set's rating, tag and library rules, and first, when only box sets \
         and playlists link it (discover_linked_roots reads each link's parent kind, so one \
         other link reaches it unfiltered), by their GetLinkedChildren(user) \
         (FilterLinkedChildrenPerUser, Context::linked_allowed as folder_children applies it: \
         an item by name passes; for a file path the owner's top folder or one of its \
         libraries must be a root child UserRootFolder.GetChildren(user, true) lists, the \
         libraries and the playlists folder that pass IsVisible(user), as \
         GetCollectionFoldersInternal matches every root child; else the owner's \
         IsVisibleStandalone), a link owner found in a root's physical tree by \
         IsVisible(user) and Context::reached, every folder above it up to the nearest root \
         passing IsVisible(user) too (a library's physical folder, which a \
         CollectionFolder's children skip, ends the walk) and no music album among them, that \
         root included (MusicAlbum.GetEligibleChildrenForRecursiveChildren returns Tracks, which \
         AddChildrenToList collects following no link below the album, so a playlist file in an \
         album is never walked), one batch of reads per level, so a \
         hidden one adds neither its members nor what it links, and a dropped one is found \
         again through a root a later level adds. Then walked keeps the songs whose parent \
         passes Context::reached (the folders below a music album above it go untested, as the \
         album's Tracks take its songs) or that a root links, read only for a user whose rating, \
         unrated or tag rules can hide a folder (parental_can_reject; IsVisible's library, \
         channel, playlist and box set rules apply to no row that holds a song physically), \
         one hierarchy read for the songs' parents and one LinkedChildren read when a song is \
         dropped); anything else an empty list. music_genre_ids: DistinctNames, each name's \
         MusicGenre by CleanName, \
         else by_name_store.rs ensure making the metadata directory and then the row, as \
         GetMusicGenre's CreateItemByName does; a create that fails stores no row and leaves the \
         name out with a warning, GetInstantMixFromGenres' catch. mix_from_genre_ids: Audio, \
         GenreIds through \
         push_referenced_item (WhereReferencedItem; no genre predicate for an empty list, as \
         upstream), Limit 200, Random, and for a user scope_to_user_libraries with the user's \
         rating and tag rules, GetItemList's AddUserToQuery) → build_result (GetResult: \
         TotalRecordCount the mix's count, a limit below it keeping the first limit items and a \
         negative one none, Take, StartIndex 0; dto_service.rs get_base_item_dtos)"
    };
}

/// How the two obsolete `?id=` InstantMix rows bind their seed.
macro_rules! instant_mix_id_binding {
    () => {
        "RequireAuth, the class's [Authorize]; Query<InstantMixIdQuery> before \
         Query<InstantMixQuery>: id is [FromQuery, Required] Guid in the generated required and \
         non_nullable tables, so a missing id is \"The id field is required.\", a blank one \
         \"The value '' is invalid.\" and a malformed one the binder's 400, before the user is \
         read; GetItemById<BaseItem>, so any item kind seeds it"
    };
}

/// InstantMix from a folder with no user.
const INSTANT_MIX_FOLDER_WITHOUT_USER: &str = "A folder seed other than a playlist, album or \
     artist (a series, season, box set, library or plain folder) with no user (an API key \
     naming no userId, or an administrator naming a userId with no account) answers a mix from \
     its songs' genres; upstream's Folder.GetRecursiveChildren throws ArgumentNullException for \
     the null user, a 400 (measured on 12.4 for a series, a season and a library). Jellyfin bug \
     not ported.";
/// The error bodies of the InstantMix rows.
const INSTANT_MIX_ERROR_BODIES: &str = "The 400 for a nil seed id (upstream's \
     ExceptionMiddleware text/plain \"Error processing request.\") or, on the {itemId} routes, a \
     route id that does not bind (the binder's ValidationProblemDetails), the 403 for another \
     user's userId without the administrator role (ExceptionMiddleware's text/plain) and the 404 \
     for a seed that is missing, hidden from the user or, on /Playlists, not a playlist \
     (NotFound()'s ProblemDetails) carry Ferrofin's error shape. Fix path: gl-666.";

/// The divergences of the six InstantMix rows whose seed may be any item.
const INSTANT_MIX_DIVERGENCES: &[&str] =
    &[INSTANT_MIX_FOLDER_WITHOUT_USER, INSTANT_MIX_ERROR_BODIES];

/// The code path the two item image upload rows share after their binding.
macro_rules! item_image_upload_tail {
    () => {
        "reject_nil_item_id (GetItemById(Guid.Empty) throws ArgumentException, a 400), \
         require_item (GetItemById(itemId, User.GetUserId()): a missing item, or one a \
         signed-in user cannot see, is a 404, and an API key's caller is not checked) → \
         save_item_image (TryGetImageExtensionFromContentType through \
         handlers/image_upload.rs try_get_image_extension_from_content_type and ferrofin-model \
         mime_types.rs to_extension, a type that is not an image ToExtension knows the 400 \
         \"Incorrect ContentType.\"; GetFromBase64Stream through decode_base64; SaveImage's \
         imageIndex null; the save on handlers.rs run_detached's task, as upstream's \
         CancellationToken.None finishes it for a client that hangs up, and a failure a throw, \
         answered as ExceptionMiddleware answers it, its status with text/plain \"Error \
         processing request.\", error.rs into_exception_response) → ferrofin-providers \
         provider_manager.rs save_image (ImageSaver.SaveImage: a Chapter refused before \
         anything is written, GetImages(Chapter)'s ArgumentException, a 400; a Backdrop \
         appended at GetImages(type).Count(), any other type in slot 0; write_image_file and \
         the image saver for GetSavePaths and SaveImageToLocation, set_item_image or set_item_image_at_index for SetImagePath, \
         remove_replaced_internal_file for \"Delete the current path\") → \
         update_to_repository(ImageUpdate), the action's UpdateToRepositoryAsync (the savers, \
         ItemUpdated, UpdateImagesAsync forced, the local versions) → 204"
    };
}

/// The divergences of the two item image upload rows.
const ITEM_IMAGE_UPLOAD_DIVERGENCES: &[&str] = &[
    "The body is read whole as UTF-8 text before the route's values bind and the item and the \
     Content-Type are checked, so a body that is not UTF-8 is the extractor's 400 whatever those \
     say; upstream binds, finds the item and checks the type first, and fails such a body with a \
     500 while decoding. Jellyfin bug not ported.",
    "The body is decoded in full before anything is written, so a body the decoder rejects is a \
     400 that changes nothing. Upstream decodes while SaveImageToLocation copies it into the save \
     path (FileMode.Create), so invalid base64 fails mid-copy with a 500 (FormatException) and \
     leaves that file truncated, the item's current image when it is saved under the same name. \
     FromBase64Transform also silently drops a trailing partial group (fewer than four \
     characters): an unpadded or short padded final group (`aGk`, `aG=`) loses its last bytes, \
     and a third `=` or a partial group after the padding is ignored. Ferrofin decodes the final \
     group in full and refuses the other two with a 400. Jellyfin bugs not ported.",
    "A body past Kestrel's 30,000,000-byte default (MAX_UPLOAD_BODY_BYTES, the same cap) is a \
     413, whatever the item; upstream's ExceptionMiddleware maps no BadHttpRequestException, so \
     Kestrel's \"request body too large\" reaches the client as a plain-text 500, once the item \
     and the type have passed. Jellyfin bug not ported.",
    "The media type is trimmed before the save, so a Content-Type with white space before its \
     parameters (`image/png ; charset=utf-8`) saves a PNG; upstream hands SaveImage \
     Request.ContentType split at ';' and not trimmed, which ToExtension does not know, a 400 \
     (\"Unable to determine image file extension from mime type image/png \", measured on 12.4; \
     `image/png;` saves on both). Jellyfin bug not ported.",
    "The 400 (the route's binder, a nil item id, a Content-Type that is not an image type, a \
     body that is not base64 or not UTF-8) and 404 bodies are Ferrofin's error shape, not \
     upstream's. Fix path: gl-666.",
];

/// The error bodies of the item routes whose only handler-produced statuses are a nil or
/// malformed item id's 400 and a missing item's 404.
const ITEM_ID_ERROR_BODIES: &str = "The 400 (a nil or malformed item id) and 404 bodies are \
     Ferrofin's error shape, not upstream's. Fix path: gl-666.";

/// The divergences of an item's external id list, which `GET
/// /Items/{itemId}/ExternalIdInfos` answers and `GET /Items/{itemId}/MetadataEditor`
/// carries, then the row's own.
macro_rules! external_id_info_divergences {
    ($($own:expr),* $(,)?) => {
        &[
            "A Live TV programme that is a movie lists no external ids; ImdbExternalId and \
             TmdbMovieExternalId support a LiveTvProgram whose IsMovie is set. Fix path: \
             gl-1737.",
            "A series also lists TheTVDB Numerical (key Tvdb, type Series): Ferrofin compiles \
             TheTVDB in, where stock v12.4 lists a TheTVDB id only with jellyfin-plugin-tvdb \
             installed. The plugin's id fields for other kinds are not offered, since nothing \
             here reads them (external_ids.rs).",
            $($own),*
        ]
    };
}

/// **The API-parity record.** One row per contract operation whose Ferrofin
/// implementation has been compared against the upstream Jellyfin C#
/// ([`UPSTREAM_TAG`], or the earlier tag [`VERIFIED_AGAINST_EARLIER_PIN`]
/// names for that row) for behavioral equivalence: parameters honored and their
/// defaults, filters, sort, paging, DTO field set and nullability, status
/// codes, side effects, auth rules.
///
/// Rules, in full:
/// - a row exists ⇔ the operation is deep-verified; the only other state is
///   being listed in [`VERIFIED_AGAINST_EARLIER_PIN`] (verified against an
///   earlier pin, owed a re-check), and there is no other published count
///   (runtime probes are supporting evidence only);
/// - rows are only ever added or amended — removing one is a visible deletion
///   in review, and a benchmark-suite rewrite cannot touch this file;
/// - `tests/contract_superset.rs` checks every row is a [`REAL_ROUTES`]
///   operation with a well-formed `upstream_file`/`upstream_method`/`date`,
///   checks every [`VERIFIED_AGAINST_EARLIER_PIN`] entry is a distinct row with
///   a tag other than [`UPSTREAM_TAG`] dated before [`UPSTREAM_PIN_DATE`],
///   checks every row dated before [`UPSTREAM_PIN_DATE`] is listed there,
///   checks every `refs` key names a [`VERIFIED_SUBSYSTEMS`] row (which obey
///   the same rules), and — with `FERROFIN_UPSTREAM_DIR` naming a Jellyfin
///   checkout at [`UPSTREAM_COMMIT`] — checks each row's `upstream_file`
///   exists there and contains `upstream_method`, and prints `N / 412 operations
///   deep-verified against <UPSTREAM_TAG>, plus M compared against an earlier
///   release` plus the per-controller table — that printout is the README
///   parity section. N moves when a row is written or re-checked, and when the
///   pin moves (its rows then become M); N reaches 100 % when the work is done.
pub const VERIFIED: &[Verified] = &[
    Verified {
        method: "get",
        path: "/Shows/NextUp",
        upstream_file: "Jellyfin.Api/Controllers/TvShowsController.cs",
        upstream_method: "GetNextUp",
        ferrofin: "handlers/tv_shows.rs get_next_up → ferrofin-core tv_series_manager.rs \
               (TVSeriesManager; keys_scope: GetItemById's 400 for a nil parentId, after \
               the seriesId return; a box set or playlist parent as DescendantOfId; \
               page_rows: GetPreferredVersion on the page's picks) → next_up_service.rs \
               (NextUpService, top_parent_ids → item_repository.rs view_top_parent_ids; \
               linked_container_scope: SetTopParentIdsOrAncestors' LinkedChildren test, \
               DescendantQueryHelper's set, AddUserToQuery's scope_to_user_libraries; \
               merge_version_groups: GetMostRecentlyPlayedVersion's played version, a tie \
               settled in get_preferred_versions by the order of GetAllVersions; \
               get_preferred_versions: the source names of video_versions.rs \
               VersionRows::media_sources; highest_position, first_after and \
               most_recently_played: the lowest id of two episodes with one number or one \
               play date, a tie NextUpService.cs:113-117, 152-155, 237-240 and 295-298 leave \
               to the row their statements read first. A live 12.4 answered the same on the home \
               row and for one series: of two episodes with one number, the lower id is \
               next up and dates the series once both are watched; after a five-episode \
               season is marked as watched in one call, a rewatch continues after its \
               lowest id, S1E5 where that is episode 4 and S1E3 where it is episode 2)",
        date: "2026-12-24",
        divergences: &[
            "parentId naming a non-view item other than a box set or playlist: v12 routes it \
         to AncestorIds, which the keys statement ignores, so the answer is always empty; \
         Ferrofin scopes by TopParentId = that item (a physical library folder answers, \
         anything else is empty as upstream). Jellyfin bug not ported.",
            "parentId naming a box set or playlist with linked children: v12.4's \
         SetTopParentIdsOrAncestors sets DescendantOfId, which NextUpService's keys \
         statement ignores, so AddUserToQuery scopes it to every library the user has \
         (those excluded from Latest included) and the answer is that whole Next Up; \
         Ferrofin answers the series under its descendant set (the episodes it links, and \
         those of a series or season it links) within those libraries, as upstream's \
         comment intends. Owner decision 2026-11-02 (gl-36): Jellyfin bug not ported. One \
         with no linked children is empty in both.",
            "The 400 (an API key with no userId, or a nil parentId), 403 (another user's id \
             without the administrator role) and 404 (a userId naming no account) bodies are \
             Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Albums/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Artists/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Movies/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Trailers",
        upstream_file: "Jellyfin.Api/Controllers/TrailersController.cs",
        upstream_method: "GetTrailers",
        ferrofin: "handlers/trailers.rs get_trailers (GetTrailers: GetItems' parameters bound \
                   with GetItems' table, includeItemTypes replaced by [Trailer] and indexNumber \
                   by none; enableTotalRecordCount and enableImages default true) → \
                   handlers/items.rs get_items, the GetItems port compared with it: \
                   resolve_user_or_api_key and effective_user_id, whitelists_tags (AllowedTags \
                   adds Tags), ItemsQuery::dto_options (AddAdditionalDtoOptions), \
                   items_query_options, search_provider_candidates and ProviderSearch \
                   (the search providers' candidates, the rows the user may not see left out \
                   by filter_visible_items_standalone, ranked by score then SortName and \
                   paged in memory; with none, TranslateQuery's own searchTerm predicate; \
                   ferrofin-core search_manager.rs get_search_results → \
                   item_repository.rs search_provider_candidates, translate_query.rs \
                   build_search_provider_query: SqlSearchProvider.SearchAsync), \
                   official_rating_score, resolve_name_filters, \
                   apply_media_stream_filter_rules, apply_location_types, apply_filters, \
                   check_parent_visibility (GetParentItem, IsVisible, and a UserView parent's \
                   UserViewBuilder through LibraryManager apply_user_view_builder, \
                   ferrofin-core library_manager/user_view_builder.rs: apply_sub_view_builder \
                   forces the movies, shows, books, favourites, latest, resume, genre and \
                   collections sub-views' queries; user_view_list_result answers a movies or TV \
                   view browsed without Recursive with its sub-views and a genres view with its \
                   genre views, through GetResult's Filter and SortAndPage, the sub-views made by \
                   user_view_manager.rs user_sub_view and user_sub_view_with_name, \
                   GetUserSubView's GetNamedView with its uniqueId; next_up_view_result answers a \
                   Next Up view with GetTvNextUp's queue), redirect_container_browse \
                   (the BoxSet and Playlist re-root), list_playlists_folder_as_playlists \
                   (the playlists collection type's recursive [Playlist] listing, and with no \
                   user PlaylistsFolder.GetItemsInternal's own children unless the browse is \
                   typed exactly [Playlist]), apply_library_browse_defaults (recursive ??= \
                   true for a typed library browse), apply_albums_by_artist_order, \
                   the UserRootFolder and HasFilters dispatch, \
                   retain_visible_ids, sort_items_by_request (Folder.GetItems' request order) \
                   → LibraryManager query_items and DtoService get_base_item_dtos, or \
                   get_linked_children_dtos for a box set's or playlist's own non-recursive \
                   listing",
        date: "2026-12-21",
        divergences: TRAILERS_DIVERGENCES,
        refs: &["access-filtering", "images", "paging-sort", "user-data"],
    },
    Verified {
        method: "get",
        path: "/Search/Hints",
        upstream_file: "Jellyfin.Api/Controllers/SearchController.cs",
        upstream_method: "GetSearchHints",
        ferrofin: "handlers/search.rs get_search_hints (RequireAuth: [Authorize]; Query: every \
                   member the action declares, the three kind lists split on commas with an \
                   unknown value dropped (CommaDelimitedCollectionModelBinder), the include \
                   toggles defaulting to true; resolve_user_opt: RequestHelpers.GetUserId, then \
                   GetUserById; require_scope_id_visible on parentId) → ferrofin-core \
                   search_manager.rs get_search_hints (SearchManager.GetSearchHintsAsync: \
                   exclude_item_types and include_item_types, BuildExcludeItemTypes and \
                   BuildIncludeItemTypes; provider_query, BuildProviderQuery, the included kinds \
                   less the excluded and the request's Limit as the candidate window; \
                   candidates, GetSearchResultsAsync and CollectFromProvidersAsync over \
                   item_repository.rs search_provider_candidates and translate_query.rs \
                   build_search_provider_query, SqlSearchProvider.SearchAsync, which skips \
                   virtual items, so no LiveTvProgram (virtual from its constructor) is a hint; \
                   no candidate answering an empty result; item_query, the InternalItemsQuery(user) the \
                   candidates are read back by, through ItemRepository::get_item_list; \
                   the stable sort by score; the count, then \
                   StartIndex and Limit) → to_hint, attach_channel_names and attach_artwork \
                   (SearchController.GetSearchHintResult, SetThumbImageInfo, \
                   SetBackdropImageInfo, GetParentWithImage) → SearchHintResult",
        date: "2026-12-23",
        divergences: &[
            "A search for MusicArtist alone (includeItemTypes=MusicArtist, or media and every \
             other category turned off) lists the artists the providers found. Upstream reads \
             them through GetAllArtists, which matches the candidate ids against the items \
             that carry an artist rather than the artist rows, so it answers no hint. Jellyfin \
             bug not ported.",
            SEARCH_PROVIDER_ORIGINAL_TITLE_DIVERGENCE,
        ],
        refs: &["access-filtering", "images", "paging-sort", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Trailers/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Tmdb/ClientConfiguration",
        upstream_file: "MediaBrowser.Providers/Plugins/Tmdb/Api/TmdbController.cs",
        upstream_method: "TmdbClientConfiguration",
        ferrofin: "handlers/tmdb.rs tmdb_client_configuration → \
               ProviderManager::tmdb_image_configuration → ferrofin-providers \
               provider_manager.rs → tmdb.rs TmdbClient::client_image_configuration \
               (TmdbClientManager.GetClientConfiguration and EnsureClientConfigAsync: one \
               /configuration request, kept for the process once answered and tried again \
               after a failure, as HasConfig; GetConfigAsync failing when TMDb answers no \
               configuration; the Images member, a null one answering 200 null) and \
               TmdbClient::settings over plugin_config.rs keep_listed_sizes \
               (ValidatePreferences once the configuration is known)",
        date: "2026-12-23",
        divergences: &[
            "Only this route fetches the configuration: upstream's TMDb lookups each await \
             EnsureClientConfigAsync, so the first lookup fetches it, runs \
             ValidatePreferences and fails when TMDb answers none, and their image URLs \
             take its SecureBaseUrl; Ferrofin's lookups build them on the fixed CDN root \
             and keep the configured sizes until this route ran. Fix path: gl-1962.",
            "ValidatePreferences's reset applies to the sizes the TMDb lookups read, not to \
             the stored configuration GET /Plugins/{pluginId}/Configuration serves the \
             settings page, which keeps the configured size; upstream changes the \
             in-memory configuration that page reads. Fix path: gl-1962.",
            "The size check reads a configured size as the lookups use it, trimmed and \
             blank as unset, keeps a size whose kind TMDb lists no sizes for, and is \
             applied at every read once the configuration is known; upstream compares the \
             stored string as it is, resets a blank one too, throws on an empty list \
             (its last-element index) and checks once, at the fetch. A size the settings \
             page saves gives the same image URL in both; a padded size TMDb lists and an \
             unlisted size saved after the fetch differ (upstream resets the first and \
             keeps the second), and a blank size reads as original in both.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Shows/{itemId}/Similar",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetSimilarItems",
        ferrofin: similar_items_path!(),
        date: "2026-11-26",
        divergences: SIMILAR_ITEMS_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Movies/Recommendations",
        upstream_file: "Jellyfin.Api/Controllers/MoviesController.cs",
        upstream_method: "GetMovieRecommendations",
        ferrofin: "handlers/movies.rs get_movie_recommendations (userId through \
               resolve_user_opt: RequestHelpers.GetUserId, then GetUserById; parentId ?? \
               Guid.Empty through require_scope_id_visible; fields; categoryLimit = 5 and \
               itemLimit = 8 by default; GetBaseItemDtos' IsVisible pass per category as one \
               filter_visible_items pass over every category's distinct items, a category it \
               empties kept with no items, then one get_base_item_dtos pass over what is \
               left, split back per category in order) → ferrofin-core \
               similar_items_manager.rs get_movie_recommendations \
               (GetMovieRecommendationsAsync: recently_played_query, played movies by \
               DatePlayed then Random, Limit 7, and liked_query, IsFavoriteOrLiked movie kinds \
               in Random order, Limit 10, without the recently played, both under ParentId and \
               EnableGroupByMetadataKey, so item_repository.rs grouped_by_metadata_key reads 4 \
               more; similar_items_repository.rs people_names_of over the first 6 played, \
               GetPeopleNamesByItems in ListOrder per item, distinct, with equal ListOrders \
               on two films in ItemId order, the order SQLite returns for upstream's \
               statement; each stream's baselines capped to categoryLimit and scored together \
               by similar_categories, GetSimilarItemsRecommendationsAsync's one \
               IBatchLocalSimilarItemsProvider and MovieSimilarItemsProvider's \
               GetBatchSimilarItemsAsync for every baseline, whatever its kind, with the user \
               and Limit = itemLimit, no remote provider: similar_items_repository.rs \
               weighted_scores for all of them, hiddenVersionIds unscored, each baseline's top \
               itemLimit * 3 by score then Id, one score_filter_query get_item_list over the \
               union of those windows, and each category picked from the rows of that union \
               its baseline scored \
               (scores.ContainsKey), best_scoring_per_key's PrimaryVersionId tie-break and \
               DistinctBy(PresentationUniqueKey), Take(itemLimit), an empty category skipped; \
               next_person_category, the lazy GetPersonRecommendations: Person = name, \
               Limit = itemLimit + 2 grouped by metadata key, PersonTypes \
               Director for the director stream and none for the \
               actor stream, IsMovie, IsPlayed = false, DistinctBy the IMDb id, Take(itemLimit), \
               CategoryId = name.GetMD5(); round_robin_categories: recently played, recently \
               played, liked, liked, directors, actors until categoryLimit or a pass adds \
               nothing, then a stable OrderBy RecommendationType)",
        date: "2026-11-26",
        divergences: &[
            SIMILAR_SCORE_WINDOW_DIVERGENCE,
            "An itemLimit above 715827882 overflows upstream's limit * 3 to a negative Take, so \
         every similar-to category is empty; the oversample saturates here. Jellyfin bug not \
         ported.",
            "A similar-to category leaves out a film sharing its baseline's presentation key \
         (another copy of the baseline); upstream's batch provider excludes only the \
         baseline's own id and can recommend that copy under its own name. Jellyfin bug not \
         ported.",
            "A request with no user (an API key naming none, or an administrator naming a \
         userId with no account) answers an empty list; upstream's recently-played query \
         throws on IsPlayed without a user (BuildIsPlayedFilter dereferences it), a 500. \
         Jellyfin bug not ported.",
            "The 403 (another user's id without the administrator role) body is Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Artists",
        upstream_file: "Jellyfin.Api/Controllers/ArtistsController.cs",
        upstream_method: "GetArtists",
        ferrofin: "handlers/artists.rs get_artists (items.rs resolve_user_or_api_key) → \
               handlers/by_name.rs (ByNameListQuery check_min_community_rating, \
               artists_query, resolve_by_name_ids, \
               project_query_result) → ferrofin-core item_repository.rs get_artists \
               (item_values_with_counts, item_counts_by_clean_name); \
               its scope rewrite top_parent_or_ancestor_scope \
               (LibraryManager.SetTopParentOrAncestorIds) compared at v12.4 on 2026-11-13",
        date: "2026-10-25",
        divergences: BY_NAME_DIVERGENCES_ARTISTS,
        refs: &["images", "access-filtering", "paging-sort"],
    },
    Verified {
        method: "get",
        path: "/Artists/AlbumArtists",
        upstream_file: "Jellyfin.Api/Controllers/ArtistsController.cs",
        upstream_method: "GetAlbumArtists",
        ferrofin: "handlers/artists.rs get_album_artists (items.rs resolve_user_or_api_key) → \
               handlers/by_name.rs (check_min_community_rating, artists_query, \
               resolve_by_name_ids) → ferrofin-core \
               item_repository.rs get_album_artists (item_values_with_counts); \
               its scope rewrite top_parent_or_ancestor_scope \
               (LibraryManager.SetTopParentOrAncestorIds) compared at v12.4 on 2026-11-13",
        date: "2026-10-25",
        divergences: BY_NAME_DIVERGENCES_ARTISTS,
        refs: &["images", "access-filtering", "paging-sort"],
    },
    Verified {
        method: "get",
        path: "/Genres",
        upstream_file: "Jellyfin.Api/Controllers/GenresController.cs",
        upstream_method: "GetGenres",
        ferrofin: "handlers/genres.rs get_genres (by_name.rs ValueListQuery::genres: the \
               declared parameters only; items.rs resolve_user_or_api_key; \
               music/musicvideos library parent → get_music_genres) → handlers/by_name.rs → \
               ferrofin-core item_repository.rs get_genres / get_music_genres \
               (item_values_with_counts, \
               top_parent_or_ancestor_scope: LibraryManager.SetTopParentOrAncestorIds); \
               the per-kind counts item_counts_by_clean_name (BuildItemCountsByCleanName's \
               rawCounts; BuildEpisodeCountsByCleanName's taggedSeries by \
               tagged_series_statement, only for the values rawCounts finds on a series, \
               and its episodesPerSeries) compared at v12.4 on 2026-12-17",
        date: "2026-11-13",
        divergences: BY_NAME_DIVERGENCES_GENRES_STUDIOS,
        refs: &["images", "access-filtering", "paging-sort"],
    },
    Verified {
        method: "get",
        path: "/MusicGenres",
        upstream_file: "Jellyfin.Api/Controllers/MusicGenresController.cs",
        upstream_method: "GetMusicGenres",
        ferrofin: "handlers/music_genres.rs get_music_genres (by_name.rs \
               ValueListQuery::genres: the declared parameters only; items.rs \
               resolve_user_or_api_key) → handlers/by_name.rs → ferrofin-core \
               item_repository.rs get_music_genres (item_values_with_counts, \
               top_parent_or_ancestor_scope: LibraryManager.SetTopParentOrAncestorIds); \
               the per-kind counts item_counts_by_clean_name (BuildItemCountsByCleanName's \
               rawCounts; BuildEpisodeCountsByCleanName's taggedSeries by \
               tagged_series_statement, only for the values rawCounts finds on a series, \
               and its episodesPerSeries) compared at v12.4 on 2026-12-17",
        date: "2026-11-13",
        divergences: BY_NAME_DIVERGENCES_GENRES_STUDIOS,
        refs: &["images", "access-filtering", "paging-sort"],
    },
    Verified {
        method: "get",
        path: "/Studios",
        upstream_file: "Jellyfin.Api/Controllers/StudiosController.cs",
        upstream_method: "GetStudios",
        ferrofin: "handlers/studios.rs get_studios (by_name.rs ValueListQuery::studios: \
               the declared parameters only; items.rs resolve_user_or_api_key) → \
               handlers/by_name.rs → ferrofin-core item_repository.rs get_studios \
               (item_values_with_counts, \
               top_parent_or_ancestor_scope: LibraryManager.SetTopParentOrAncestorIds); \
               the per-kind counts item_counts_by_clean_name (BuildItemCountsByCleanName's \
               rawCounts; BuildEpisodeCountsByCleanName's taggedSeries by \
               tagged_series_statement, only for the values rawCounts finds on a series, \
               and its episodesPerSeries) compared at v12.4 on 2026-12-17",
        date: "2026-11-13",
        divergences: BY_NAME_DIVERGENCES_GENRES_STUDIOS,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/UserItems/Resume",
        upstream_file: "Jellyfin.Api/Controllers/ItemsController.cs",
        upstream_method: "GetResumeItems",
        ferrofin: "handlers/items.rs get_resume_items (active_session_item_ids → \
               ferrofin-core session_manager.rs get_session_summaries) → ferrofin-core \
               item_repository.rs get_items → translate_query.rs (push_resumable_predicate, \
               push_order_expression DatePlayed); the rows read from the user's in-progress \
               items (in_progress_leaves_user) or, when a series or a season can match, from \
               push_resume_candidates (rows tied on DatePlayed and SortName then ordered by \
               RESUME_CANDIDATE_TIES, where ApplyOrder adds no further key), the predicate \
               still applied to each row",
        date: "2026-12-17",
        divergences: RESUME_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Sessions",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "GetSessions",
        ferrofin: "handlers/session.rs get_sessions (items.rs effective_user_id) → \
               ferrofin-core session_manager.rs get_sessions (shared_device_control_for, \
               retain_accessible_session_devices → device_manager.rs can_access_devices, \
               to_dto → session_info_to_dto) (SessionManager.GetSessions, CanAccessDevice, \
               ToSessionInfoDto), the users' permissions and EnabledDevices read from the policy \
               cache (user_entity_ext.rs cached_permission, cached_preference; the User \
               upstream holds) and a controllableByUserId naming the caller answered from the \
               caller's row; the NowPlayingItem it shows is \
               the report's own Item as sent, else the library item on_playback_start and \
               on_playback_progress name (NowPlayingItem::of on the report's row, \
               kept_now_playing_item, shown_reported_item; UpdateNowPlayingItem), built by the \
               first listing and then copied (shown_now_playing_item → now_playing_item → \
               MediaSourceManager::get_media_source on that row, get_item_info; GetMediaSource, \
               GetItemInfo), and cleared by on_playback_stopped (RemoveNowPlayingItem); the \
               PlayState and PlaylistItemId are the last report's (update_now_playing; \
               UpdateNowPlayingItem, MediaSourceId the item's own when none is reported), the \
               position and LastActivityDate moving on a second each second until the next one \
               (run_automatic_progress; SessionInfo.StartAutomaticProgress), the \
               stop keeps a reported NowPlayingQueue and resets the PlayState \
               (OnPlaybackStopped, RemoveNowPlayingItem); TranscodingInfo is cleared by a report \
               that does not transcode, by the stop and by a transcode that fails to start \
               (set_device_transcoding_info, on the device's session active last, as \
               ReportTranscodingInfo's Sessions order; mediaencoding manager.rs start_ffmpeg → \
               on_job_failed_to_start; ClearTranscodingInfo, OnTranscodeFailedToStart), whose \
               reported PlayMethod handlers/playstate.rs validate_play_method keeps only while \
               the play session transcodes (ValidatePlayMethod); its TranscodeReasons are the \
               job's (manager.rs transcoding_info; ReportTranscodingProgress's \
               state.TranscodeReasons): the request's TranscodeReasons as ferrofin-model \
               parse_transcode_reasons reads them (EncodingJobInfo.TranscodeReasons' \
               Enum.TryParse), plus the AudioCodecNotSupported apps/ferrofin-server planner.rs \
               plan adds to audio it re-encodes (TryStreamCopy's AddTranscodeReason); NowViewingItem is \
               report_now_viewing_item's (ReportNowViewingItem) and UserPrimaryImageTag is \
               stamped by upsert_session (GetSessionInfo, GetImageCacheTag); \
               LastPlaybackCheckIn is DateTime.MinValue until update_now_playing stamps it \
               (SessionInfo.LastPlaybackCheckIn, UpdateNowPlayingItem) and \
               NowPlayingQueueFullItems is never sent (v12.4's SessionInfoDto has none); the \
               pool loses a session where upstream's does (report_session_ended, close_if_needed; \
               ReportSessionEnded, CloseIfNeededAsync) and also to evict_idle_sessions",
        date: "2026-12-23",
        divergences: SESSIONS_DIVERGENCES,
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/Logout",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "ReportSessionEnded",
        ferrofin: "handlers/session.rs report_session_ended (RequireAuth: [Authorize]; the \
               caller's own token, User.GetToken) → ferrofin-core session_manager.rs logout \
               (SessionManager.Logout(string): the device holding the token, none for an API \
               key, whose logout ends nothing) → logout_device (Logout(Device): delete_device, \
               then report_session_ended for every session whose DeviceId matches ignoring \
               case, an error logged) → end_session (ReportSessionEnded, OnSessionEnded: the \
               session leaves the pool, SessionEnded is raised and SessionInfo.DisposeAsync \
               closes every socket of the session: session_bus.rs disconnect → \
               handlers/websocket.rs handle_socket, close_ended, WebSocketController.\
               DisposeAsync and WebSocketConnection.DisposeAsyncCore's NormalClosure, \"System \
               Shutdown\"; a socket closed so never runs close_if_needed, as Closed is \
               detached first). The close frame, two sockets on one session and a sign-in \
               again on the same device compared live with 12.4",
        date: "2026-12-23",
        divergences: &[
            "The session's sockets are closed before the SessionEnded consumers run, where \
             upstream publishes the event first, so a slow consumer does not keep a revoked \
             token's socket open. What a consumer sends the ended session (SyncPlay's GroupLeft \
             to the member that left) is not delivered; upstream's queued SessionEnded handler \
             races the dispose.",
            "A socket whose token is signed out while its upgrade is under way is closed; \
             upstream adds it to a session of the revoked token and serves it. Jellyfin bug \
             not ported.",
            MALFORMED_ACTIVITY_TEMPLATE,
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
             path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/Playing",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "ReportPlaybackStart",
        ferrofin: "handlers/playstate.rs report_playback_start (validate_play_method: \
               ValidatePlayMethod over AppState::hls get_transcoding_job, \
               TranscodeManager.GetTranscodingJob; current_session_id: RequestHelpers.GetSessionId) \
               → ferrofin-core session_manager.rs on_playback_start (SessionManager.OnPlaybackStart: \
               update_live_stream_session_mapping, update_now_playing for UpdateNowPlayingItem \
               with the report's own Item as sent, else the NowPlayingItem kept or named on the \
               library row it read (NowPlayingItem::of) and, for StartAutomaticProgress, the \
               position run_automatic_progress advances from, the ClearTranscodingInfo \
               of a report that does not transcode, record_playback_start per session user on \
               progress_item for GetProgressItem only for a library item, the log line and the \
               PlaybackStart event's MediaInfo (NowPlayingItem::media_info: \
               reported_media_info or playback_media_info) named from info.Item, the now-playing \
               item, and its Item (playback_library_item) the library item) → \
               playback_activity.rs (PlaybackStartLogger, from that MediaInfo and Item: the \
               entry's ItemId and the theme-media check from Item, reading nothing)",
        date: "2026-12-23",
        divergences: PLAYBACK_START_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "post",
        path: "/PlayingItems/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "OnPlaybackStart",
        ferrofin: "handlers/playstate.rs on_playback_start (LegacyStartQuery: the query members \
               with canSeek false and PlayMethod Transcode when absent) → the POST \
               /Sessions/Playing path from validate_play_method on",
        date: "2026-11-11",
        divergences: PLAYBACK_START_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "post",
        path: "/Sessions/Playing/Progress",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "ReportPlaybackProgress",
        ferrofin: "handlers/playstate.rs report_playback_progress (validate_play_method: \
               ValidatePlayMethod; AppState::hls ping_transcoding_job, the keep-alive upstream's \
               TranscodeManager.OnPlaybackProgress runs off the PlaybackProgress event, here \
               before the report reaches the session manager) → \
               ferrofin-core session_manager.rs on_playback_progress \
               (SessionManager.OnPlaybackProgress: kept_now_playing_item, else the row the \
               session holds for that ItemId (library_row, FullNowPlayingItem) or the one read \
               for GetNowPlayingItem, the report's own Item as sent in its place \
               (NowPlayingItem::of), update_now_playing, where only a client's report sets the \
               check-in's time and position and runs StartAutomaticProgress, \
               the ClearTranscodingInfo of a report that does not transcode, update_play_progress \
               per session user for OnPlaybackProgress(user, item, info) only for a library item \
               a client reported, \
               update_live_stream_session_mapping, the PlaybackProgress event carrying the \
               now-playing item's NowPlayingItem::media_info for MediaInfo = info.Item and \
               playback_library_item for Item; between reports run_automatic_progress, one loop \
               for SessionInfo's timers, whose advance_positions is OnProgressTimerCallback and \
               the automated OnPlaybackProgress: the position, LastActivityDate, \
               ClearTranscodingInfo and an IsAutomated event, which the server's \
               subscribe_transcode_keep_alive answers for TranscodeManager.OnPlaybackProgress)",
        date: "2026-12-23",
        divergences: PLAYBACK_PROGRESS_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "post",
        path: "/PlayingItems/{itemId}/Progress",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "OnPlaybackProgress",
        ferrofin: "handlers/playstate.rs on_playback_progress (LegacyProgressQuery: the query \
               members with isPaused and isMuted false, PlayMethod Transcode and RepeatMode \
               RepeatNone when absent) → the POST /Sessions/Playing/Progress path from \
               validate_play_method on",
        date: "2026-11-11",
        divergences: PLAYBACK_PROGRESS_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "post",
        path: "/Sessions/Playing/Stopped",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "ReportPlaybackStopped",
        ferrofin: "handlers/playstate.rs report_playback_stopped (finish_playback_stop, on a \
               task the request awaits and a hang-up does not cut off; kill_session_transcodes: \
               KillTranscodingJobs, only for a PlaySessionId that is not blank, awaited with its \
               partial-file deletion) → ferrofin-core \
               session_manager.rs on_playback_stopped \
               (SessionManager.OnPlaybackStopped: StopAutomaticProgress, the negative-position \
               refusal after releasing the live stream, the reported NowPlayingQueue and PlaylistItemId, RemoveNowPlayingItem's \
               PlayState reset and ClearTranscodingInfo, save_stopped_play_state per session user \
               unless the playback failed, close_live_stream_if_needed \
               (CloseLiveStreamIfNeededAsync, whose close is media_source_manager.rs \
               close_live_stream: MediaSourceManager.CloseLiveStream, nothing for an id with no \
               open stream), the log line and the PlaybackStopped event's MediaInfo named from \
               info.Item (PlaybackSession::stopped_item): \
               the stop's own Item as sent (reported_media_info), else the now-playing item when \
               the stop names it (info.Item = current), else the row the stop read \
               (playback_media_info), none once \
               the library no longer has it; its Item (playback_library_item) the library item; \
               the idle stop carries a reported Item the session shows, as CheckForIdlePlayback's \
               Item = session.NowPlayingItem, and LastPlaybackCheckInPositionTicks) → playback_activity.rs (PlaybackStopLogger, from \
               that MediaInfo and Item, reading nothing)",
        date: "2026-12-23",
        divergences: PLAYBACK_STOP_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "delete",
        path: "/PlayingItems/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "OnPlaybackStopped",
        ferrofin: "handlers/playstate.rs on_playback_stopped (LegacyStopQuery: mediaSourceId, \
               nextMediaType, positionTicks, liveStreamId, playSessionId) → the POST \
               /Sessions/Playing/Stopped path from finish_playback_stop on",
        date: "2026-11-11",
        divergences: PLAYBACK_STOP_DIVERGENCES,
        refs: &["user-data"],
    },
    Verified {
        method: "post",
        path: "/Sessions/Viewing",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "ReportViewing",
        ferrofin: "handlers/session.rs report_viewing (a missing or blank itemId a 400 before \
               anything else, as [Required] model validation; current_session_id first, \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's user-less \
               one too; the itemId read as new Guid(itemId) reads it (parse_dotnet_guid: \
               Guid.Parse's formats, trimmed) and a nil one refused, GetItemById's \
               ArgumentException 400, before the session is looked up; sessionId absent or \
               blank the caller's own; assert_can_control: GetSession's 404 and \
               AssertCanControl's 403) → ferrofin-core session_manager.rs \
               report_now_viewing_item (SessionManager.ReportNowViewingItem: the library item, \
               with no user check, built by get_item_info as GetItemInfo(item, null), an unknown \
               item GetItemInfo's ArgumentNullException 400), shown by GET /Sessions",
        date: "2026-12-20",
        divergences: &[
            "An itemId that is not a GUID answers 400; upstream's new Guid(itemId) throws a \
         FormatException, a 500. Jellyfin bug not ported.",
            "The 400 (a malformed, nil or unknown itemId), 403 and 404 bodies are Ferrofin's \
             error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Viewing",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "DisplayContent",
        ferrofin: "handlers/session.rs display_content (RequiredRouteString sessionId, a blank \
               one [Required]'s 400; DisplayContentQuery: itemType a defined BaseItemKind \
               (defined_enum), itemId and itemName kept as sent, each refused absent or blank by \
               the query binder's [Required] table; current_session_id: \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's \
               user-less one too) → a DisplayContent GeneralCommand carrying ItemId, ItemName \
               and ItemType (the enum's name) with the nil ControllingUserId \
               (SessionManager.SendBrowseCommand; the item is never looked up) → ferrofin-core \
               session_manager.rs send_general_command → send_to_controllable \
               (SendGeneralCommand: GetSessionToRemoteControl's 404, AssertCanControl's 403, \
               then SendMessageToSession to whatever controllers the session has, none a 204 \
               that sends nothing)",
        date: "2026-12-20",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Message",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "SendMessageCommand",
        ferrofin: "handlers/session.rs send_message_command (RequiredRouteString sessionId; \
               JsonBody<MessageCommand>, a missing, empty or malformed body the binder's 400 and \
               TimeoutMs a long read bare or quoted; a missing, null, empty or blank Text model \
               validation's 400 keyed Text before anything else, MessageCommand.Text's \
               [Required(AllowEmptyStrings = false)]; a Header string.IsNullOrWhiteSpace \
               matches becomes \"Message from Server\"; current_session_id: \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's \
               user-less one too) → ferrofin-core session_manager.rs send_message_command \
               (SessionManager.SendMessageCommand: a DisplayMessage GeneralCommand carrying \
               Header, Text and TimeoutMs when set, with the nil ControllingUserId) → \
               send_general_command → send_to_controllable (SendGeneralCommand: \
               GetSessionToRemoteControl's 404, AssertCanControl's 403, then the session's \
               controllers)",
        date: "2026-12-20",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/User/{userId}",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "AddUserToSession",
        ferrofin: "handlers/session.rs add_user_to_session (RequiredRouteString sessionId; userId \
               a DotnetGuid, Guid's route binding, a malformed one the binder's 400; \
               current_session_id: RequestHelpers.GetSessionId, logging the caller's session, an \
               API key's user-less one too; assert_can_control: GetSession's 404 and \
               AssertCanControl's 403; then AssertCanAttachUser's 403 for a caller that attaches \
               another user without being an administrator, an API key exempt) → ferrofin-core \
               session_manager.rs add_additional_user (SessionManager.AddAdditionalUser: the \
               session's own user ArgumentException's 400; an attached user again changes \
               nothing and is never read; a user not attached yet is read (GetUserById, \
               between two holds of the session lock), one that does not exist, the nil id \
               included, a 400, else appended as a SessionUserInfo with its name), shown by GET \
               /Sessions' AdditionalUsers",
        date: "2026-12-20",
        divergences: &[
            "The 400 (the session's own user, a user that does not exist), 403 and 404 bodies \
             are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Sessions/{sessionId}/User/{userId}",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "RemoveUserFromSession",
        ferrofin: "handlers/session.rs remove_user_from_session (RequiredRouteString sessionId; \
               userId a DotnetGuid, Guid's route binding, a malformed one the binder's 400 and \
               the nil id bound; current_session_id: RequestHelpers.GetSessionId, logging the \
               caller's session, an API key's user-less one too; assert_can_control: GetSession's \
               404 and AssertCanControl's 403) → ferrofin-core session_manager.rs \
               remove_additional_user (SessionManager.RemoveAdditionalUser: the session's own \
               user, the nil id on a user-less session included, ArgumentException's 400; an \
               attached user removed, any other id a 204 that changes nothing, no user ever \
               read), shown by GET /Sessions' AdditionalUsers",
        date: "2026-12-21",
        divergences: &[
            "The 400 (the session's own user), 403 and 404 bodies are Ferrofin's error shape, \
             not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Playing",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "Play",
        ferrofin: "handlers/session.rs play (RequiredRouteString sessionId; PlayQuery: playCommand \
               a PlayCommand name in any case or a defined number, absent [Required]'s 400 and an \
               undefined number EnumTypeModelBinder's; itemIds through parse_csv_uuids, \
               CommaDelimitedCollectionModelBinder's split (commas, empty entries skipped, each \
               trimmed and read as Guid.Parse reads it), absent or empty an empty list the \
               command still goes out with; the other members as sent; current_session_id: \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's user-less \
               one too) → ferrofin-core session_manager.rs send_play_command \
               (SessionManager.SendPlayCommand: GetSessionToRemoteControl's 404, then \
               translate_play_request: the target session's user; a nil id GetItemById's \
               ArgumentException 400, whatever the other ids; PlayInstantMix through \
               translate_item_for_instant_mix (TranslateItemForInstantMix, \
               MusicManager.GetInstantMixFromItem) and sent as PlayNow, any other command through \
               translate_item_for_playback (TranslateItemForPlayback: a box set or playlist its \
               linked items, a folder its recursive non-folder, non-virtual children, an item by \
               name its tagged playable items, in SortName order for the target's user; an \
               unknown id nothing); PlayShuffle shuffled and sent as PlayNow; GetPlayAccess's 400 \
               \"{user} is not allowed to play media.\" when an item is listed and the user lacks \
               EnableMediaPlayback; a lone episode with EnableNextEpisodeAutoPlay replaced by \
               episodes_from's list when it is not empty: Episode.Series (its SeriesId row, else \
               the first series up its ParentId chain), Series.GetEpisodes for the target's user \
               (the Episode and Season rows under the series' presentation key, IsMissing = false \
               unless the user displays missing episodes, walked season by season by ferrofin-db \
               series_episodes.rs series_episode_rows with DisplaySpecialsWithinSeasons read \
               live, as GET /Shows/{itemId}/Episodes lists all episodes), virtual items dropped, \
               then SkipWhile to the cast episode; ControllingUserId the controlling session's user when it \
               has one) → send_to_controllable (GetSession's 404 for the controlling session, \
               AssertCanControl's 403, then the session's controllers), the Play message",
        date: "2026-12-21",
        divergences: &[
            "A malformed id in itemIds is a 400; upstream's CommaDelimitedCollectionModelBinder \
             drops it. Fix path: gl-884.",
            "The 400 (a nil id, no play access), 403 and 404 bodies are Ferrofin's error shape, \
             not upstream's. Fix path: gl-666.",
        ],
        refs: &["query-binding", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Playing/{command}",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "SendPlaystateCommand",
        ferrofin: "handlers/session.rs send_playstate_command (RequiredRouteString sessionId; \
               command through bind_route_enum, a PlaystateCommand name in any case or a defined \
               number, an undefined number or a name no member has the binder's 400; \
               PlaystateQuery: seekPositionTicks a long, a malformed one the binder's 400, \
               controllingUserId kept as sent; current_session_id: RequestHelpers.GetSessionId, \
               logging the caller's session, an API key's user-less one too) → ferrofin-core \
               session_manager.rs send_playstate_command (SessionManager.SendPlaystateCommand: \
               ControllingUserId replaced by the controlling session's user, \"N\" format, when \
               it has one, else the query's kept) → send_to_controllable \
               (GetSessionToRemoteControl's 404, GetSession's 404 for the controlling session, \
               AssertCanControl's 403, then the session's controllers), the Playstate message",
        date: "2026-12-21",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/System/{command}",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "SendSystemCommand",
        ferrofin: "handlers/session.rs send_system_command (RequiredRouteString sessionId; command \
               through bind_route_enum and defined_enum, a GeneralCommandType name in any case or \
               a defined number, an undefined number or a name no member has the binder's 400) → \
               send_named_command (RequestHelpers.GetSession: current_session_id, logging the \
               caller's session, an API key's user-less one too; a GeneralCommand with no \
               arguments, ControllingUserId the caller's user, currentSession.UserId, nil for an \
               API key) → ferrofin-core session_manager.rs send_general_command → \
               send_to_controllable (SendGeneralCommand: GetSessionToRemoteControl's 404, \
               AssertCanControl's 403, then the session's controllers)",
        date: "2026-12-21",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Command/{command}",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "SendGeneralCommand",
        ferrofin: "handlers/session.rs send_general_command (RequiredRouteString sessionId; command \
               through bind_route_enum and defined_enum, a GeneralCommandType name in any case or \
               a defined number, an undefined number or a name no member has the binder's 400) → \
               send_named_command (RequestHelpers.GetSession: current_session_id, logging the \
               caller's session, an API key's user-less one too; a GeneralCommand with no \
               arguments, ControllingUserId the caller's user, currentSession.UserId, nil for an \
               API key) → ferrofin-core session_manager.rs send_general_command → \
               send_to_controllable (SendGeneralCommand: GetSessionToRemoteControl's 404, \
               AssertCanControl's 403, then the session's controllers)",
        date: "2026-12-21",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "post",
        path: "/Sessions/{sessionId}/Command",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "SendFullGeneralCommand",
        ferrofin: "handlers/session.rs send_full_general_command (RequiredRouteString sessionId; \
               JsonBody<GeneralCommand>, a missing, empty or malformed body the binder's 400; Name \
               a GeneralCommandType name in any case or any number, absent MoveUp, the C# \
               default; Arguments a null map empty, as the [JsonConstructor]'s arguments ?? new(), \
               a number or bool value its raw text (JsonStringConverter) and a null value kept; \
               current_session_id: RequestHelpers.GetSession, logging the caller's session, an \
               API key's user-less one too; ControllingUserId overwritten with the caller's user, \
               currentSession.UserId) → ferrofin-core session_manager.rs send_general_command → \
               send_to_controllable (SendGeneralCommand: GetSessionToRemoteControl's 404, \
               AssertCanControl's 403, then the session's controllers, the arguments forwarded as \
               bound, a null one as null)",
        date: "2026-12-21",
        divergences: &[
            "The 400 (a body or a member that does not bind, keyed and worded by Ferrofin's \
             binder), 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Sessions/Capabilities",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "PostCapabilities",
        ferrofin: "handlers/session.rs post_capabilities (CapabilitiesQuery: id, absent or blank \
               (ConvertEmptyStringToNull) the caller's own session; playableMediaTypes and \
               supportedCommands through parse_csv_enums_lenient, CommaDelimitedCollectionModelBinder's \
               split, a name in any case or a number, a token that does not convert dropped; \
               supportsMediaControl false and supportsPersistentIdentifier true when absent, \
               bool.TryParse, a malformed or blank one the binder's 400; current_session_id: \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's user-less \
               one too; assert_can_control: GetSession's 404 for the named session, then the \
               caller's, AssertCanControl's 403) → ferrofin-core session_manager.rs \
               report_capabilities (SessionManager.ReportCapabilities: the session's Capabilities \
               replaced, CapabilitiesChanged raised, device_manager save_capabilities for its \
               device), shown by GET /Sessions' Capabilities",
        date: "2026-12-21",
        divergences: &[
            "The 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "post",
        path: "/Sessions/Capabilities/Full",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "PostFullCapabilities",
        ferrofin: "handlers/session.rs post_full_capabilities (FullCapabilitiesQuery: id, absent or \
               blank the caller's own session; JsonBody<ClientCapabilitiesDto>, a missing, empty or \
               malformed body the binder's 400, every member optional with the DTO's defaults (no \
               media types or commands, both flags false), PlayableMediaTypes and \
               SupportedCommands an array or a comma-delimited string \
               (JsonCommaDelimitedCollectionConverterFactory); current_session_id: \
               RequestHelpers.GetSessionId, logging the caller's session, an API key's user-less \
               one too; assert_can_control: GetSession's 404 for the named session, then the \
               caller's, AssertCanControl's 403) → ClientCapabilitiesDto to_client_capabilities \
               (ToClientCapabilities) → ferrofin-core session_manager.rs report_capabilities \
               (SessionManager.ReportCapabilities: the session's Capabilities replaced, \
               CapabilitiesChanged raised, saved for its device)",
        date: "2026-12-21",
        divergences: &[
            "A body past 256 KiB (session.rs MAX_CAPABILITIES_BODY_BYTES) is a 413 and changes \
             nothing; upstream reads and keeps one up to Kestrel's 30,000,000 bytes, and past \
             that answers its plain-text 500. The capabilities are kept per session and, for \
             good, per device; jellyfin-web's are about 14 KB. Owner decision (gl-1491, \
             2026-12-23).",
            "The 400 (a body that does not bind), 403 and 404 bodies are Ferrofin's error shape, \
             not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/UserImage",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetUserImage",
        ferrofin: "handlers/images.rs get_user_image (UserImageQuery; ImageQuery::tagged, \
               no sizes and quality 90) → serve_image_file (GetImageInternal, \
               GetImageResult) → ferrofin-drawing processor.rs process_image \
               (ImageProcessor.ProcessImage) → image_encoder.rs encode_image \
               (SkiaEncoder.EncodeImage) → limits.rs ImageMemory (SkiaEncoder.Decode, GetBitmap). \
               Only userId, tag and format are bound, so a size or a quality has no effect \
               and a malformed one is no 400; every request reaches the processor. userId \
               falls back to the caller, a nil result is a 400, no user or no profile image \
               a 404, and no credentials are needed, as upstream. The hidden \
               get_user_image_legacy and get_user_image_by_index_legacy \
               (LegacyUserImageQuery; GetUserImageLegacy, GetUserImageByIndexLegacy; the \
               route's imageIndex bound by bind_route_number's int rules, a malformed one \
               the binder's 400) take \
               userId from the route and bind every member those actions declare, then pass \
               on only tag and format: measured on 12.4, a malformed size, quality, blur, \
               percentPlayed or unplayedCount is a 400 there, a valid one has no effect, and \
               imageIndex is a query member only on the form with no index in its route",
        date: "2026-11-26",
        divergences: &[
            "The 400 (a nil effective user, or a malformed userId or imageIndex in a legacy \
             route) and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["images"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Images/{imageType}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImage",
        ferrofin: concat!(
            "handlers/images.rs get_item_image (ImageQuery: every member the action \
             declares is bound, so a malformed number is a 400; imageIndex from the query \
             through the binder's int rules, 0 when absent) → ",
            item_image_tail!()
        ),
        date: "2026-11-03",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "head",
        path: "/Items/{itemId}/Images/{imageType}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImage",
        ferrofin: "HeadItemImage is GetItemImage's own action: handlers/images.rs \
               get_item_image, the GET row's path, with ServeFile sending the headers alone \
               (measured on 12.4, Range included)",
        date: "2026-11-03",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImageByIndex",
        ferrofin: concat!(
            "handlers/images.rs get_item_image_by_index (ImageQuery: every member the action \
             declares is bound, so a malformed number is a 400; the index is the route's, \
             bound by bind_route_number's int rules (trimmed, the 0x, # and &h hex forms), a \
             malformed one the binder's 400, and the query's imageIndex, which the action \
             does not declare, is not read) → ",
            item_image_tail!()
        ),
        date: "2026-11-26",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "head",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImageByIndex",
        ferrofin: "HeadItemImageByIndex is GetItemImageByIndex's own action: \
               handlers/images.rs get_item_image_by_index, the GET row's path, with ServeFile \
               sending the headers alone",
        date: "2026-11-26",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImage2",
        ferrofin: concat!(
            "handlers/images.rs get_item_image_parametrized (the route's imageIndex, maxWidth, \
             maxHeight and unplayedCount bind with the query binder's int rules, trimmed and \
             with the 0x, # and &h hex forms, percentPlayed with its double rules \
             (DoubleModelBinder: NumberStyles.Float | AllowThousands in the invariant culture, \
             so 1,000 binds and inf is a 400; no hex), format as the ImageFormat enum and tag \
             as a required string (RequiredRouteString: a blank one is the 400), so a malformed \
             member is a 400; tag, format and both sizes are passed on as given, a 0 or \
             negative size and a tag of 0 included; PositionalImageQuery binds only the query \
             members the action declares, so a malformed maxWidth, percentPlayed or imageIndex \
             in the query is not read; measured on 12.4) → ",
            item_image_tail!()
        ),
        date: "2026-11-15",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "head",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}/{tag}/{format}/{maxWidth}/{maxHeight}/{percentPlayed}/{unplayedCount}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImage2",
        ferrofin: "HeadItemImage2 is GetItemImage2's own action: handlers/images.rs \
               get_item_image_parametrized, the GET row's path, with ServeFile sending the \
               headers alone (measured on 12.4)",
        date: "2026-11-11",
        divergences: ITEM_IMAGE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "delete",
        path: "/Items/{itemId}/Images/{imageType}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "DeleteItemImage",
        ferrofin: concat!(
            "handlers/images.rs delete_item_image (RequireAdmin, as RequiresElevation; \
             ImageIndexQuery: imageIndex is the action's only query member, so a malformed \
             one is the binder's 400 before the item is read, a blank one is 0, and no other \
             query parameter is read, measured on 12.4; ",
            item_image_delete_tail!()
        ),
        date: "2026-11-26",
        divergences: ITEM_IMAGE_DELETE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "delete",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "DeleteItemImageByIndex",
        ferrofin: concat!(
            "handlers/images.rs delete_item_image_by_index (RequireAdmin, as \
             RequiresElevation; the index is the route's, bound by bind_route_number's int \
             rules (trimmed, the 0x, # and &h hex forms), a malformed one the binder's 400, \
             and the action declares no query member, so none is read; ",
            item_image_delete_tail!()
        ),
        date: "2026-11-26",
        divergences: ITEM_IMAGE_DELETE_DIVERGENCES,
        refs: &["images"],
    },
    Verified {
        method: "post",
        path: "/UserImage",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "PostUserImage",
        ferrofin: "handlers/images.rs post_user_image (UserIdQuery, userId alone) → \
               handlers/items.rs resolve_user, handlers/users.rs assert_can_update_user, \
               handlers/image_upload.rs (try_get_image_extension_from_content_type → \
               ferrofin-model mime_types.rs to_extension, decode_base64) → ferrofin-core \
               user_manager.rs save_profile_image. The hidden post_user_image_legacy and \
               post_user_image_by_index_legacy (PostUserImageLegacy, \
               PostUserImageByIndexLegacy; the route's index bound by bind_route_number's \
               int rules, a malformed one the binder's 400) take userId from the route and bind no query \
               member, measured on 12.4",
        date: "2026-11-26",
        divergences: &[
            "The body is decoded in full before anything is written, so a body the decoder \
         rejects is a 400 that changes nothing. Upstream clears the old profile image row \
         first and decodes while copying, so invalid base64 fails mid-copy with a 500 \
         (FormatException) and leaves the user with no profile image. FromBase64Transform \
         also silently drops a trailing partial group (fewer than four characters): an \
         unpadded or short padded final group (`aGk`, `aG=`) loses its last bytes, and a \
         third `=` or a partial group after the padding is ignored. Ferrofin decodes the \
         final group in full and refuses the other two with a 400. Jellyfin bugs not \
         ported.",
            "The body is read as UTF-8 text before the user and the Content-Type are \
         checked, so a body that is not UTF-8 is the extractor's 400 whatever the user or \
         type; upstream resolves the user and checks the type first, and fails such a body \
         with a 500 while decoding. Jellyfin bug not ported.",
            "A body past Kestrel's 30,000,000-byte default (MAX_UPLOAD_BODY_BYTES, the same \
         cap) is a 413; upstream's ExceptionMiddleware maps no BadHttpRequestException, so \
         Kestrel's \"request body too large\" reaches the client as a plain-text 500. \
         Jellyfin bug not ported.",
            "The 400 (a nil effective user, a Content-Type that is not an image type, a body that \
             is not base64, or a username outside the users directory), 403 (another user's id \
             without the administrator role, or a user without EnableUserPreferenceAccess) and \
             404 (no such user) bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/UserImage",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "DeleteUserImage",
        ferrofin: "handlers/images.rs delete_user_image (UserIdQuery, userId alone) → \
               handlers/items.rs resolve_user, handlers/users.rs assert_can_update_user → \
               ferrofin-core user_manager.rs clear_profile_image. The hidden \
               delete_user_image_legacy (DeleteUserImageLegacy) and \
               delete_user_image_by_index_legacy (DeleteUserImageByIndexLegacy; the route's \
               index bound by bind_route_number's int rules, a malformed one the binder's \
               400) take userId from the route; the first binds its one query member, int? index, and drops \
               it, so ?index=x is a 400 there, and the second binds none, measured on 12.4",
        date: "2026-11-26",
        divergences: &[
            "The 400 (a nil effective user), 403 (another user's id without the administrator \
             role, or a user without EnableUserPreferenceAccess) and 404 (no such user) bodies \
             are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Audio/{itemId}/Lyrics",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "GetLyrics",
        ferrofin: "handlers/lyrics.rs get_lyrics (require_item: GetItemById's 400 for a nil \
               id) → ferrofin-core lyric_manager.rs get_lyrics (the item's Lyric streams, \
               LrcLyricParser then TxtLyricParser)",
        date: "2026-11-11",
        divergences: &[
            "A Lyric stream whose file cannot be read (removed outside the server before the next \
         refresh, or unreadable) is skipped and the next stream read; upstream's \
         File.ReadAllTextAsync throws on the first such stream, a plain-text 404 when the \
         file or its folder is gone and a 500 otherwise, so a later stream's lyric is never \
         served. Jellyfin bug not ported.",
            "The 400 (nil item id) and 404 (no such item, one the caller may not see, or no \
         lyrics) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Audio/{itemId}/Lyrics",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "UploadLyrics",
        ferrofin: "handlers/lyrics.rs upload_lyrics (require_item with GetItemById's 400 for \
               a nil id, an empty body by its size hint, upload_format, then the Bytes read \
               under upload_body_limit; the save and queue_high_priority_refresh on \
               handlers.rs run_detached's task, so they finish for a client that hangs up \
               once the body is read, as SaveLyricAsync takes no token) → ferrofin-core \
               lyric_manager.rs save_lyric \
               (decode_stream_text, parse_by_format on the format as given, save_targets \
               with save_extension, try_save_to_files)",
        date: "2026-11-11",
        divergences: &[
            "An upload with no Content-Length (a chunked body) is read and saved; upstream \
         tests Request.ContentLength and answers every chunked upload 400 \"No lyrics \
         uploaded\". Jellyfin bug not ported.",
            "A body past Kestrel's 30,000,000-byte default (MAX_UPLOAD_BODY_BYTES, the same \
         cap) is a 413 once the item, the empty-body and the extension checks pass, where \
         upstream reads it too; upstream's ExceptionMiddleware maps no \
         BadHttpRequestException, so Kestrel's \"request body too large\" reaches the \
         client as a plain-text 500. Jellyfin bug not ported.",
            "The 400 (a nil item id, an empty body, a file name without an extension, or a format \
             no parser reads) and 404 (no such item, or one the caller may not see) bodies are \
             Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Audio/{itemId}/Lyrics",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "DeleteLyrics",
        ferrofin: "handlers/lyrics.rs delete_lyrics (require_item: GetItemById's 400 for a \
               nil id; the delete and run_item_refresh on handlers.rs run_detached's task, so \
               they finish for a client that hangs up, as DeleteLyricsAsync's \
               RefreshMetadata(CancellationToken.None) does) → ferrofin-core lyric_manager.rs \
               delete_lyrics",
        date: "2026-11-11",
        divergences: &[
            "The 400 (nil item id) and 404 (no such item, or one the caller may not see) bodies \
         are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Audio/{itemId}/RemoteSearch/Lyrics",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "SearchRemoteLyrics",
        ferrofin: "handlers/lyrics.rs search_remote_lyrics (require_item: GetItemById's 400 \
               for a nil id) → ferrofin-core lyric_manager.rs search_lyrics \
               (search_request_for, search_request, search_provider)",
        date: "2026-11-11",
        divergences: &[
            "The 400 (nil item id) and 404 (no such item, or one the caller may not see) bodies \
         are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Audio/{itemId}/RemoteSearch/Lyrics/{lyricId}",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "DownloadRemoteLyrics",
        ferrofin: "handlers/lyrics.rs download_remote_lyrics (RequiredRouteString lyricId: \
               ConvertEmptyStringToNull, then [Required]; require_item: GetItemById's 400 for \
               a nil id; the download and queue_high_priority_refresh on handlers.rs \
               run_detached's task, so they finish for a client that hangs up, as \
               DownloadLyricsAsync gets CancellationToken.None) → ferrofin-core \
               lyric_manager.rs download_lyrics (fetch_remote, save_targets, \
               try_save_to_files)",
        date: "2026-11-11",
        divergences: &[
            "The 400 (nil item id) and 404 (no such item, one the caller may not see, or no \
         lyric for the id) bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Providers/Lyrics/{lyricId}",
        upstream_file: "Jellyfin.Api/Controllers/LyricsController.cs",
        upstream_method: "GetRemoteLyrics",
        ferrofin: "handlers/lyrics.rs get_remote_lyrics (RequiredRouteString lyricId: \
               ConvertEmptyStringToNull, then [Required]) → ferrofin-core lyric_manager.rs \
               get_remote_lyrics (fetch_remote, parse_by_format)",
        date: "2026-10-30",
        divergences: &[
            "The 404 (no provider owns the id, or it has no such lyric) body is Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Localization/Countries",
        upstream_file: "Jellyfin.Api/Controllers/LocalizationController.cs",
        upstream_method: "GetCountries",
        ferrofin: "handlers/localization.rs get_countries → ferrofin-core localization_manager.rs \
               get_countries (COUNTRIES, data/countries.json byte-equal to UPSTREAM_TAG's)",
        date: "2026-10-28",
        divergences: &[],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Branding/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/BrandingController.cs",
        upstream_method: "GetBrandingOptions",
        ferrofin: "handlers/branding.rs get_branding_options (anonymous, as the controller has \
               no [Authorize]; no parameter) → ferrofin-core configuration_manager.rs \
               get_branding (read_named_kept: GetConfiguration<BrandingOptions>(\"branding\")) → \
               the BrandingOptionsDto projection, SplashscreenLocation left out, nulls omitted \
               as JsonDefaults' WhenWritingNull does → login_buttons and with_login_buttons over \
               SsoManager::login_buttons (ferrofin-extensions sso/login_buttons.rs)",
        date: "2026-11-20",
        divergences: &[
            "While the Single Sign-On plugin (Ferrofin's own: Jellyfin has no sign-in through an \
         identity provider) is enabled with ShowLoginButton on, a usable public URL and at least \
         one enabled provider, LoginDisclaimer is the stored text, a blank line, then one \
         \"Sign in with\" <form> per provider between <!-- ferrofin:sso-login-buttons --> \
         marker comments, for every client (D7 and D17 of the OIDC sign-in milestone). In \
         every other case, a plugin configuration that does not read included, the body is \
         the stored configuration's, unchanged, as upstream's. Deliberate.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Branding/Splashscreen",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetSplashscreen",
        ferrofin: "handlers/branding.rs get_splashscreen (only tag and format are bound; \
               !SplashscreenEnabled is a 404 unless the caller is an administrator; \
               resolve_splashscreen_path: SplashscreenLocation when that file exists, else \
               {DataPath}/splashscreen.png, else a 404; is_file is File.Exists, false for a \
               directory, stat'd through tokio::fs) → handlers/images.rs \
               ImageQuery::splashscreen (no sizes, quality 90, and none of the DLNA \
               headers, as GetSplashscreen passes GetImageResult none) → serve_image_file \
               (GetImageResult: ProcessImage on every request, so a format the client's \
               output formats do not list is re-encoded) → ferrofin-drawing processor.rs \
               process_image. Measured on 12.4 with a BMP and a PNG splashscreen, as an \
               administrator: plain and If-Modified-Since",
        date: "2026-11-05",
        divergences: &[
            "Age, Last-Modified on a 304 and the If-Modified-Since check count from the \
         splashscreen file's modification time. Upstream's ItemImageInfo carries no \
         DateModified, so a splashscreen served as stored has an Age counted from \
         0001-01-01 and answers any If-Modified-Since with a 304, and a client that cached \
         one never sees its replacement. Jellyfin bug not ported.",
            "The 404 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Branding/Splashscreen",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "UploadCustomSplashscreen",
        ferrofin: "handlers/branding.rs upload_splashscreen → handlers/image_upload.rs \
               (try_get_image_extension_from_content_type → ferrofin-model mime_types.rs \
               to_extension, decode_base64) → the write and the save on handlers.rs \
               run_detached's task, so a client that hangs up once the body is in stops \
               neither, as upstream's CancellationToken.None copy and synchronous save",
        date: "2026-10-28",
        divergences: &[
            "The body is decoded in full before anything is written, and the location is \
         recorded only after the file is: a body the decoder rejects is a 400 that changes \
         nothing. Upstream records the new SplashscreenLocation first and decodes while \
         copying, so invalid base64 fails mid-copy with a 500 (FormatException), and any \
         write failure leaves the recorded location pointing at a missing or truncated \
         file. FromBase64Transform also silently drops a trailing partial group (fewer \
         than four characters): an unpadded or short padded final group (`aGk`, `aG=`) \
         loses its last bytes, and a third `=` or a partial group after the padding is \
         ignored. Ferrofin decodes the final group in full and refuses the other two with \
         a 400. Jellyfin bugs not ported.",
            "The body is read as UTF-8 text before the Content-Type is checked, so a body \
         that is not UTF-8 is the extractor's 400 whatever its type; upstream checks the \
         type first and fails such a body with a 500 while decoding. Jellyfin bug not \
         ported.",
            "A body past Kestrel's 30,000,000-byte default (MAX_UPLOAD_BODY_BYTES, the same \
         cap) is a 413; upstream's ExceptionMiddleware maps no BadHttpRequestException, so \
         Kestrel's \"request body too large\" reaches the client as a plain-text 500. \
         Jellyfin bug not ported.",
            "The 400 (a Content-Type that is not an image type) body is Ferrofin's error shape, \
         not upstream's JSON string. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Users/AuthenticateByName",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "AuthenticateUserByName",
        ferrofin: "handlers/users.rs authenticate_by_name, authenticate, login_failure, \
               authentication_result → ferrofin-core session_manager.rs authenticate_internal \
               (AuthenticateNewSessionInternal), admit_session → user_manager.rs \
               authenticate_user (UserManager.AuthenticateUser) with ensure_sign_in_allowed \
               (its disabled, remote and schedule checks), authentication_providers_for \
               (GetAuthenticationProviders(User)), authenticate_with_providers \
               (AuthenticateLocalUser) and apply_external_administrator; a 401 or 403 \
               answers as ExceptionMiddleware does \
               outside Development, the same on a live 12.4 for each refusal. Compared: user \
               lookup and lock, provider order and selection by the saved id \
               (AuthenticationManager::id, GetType().FullName), the warning naming the user \
               and the saved id when no enabled provider has it (InvalidAuthProvider then \
               refuses the sign-in), the provider's canonical username, the new-user \
               policy (saved with update_policy, which announces UserUpdated: the push, \
               then the device check, as UpdatePolicyAsync does), the saved provider id, \
               the disabled, remote and schedule checks, \
               the failure counter and lockout, the device and session limits, token \
               rotation (device_manager.rs query_devices for DeviceManager.GetDevices: the \
               user's rows for the device id in Id order, then Logout(Device) of each) and \
               session activity, and that upstream has no login rate limit. \
               The UserDto and SessionInfoDto \
               builders are shared with other routes and not compared here. User, compared on \
               2026-11-15 (gl-1719), is user_manager.rs get_user_dto of the user \
               authenticate_internal signed in, as upstream's is GetUserDto of the user it \
               holds; it reads the database where upstream's reads memory, so it is built \
               before the token is minted and a read error fails the sign-in with nothing \
               minted, as a store error elsewhere in the sign-in fails it upstream. The \
               minted Devices row, compared on 2026-11-26 (gl-1600), is the Device \
               constructor's: one instant in DateCreated, DateModified and \
               DateLastActivity, and IsActive never set (0). The AuthenticationFailed \
               entry's text, compared on 2026-11-26 (gl-429) with AuthenticationFailedLogger, \
               is FailedLoginAttemptWithUserName and LabelIpAddressValue in the server's \
               UICulture (LocalizationManager format_server_localized, \
               GetServerLocalizedString with string.Format), whatever the request's culture, \
               the same on a live 12.4 set to de",
        date: "2026-11-05",
        divergences: &[
            MALFORMED_ACTIVITY_TEMPLATE,
            CLIENT_STRINGS_CUT,
            "User reads the database (the user's permissions, preferences, access schedules \
         and profile image) where upstream's GetUserDto reads the user it holds in memory, \
         so a read error there answers 500 with nothing minted; upstream cannot fail at that \
         step. Ferrofin keeps users in the database, not in memory (no domain-object \
         hierarchy, CLAUDE.md).",
            "The 400 (no client identity, an empty username) and 500 bodies are Ferrofin's error \
         shape, not upstream's. Fix path: gl-666.",
            "MaxActiveSessions counts the user's sessions in the pool, as upstream \
         (SessionManager.cs Sessions.Count), but the pool ends a session with no WebSocket that \
         plays nothing once it is idle past session_idle_hours (the GET /Sessions row), so \
         stale HTTP-only sessions stop counting then; upstream counts them until the server \
         restarts. Owner decision (gl-1267, 2026-11-05).",
            "Ferrofin's login backoff (owner decisions on gl-1099; upstream has no rate limit): \
         past login_backoff_attempts failures an account's and a client address's next \
         attempts wait, from 1 s doubling to login_backoff_max_delay_secs. An address that \
         would wait longer is answered as a wrong password without its password being \
         checked; an account only waits. The backoff never disables an account.",
            "An authentication provider reports the user's administrator flag in its result \
         (ProviderAuthenticationResult.administrator) and the user manager applies it \
         (UserManager::apply_external_administrator), never demoting the last administrator: \
         that sign-in succeeds, the user stays one and a warning is logged. Upstream's LDAP \
         plugin writes the flag itself through UpdateUserAsync, which has no such guard. No \
         built-in provider reports a flag. \
         Owner decision (2026-11-01). Like UpdateUserAsync, applying it announces nothing (no \
         UserUpdated push, no device check), so an administrator a provider demotes keeps \
         the devices their policy refuses signed in until a later policy save or rename, as \
         upstream does (gl-1191 asks the owner whether to keep that).",
            "A provider may say a password it refuses never counts toward lockout \
         (AuthenticationManager::counts_failed_passwords, read for the provider the account \
         names, enabled or not): such a refusal answers the usual 401 and leaves \
         InvalidLoginAttemptCount and the enabled flag alone, where upstream's AuthenticateUser \
         counts every refused password. Only the Single Sign-On extension's provider says so, \
         since it refuses every password of the accounts it owns; the built-in providers and \
         LDAP-Auth count as upstream does, and the login backoff still paces the caller. \
         Owner decision (D20 of the OIDC sign-in milestone, 2026-11-20).",
            "Every failed login writes the dashboard's AuthenticationFailed entry, where upstream \
         publishes AuthenticationRequestEventArgs only for a wrong password: an exception from \
         AuthenticateUser (an unknown user, a disabled account) or a device or session-limit \
         refusal skips it, so those attempts never reach the Alerts feed. Jellyfin bug not \
         ported; whether to keep it is an owner decision, gl-1981.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/Users/AuthenticateWithQuickConnect",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "AuthenticateWithQuickConnect",
        ferrofin: "handlers/users.rs authenticate_with_quick_connect, login_failure, \
               quick_connect_user, authentication_result → ferrofin-core \
               quick_connect_manager.rs get_authorized_request (the result authorize_request \
               stored); the fallback to the stored User compared on 2026-11-15 (gl-1719) \
               against QuickConnectManager.GetAuthorizedRequest",
        date: "2026-11-01",
        divergences: &[
            "The User member is built at the exchange, from the user as it is then, where \
         upstream returns the UserDto it snapshotted when the code was authorized, up to \
         10 minutes stale; a user deleted meanwhile, or whose DTO cannot be read, gets \
         that snapshot, as upstream answers, though its LastActivityDate can predate the \
         session's activity stamp upstream's carries (built before it). The session, \
         token and ServerId are the stored ones on both. Jellyfin bug not ported.",
            "The 404 (unknown or expired secret) body is Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/Users/ForgotPassword",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "ForgotPassword",
        ferrofin: "handlers/users.rs forgot_password (ForgotPasswordDto, extract.rs \
               RequiredString and body_parameter, ip_access.rs is_local_connection) → \
               ferrofin-core user_manager.rs start_forgot_password_process \
               (UserManager.StartForgotPasswordProcess), password_reset_provider_for \
               (GetPasswordResetProvider(User?)) → password_reset.rs \
               DefaultPasswordResetProvider (issue_reset_pin). Compared: the [Required] \
               required string EnteredUsername (missing, null, empty and whitespace are 400s \
               before the action, with Jellyfin 12.4's messages, measured), the body's \
               forgotPasswordRequest entry when it fails to bind (measured), isLocal as \
               IsLocal() || IsInLocalNetwork(ip), the warning for a request from outside the \
               local network, the user lookup, the provider chosen by the saved \
               PasswordResetProviderId among the enabled ones with the built-in fallback, the \
               PIN file written only for an existing user on the local network, its name \
               (the entered name's invariant-uppercase MD5), the 30-minute expiry, the PIN's \
               format, and the PinCode answer every caller gets",
        date: "2026-11-02",
        divergences: &[
            "After a local request for an existing user, upstream saves the user unchanged \
         (UpdateUserAsync), which deletes and re-adds their access schedules, so each one's \
         Id in UserPolicy.AccessSchedules changes. Ferrofin saves nothing. Jellyfin bug not \
         ported.",
            "The 500 body (a PIN file that cannot be written) is Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/Users/ForgotPassword/Pin",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "ForgotPasswordPin",
        ferrofin: "handlers/users.rs forgot_password_pin (ForgotPasswordPinDto, extract.rs \
               RequiredString and body_parameter) → ferrofin-core user_manager.rs \
               redeem_password_reset_pin (UserManager.RedeemPasswordResetPin), redeem_with → \
               password_reset.rs \
               DefaultPasswordResetProvider (redeem_reset_pins), change_password (which \
               writes the UserPasswordChanged activity entry). Compared: the [Required] \
               required string Pin (missing, null, empty and whitespace are 400s before the \
               action, with Jellyfin 12.4's \
               messages, measured), the body's forgotPasswordPinRequest entry when it fails \
               to bind (measured), every provider asked in order whether enabled or not, \
               the first success answered, an expired record deleted, the PIN compared \
               ordinally with its dashes removed, the password set to the PIN as entered, \
               the UserPasswordChanged activity entry (UserPasswordChangedWithName in the \
               server's UICulture, gl-429), the record removed once the password \
               is saved, a record whose user is gone or that reads as null a 404, and no \
               match a 404",
        date: "2026-11-02",
        divergences: &[
            "A PIN that no built-in record matches is offered to each extension's \
         password-reset provider in turn. Upstream's DefaultPasswordResetProvider is \
         registered before every plugin's and throws ResourceNotFoundException when nothing \
         matches, so RedeemPasswordResetPin never reaches a plugin's provider. Jellyfin bug \
         not ported.",
            "The built-in provider reads every record before it changes any password, so an \
         unreadable record fails the request with nothing reset. Upstream resets each match as \
         it walks the directory, so the matches before the failing record (in directory \
         order) are applied and their files deleted. Jellyfin bug not ported.",
            "The 404 (no provider redeemed the PIN) and 500 bodies are Ferrofin's error shape, \
         not upstream's. Fix path: gl-666.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/QuickConnect/Initiate",
        upstream_file: "Jellyfin.Api/Controllers/QuickConnectController.cs",
        upstream_method: "InitiateQuickConnect",
        ferrofin: "handlers/quick_connect.rs initiate → ferrofin-core quick_connect_manager.rs \
               try_connect (make_room, draw_free_code, generate_code, generate_secret)",
        date: "2026-12-24",
        divergences: &[
            "A drawn code that a pending request already holds is drawn again; upstream \
         TryConnect's `_currentRequests[code] = result` overwrites the other device's \
         request, so authorizing that code would pair the wrong device. Jellyfin bug not \
         ported. With all 900,000 codes pending, which the limits below prevent, Initiate \
         would fail with 500.",
            "Each remote IP holds at most FERROFIN_QUICK_CONNECT_PENDING_PER_IP (default 10) \
         unauthorized requests, an IPv6 address counting by its /64, and the server at most \
         FERROFIN_QUICK_CONNECT_PENDING_TOTAL (default 128). The next Initiate drops that \
         IP's oldest, or the server's, whose poll then gets 404 as an expired one does; \
         authorized requests are exempt. Upstream has no cap (owner decisions 2026-10-20, \
         2026-12-23 and 2026-12-24).",
            CLIENT_STRINGS_CUT,
            "The 400 (a missing DeviceId, Device, Client or Version) and 401 (Quick Connect \
         disabled) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/LiveTv/ListingProviders",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "AddListingProvider",
        ferrofin: "handlers/live_tv.rs add_listing_provider, which ends with \
               queue_guide_refresh once the provider is stored (the DELETE \
               /LiveTv/TunerHosts row's) → ferrofin-livetv manager.rs \
               save_listing_provider (ListingsBackend::of, validate_xmltv, \
               store_listing_provider) → schedules_direct.rs SchedulesDirect::validate \
               (ListingsManager.SaveListingProvider, XmlTvListingsProvider.Validate, \
               SchedulesDirect.Validate)",
        date: "2026-11-26",
        divergences: &[
            "An XMLTV provider with no Path, or a null one, is a 400; upstream's Validate \
         dereferences the null path and answers a NullReferenceException 500 (an empty or \
         blank Path is the FileNotFoundException 404 on both). Jellyfin bug not ported.",
            "Schedules Direct's /token body is serialized, so a username with a quote or a \
         backslash stays valid JSON; upstream concatenates it into the body raw. Jellyfin \
         bug not ported.",
            "SchedulesDirect.GetTokenInternal logs the session token at info; Ferrofin never \
         logs the password, its hash or the token. Jellyfin bug not ported.",
            "A null EnabledTuners or ChannelMappings is saved and answered as the empty list, \
         and a null category list (answered without the member, as upstream does) reads \
         back as its default keywords: the values upstream reads back from livetv.xml after \
         a restart. Until then upstream keeps the null, so GET /System/Configuration/livetv \
         omits the member (and so does upstream's own answer, for the two lists), mapping \
         the guide dereferences a null ChannelMappings (a NullReferenceException), and with \
         EnableAllTuners off the tuner check calls Contains on a null EnabledTuners (an \
         ArgumentNullException). Jellyfin bug not ported.",
            "A null element in a list (\"EnabledTuners\":[null], \"ChannelMappings\":[null] or \
         a category list) is saved, answered and kept through livetv.xml as upstream keeps \
         it, but read as enabling no tuner, matching no category and mapping no channel; \
         upstream's guide mapping and channel-mapping options dereference a null \
         ChannelMappings element once a listed tuner channel's lookup reaches it, and its \
         channel-mapping save always does (a NullReferenceException). Jellyfin bug not \
         ported.",
            "Ahead of the pin (gl-2136), from jellyfin/jellyfin#18048, in no release yet: a \
         save that validates the login or the lineup fails while Schedules Direct says it is \
         offline, and fails when Schedules Direct refuses to add the lineup, which v12.4 only \
         logs. When the status check learns that the account is refused, a save that \
         validates only the lineup is a 401 that says why; upstream's is a 400 for the \
         missing token. A save that validates neither asks nothing, as in v12.4; #18048 logs in for \
         the status check there too.",
            "The 400 (an XMLTV provider with no Path, a Schedules Direct save missing its \
             Username, Password or ListingsId), 401 (Schedules Direct refuses the login) and 404 \
             (an unknown or missing Type, or an XMLTV file that is not there) bodies are \
             Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["outbound-http", "task-queue"],
    },
    Verified {
        method: "delete",
        path: "/LiveTv/ListingProviders",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "DeleteListingProvider",
        ferrofin: "handlers/live_tv.rs delete_listing_provider (RequireAdmin, \
               Policies.RequiresElevation; id as string?, other query values ignored) → \
               ferrofin-livetv manager.rs delete_listing_provider (the row whose Id equals id \
               ignoring case, as OrdinalIgnoreCase over ids both servers mint as 32 hex \
               digits; xmltv_cache.rs XmlTvCache::invalidate, for an id of exactly those 32 \
               digits, as InvalidateListingsProviderCache's Guid.TryParseExact(id, \"N\"), \
               whose in-memory EPG channel cache has no counterpart to clear; \
               spawn_recording_folders, as the livetv configuration's \
               NamedConfigurationUpdated) (ListingsManager.DeleteListingsProvider). A missing, \
               empty or unknown id deletes nothing, and the answer is 204 either way. The \
               provider's airings stay listed until the refresh's clean-up drops them \
               (GuideManager.CleanDatabase). Then queue_guide_refresh, the DELETE \
               /LiveTv/TunerHosts row's",
        date: "2026-11-27",
        divergences: &[],
        refs: &["task-queue"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/ListingProviders/Lineups",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetLineups",
        ferrofin: "handlers/live_tv.rs get_lineups → ferrofin-livetv manager.rs get_lineups \
               (ListingsBackend::of, provider_channels: xmltv_cache.rs XmlTvCache::get_xml; \
               with no copy cached, a local file or directory that is not there is a 404 \
               through fetch.rs missing_file_is_not_found, an empty Path a 400) → \
               schedules_direct.rs \
               SchedulesDirect::get_lineups (ListingsManager.GetLineups, \
               XmlTvListingsProvider.GetLineups and GetXml, ExceptionMiddleware.GetStatusCode, \
               SchedulesDirect.GetHeadends)",
        date: "2026-11-17",
        divergences: &[
            "An XMLTV guide declaring an encoding name the WHATWG labels know but .NET's \
         encoding table does not (iso8859-9, iso88599, x-cp1254, …) is decoded by the \
         WHATWG encoding; upstream's XmlReader refuses the name, so the guide is unreadable \
         and Lineups answers 500. Fix path: gl-939.",
            "An XMLTV guide using an undeclared namespace prefix is read, where upstream's \
         XmlReader refuses it (500); a <tv> that held programmes but no channel, followed by \
         something not well-formed, is unreadable here (500) where upstream's GetChannels \
         stops at </tv> and answers []; and prefixed channel elements are matched by local \
         name. Fix path: gl-942.",
            "A blank id is a 404 whatever the type; upstream calls \
         GetProvider(type).GetLineups(null, …), which is a 404 for an unknown type but \
         dereferences the null provider (500) for xmltv and SchedulesDirect. Jellyfin bug \
         not ported.",
            "The country and postal code are percent-encoded into Schedules Direct's \
         headends query; upstream concatenates them raw, so a value holding `&` or `#` \
         changes the query. Jellyfin bug not ported.",
            "Ahead of the pin (gl-2136), from jellyfin/jellyfin#18048, in no release yet: while \
         Schedules Direct says it is offline the answer is a 500 that says so, and the \
         headends are not asked for. #18048 answers a 401 for the rest of that hour.",
            "An XMLTV provider with no Path (only an adopted livetv.xml stores one) is read \
         from a stale cached copy; upstream's GetXml dereferences the null Path before it \
         falls back to one (a NullReferenceException 500). With no copy cached both answer \
         500. Jellyfin bug not ported.",
            "An XMLTV guide at a .gz or .gzip URL that its server sends with \
         Content-Encoding: gzip, which the HTTP client decodes as upstream's \
         AutomaticDecompression does, is read, as is any such URL whose body does not start \
         with gzip's magic number; upstream's UnzipIfNeededAndCopy runs GZipStream over \
         those bytes, logs the failure and then fails the download as empty, so the guide \
         is not read, or stays stale where an older copy is cached. Jellyfin bug not ported.",
            "The 400 (an empty Path) and 404 (a blank id, no such provider, or a \
         local XMLTV file or directory that is not there) bodies are Ferrofin's error shape, \
         not upstream's. Fix path: gl-666.",
        ],
        refs: &["outbound-http"],
    },
    Verified {
        method: "post",
        path: "/LiveTv/TunerHosts",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "AddTunerHost",
        ferrofin: "handlers/live_tv.rs add_tuner_host → ferrofin-livetv manager.rs \
               save_tuner_host (tuner_host::find_host, guide_repository::existing_config_id, \
               TunerHost::validate, guide_repository::store_tuner_host), then \
               queue_guide_refresh (TunerHostManager.SaveTunerHost, M3UTunerHost.Validate, \
               HdHomerunHost.Validate)",
        date: "2026-10-28",
        divergences: &[
            "An M3U tuner without a Url, or with a null one, is a 400; upstream's \
         M3uParser.GetListingsStream dereferences the null Url and answers a \
         NullReferenceException 500. Jellyfin bug not ported.",
            "The 404 (an unknown or missing tuner Type, or an M3U playlist file that is not \
         there) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["outbound-http", "task-queue"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Channels",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetLiveTvChannels",
        ferrofin: "handlers/live_tv.rs get_channels (items.rs resolve_user_opt, \
               program_dto_options, add_current_program) → ferrofin-livetv manager.rs \
               get_channels (user_restrictions; guide_repository.rs listed_channel_rows: \
               only the lineup channels whose item is stored, the user's parental \
               restrictions, isMovie/isSeries over the stored channel item's columns and \
               isKids/isNews/isSports over its Kids/News/Sports tags, ordered over that \
               item in SQL: GetInternalChannels' list (the sortBy keys in sortOrder, \
               IsFavoriteOrLiked descending first for enableFavoriteSorting, SortName \
               ascending appended whatever was asked) through manager.rs push_apply_order \
               (ApplyOrder: Default dropped, Name after a leading SortName, \
               SeriesDatePlayed to SortName) and push_item_sort_key (OrderMapper, StartDate \
               the item's column), so SortName is the stored one byte-wise and Name is \
               CleanName (gl-1681); channel_user_data; projection.rs filter_channel_rows, \
               remove_fields; channel_entity → DtoService get_base_item_dtos, which runs \
               add_channel_info: CurrentProgram from one query_program_rows read of the page's \
               airings, projected by program_dtos over the stored programme items) \
               (RequestHelpers.GetUserId, LiveTvManager.GetInternalChannels, \
               BaseItemRepository.TranslateQuery, RemoveFields, AddChannelInfo)",
        date: "2026-11-26",
        divergences: &[
            "type keeps the channels of that ChannelType, as the parameter documents; \
         upstream's GetInternalChannels never passes LiveTvChannelQuery.ChannelType on and \
         lists every channel. Jellyfin bug not ported.",
            "isFavorite and isLiked with no user (an API key naming none) match no channel \
         when true and every channel when false, enableFavoriteSorting sorts nothing, and a \
         user-data sortBy key but DatePlayed sorts on SortName, as /Items does; upstream's \
         TranslateQuery and OrderMapper dereference the null user (filter.User!.Id) and \
         fail the request. Jellyfin bug not ported.",
            "CurrentProgram is the airing whose guide row is on now, so a programme's EndDate \
         changed on its item (POST /Items/{itemId}) does not change which airing is picked; \
         upstream's AddChannelInfo queries the stored items. Fix path: gl-1997.",
            "The 403 (another user's id without the administrator role) body is Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering", "user-data", "guide-programme-items"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Recordings",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetRecordings",
        ferrofin: "handlers/live_tv.rs get_recordings (items.rs resolve_user_opt, \
               program_dto_options, RemoveFields' four fields; recording_folder_items, \
               GetRecordingFoldersAsync as GET /LiveTv/Recordings/Folders reads it, every \
               library holding a location for no user; an empty page for no folder; \
               InternalItemsQuery with set_user: MediaTypes Video, Recursive, AncestorIds the \
               folders, IsFolder and IsVirtualItem false, DateCreated descending, \
               enableTotalRecordCount, isMovie and isSeries as the Movie and Episode kinds, \
               isSports and isKids as their genres; isInProgress=true drops limit, adds Tags \
               and keeps the page's files LiveTvManager::active_recording_paths names, \
               counting them; LibraryManager::query_items; DtoService get_base_item_dtos with \
               IsVisible) → ferrofin-core dto_service.rs build_dto's recording rewrite \
               (as_recording_in_progress) → ferrofin-livetv manager.rs \
               add_info_to_recording_dto (active_recording_at; guide_repository.rs \
               channel_row, channel_image_tags) (RequestHelpers.GetUserId, \
               LiveTvManager.GetRecordingsAsync, GetEmbyRecordingsAsync, \
               GetRecordingFoldersAsync, RemoveFields, DtoService.GetBaseItemDto, \
               AddInfoToRecordingDto, RecordingsManager.GetActiveRecordingInfo)",
        date: "2026-11-25",
        divergences: &[
            "A request with no user (an API key naming none, or an administrator naming an \
         account that does not exist) lists the files under every recording folder, as GET \
         /LiveTv/Recordings/{recordingId} answers the same request for each, while GET \
         /LiveTv/Recordings/Folders answers it an empty list; upstream's \
         GetEmbyRecordingsAsync answers an empty page for a null user. Deliberate: API keys \
         are exempt from the library rule gl-1091 made a hard boundary.",
            "The recording folders are GET /LiveTv/Recordings/Folders' folders, with that \
         row's divergences: no channel's folder, and a location resolved to the libraries \
         holding it from their configured locations.",
            "A recording in progress reports CompletionPercentage as how far through its \
         padded window it is, from 0 to 100; upstream divides the elapsed ticks by the end \
         date's ticks since the year 1 (pct /= end), a figure that stays near 0. Jellyfin \
         bug not ported.",
            "The 403 (another user's id without the administrator role) body is Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Recordings/{recordingId}",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetRecording",
        ferrofin: "handlers/live_tv.rs get_recording (RequireLiveTvAccess; items.rs \
               resolve_user_opt, RequestHelpers.GetUserId; the nil id the user root folder, \
               LibraryManager::get_user_root_folder, else get_item_by_id_for_user, \
               GetItemById(id, user), any item the user may open, a 404 otherwise; DtoService \
               get_base_item_dto with DtoOptions::with_all_fields, new DtoOptions()) → \
               ferrofin-core dto_service.rs build_dto's recording rewrite \
               (as_recording_in_progress) → ferrofin-livetv manager.rs \
               add_info_to_recording_dto (DtoService.GetBaseItemDto, \
               AddInfoToRecordingDto)",
        date: "2026-11-25",
        divergences: &[
            "The 403 (another user's id without the administrator role) body is \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "delete",
        path: "/LiveTv/Recordings/{recordingId}",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "DeleteRecording",
        ferrofin: "handlers/live_tv.rs delete_recording (RequireLiveTvManagement; a nil id is \
               GetItemById's ArgumentException, a 400; get_item_by_id_for_user, \
               GetItemById<BaseItem>(id, User.GetUserId()): a missing or hidden item is a \
               404; LiveTvManager::delete_recording_file → ferrofin-livetv manager.rs \
               cancel_recording and the file's removal; LibraryManager::delete_item with \
               DeleteFileLocation = false; LiveTvManager::forget_recordings) \
               (LibraryManager.DeleteItem)",
        date: "2026-11-25",
        divergences: &[
            "A recording's file (one a capture is writing, or under a recording folder) is \
         deleted before its item, after a capture still writing it is stopped; upstream \
         deletes the item only (DeleteFileLocation = false), so the file stays, a capture \
         goes on writing it, and the next scan lists the recording again. Any other item, \
         and everything beside a recording's file, is deleted as upstream deletes it. Kept \
         from Ferrofin's delete before recordings were library items, which removed the \
         recording's file.",
            "The 400 body (a nil id) is Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Programs",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetLiveTvPrograms",
        ferrofin: "handlers/live_tv.rs get_programs (ProgramsQuery::into_parts: parse_csv_uuids, \
               parse_pipe_strings, parse_csv_enums_lenient, query_parse.rs parse_order_by, \
               program_dto_options; items.rs resolve_user_opt) → query_programs_inner (the \
               StartDate default order, the librarySeriesId block) → ferrofin-livetv \
               manager.rs get_programs (stored_series_timer for seriesTimerId, \
               user_restrictions, program_rows_query (the stored programme item joined by \
               id) over push_program_filters, push_program_order over push_apply_order \
               and push_item_sort_key, push_program_paging, the PROGRAM_COUNT total, \
               projection.rs remove_fields, program_dtos → program_items_by_id (the page's \
               programme items in one ItemRepository retrieve_items read; projection.rs \
               program_entity for an airing with none) and dto_service.rs \
               get_base_item_dtos, apply_program_info, add_recording_info → \
               scheduled_timers_for over dvr_repository.rs scheduled_timers_for_programs, \
               timer_program_ids, apply_recording_info, then series_timers_by_name over \
               dvr_repository.rs series_timer_series_ids for a programme its timer gave no \
               series timer) (RequestHelpers.GetUserId, RequestHelpers.GetOrderBy, \
               DtoExtensions.AddAdditionalDtoOptions, LiveTvManager.GetPrograms, \
               LibraryManager.QueryItems, BaseItemRepository.TranslateQuery and ApplyOrder, \
               OrderMapper, RemoveFields, DtoService.GetBaseItemDtos, AddInfoToProgramDto, \
               AddRecordingInfo, GetTimersInternal, DefaultLiveTvService.GetTimersAsync, \
               GetSeriesTimersInternal)",
        date: "2026-11-26",
        divergences: &[
            "With no user (an API key), sortBy PlayCount, IsFavoriteOrLiked, IsPlayed or \
         IsUnplayed sorts by SortName, as /Items does; upstream's OrderMapper reads the \
         missing user's id (query.User!.Id), which throws. Jellyfin bug not ported.",
            "The isNews, isKids and isSports filters, the genres filter (by name; genreIds \
         reads the stored item), the librarySeriesId name scope and the minEndDate, \
         maxEndDate, hasAired and isAiring windows match the guide table, so a programme's \
         tags, genres, name or EndDate changed on its item (POST /Items/{itemId}) does not \
         change what they keep, though an edited EndDate shows in the DTO; upstream's \
         TranslateQuery filters the stored items. Fix path: gl-1997.",
            "A malformed id in channelIds or genreIds is a 400; upstream's \
         CommaDelimitedCollectionModelBinder drops it. Fix path: gl-884.",
            "The 403 (another user's id without the administrator role) body is Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[
            "access-filtering",
            "images",
            "paging-sort",
            "guide-programme-items",
        ],
    },
    Verified {
        method: "post",
        path: "/LiveTv/Programs",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetPrograms",
        ferrofin: "handlers/live_tv.rs post_programs (GetProgramsDto::into_parts, its four \
               dates through json::datetime::server_local_option: EF's \
               DateTimeKindValueConverter reads one with no offset as server-local time, as \
               the GET form's query binder does; get_order_by, program_dto_options; items.rs \
               resolve_user_opt for a non-nil body UserId only) → query_programs_inner (the \
               StartDate default order, the LibrarySeriesId block) → ferrofin-livetv \
               manager.rs get_programs \
               (stored_series_timer for SeriesTimerId, user_restrictions, program_rows_query \
               (the stored programme item joined by id) over push_program_filters, \
               push_program_order over push_apply_order and push_item_sort_key, \
               push_program_paging, the \
               PROGRAM_COUNT total, projection.rs remove_fields, program_dtos → \
               program_items_by_id (the page's programme items in one ItemRepository \
               retrieve_items read; projection.rs program_entity for an airing with none) and \
               dto_service.rs get_base_item_dtos, apply_program_info, \
               add_recording_info → scheduled_timers_for over dvr_repository.rs \
               scheduled_timers_for_programs, timer_program_ids, apply_recording_info, then \
               series_timers_by_name over dvr_repository.rs series_timer_series_ids for a \
               programme its timer gave no series timer) (GetProgramsDto, \
               RequestHelpers.GetOrderBy, DtoExtensions.AddAdditionalDtoOptions, \
               LiveTvManager.GetPrograms, LibraryManager.QueryItems, \
               BaseItemRepository.TranslateQuery and ApplyOrder, OrderMapper, RemoveFields, \
               DtoService.GetBaseItemDtos, AddInfoToProgramDto, AddRecordingInfo, \
               GetTimersInternal, DefaultLiveTvService.GetTimersAsync, GetSeriesTimersInternal)",
        date: "2026-12-24",
        divergences: &[
            "A body UserId naming another user, sent without the administrator role, is a 403 \
         (the RequestHelpers.GetUserId rule GET applies); upstream's GetPrograms reads \
         body.UserId through GetUserById with no such check, so any Live TV user can list \
         the guide as another user, with that user's user data and parental restrictions. \
         Jellyfin bug not ported.",
            "With no body UserId, SortBy PlayCount, IsFavoriteOrLiked, IsPlayed or \
         IsUnplayed sorts by SortName, as /Items does; upstream's OrderMapper reads the \
         missing user's id (query.User!.Id), which throws. Jellyfin bug not ported.",
            "The isNews, isKids and isSports filters, the genres filter (by name; genreIds \
         reads the stored item), the librarySeriesId name scope and the minEndDate, \
         maxEndDate, hasAired and isAiring windows match the guide table, so a programme's \
         tags, genres, name or EndDate changed on its item (POST /Items/{itemId}) does not \
         change what they keep, though an edited EndDate shows in the DTO; upstream's \
         TranslateQuery filters the stored items. Fix path: gl-1997.",
            "The 400 (a body that does not bind) body is Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &[
            "access-filtering",
            "images",
            "paging-sort",
            "guide-programme-items",
        ],
    },
    Verified {
        method: "delete",
        path: "/LiveTv/TunerHosts",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "DeleteTunerHost",
        ferrofin: "handlers/live_tv.rs delete_tuner_host (RequireAdmin, Policies.RequiresElevation; \
               id as string?, other query values ignored) → ferrofin-livetv manager.rs \
               delete_tuner_host (the row whose Id equals id ignoring case, as \
               OrdinalIgnoreCase over ids both servers mint as 32 hex digits; \
               spawn_recording_folders, as the livetv configuration's \
               NamedConfigurationUpdated) (TunerHostManager.DeleteTunerHost, whose \
               {cache}/{id}_channels file has no counterpart to delete: no tuner's channels \
               are cached on disk). A missing, empty or unknown id deletes nothing, and the \
               answer is 204 either way. The host's channels and airings stay listed until \
               the refresh's clean-up drops them (GuideManager.CleanDatabase). Then \
               queue_guide_refresh, which the five Live TV configuration writes share → \
               TaskManager::cancel_if_running_and_queue on the RefreshGuide task's wire id \
               (TaskManager.CancelIfRunningAndQueue<RefreshGuideScheduledTask>) → \
               ferrofin-core scheduled_tasks.rs cancel (CancelIfRunning: a Running run's \
               token is cancelled, and the refresh ends where it checks it) and \
               queue_scheduled (QueueScheduledTask with new TaskOptions(): started when \
               Idle, else one run queued until the current one has ended, \
               ExecuteQueuedTasks). The run that ends last started after the last write \
               and reads what it stored, and the request waits for none of it. A registry \
               that refuses the run (the server is shutting down) is logged and the write \
               still answers; upstream's call cannot fail",
        date: "2026-11-27",
        divergences: &[],
        refs: &["task-queue"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/ChannelMappingOptions",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetChannelMappingOptions",
        ferrofin: "handlers/live_tv.rs get_channel_mapping_options (RequireAdmin for \
               RequiresElevation) → ferrofin-livetv manager.rs get_channel_mapping_options \
               (listing_provider_by_id, ListingsBackend::of, channels_for_listings_provider's \
               live read of every tuner through its host, matcher_channel, provider_channels) \
               → mapping.rs tuner_channel_mapping, epg_channel_for_tuner_channel, \
               EpgChannelData (ListingsManager.GetChannelMappingOptions, \
               GetChannelsForListingsProvider, BaseTunerHost.GetChannels, \
               GetTunerChannelMapping, GetEpgChannelFromTunerChannel, GetMappedChannel, \
               EpgChannelData, XmlTvListingsProvider.GetChannels and GetXml, \
               ExceptionMiddleware.GetStatusCode, SchedulesDirect.GetChannels). \
               A tuner channel's Id is the ChannelInfo.Id its host mints, hdhr_{GuideNumber} \
               for an HDHomeRun since gl-1751. provider_channels reads the guide through \
               xmltv_cache.rs XmlTvCache::get_xml: with no copy cached, a local file or \
               directory that is not there is a 404 (fetch.rs missing_file_is_not_found, \
               FileNotFoundException and DirectoryNotFoundException), an empty Path a 400 \
               (ArgumentException)",
        date: "2026-11-26",
        divergences: &[
            "An absent providerId, or one that names no listings provider, is a 404; \
         upstream's .First(...) throws InvalidOperationException, a 500. Jellyfin bug not \
         ported.",
            "An M3U entry with neither tvg-id nor channel-id is matched to the guide by its \
         display name (or a CUID attribute) as its TunerChannelId; upstream's is null, so its \
         match goes on to the number. Fix path: gl-751.",
            "Ahead of the pin (gl-2136), from jellyfin/jellyfin#18048, in no release yet: while \
         Schedules Direct must not be asked (no credentials, a refused login or account, an \
         offline service) the answer is an error, a 500 when it is offline and a 401 that \
         says why otherwise. #18048 answers a 401 for the rest of the offline hour, and v12.4 \
         lists no provider channels.",
            "Ahead of the pin (gl-2137), from jellyfin/jellyfin#18048, in no release yet: the \
         stations of a Schedules Direct lineup come from the cache until /status, read at most \
         every 10 minutes, gives the lineup another modified date. v12.4 downloads it for every \
         request.",
            "An XMLTV guide declaring an encoding name the WHATWG labels know but .NET's \
         encoding table does not is decoded, where upstream's XmlReader refuses it and the \
         options answer 500. Fix path: gl-939.",
            "An XMLTV guide using an undeclared namespace prefix is read, where upstream's \
         XmlReader refuses it (500); a <tv> that held programmes but no channel, followed by \
         something not well-formed, is unreadable here (500) where upstream's GetChannels \
         stops at </tv> and lists no provider channels; and prefixed channel elements are \
         matched by local name. Fix path: gl-942.",
            "A ChannelMappings saved as null reads as the empty list; upstream keeps the null \
         until a restart and, once a tuner channel is listed, dereferences it (a \
         NullReferenceException 500). A null element in it maps no channel and is always \
         left out of Mappings; upstream answers it in Mappings ([null]) when no listed tuner \
         channel's lookup reaches it, and otherwise GetMappedChannel dereferences it (the \
         same 500). Jellyfin bug not ported.",
            "An XMLTV provider with no Path (only an adopted livetv.xml stores one) is read \
         from a stale cached copy; upstream's GetXml dereferences the null Path before it \
         falls back to one (a NullReferenceException 500). With no copy cached both answer \
         500. Jellyfin bug not ported.",
            "An XMLTV guide at a .gz or .gzip URL that its server sends with \
         Content-Encoding: gzip, which the HTTP client decodes as upstream's \
         AutomaticDecompression does, is read, as is any such URL whose body does not start \
         with gzip's magic number; upstream's UnzipIfNeededAndCopy runs GZipStream over \
         those bytes, logs the failure and then fails the download as empty, so the guide \
         is not read, or stays stale where an older copy is cached. Jellyfin bug not ported.",
            "The 400 (an empty Path), 404 (no such provider, an unknown provider \
         Type, or a local XMLTV file or directory that is not there) and 500 (a guide that \
         cannot be read) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["outbound-http"],
    },
    Verified {
        method: "post",
        path: "/LiveTv/ChannelMappings",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "SetChannelMapping",
        ferrofin: "handlers/live_tv.rs set_channel_mapping (RequireAdmin for \
               RequiresElevation; SetChannelMappingDto::validation, each [Required] member \
               left out, null or blank a 400) → ferrofin-livetv manager.rs set_channel_mapping \
               (listing_provider_by_id, provider_channels, the channelMappingExists toggle, \
               store_listing_provider as SaveConfiguration, without the XMLTV cache \
               invalidation SaveListingProvider adds, channels_for_listings_provider, \
               mapping.rs tuner_channel_mapping), then, before the 404 for \
               a tuner channel no lineup has, queue_guide_refresh, the DELETE \
               /LiveTv/TunerHosts row's (ListingsManager.SetChannelMapping, \
               CancelIfRunningAndQueue<RefreshGuideScheduledTask>). The tuner list and the \
               match ladder are the ChannelMappingOptions row's, so a mapping keyed \
               hdhr_{GuideNumber} applies since gl-1751, and so is the guide read: a local \
               XMLTV file or directory that is not there, with no copy cached, is a 404, as \
               upstream's FileNotFoundException is, and queues no refresh",
        date: "2026-11-26",
        divergences: &[
            "A ProviderId that names no listings provider is a 404 before anything is stored, \
         and a TunerChannelId no tuner channel has is a 404 after the pair is stored; \
         upstream's .First(...) throws InvalidOperationException (a 500) at the same two \
         points, and both queue the guide refresh before the second. Jellyfin bug not \
         ported.",
            "An M3U entry with neither tvg-id nor channel-id is matched to the guide by its \
         display name (or a CUID attribute) as its TunerChannelId; upstream's is null, so its \
         match goes on to the number. Fix path: gl-751.",
            "Ahead of the pin (gl-2136), from jellyfin/jellyfin#18048, in no release yet: while \
         Schedules Direct must not be asked, the answer is the ChannelMappingOptions row's error. v12.4 \
         answers the row without a provider channel.",
            "The guide's channels are read before the pair is stored, so a save that cannot \
         read them stores nothing. Upstream stores the pair, then fails, and its toggle \
         removes the pair when the save is tried again. Jellyfin bug not ported.",
            "The guide's channels are read with the \
         ChannelMappingOptions row's XMLTV differences: encoding names .NET does not know \
         (gl-939) and undeclared namespace prefixes (gl-942) are read where upstream answers \
         500, a <tv> with programmes but no channel followed by something not well-formed is \
         a 500 here where upstream reads no provider channels and goes on (gl-942), prefixed \
         channel elements are matched by local name (gl-942), and an XMLTV provider with no \
         Path (only an adopted livetv.xml stores one) is read from a stale cached copy where \
         upstream's GetXml dereferences the null (a NullReferenceException 500; Jellyfin bug \
         not ported). Fix path: gl-939, gl-942.",
            "A ChannelMappings saved as null reads as the empty list; upstream keeps the null \
         until a restart, and its .Any(...) throws ArgumentNullException before anything is \
         stored (a 400). A null element in it is kept and matches nothing, where upstream's \
         .Any(...), or its .Where(...) when .Any stops at an earlier match, dereferences it \
         (a NullReferenceException) before anything is stored. Jellyfin bug not ported.",
            "An XMLTV guide at a .gz or .gzip URL that its server sends with \
         Content-Encoding: gzip, which the HTTP client decodes as upstream's \
         AutomaticDecompression does, is read, as is any such URL whose body does not start \
         with gzip's magic number; upstream's UnzipIfNeededAndCopy runs GZipStream over \
         those bytes, logs the failure and then fails the download as empty, so the guide \
         is not read, or stays stale where an older copy is cached. Jellyfin bug not ported.",
            "The 400 (a body that does not bind, or an empty Path), 404 and 500 (a \
         guide that cannot be read) bodies are Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &["outbound-http", "task-queue"],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/ItemUpdateController.cs",
        upstream_method: "UpdateItem",
        ferrofin: "handlers/item_update.rs update_item (RequireAdmin for the controller's \
               RequiresElevation; JsonBody for the [FromBody, Required] BaseItemDto into \
               UpdateItemRequest, the members UpdateItem reads; a 400 for a nil id, as \
               GetItemById(Guid.Empty) throws; the item by GetItemById(itemId, \
               User.GetUserId()), a 404 when it is missing or the caller cannot see it; the \
               item read and written, its files by the savers included, under \
               ProviderManager::lock_item_metadata, where upstream edits the cached instance a \
               refresh of it holds). isLockedChanged and \
               displayOrderChanged (a series only, OrdinalIgnoreCase, null as empty) from the \
               stored row; a series' Status checked by parse_series_status (GetSeriesStatus) \
               before any write; the cast first through LibraryManager::update_people \
               (PersonRequest::entity keeps Name, Role and Type, Unknown when absent, as the \
               new PersonInfo does) → ferrofin-core library_manager.rs update_people \
               (SupportsPeople) → people_repository.rs update_people (PeopleRepository \
               .UpdatePeople and SavePeopleMetadataAsync's person items). apply_update and \
               apply_kind_fields assign as the private UpdateItem does: Name, ForcedSortName \
               and Overview as sent; OriginalTitle, OriginalLanguage (through the setter's \
               normalize_original_language) and OfficialRating blank as null; CustomRating as \
               sent; CriticRating and CommunityRating through FiniteOrNull; IndexNumber, \
               ParentIndexNumber, ProductionYear, EndDate and PremiereDate, null clearing; \
               DateCreated only when sent; Genres, Studios and ProductionLocations \
               Distinct(OrdinalIgnoreCase), the blank locations dropped as the mapper drops \
               them; Tags, ArtistItems and AlbumArtists trimmed first; the first of Taglines; \
               SeriesName on an IHasSeries (AudioBook, Book, Episode, Season); \
               PreferredMetadataCountryCode and PreferredMetadataLanguage; DisplayOrder on a \
               series or box set; AspectRatio and Video3DFormat on a video; an episode's \
               AirsBeforeSeasonNumber, AirsAfterSeasonNumber and AirsBeforeEpisodeNumber; a \
               Live TV channel's Height when sent; IsLocked = LockData ?? false; a series' \
               RunTimeTicks, Status, and AirDays with AirTime when the days are sent; Album on \
               Audio and MusicVideo; ArtistItems on an IHasArtist and AlbumArtists on an \
               IHasAlbumArtist. Then LibraryManager::update_items (library_manager.rs: \
               SortName re-derived as the getter does, OnMetadataChanged's \
               InheritedParentalRatingValue through update_rating_scores, the ItemValues \
               re-indexed, ItemUpdated from the save), update_item_provider_ids when ProviderIds \
               is sent (SetProviderIds: the set replaced, its pairs in document order through \
               ferrofin-providers metadata_merge.rs set_provider_ids, TrySetProviderId's trim, \
               validity check and canonical names) and update_item_locked_fields when \
               LockedFields is; UpdateToRepositoryAsync(MetadataEdit) through \
               ProviderManager::update_to_repository (the metadata savers, DateLastSaved, \
               UpdateImagesAsync, the local versions); cascade_to_children for the series, \
               season and album walks \
               (rewrite_child reads and saves each child under its own metadata lock; \
               GetPropagatedRating, the child's LockedFields guarding OfficialRating and Tags, \
               the tag edit as Concat, Except and Distinct(OrdinalIgnoreCase), SeriesName and \
               SeasonName); a changed LockData onto every \
               descendant of a folder (recursive_children for GetRecursiveChildren, a box set's \
               or playlist's linked members included) through rewrite_child; last, a series \
               whose display order changed queues a FullRefresh of metadata and images with \
               ReplaceAllMetadata through LibraryManager::queue_item_refresh, routed as the \
               POST /Items/{itemId}/Refresh row routes a series → 204",
        date: "2026-12-24",
        divergences: &[
            "The item's own UpdateToRepositoryAsync runs before the cascade to its children, \
         under the item's metadata lock; upstream's UpdateItem cascades first. A failed one \
         still cascades and then answers its error, as upstream's order does. The rows \
         end the same, unless the cascade fails: the item's own row is stored by then.",
            "A series' Status that does not parse is a 400 before anything is written; \
         upstream's Enum.Parse throws ArgumentException (also a 400) only after UpdatePeople \
         wrote the cast and the series' cascade saved its seasons and episodes. Jellyfin bug \
         not ported. A number outside 0-2 and a comma-separated list of names are 400s too, \
         where Enum.Parse stores the number, or the members ORed together. Jellyfin quirk not \
         ported.",
            "A People entry whose Name is null or blank is left out and the rest of the edit \
         saved; upstream's PeopleRepository.UpdatePeople dereferences a null Name \
         (NullReferenceException, a 500 before anything is written) and credits a blank one \
         under the empty name. Jellyfin bug not ported.",
            "A Studios, ArtistItems or AlbumArtists entry with no Name is left out; upstream \
         keeps a null studio, stored and read back as an empty one, and fails the request on \
         a null artist name (i.Name.Trim(), a NullReferenceException 500 after the cast and the \
         cascade were written). Jellyfin bug not ported.",
            "The body binds only the members UpdateItem reads, so a body whose other \
         BaseItemDto members do not bind (a non-numeric string where a number belongs, an \
         unknown enum name) is applied where upstream's binder answers 400; and a null entry in Genres, \
         Tags, Taglines or ProductionLocations is the binder's 400 here, where upstream binds \
         it. Fix path: gl-2019.",
            "A DateCreated, EndDate or PremiereDate with an offset is stored as its UTC \
         instant; upstream's GetDateTime converts it to the server's local time and \
         NormalizeDateTime relabels that as UTC, so on a server not running in UTC the date is \
         stored shifted by the server's offset. Jellyfin bug not ported.",
            "A season's walk, alone or under its series, reaches the episodes of a virtual \
         season, which are stored under the series and name the season by SeasonId only, by \
         ancestry (season_episodes_of); upstream's season.Children reads only the episodes \
         whose ParentId is the season, so a virtual season's rating, tag and name edits reach \
         none of its episodes. Jellyfin bug not ported.",
            "In a library with no metadata saver list and SaveLocalMetadata off, the edit \
         writes no .nfo into the media folders, and no playlist.xml into a playlist folder in \
         one, not even over a file already there; upstream's IsSaverEnabledForItem rewrites an \
         existing .nfo on a MetadataEdit, and Playlist.IsSaveLocalMetadataEnabled always \
         writes playlist.xml (owner decisions 2026-10-17 and 2026-11-19).",
            LEGACY_LANGUAGE_CODES_DIVERGENCE,
            BOX_SET_SAVE_LOCAL_DIVERGENCE,
            "The display-order refresh is queued as POST /Items/{itemId}/Refresh queues a \
         series' refresh, so that row's differences for a series apply to it: one whose path \
         no library location covers refreshes as in no library, and the refresh waits for a \
         running scan that cannot serve it. Fix path: gl-2031, gl-2266.",
            "The 400 (a nil id, a Status that does not parse, or a body the binder cannot \
         read), 401, 403 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &[
            "access-filtering",
            "metadata-refresh",
            "metadata-providers",
            "images",
            "scan-failure-isolation",
            "trickplay",
        ],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/ContentType",
        upstream_file: "Jellyfin.Api/Controllers/ItemUpdateController.cs",
        upstream_method: "UpdateItemContentType",
        ferrofin: "handlers/item_update.rs update_item_content_type (GetItemById's 400 for a \
               nil id) → on handlers.rs run_detached's task, so the synchronous action finishes \
               for a client that hangs up → ferrofin-core library_manager.rs \
               containing_folder_path (BaseItem/Video/Playlist and the by-name \
               ContainingFolderPath overrides) → \
               configuration_manager.rs edit_configuration (Configuration.ContentTypes = types, \
               on the document read under the save lock, through ferrofin-model \
               content_type_overrides.rs with_content_type_override) → commit \
               (SaveConfiguration, as POST /Startup/Complete's row traces it) → that row's \
               listeners → 204",
        date: "2026-12-23",
        divergences: &[
            "The list is changed on the document read under the save lock, so another item's \
         override, or any server configuration save, that lands while this one waits is kept; \
         upstream builds the new list from the live one and then assigns it, so of two requests \
         at once it can drop one's override. Jellyfin bug not ported.",
            SERVER_CONFIGURATION_FOLDERS,
            SERVER_CONFIGURATION_PORT_AUTHORIZED,
            SERVER_CONFIGURATION_LISTENERS_FIRST,
            SERVER_CONFIGURATION_RESTART_PENDING,
            "The 400 (nil item id) and 404 (no such item, or one the caller may not see) bodies \
         are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/System/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/ConfigurationController.cs",
        upstream_method: "UpdateConfiguration",
        ferrofin: "handlers/config.rs update_configuration (RequireAdminWithDefault: the \
               controller's [Authorize] and the action's RequiresElevation; \
               JsonBody<ServerConfiguration>, [FromBody, Required], member names matched \
               ignoring case, an empty or null body a 400) → on handlers.rs run_detached's \
               task, so the synchronous action's save finishes for a client that hangs up → \
               ferrofin-core configuration_manager.rs update_configuration \
               (ReplaceConfiguration, under the save lock until the listeners have run) → \
               commit (a stored IsStartupWizardCompleted = true kept; IsPortAuthorized stored \
               false while the saved ports differ from those served; prepare_metadata_path: \
               ValidateMetadataPath's 404 for a changed MetadataPath that is not a directory, \
               then UpdateMetadataPath's CreateDirectory; the same for a changed CachePath, \
               ValidateCachePath, then prepare_cache_path; the atomic write of system.json, \
               upstream's system.xml; the live document swapped, with publish_key_policies, \
               set_cache_path and set_internal_metadata_path; UpdateCachePath's \
               CreateAndCheckMarker and CreateCacheDirTag in prepare_cache_path, on the cache \
               folder in use, the live one when CachePath is empty) → the listeners, for \
               ConfigurationUpdated's subscribers: ApplicationHost.OnConfigurationUpdated \
               (ferrofin-server tls.rs CertificatePathCheck for ValidateSslCertificate; commit's \
               IsPortAuthorized for the port check), LibraryManager.ConfigurationUpdated and \
               RecordConfigurationValues (ferrofin-server lib.rs wizard_change_scan_listener, \
               registered by serve_once after ensure_startup_wizard_integrity, which queues \
               queue_library_scan on its own task when IsStartupWizardCompleted changes: a \
               RefreshLibrary task run through FerrofinTaskManager::queue_library_change, \
               QueueLibraryScan's QueueScheduledTask), \
               LocalizationManager.OnConfigurationUpdated (none needed: \
               localization_manager.rs reads UICulture on each call) and \
               ProviderManager.OnConfigurationUpdated (none needed: there is no provider-list \
               cache to clear, MetadataOptions are read on each call); ConfigurationUpdating \
               has no subscriber at v12.4 → 204",
        date: "2026-12-23",
        divergences: &[
            "A stored IsStartupWizardCompleted = true is kept whatever the body says, read \
         under the save lock so a save that raced the completion cannot clear it either: no \
         save re-opens the anonymous first-time-setup routes of a server that is set up, and \
         none queues the library scan upstream's LibraryManager.ConfigurationUpdated queues \
         when a save clears the flag. Upstream's ReplaceConfiguration stores the posted value (owner \
         decision 2026-12-12).",
            SERVER_CONFIGURATION_PORT_AUTHORIZED,
            SERVER_CONFIGURATION_LISTENERS_FIRST,
            SERVER_CONFIGURATION_FOLDERS,
            "An omitted member binds to its type's zero value (false, 0, empty), not to its C# \
         initializer (QuickConnectAvailable and EnableCaseSensitiveItemIds true, MinResumePct \
         5, MaxResumePct 90, LogFileRetentionDays 3, …), and a nested object (in \
         TrickplayOptions, MetadataOptions, PathSubstitution, RepositoryInfo) that omits a \
         member that is not optional is a 400 where upstream fills in its initializer. Fix \
         path: gl-2056.",
            "A null list in MetadataOptions is a 400, as a null in any other reference member is \
         in both (upstream's implicit [Required] on its non-nullable members); upstream's \
         MetadataOptions is #nullable disable, so it stores the null and later throws in \
         EnumerableExtensions.Contains (ProviderManager, LibraryController). Jellyfin bug not \
         ported.",
            SERVER_CONFIGURATION_RESTART_PENDING,
            "A saved empty UICulture localizes the work no request started in en-US at once, as \
         upstream's startup does; upstream's LocalizationManager.OnConfigurationUpdated skips \
         an empty value, so that work keeps the culture saved before until a restart. \
         Jellyfin bug not ported.",
            "The 401 (no or bad token), 403 (not an administrator, or a remote caller without \
         remote access), 404 and 500 bodies are Ferrofin's error shape, where upstream \
         sends an empty 401 and 403 and its exception middleware's text/plain \"Error processing request.\". Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "get",
        path: "/System/Configuration/{key}",
        upstream_file: "Jellyfin.Api/Controllers/ConfigurationController.cs",
        upstream_method: "GetNamedConfiguration",
        ferrofin: "handlers/config.rs get_named_configuration (RequiredRouteString key: \
               ConvertEmptyStringToNull, then [Required]) → ferrofin-core \
               configuration_manager.rs get_named_configuration and get_encoding_options \
               (read_named, through read_named_kept for branding and encoding; \
               BaseConfigurationManager.GetConfiguration and LoadConfiguration, the seven \
               ConfigurationStore registrations) → encoding_response for encoding, the Live \
               TV manager's tuner and provider rows for livetv (ferrofin-livetv manager.rs \
               get_tuner_hosts and get_listing_providers, in the order they were added, as \
               TunerHostManager.SaveTunerHost and ListingsManager.SaveListingProvider keep \
               the arrays; gl-762), blank_for_non_administrator for livetv and network",
        date: "2026-11-26",
        divergences: &[
            "The stored document is not cached from the first load until a save: branding and \
         encoding are kept until their file's stamp changes, and the other stored documents \
         are reread on every call. So a hand-edited file applies without a restart, and a \
         document that does not parse is logged at warn once per change of the file where \
         upstream logs it at error once.",
            "A stored document that exists but cannot be read is a 500, and so is a save of \
         encoding (the one store with a validator) over it. LoadConfiguration catches every \
         exception but IOException, so upstream serves the defaults for a permission-denied \
         read (UnauthorizedAccessException, logged at error) and for a directory in the \
         file's place (File.Exists is false), and only other I/O errors fail. Jellyfin quirk \
         not ported: serving the defaults lets the next save replace a document nobody saw.",
            "database always reads as Jellyfin-SQLite without locking, the document Jellyfin \
         writes on its first start: Ferrofin has no other database provider and refuses to \
         save another (owner decision 2026-10-23).",
            "livetv's TunerHosts and ListingProviders are the Live TV manager's rows, kept in \
         the database rather than in the document; when they cannot be read the lists are \
         empty and the failure is logged.",
            "For a caller who is not an administrator, every string, list or object member of \
         livetv and network that handlers/config.rs does not list as open reads empty: today \
         a tuner's Url and UserAgent, a listing provider's \
         Username, Password, ListingsId, ZipCode, Path, UserAgent and ChannelMappings, livetv's \
         RecordingPostProcessor and RecordingPostProcessorArguments, and network's \
         CertificatePath and CertificatePassword. Upstream's plain [Authorize] serves them to \
         every signed-in user (owner decision 2026-10-23, widened by gl-1093). encoding stays \
         whole: the player reads it.",
            "The 404 body for a key no store has is Ferrofin's error shape, not upstream's \
         text/plain \"Error processing request.\" (a blank key's 400 ValidationProblemDetails \
         is upstream's, checked live). Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/System/Configuration/{key}",
        upstream_file: "Jellyfin.Api/Controllers/ConfigurationController.cs",
        upstream_method: "UpdateNamedConfiguration",
        ferrofin: "handlers/config.rs update_named_configuration (RequiredRouteString key: \
               ConvertEmptyStringToNull, then [Required]; normalize_named_configuration: \
               GetConfigurationType and Deserialize) → for branding, strip_login_buttons, \
               then ServerConfigurationManager::update_branding and the committed checks on \
               run_detached's task; otherwise save_named_configuration, on \
               handlers.rs run_detached's task so it finishes for a client that hangs up, in \
               the request's span and culture \
               (BaseConfigurationManager.SaveConfiguration: the validating store, the write \
               of {config}/{key}.json, beside system.json as GetConfigurationFile's \
               {config}/{key}.xml, the live network policy (ferrofin-networking \
               NetworkManager::update_settings: UpdateSettings, warning of each LAN or exclusion entry InitializeLan ignores \
               and logging an error for each override InitializeOverrides cannot parse, the \
               loop stopping at the first without exactly one '=' as upstream's does, then \
               PrintNetworkInformation(config, false): its seven Information lines), the \
               listeners (ferrofin-server listen.rs \
               restart_listener: the port restart of OnConfigurationUpdated, with \
               ferrofin-core configuration_manager.rs set_ports_changed and \
               revoke_port_authorization, its clear and save of IsPortAuthorized), the committed \
               checks for ApplicationHost.OnConfigurationUpdated) → for livetv \
               LiveTvManager::create_recording_folders (ferrofin-livetv recording_folders.rs: \
               RecordingsManager.OnNamedConfigurationUpdated, which the Live TV manager's tuner \
               and provider saves run too, as upstream's save of livetv does)",
        date: "2026-11-26",
        divergences: &[
            "database is refused with a 400: Ferrofin has no other database provider (owner \
         decision 2026-10-23).",
            "A branding LoginDisclaimer is saved without the Single Sign-On sign-in buttons \
         GET /Branding/Configuration appends (the block between its \
         <!-- ferrofin:sso-login-buttons --> markers and the blank line before it), as \
         POST /System/Configuration/Branding saves it. Ferrofin's own: upstream has no such \
         block.",
            "livetv's TunerHosts and ListingProviders are the Live TV manager's rows, kept in \
         the database, so lists in a posted document are stored with it but neither add nor \
         change a tuner or a provider.",
            "A null list in livetv (TunerHosts, ListingProviders, MediaLocationsCreated, or a \
         provider's EnabledTuners or ChannelMappings) is saved as the empty list, the value \
         upstream reads back from livetv.xml after a restart; until then upstream keeps the \
         null and its GET omits the member.",
            "The save answers once CreateRecordingFolders has finished, where upstream's async \
         void handler runs alongside it. It still cannot fail the save.",
            "The first CreateRecordingFolders on a data directory forgets the \
         MediaLocationsCreated entries that are not recording folders instead of removing \
         them from their libraries: adoption carries that list over but not the recording \
         paths, so upstream's rule would delete the library holding the recordings.",
            "A network save whose BaseUrl changes the base URL this lifetime serves \
         (FERROFIN_BASE_URL outranks it) marks a restart pending, and the redirects and \
         advertised URLs keep the running value until then. Upstream's \
         OnConfigurationUpdated flags no restart for BaseUrl, while its redirect middleware \
         and GetLocalApiUrl read the new value at once and its mount keeps the old one \
         (owner decision on gl-555).",
            "A network save marks a restart pending, as OnConfigurationUpdated does, when the \
         ports it resolves to differ from the ports this lifetime listens on. Resolving \
         differs from upstream's raw comparison in three ways: --port/FERROFIN_PORT and \
         FERROFIN_HTTPS_PORT outrank InternalHttpPort and InternalHttpsPort (owner decision \
         on gl-554); a saved port at its default (8096, 8920) leaves config.toml's, as an empty \
         BaseUrl does (gl-554's fix, reading the owner's precedence); and equal saved ports \
         are reset to the defaults first, as ApplicationHost.Init does, where upstream flags a \
         restart that changes nothing for a save of two equal ports. Upstream's guard on a \
         running port of 0 (the ports not read yet) needs no counterpart: the listener is \
         registered once the ports are resolved. Its guard on IsPortAuthorized is not \
         ported: the restart is flagged whenever the ports differ. That matches upstream's \
         once-per-lifetime flag, since IsPortAuthorized is set at every boot and a raised \
         restart flag stays raised, except after a client saved IsPortAuthorized false with \
         no restart pending, where upstream announces no restart for a port change that \
         needs one. Jellyfin bug not ported.",
            "When a network save changes a port served, IsPortAuthorized is cleared and saved, \
         as OnConfigurationUpdated does, but on a task of its own (a configuration listener \
         may not save), so it may still read true for a moment after the save answers; \
         upstream's NamedConfigurationUpdated handler saves it before.",
            "An unparsable PublishedServerUriBySubnet entry is logged with its URL cut to \
         scheme, host and port (docs/conventions/LOGGING.md rule 5), where upstream logs the \
         entry whole.",
            "The 400 and 500 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["task-queue", "body-limits"],
    },
    Verified {
        method: "post",
        path: "/System/Configuration/Branding",
        upstream_file: "Jellyfin.Api/Controllers/ConfigurationController.cs",
        upstream_method: "UpdateBrandingConfiguration",
        ferrofin: "handlers/config.rs update_branding_configuration (RequireAdminWithDefault: \
               RequiresElevation; JsonBody<BrandingOptionsDto>: [FromBody, Required] through \
               JsonDefaults' converters, member names matched ignoring case, an empty or null \
               body a 400) → on handlers.rs run_detached's task, so the synchronous action's \
               save finishes for a client that hangs up, in the request's span and culture: \
               ferrofin-core configuration_manager.rs get_branding \
               (GetConfiguration(\"branding\"), which keeps SplashscreenLocation) → the DTO's \
               LoginDisclaimer, CustomCss and SplashscreenEnabled over it → handlers/branding.rs \
               strip_login_buttons → update_branding (SaveConfiguration(\"branding\", …): the \
               atomic write, then the listeners) → run_committed_checks. Every spelling of \
               POST /System/Configuration/branding reaches it, jellyfin-web's \
               updateNamedConfiguration('branding') included, as ASP.NET prefers this literal \
               route to Configuration/{key}",
        date: "2026-11-20",
        divergences: &[
            "A LoginDisclaimer holding the Single Sign-On sign-in buttons \
         GET /Branding/Configuration appends (the block between its \
         <!-- ferrofin:sso-login-buttons --> markers, and the blank line before it, in \\n \
         line breaks as jellyfin-web 12.4 sends them, or \\r\\n) is saved without them, so \
         jellyfin-web's branding page, which saves the text it was served, never stores the \
         buttons (D7 of the OIDC sign-in milestone). Ferrofin's own: upstream has no such \
         block.",
            "The 404 and 500 bodies (a store that cannot be read or written, or a committed \
         check that fails) are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Recordings/Folders",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetRecordingFolders",
        ferrofin: "handlers/live_tv.rs get_recording_folders (resolve_user_opt, then \
               LiveTvManager.GetRecordingFoldersAsync: FindByPath, IsVisibleStandalone and \
               GetCollectionFolders over VirtualFolderManager::library_folders) → \
               ferrofin-livetv recording_folders.rs recording_folders \
               (RecordingsManager.GetRecordingFolders)",
        date: "2026-10-30",
        divergences: &[
            "No channel's folder is added (GetChannelsInternalAsync with IsRecordingsFolder): \
         Ferrofin has no channel plugins, by design.",
            "A request with no user (an API key without userId, or a userId naming no account) \
         answers an empty list. Upstream reads user.Id and fails with a 500; Jellyfin bug not \
         ported.",
            "A location resolves to the libraries holding it from their configured locations, \
         not through FindByPath's stored Folder row, compared ignoring case. So a new library \
         is answered before its first scan created that row, and so is a location no scan has \
         stored under a larger library.",
            "SortName compares ordinally rather than through OrderBy's culture comparer.",
            "The 403 (another user's id without elevation) body is Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Timers/{timerId}",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetTimer",
        ferrofin: "handlers/live_tv.rs get_timer (RequiredRouteString: a blank timerId is a 400) → \
               find_timer (LiveTvManager.GetTimer: GetTimers with TimerQuery.Id, then the first \
               whose Id equals timerId ignoring case; none is 200 null, unchecked as upstream) → \
               ferrofin-livetv manager.rs get_timers_matching (get_timers, \
               DefaultLiveTvService.GetTimersAsync: every timer but a Completed one; \
               ferrofin-traits live_tv.rs filter_timers) → build_timer_dto for each \
               (LiveTvDtoService.GetTimerInfoDto: program_row_for_timer and program_dtos, over \
               the stored programme item, with DtoOptions::default and no user for ProgramInfo, GetBaseItemDto(program, new \
               DtoOptions()) with AddInfoToProgramDto, then TimerId and Status unless Cancelled \
               or Error, SeriesTimerId, and for a series timer's timer fill_images, \
               FillImages(BaseItemDto, …) by the timer's name and the programme's \
               ExternalSeriesId over first_with_image, item_images and image_tag; \
               guide_repository.rs channel_row and manager.rs channel_image_tags for ChannelName and \
               ChannelPrimaryImageTag, none without the channel; RunTimeTicks from the window; \
               ProgramId as GetInternalProgramId(info.ProgramId) through derive_program_id over \
               the stored listing id, as stored without one)",
        date: "2026-11-26",
        divergences: &[
            "A series timer's timer whose name is blank runs no lookup by name, so its \
         ProgramInfo takes no Thumb or Backdrop from a library series, and without a listings \
         series id no Primary from a guide programme; upstream's FillImages then filters on \
         nothing and takes the library's first series with a Thumb and the guide's first \
         programme with a Primary. Fix path: gl-1790, an owner decision.",
            "The 400 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "guide-programme-items"],
    },
    Verified {
        method: "delete",
        path: "/LiveTv/Timers/{timerId}",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "CancelTimer",
        ferrofin: "handlers/live_tv.rs cancel_timer (RequiredRouteString) → find_timer \
               (LiveTvManager.CancelTimer's GetTimer: none is a 404) → ferrofin-livetv \
               manager.rs cancel_timer → cancel_timer_internal (DefaultLiveTvService.\
               CancelTimerAsync → CancelTimerInternal(id, false, true): Cancelled and manual, \
               deleted without a SeriesTimerId, else kept; raise_timer_event TimerCancelled only \
               when the status was not already Cancelled (statusChanging); disarm_timer and \
               cancel_recording for RecordingsManager.CancelRecording) → relay_timer_events, to \
               the sessions of the users holding EnableLiveTvAccess (RecordingNotifier.SendMessage: \
               ferrofin-core session_manager.rs send_message_to_sessions_with_permission)",
        date: "2026-12-25",
        divergences: &[
            "A timer cancelled between its fire and the start of its capture, or as a failed \
         capture is about to retry, stays cancelled and is not recorded (update_uncancelled_timer \
         in start_capture and settle_timer); a showing of a series timer keeps its Cancelled \
         entry when nothing was recorded. Upstream's RecordStream puts the timer back \
         (OnStarted's and the retry's AddOrUpdate) and records it, and its Delete drops that \
         entry, so the next guide refresh schedules the showing again. Jellyfin bug not ported.",
            "TimerCancelled carries the timer's own Id, as Ferrofin's TimerCreated does. \
         Upstream's default service relays its external id for both \
         (OnEmbyTvTimerCancelled, OnEmbyTvTimerCreated), so jellyfin-web's onTimerCancelled \
         clears only a card its own TimerCreated push marked, never one rendered with the \
         programme's TimerId (cardBuilder's data-timerid). Jellyfin bug not ported.",
            "The 404 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Timers",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetTimers",
        ferrofin: "handlers/live_tv.rs get_timers (TimersQuery: channelId, seriesTimerId, \
               isActive, isScheduled) → ferrofin-livetv manager.rs get_timers_matching \
               (LiveTvManager.GetTimers: get_timers, DefaultLiveTvService.GetTimersAsync's every \
               timer but a Completed one; ferrofin-traits live_tv.rs filter_timers: isActive as \
               InProgress, isScheduled as New, channelId and seriesTimerId compared as GUIDs, \
               ordered by StartDate) → build_timer_dto for each \
               (LiveTvDtoService.GetTimerInfoDto: program_row_for_timer and program_dtos, over \
               the stored programme item, with DtoOptions::default and no user for ProgramInfo, GetBaseItemDto(program, new \
               DtoOptions()) with AddInfoToProgramDto, then TimerId and Status unless Cancelled \
               or Error, SeriesTimerId, and for a series timer's timer fill_images, \
               FillImages(BaseItemDto, …) by the timer's name and the programme's \
               ExternalSeriesId over first_with_image, item_images and image_tag; \
               guide_repository.rs channel_row and manager.rs channel_image_tags for ChannelName and \
               ChannelPrimaryImageTag, none without the channel; RunTimeTicks from the window; \
               ProgramId as GetInternalProgramId(info.ProgramId) through derive_program_id over \
               the stored listing id, as stored without one)",
        date: "2026-11-26",
        divergences: &[
            "A guide refresh keeps a timer whose programme left the guide while its capture starts \
         or runs, and one that is over while its capture starts (refresh_timer). Upstream's \
         RefreshTimers deletes both, and they are gone from the list until the capture's next \
         AddOrUpdate. Jellyfin bug not ported.",
            "A channelId or seriesTimerId that is no GUID matches no timer; upstream's new Guid \
         throws a FormatException, a 500. Jellyfin bug not ported.",
            "A seriesTimerId naming the id an empty series timer id hashes to (the new-timer \
         defaults' Id) matches no timer; upstream hashes each timer's empty SeriesTimerId to \
         that id (GetInternalSeriesTimerId), so it lists every timer of no series timer. \
         Jellyfin bug not ported.",
            "A series timer's timer whose name is blank runs no lookup by name, so its \
         ProgramInfo takes no Thumb or Backdrop from a library series, and without a listings \
         series id no Primary from a guide programme; upstream's FillImages then filters on \
         nothing and takes the library's first series with a Thumb and the guide's first \
         programme with a Primary. Fix path: gl-1790, an owner decision.",
        ],
        refs: &["images", "guide-programme-items"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/Timers/Defaults",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetDefaultTimer",
        ferrofin: "handlers/live_tv.rs get_default_timer (TimerDefaultsQuery: \
               empty_as_none_uuid, so an empty or blank programId is none; a nil one is \
               GetItemById's 400) → ferrofin-livetv manager.rs get_new_timer_defaults \
               (LiveTvManager.GetNewTimerDefaults and GetNewTimerDefaultsInternal: \
               ferrofin-traits live_tv.rs new_timer_defaults for \
               DefaultLiveTvService.GetNewTimerDefaultsAsync, with live_tv_options' padding; for \
               a programme, program_row for its channel, start, RecordNewOnly and \
               SkipEpisodesInLibrary from IsRepeat, ProgramId and ExternalProgramId, and \
               program_items_by_id for the stored item's Name, Overview and EndDate, the guide \
               row's without one; then GetSeriesTimerInfoDto's FillImages(dto, program.Name, \
               null) through fill_images: first_with_image, item_images and image_tag)",
        date: "2026-11-26",
        divergences: &[
            "A programId that does not parse is the binder's 400; upstream's new Guid throws a \
         FormatException, a 500. Jellyfin bug not ported.",
            "A programId naming no programme (an unknown id, or another kind of item) answers \
         the standing defaults; upstream dereferences the null programme or fails the cast, \
         a 500. Jellyfin bug not ported.",
            "Without a programId, or for a programme whose title is blank, the defaults carry \
         no artwork; upstream's FillImages with no name filters on nothing and gives them the \
         library's first series' Thumb, Backdrop and Primary. Fix path: gl-1790, an owner \
         decision.",
            "ChannelName comes from the lineup table, so a channel's name changed on its item \
         (POST /Items/{itemId}) is not shown; upstream takes it from GetProgram's DTO, whose \
         AddInfoToProgramDto reads the channel item. Fix path: gl-1997.",
            "The 400 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "guide-programme-items"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/SeriesTimers",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetSeriesTimers",
        ferrofin: "handlers/live_tv.rs get_series_timers (SeriesTimersQuery: sortBy, \
               sortOrder, Ascending when absent) → ferrofin-livetv manager.rs get_series_timers \
               (LiveTvManager.GetSeriesTimers: dvr_repository.rs series_timer_rows; \
               sort_series_timers, Priority then the name, else the name, names compared by \
               ferrofin-util numeric_collation.rs invariant_numeric_cmp, SortExtensions' \
               invariant-culture NumericOrdering comparer, a null name first; \
               build_series_timer_dto for each: the channel's current name from \
               guide_repository.rs channel_row, none without a channel, ProgramId as \
               GetInternalProgramId(info.ProgramId) through derive_program_id over the \
               stored listing id (as stored without one), and GetSeriesTimerInfoDto's \
               FillImages(dto, info.Name, info.SeriesId) through fill_images with the stored \
               SeriesId: first_with_image, item_images and image_tag)",
        date: "2026-11-15",
        divergences: &[
            "A series timer whose name is blank runs no lookup by name: it takes no Thumb or \
         Backdrop from a library series, and its Primary only from an airing of its listings \
         series. Upstream's FillImages then filters on nothing and takes the library's first \
         series' Thumb, Backdrop and Primary. Fix path: gl-1790, an owner decision.",
        ],
        refs: &["images"],
    },
    Verified {
        method: "get",
        path: "/LiveTv/SeriesTimers/{timerId}",
        upstream_file: "Jellyfin.Api/Controllers/LiveTvController.cs",
        upstream_method: "GetSeriesTimer",
        ferrofin: "handlers/live_tv.rs get_series_timer (RequiredRouteString: a blank timerId \
               is a 400; find_series_timer, LiveTvManager.GetSeriesTimer: GetSeriesTimers \
               with a default query, then the first whose Id equals timerId ignoring case; \
               none is a 404) → \
               ferrofin-livetv manager.rs get_series_timers (as GET /LiveTv/SeriesTimers: \
               series_timer_rows, build_series_timer_dto with ProgramId derived from the \
               stored listing id (as stored without one), and fill_images)",
        date: "2026-11-15",
        divergences: &[
            "A series timer whose name is blank runs no lookup by name: it takes no Thumb or \
         Backdrop from a library series, and its Primary only from an airing of its listings \
         series. Upstream's FillImages then filters on nothing and takes the library's first \
         series' Thumb, Backdrop and Primary. Fix path: gl-1790, an owner decision.",
            "The 400 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["images"],
    },
    Verified {
        method: "post",
        path: "/Users/{userId}/Policy",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "UpdateUserPolicy",
        ferrofin: "handlers/users.rs update_user_policy (ferrofin-model UserPolicy's serde \
               default constructor_policy: new UserPolicy()'s values for a member the body \
               leaves out; policy_validation: UserPolicy's [Required(AllowEmptyStrings = false)] \
               provider ids; load_user: GetUserById's 400 for a nil id) → ferrofin-core \
               user_manager.rs update_policy_guarded (save_policy: UserManager.UpdatePolicyAsync \
               behind ferrofin-traits policy_update_refusal; announce_user_updated: its \
               UserUpdatedEventArgs and OnUserUpdated → ferrofin-core user_updated.rs, \
               UserUpdatedNotifier then DeviceAccessHost) → session_manager.rs \
               revoke_user_tokens",
        date: "2026-11-02",
        divergences: &[
            "The three guards (the last administrator, an administrator disabled, the last \
         enabled user) are read inside the transaction that saves, and a newly disabled \
         user's tokens are revoked once it committed. Upstream counts from its user cache \
         before saving and revokes first, so two concurrent saves could both pass a guard and \
         leave the server without an administrator or an enabled user. Jellyfin bug not \
         ported.",
            "Because the revocation waits for the guarded save, it comes after the save's \
         UserUpdated push and device check: a newly disabled user's open sessions hear \
         UserUpdated just before they are signed out, where upstream's are already gone when \
         UpdatePolicyAsync publishes. Their end state is the same.",
            "The 400 (nil user id), 403 (a guard refused) and 404 (unknown user) bodies are \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Users",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "GetUsers",
        ferrofin: "handlers/users.rs get_users → filtered_user_dtos (the private Get with \
               filterByDevice and filterByNetwork off: IsHidden and IsDisabled through the \
               projected policy; OrderBy(u => u.Username), the current culture's comparer) → \
               ferrofin-core user_manager.rs get_user_dto (UserManager.GetUserDto: \
               build_user_policy, resolve_cast_receiver_id); strip_other_accounts",
        date: "2026-11-01",
        divergences: &[USER_FIELDS_STRIPPED, USER_LYRIC_MANAGEMENT],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Users/Public",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "GetPublicUsers",
        ferrofin: "handlers/users.rs get_public_users (Get(false, false, false, false) until \
               the wizard is done, then Get(false, false, true, true): the device from the \
               authenticated claim only, and the live network policy's remote-access filter) → \
               filtered_user_dtos → ferrofin-core user_manager.rs get_user_dto; \
               strip_other_accounts, after the filters that read Policy",
        date: "2026-11-01",
        divergences: &[USER_FIELDS_STRIPPED, USER_LYRIC_MANAGEMENT],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Users/{userId}",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "GetUserById",
        ferrofin: "handlers/users.rs get_user_by_id (RequireAuthIgnoringSchedule: \
               IgnoreParentalControl; the route id binds through extract::DotnetGuid, \
               GuidConverter's trimmed Guid.Parse; load_user: GetUserById's 400 for a nil id) → \
               ferrofin-core user_manager.rs get_user_dto; strip_other_accounts",
        date: "2026-11-08",
        divergences: &[
            USER_FIELDS_STRIPPED,
            USER_LYRIC_MANAGEMENT,
            "The 400 (a nil or malformed user id) and 404 (unknown user) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Users",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "UpdateUser",
        ferrofin: "handlers/users.rs update_user (also behind the hidden POST /Users/{userId}; \
               policy_validation for the nested Policy's [Required] provider ids; UserDto's \
               serde default for a missing Configuration; load_user: GetUserById's 400 for a \
               nil id, an API key's userId ?? User.GetUserId() included) → ferrofin-core \
               user_manager.rs rename_user (require_valid_username: ThrowIfInvalidUsername; \
               move_profile_image_on; announce_user_updated: RenameUser's \
               UserUpdatedEventArgs and OnUserUpdated → ferrofin-core user_updated.rs, \
               UserUpdatedNotifier then DeviceAccessHost), update_configuration (one writer \
               transaction, as one SaveChangesAsync; accepted_cast_receiver_id; announces \
               nothing)",
        date: "2026-11-02",
        divergences: &[
            "\"Configuration\": null skips the configuration save, where upstream dereferences \
         the null in UpdateConfigurationAsync and answers 500. Jellyfin bug not ported.",
            "A name ending in a newline (\"alice\\n\") is refused as invalid. Upstream's \
         ValidUsernameRegex ends in $, which .NET also matches before a final newline, so it \
         saves the name. Jellyfin bug not ported.",
            "A rename moves a profile image stored in the old name's directory to the new \
         name's directory, so its PrimaryImageTag changes, and a move that fails answers 500 \
         and rolls the rename back. \
         Upstream's RenameUser leaves the file where it is, and a later user given the old \
         name then overwrites the renamed user's image. Jellyfin bug not ported.",
            "The 400 (nil user id, invalid or taken name), 403 (update not allowed) and 404 \
         (unknown user) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Users/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "UpdateUserConfiguration",
        ferrofin: "handlers/users.rs update_user_configuration (also behind the hidden \
               POST /Users/{userId}/Configuration; JsonBody for the [Required] body; \
               load_user: GetUserById's 400 for a nil id, an API key's \
               userId ?? User.GetUserId() included; \
               assert_can_update_user: RequestHelpers.AssertCanUpdateUser with \
               restrictUserPreferences) → ferrofin-core user_manager.rs update_configuration \
               (UserManager.UpdateConfigurationAsync: the Users columns and the OrderedViews, \
               GroupedFolders, MyMediaExcludes and LatestItemExcludes preferences in one writer \
               transaction; accepted_cast_receiver_id: a non-empty id naming a configured \
               receiver, else the stored one is kept); no UserUpdated push, as \
               UpdateConfigurationAsync raises no event",
        date: "2026-10-29",
        divergences: &[
            "The 400 (nil user id), 403 (update not allowed) and 404 (unknown user) bodies are \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Users/Password",
        upstream_file: "Jellyfin.Api/Controllers/UserController.cs",
        upstream_method: "UpdateUserPassword",
        ferrofin: "handlers/users.rs update_user_password (also behind the hidden \
               POST /Users/{userId}/Password; JsonBody for the [Required] body; load_user: \
               GetUserById's 400 for a nil id, an API key's userId ?? User.GetUserId() \
               included; assert_can_update_user: RequestHelpers.AssertCanUpdateUser with \
               restrictUserPreferences; CurrentPw asked of a non-administrator and of an \
               administrator changing their own password) → ferrofin-core user_manager.rs \
               authenticate_user (AuthenticateUser, compared in the \
               /Users/AuthenticateByName row), reset_password and change_password \
               (UserManager.ResetPassword and ChangePassword: the user lock, the 400 for an \
               administrator's blank password, the account's provider, an empty password \
               stored as null, the UserPasswordChanged activity entry) → session_manager.rs \
               revoke_user_tokens (RevokeUserTokens: every device but the caller's token)",
        date: "2026-12-24",
        divergences: &[
            "An administrator changing their own password gives the current one whether or not \
         the request names their userId; upstream asks only when it does. Jellyfin bug not \
         ported (gl-2292).",
            "ResetPassword from a caller who is not an administrator answers 403; upstream \
         accepts it. The user can still remove the password with CurrentPw \
         and an empty NewPw. jellyfin-web offers its Reset Password button to these users \
         too; refused, it shows no message and never hides its loading spinner. Jellyfin bug \
         not ported (gl-2255).",
            "An administrator's ResetPassword revokes the user's tokens, as a change does. \
         Upstream's reset leaves them working. Jellyfin bug not ported (gl-2255).",
            "The CurrentPw check is paced by Ferrofin's login backoff (the \
         /Users/AuthenticateByName row): an address that would wait longer than the limit is \
         answered as a wrong password.",
            "The 400 (nil user id, an administrator's blank password), 403 (update or reset not \
         allowed, wrong current password) and 404 (unknown user) bodies are Ferrofin's error \
         shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/Counts",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetItemCounts",
        ferrofin: "handlers/items.rs get_item_counts (resolve_user_opt, the \
               RequestHelpers.GetUserId port) → ferrofin-core library_manager.rs \
               get_item_counts → item_count_service.rs get_item_counts \
               (scope_to_user_libraries, the LibraryManager.AddUserToQuery port; \
               ItemCountService.GetItemCounts as QueryShape::TypeCounts and \
               counts_from_type_map)",
        date: "2026-10-28",
        divergences: &[
            "isFavorite with no user (an API key without userId, or a userId naming no \
         account) is ignored and the totals are unfiltered (200); upstream's TranslateQuery \
         dereferences the null User for the favourites subquery and fails (500). Jellyfin bug \
         not ported.",
            "The 403 (a userId other than the caller's, from a caller who is not an \
         administrator) body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Auth/Keys",
        upstream_file: "Jellyfin.Api/Controllers/ApiKeyController.cs",
        upstream_method: "GetKeys",
        ferrofin: "handlers/api_key.rs get_keys (RequireAdmin, Policies.RequiresElevation) → \
               ferrofin-core api_key_manager.rs get_api_keys and to_authentication_info \
               (AuthenticationManager.GetApiKeys) → ferrofin-model security.rs \
               AuthenticationInfo, querying QueryResult::from_items",
        date: "2026-10-28",
        divergences: &[
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Auth/Keys",
        upstream_file: "Jellyfin.Api/Controllers/ApiKeyController.cs",
        upstream_method: "CreateKey",
        ferrofin: "handlers/api_key.rs create_key (RequireAdmin, Policies.RequiresElevation; \
               the query binder's non_nullable and required tables refuse an absent, empty \
               or blank app, as [FromQuery, Required] string does, and keep any other as \
               sent) → ferrofin-core api_key_manager.rs create_api_key \
               (AuthenticationManager.CreateApiKey). Compared: the ApiKey(name) row (Name \
               as sent, AccessToken Guid.NewGuid().ToString(\"N\"), DateCreated now, \
               DateLastActivity default(DateTime), stored as 0001-01-01 00:00:00), the 204, \
               and on a live 12.4 the 400 for an absent, empty or blank app, the first of \
               repeated app values, and an undeclared parameter ignored",
        date: "2026-11-26",
        divergences: &[
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Auth/Keys/{key}",
        upstream_file: "Jellyfin.Api/Controllers/ApiKeyController.cs",
        upstream_method: "RevokeKey",
        ferrofin: "handlers/api_key.rs revoke_key (RequireAdmin, Policies.RequiresElevation; \
               RequiredRouteString for [FromRoute, Required]) → ferrofin-core \
               api_key_manager.rs delete_api_key (AuthenticationManager.DeleteApiKey: the rows \
               with exactly that AccessToken, none being no error; the auth cache forgets the \
               token, where upstream reads the table on each request), then \
               handlers/websocket.rs close_deleted_api_key_sockets, both finished for a client \
               that hung up (run_detached: upstream reads no RequestAborted). Compared live with 12.4: \
               the 204, the 401 for the deleted key, and its open WebSocket",
        date: "2026-12-24",
        divergences: &[
            "The WebSockets opened with the deleted key are closed (api_key_deleted: with the \
             frame a signed-out device's get, also one whose upgrade was under way or whose \
             key cannot be looked up), and the session, which keys of one name share, ends \
             with its last socket. Upstream leaves them open and sending. Jellyfin bug not \
             ported (gl-2293).",
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Auth/Providers",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "GetAuthProviders",
        ferrofin: "handlers/session.rs get_auth_providers (RequireAdmin, \
               Policies.RequiresElevation) → ferrofin-core user_manager.rs \
               get_authentication_providers (UserManager.GetAuthenticationProviders) over the \
               built-in default and the providers compiled-in extensions register \
               (set_extension_providers). Compared: the IsEnabled filter, the Default \
               provider first and the rest by Name in the current culture, and each pair's \
               Name and Id (the provider's GetType().FullName, AuthenticationManager::id)",
        date: "2026-11-02",
        divergences: &[
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Auth/PasswordResetProviders",
        upstream_file: "Jellyfin.Api/Controllers/SessionController.cs",
        upstream_method: "GetPasswordResetProviders",
        ferrofin: "handlers/session.rs get_password_reset_providers (RequireAdmin, \
               Policies.RequiresElevation) → ferrofin-core user_manager.rs \
               get_password_reset_providers (UserManager.GetPasswordResetProviders) over the \
               built-in password_reset.rs DefaultPasswordResetProvider and the providers \
               compiled-in extensions register (set_extension_reset_providers). Compared: the \
               IsEnabled filter, the default provider first and the rest by Name in the \
               current culture, and each pair's Name and Id (GetType().FullName, \
               PasswordResetManager::id)",
        date: "2026-11-02",
        divergences: &[
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Collections",
        upstream_file: "Jellyfin.Api/Controllers/CollectionController.cs",
        upstream_method: "CreateCollection",
        ferrofin: "handlers/collection.rs create_collection (parse_csv_uuids for the \
               CommaDelimitedCollectionModelBinder ids; parentId bound and unused, as \
               upstream) → ferrofin-core collection_manager.rs create_collection \
               (CollectionManager.CreateCollectionAsync: new_box_set_folder_and_id for the \
               [boxset] folder and AddChild's path-derived id, its Path stored through \
               VirtualPathExpander::reverse as AddChild's save stores it, \
               %AppDataPath%/collections/<name> [boxset] (BaseItemMapper.Map → \
               GetPathToSave → ReverseVirtualPath), the folder claimed and the row stored \
               under box_set_folders, which a Collections scan storing the box sets of \
               the folders it found (resolve_box_set_folders, BoxSetResolver) holds too, \
               AddToCollectionAsync's refusal of an id naming no item after the box set \
               is stored, then its UpdateToRepositoryAsync(MetadataEdit) through \
               save_membership → ProviderManager::update_to_repository, whose \
               ferrofin-providers container_xml.rs ContainerXmlSaver writes the box set's \
               collection.xml (BoxSetXmlSaver, BaseXmlSaver.AddCommonNodesAsync and \
               AddLinkedChildren in local_xml.rs save_collection_xml, \
               ProviderManager.IsSaverEnabledForItem) and stamps DateLastSaved after it \
               (LibraryManager.UpdateItemsAsync)) and \
               ensure_collections_folder → collections_library.rs (EnsureLibraryFolder: \
               physical_folder for FindFolders, ensure_library for AddVirtualFolder with its \
               LibraryOptions, ensure_folder for the Folder row ValidateTopLibraryFolders \
               makes, and the new library's scan, AddVirtualFolder's StartScanInBackground, \
               queue_library_scan's RefreshLibrary task run)",
        date: "2026-11-20",
        divergences: &[
            "A missing name makes a box set with an empty name, where upstream's \
         GetValidFilename dereferences the null and answers 500. Jellyfin bug not ported.",
            "A malformed id is a 400 before anything is written, and a whitespace-only entry \
         in ids is dropped. Upstream's new Guid(x) throws a FormatException on either once \
         the box set is stored, which answers 500 and leaves it behind. Jellyfin bug not \
         ported.",
            "A second box set of one name gets a folder of its own (<name>1 [boxset]). \
         Upstream reuses the folder, so the path-derived id is the first box set's and \
         AddChild overwrites it. Jellyfin bug not ported.",
            "The 400 bodies (a malformed id, an id naming no item) are Ferrofin's error \
         shape, not upstream's. Fix path: gl-666.",
            "The first collection's box-set refresh runs in a background task \
         (refresh_full_item) rather than the High-priority refresh queue, and the new \
         library's scan is queued once it has run, where upstream queues the scan when \
         AddVirtualFolder makes the library and the refresh through QueueRefresh. \
         Upstream's slower background scan almost always loses that race; Ferrofin's \
         would win it and give the box set a Default first refresh, which takes TMDb's \
         collection name over the typed one of a create with items. The scan this create \
         queues now always follows the refresh; a membership change or an unrelated scan \
         during that refresh can still race it, as upstream (gl-1622).",
            "The new library's scan is queued behind a running scan, as a RefreshLibrary task \
         run once the running one ends; upstream's StartScanInBackground drops it when a \
         scan is running, which misses the new library when that scan listed the libraries \
         before it. Jellyfin bug not ported.",
            BOX_SET_XML_DATES_DIVERGENCE,
            BOX_SET_DISPLAY_ORDER_DIVERGENCE,
            BOX_SET_SAVE_LOCAL_DIVERGENCE,
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/Collections/{collectionId}/Items",
        upstream_file: "Emby.Server.Implementations/Collections/CollectionManager.cs",
        upstream_method: "AddToCollectionAsync",
        ferrofin: "handlers/collection.rs add_to_collection (RequireCollectionManagement for the \
               CollectionManagement policy; parse_csv_uuids for the \
               CommaDelimitedCollectionModelBinder ids) → ferrofin-core collection_manager.rs \
               add_to_collection (require_box_set, the `is not BoxSet` ArgumentException; \
               require_items, GetItemById's ArgumentException for an id naming no item, the \
               empty one included, before anything is written; the ids the box set does not \
               list yet appended once each, in order, and its LinkedChildren rewritten from 0 \
               through write_entries_in, as the save rewrites a folder's rows \
               (ItemPersistenceService.UpdateOrInsertItems), an entry whose item row is gone \
               by then skipped as the save's existingChildIds check skips it; then, only when \
               an id was new, \
               update_rating_to_items (UpdateRatingToItems, called directly), save_membership \
               (UpdateToRepositoryAsync(MetadataEdit): the collection.xml saver and \
               DateLastSaved) and the ForceSave queue_refresh at High priority)",
        date: "2026-11-26",
        divergences: &[
            "A malformed id in ids is a 400; upstream's CommaDelimitedCollectionModelBinder \
         drops it. Fix path: gl-884.",
            "ItemsAddedToCollection is not raised: nothing in the server subscribes to it, only \
         .NET plugins, which Ferrofin does not load.",
            "The 400 bodies (a malformed id, an id naming no box set or no item) are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
            BOX_SET_RATING_LOCK_DIVERGENCE,
            BOX_SET_XML_DATES_DIVERGENCE,
            BOX_SET_DISPLAY_ORDER_DIVERGENCE,
            BOX_SET_SAVE_LOCAL_DIVERGENCE,
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Collections/{collectionId}/Items",
        upstream_file: "Emby.Server.Implementations/Collections/CollectionManager.cs",
        upstream_method: "RemoveFromCollectionAsync",
        ferrofin: "handlers/collection.rs remove_from_collection (RequireCollectionManagement; \
               parse_csv_uuids) → ferrofin-core collection_manager.rs remove_from_collection \
               (require_box_set; the empty id refused, GetItemById's ArgumentException, before \
               anything is written; the rows naming any of ids dropped, an id the box set does \
               not list skipped, and the rest rewritten from 0 through write_entries_in whatever \
               was removed, as LinkedChildren.Except and the save do (an entry whose item row \
               is gone skipped, as the save's existingChildIds check skips it); \
               update_rating_to_items \
               under the rule of the refresh queued after it (MetadataService.\
               UpdateOfficialRating: a locked box set keeps its rating, a failure is logged); \
               save_membership; the ForceSave queue_refresh at High priority, always)",
        date: "2026-11-26",
        divergences: &[
            "A malformed id in ids is a 400; upstream's CommaDelimitedCollectionModelBinder \
         drops it. Fix path: gl-884.",
            "The box set takes its members' rating before the answer, under the rule of the \
         ForceSave refresh queued after it, which re-rates it again; upstream re-rates it only \
         when that refresh runs, so a read in between sees the old rating there.",
            "ItemsRemovedFromCollection is not raised: nothing in the server subscribes to it, \
         only .NET plugins, which Ferrofin does not load.",
            "The 400 bodies (a malformed id, the empty id, an id naming no box set) are \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
            BOX_SET_XML_DATES_DIVERGENCE,
            BOX_SET_DISPLAY_ORDER_DIVERGENCE,
            BOX_SET_SAVE_LOCAL_DIVERGENCE,
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Library/VirtualFolders",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "GetVirtualFolders",
        ferrofin: "handlers/library_structure.rs get_virtual_folders → ferrofin-core \
               virtual_folder_manager.rs get_virtual_folders and list_libraries \
               (LibraryManager.GetVirtualFolders(true) and GetVirtualFolderInfo: \
               is_directory for Directory.EnumerateDirectories, resolve_locations and \
               resolve_shortcut for the Locations and their culture sort, \
               read_collection_type, load_options, stored_options and \
               adopt_jellyfin_options for CollectionFolder.GetLibraryOptions and \
               LoadLibraryOptions (its defaults, its error log, its ExpandVirtualPath), \
               scan_progress for RefreshProgress and RefreshStatus; the CollectionFolder \
               row it writes through ensure_collection_folder and sync_physical_folders, \
               whose PhysicalLocationsList is the folder's path then read_locations' \
               shortcut targets in the order the folder lists them, unsorted \
               (CollectionFolder.CreateResolveArgs, FileData.GetFilteredFileSystemEntries), \
               with PhysicalFolderIds in that order (GetPhysicalFolders) and both compared \
               in order for RequiresRefresh's SequenceEqual) → ferrofin-model \
               entities_media.rs VirtualFolderInfo, configuration.rs LibraryOptions, \
               TypeOptions, ImageOption, MediaPathInfo",
        date: "2026-11-26",
        divergences: &[
            "An unreadable shortcut is logged at error the first time a listing meets it and \
         at debug while it stays unreadable; upstream logs it at error on every listing. \
         The listing runs on every dashboard load, and docs/conventions/LOGGING.md rule 1 \
         keeps a level whose volume scales with the request rate out of error.",
            "A library directory without a CollectionFolder row gets one written by the \
         listing, so ItemId, LibraryOptions and RefreshStatus are always sent; upstream \
         leaves the folder members out until its in-memory root folder's children are \
         revalidated. Ferrofin has no in-memory tree, and the row keeps the library's id \
         resolvable and a scan clear of the foreign key (owner decision 2026-10-24).",
            "A failed write of that CollectionFolder row is logged at warn and the library \
         is listed with its projected ItemId; the next listing retries the write. No row is \
         written while a library-structure change is under way: the change records its own \
         library's locations, and a later listing writes any other row.",
            "An empty .mblink is dropped; upstream filters only nulls, so it lists an empty \
         location, which names no folder. Jellyfin bug not ported.",
            "An options.json that cannot be read or parsed serves the defaults, logged at \
         error the first time a read meets it and at debug while it stays so. Upstream \
         caches the options per library and logs a parse or permission failure at error \
         once per cache fill (a library-structure change clears it), and any other I/O \
         failure (an IOException) not at all. The listing reads the file on every \
         dashboard load, and docs/conventions/LOGGING.md rule 1 keeps a level whose \
         volume scales with the request rate out of error.",
            "An adopted options.xml that cannot be read or does not convert, with no \
         options.json beside it, serves the defaults and is read again on every listing, \
         logged at error the first time a read meets it and at debug while it stays so (at \
         error again after it has converted or been removed, or after an options.json that \
         took over is gone). Upstream logs a parse or permission failure at error once per fill of its \
         options cache, which a library-structure change clears, and any other I/O failure \
         not at all; the same LOGGING.md rule applies.",
            "An adopted options.xml that converts is saved as options.json by a listing \
         outside a library-structure change; upstream reads options.xml and never writes on \
         a read. A save that fails (a read-only library folder) serves the converted options \
         and is retried on every listing, logged at warn the first time and at debug while \
         it keeps failing, until a save succeeds or an options.json appears; the same \
         LOGGING.md rule applies.",
            "An adopted options.xml element Ferrofin has no field for, or whose value does \
         not convert, keeps that field's default; the rest of the file is imported. The \
         fields are named with the file at warn the first time a read converts it and at \
         debug while it converts the same way (at warn again once what it loses changes, \
         after it has converted whole, failed or been removed, or after an options.json \
         that took over is gone). Upstream's XmlSerializer skips an unknown element without \
         logging, and a value it cannot convert fails the whole file, served as the defaults \
         and logged at error once per fill of its options cache; the same LOGGING.md rule \
         applies.",
            "The 401 and 403 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Library/VirtualFolders",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "RemoveVirtualFolder",
        ferrofin: "handlers/library_structure.rs remove_virtual_folder → finish_structure_change \
               (after_structure_change: LibraryMonitor::restart, then queue_library_scan when \
               refreshLibrary, a RefreshLibrary task run through FerrofinTaskManager::queue_library_change, \
               QueueLibraryScan's QueueScheduledTask) → ferrofin-core virtual_folder_manager.rs remove_virtual_folder \
               (LibraryManager.RemoveVirtualFolder: child_path and require_folder for \
               GetChildPath and Directory.Exists, preserve_legacy_children, the CollectionFolder \
               row deleted, remove_dir_all, prune_orphan_collection_folders for \
               ValidateTopLibraryFolders' tail) → library_monitor.rs restart and run \
               (LibraryMonitor.Stop and Start, StartWatchingPath); the removed library's \
               items go at the scan's library_scan.rs prune_orphan_locations \
               (AggregateFolder.ValidateChildren over the root's PhysicalLocations, the \
               union of the libraries' resolved locations, read by virtual_folder_manager.rs \
               locations_for_removal, where a library created with no folder adds none), \
               which first stores that list after the root's own path as the root's \
               PhysicalLocationsList (record_root_locations: CreateResolveArgs with \
               setPhysicalLocations, the libraries and their shortcuts in the order their \
               folders list them, expanded; merged into Data, written when it changed)",
        date: "2026-11-21",
        divergences: &[
            "Without refreshLibrary, upstream waits 1000 ms (Task.Delay) inside the request before \
         LibraryMonitor.Start, so its directory watchers miss the removal; Ferrofin answers at \
         once and the monitor restarts on its own task without the wait. The removal writes \
         only under the libraries root, which is not a library location, so no watcher sees it \
         either way.",
            "The monitor keeps watching while the folder is removed and restarts after; upstream \
         stops it first. For the reason above, no event of the removal reaches it.",
            "The library's CollectionFolder row is deleted and the rows of libraries whose folder \
         is gone are pruned whatever refreshLibrary says; upstream runs \
         ValidateTopLibraryFolders(removeRoot: true) only with refreshLibrary, so without it the \
         removed library's row and view stay until the next scan. Jellyfin bug not ported.",
            "With refreshLibrary the monitor is restarted too, and the full scan is queued behind a \
         running one; upstream leaves the restart to the scan's ValidateMediaLibraryInternal \
         (Ferrofin's scan does not restart the monitor) and drops the scan when one is running \
         (StartScanInBackground), which misses the removal when that scan listed the libraries \
         before it. Jellyfin bug not ported.",
            "A change the monitor was still settling when the restart came is refreshed after it; \
         upstream's Stop disposes its FileRefreshers, so that change waits for the next scan. \
         Jellyfin bug not ported.",
            "A scan deletes no removed location's folder, and leaves the root's stored \
         PhysicalLocationsList as it is, while a library shortcut resolves to no location (it \
         cannot be read, or it is empty); upstream's root leaves such a shortcut's location \
         out of its list and deletes its folder with every item under it, so one damaged \
         shortcut file deletes a library's items. Jellyfin bug not ported.",
            "A scan deletes no removed location's folder, and leaves the root's stored \
         PhysicalLocationsList as it is, while no library is configured, or while a library \
         lists no location and its options are missing, cannot be read or name a path no \
         shortcut gives; upstream reads no options there, lists what the shortcuts give and \
         deletes every folder no shortcut lists. Accepted divergence (owner decision \
         2026-11-24, gl-1929): a restore that lacks the libraries folder would otherwise read \
         as every location removed; after the last library is deleted its rows stay, unseen \
         by clients, until another library exists. A scan warns about a library that lists no \
         location and whose options do not read as empty, and says nothing while no library \
         is configured.",
            "The root's PhysicalLocationsList is stored by the scan alone, as the list that \
         scan computes. Upstream's ValidateTopLibraryFolders (a scan's opening, a library \
         added, a library removed with refreshLibrary) saves the list its previous \
         validation computed, so its stored list trails the libraries by one validation \
         (Jellyfin 12.4: the first scan after a library removed without refreshLibrary \
         still stores its location, the second drops it). Jellyfin bug not ported: a \
         returned Jellyfin that reads the list's paths in its own layout (the export's \
         rewrite, gl-1924) and lists the library folders in the same order (gl-1933) \
         computes the same list, finds it equal and saves nothing.",
            "The 404 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "get",
        path: "/Items/Filters",
        upstream_file: "Jellyfin.Api/Controllers/FilterController.cs",
        upstream_method: "GetQueryFiltersLegacy",
        ferrofin: "handlers/filter.rs get_query_filters_legacy (items.rs resolve_user_opt for \
               RequestHelpers.GetUserId and GetUserById, an id naming no account leaving no \
               user; parse_csv_enums_lenient for the comma-delimited includeItemTypes and \
               mediaTypes; is_trailer_or_program skipping GetParentItem; by_name.rs \
               resolve_parent for GetParentItem's 400s, a nil id or one naming no item, and \
               require_scope_visible; is_folder for `item is not Folder`; AncestorIds = \
               [parentId], Recursive) → ferrofin-core item_repository.rs \
               get_query_filters_legacy (LibraryManager.GetQueryFiltersLegacy: \
               top_parent_or_ancestor_scope for SetTopParentOrAncestorIds and resolve_views \
               for AddUserToQuery, query_restrictions.rs resolve for SetUser's preferences; \
               BaseItemRepository.GetQueryFiltersLegacy: distinct_years_and_ratings over \
               years_and_ratings_statement for the years and official ratings, \
               distinct_genres_and_tags over genres_and_tags_statement, or two \
               item_values_statement under an ancestor scope, for the genres and tags \
               grouped by CleanValue, MIN(Value), ordered); translate_query.rs \
               append_predicates for the TranslateQuery fields the query sets, which no \
               query-translation row covers yet (gl-1769)",
        date: "2026-12-17",
        divergences: &[
            "With a user and no parentId, upstream's GetParentItem answers the user root \
             folder, under which the libraries are linked rather than nested, so AncestorIds \
             = [user root] matches nothing and all four lists are empty; Ferrofin answers the \
             values of everything the user can see, scoped as the user's unscoped browse. \
             Jellyfin bug not ported (owner decision 2026-10-24, gl-862).",
            "With no user (an API key naming none) and no parentId, upstream scopes the \
             facets to the root folder's descendants (AncestorIds = [RootFolder]); Ferrofin \
             runs them over every item, so a value on a row in no library can be listed. Fix \
             path: gl-972.",
            "The 400 (a nil parentId, or one naming no item) and 403 (another user's id without \
             the administrator role) bodies are Ferrofin's error shape, not upstream's. Fix path: \
             gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Items/Filters2",
        upstream_file: "Jellyfin.Api/Controllers/FilterController.cs",
        upstream_method: "GetQueryFilters",
        ferrofin: "handlers/filter.rs get_query_filters (items.rs resolve_user_opt for \
               RequestHelpers.GetUserId and GetUserById, an id naming no account leaving no \
               user; is_trailer_or_program skipping GetItemById; the nil parentId's 400 and \
               require_scope_visible; parent_scope for the AncestorIds-or-Parent choice, Parent \
               as physical_children_only's strict ParentId; is_music_type_set, \
               stream_language_types, has_language_facets, and language_pairs for \
               FindLanguageInfo and OrderBy(Name) under CurrentCulture) → ferrofin-core \
               item_repository.rs get_genres / get_music_genres (item_values_with_counts, as \
               the /Genres and /MusicGenres rows), get_tag_names (BaseItemRepository.GetTagNames: \
               item_values_statement) and get_media_stream_languages_by_type \
               (GetMediaStreamLanguages: stream_language_query, stream_languages_statement, one \
               statement for both stream types), each after top_parent_or_ancestor_scope \
               (LibraryManager.SetTopParentOrAncestorIds) and AddUserToQuery \
               (scope_to_user_libraries, through resolve_views on the tag and language \
               facets); translate_query.rs append_predicates for the TranslateQuery fields these \
               queries set, which no query-translation row covers yet (gl-1769)",
        date: "2026-11-14",
        divergences: &[
            LEGACY_LANGUAGE_CODES_DIVERGENCE,
            "The 400 (a nil parentId) and 403 (another user's id without the administrator role) \
             bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Library/VirtualFolders/Name",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "RenameVirtualFolder",
        ferrofin: "handlers/library_structure.rs rename_virtual_folder (the name and newName 400s) \
               → library_id_by_name for the scan's scope → finish_structure_change \
               (after_structure_change: LibraryMonitor::restart, then queue_library_scan_scoped \
               when refreshLibrary, a RefreshLibrary task run) → ferrofin-core \
               virtual_folder_manager.rs rename_virtual_folder (child_path for GetChildPath, the 404 and 409 checks, \
               case_hop for the case-only temp hop, the preference remap for \
               ReplaceLibraryIdInUserPreferencesAsync over library_preference_repository.rs, \
               repath_collection_folder and prune_orphan_collection_folders) → \
               library_monitor.rs restart and run (LibraryMonitor.Stop and Start)",
        date: "2026-11-20",
        divergences: &[
            "The monitor keeps watching while the folder moves and restarts after; upstream stops \
         it first. The move happens under the libraries root, which is not a library location, \
         so no event of it reaches the monitor.",
            "Without refreshLibrary the restart runs at once on the monitor's own task; upstream's \
         RefreshAfterRenameAsync waits 1000 ms (Task.Delay) first, which for the reason above \
         has nothing to let settle here.",
            "With refreshLibrary a scan scoped to the renamed library runs as a RefreshLibrary task \
         run, queued behind a running one (owner decision 2026-11-20), and the monitor is \
         restarted; upstream refreshes the library's physical folders directly on a background \
         task, outside the task and beside any running scan, and never calls Start, so real-time monitoring stays off \
         until the next full scan. Jellyfin bug not ported (the missing restart).",
            "Without refreshLibrary the old library's row is repathed or deleted and orphan rows \
         pruned at once, and the listing writes the new row; upstream validates the top folders \
         only with refreshLibrary, so the old row stays while users' preferences already name the \
         new id. Jellyfin bug not ported.",
            "A case-only rename onto another library's spelling on a case-sensitive filesystem is a \
         409, and a failed second hop moves the folder back; upstream skips the conflict check \
         for a case-only rename, answers 500 from the second move and leaves the folder under its \
         temporary name. Jellyfin bug not ported.",
            "A newName that names a regular file in the libraries root is a 409; upstream's \
         Directory.Exists misses the file and the move fails with 500.",
            "When the preference remap fails after the move, the requested scan is a full one, \
         since no settled id scopes it; upstream still refreshes the renamed library.",
            "A change the monitor was still settling when the restart came is refreshed after it; \
         upstream's Stop disposes its FileRefreshers. Jellyfin bug not ported.",
            "The 400, 404 and 409 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/Library/VirtualFolders/Paths",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "AddMediaPath",
        ferrofin: "handlers/library_structure.rs add_media_path (the Name and PathInfo/Path 400s, \
               PathInfo preferred over Path) → finish_structure_change (after_structure_change: \
               LibraryMonitor::restart, then queue_library_scan when refreshLibrary, \
               a RefreshLibrary task run through FerrofinTaskManager::queue_library_change, \
               QueueLibraryScan's QueueScheduledTask) → ferrofin-core virtual_folder_manager.rs add_media_path \
               (LibraryManager.AddMediaPath and AddMediaPathInternal: the path's existence, \
               require_folder, create_shortcut for CreateShortcut, \
               remove_content_type_overrides, sync_options_to_locations for \
               SyncLibraryOptionsToLocations, save_options, record_changed_locations) → \
               library_monitor.rs restart and run (LibraryMonitor.Stop and Start)",
        date: "2026-11-20",
        divergences: &[
            "A request refused for its arguments or for a missing library or path (400, 404) \
         restarts nothing and queues no scan; upstream makes those checks inside its try, so its \
         finally still queues the requested full scan, or restarts the monitor, for a library it \
         did not change.",
            "The monitor keeps watching while the shortcut is written and restarts after it, at \
         once; upstream stops it first and starts it again after 1000 ms (Task.Delay). The \
         shortcut is written under the libraries root, which is not a library location, so no \
         event of it reaches the monitor and there is nothing for the wait to let settle.",
            "With refreshLibrary the monitor is restarted as well as the full scan queued; upstream \
         leaves the restart to the scan's ValidateMediaLibraryInternal, and Ferrofin's scan does \
         not restart the monitor.",
            "A change the monitor was still settling when the restart came is refreshed after it; \
         upstream's Stop disposes its FileRefreshers. Jellyfin bug not ported.",
            "The 400 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/Library/VirtualFolders/Paths/Update",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "UpdateMediaPath",
        ferrofin: "handlers/library_structure.rs update_media_path (the Name and PathInfo 400s; \
               no monitor restart, as upstream's) → ferrofin-core virtual_folder_manager.rs \
               update_media_path (LibraryManager.UpdateMediaPath: require_folder, load_options, \
               sync_options_to_locations for SyncLibraryOptionsToLocations, save_options, \
               record_changed_locations; the posted PathInfo is not applied, as upstream's is not) \
               → ferrofin-model configuration.rs MediaPathInfo (a missing Path binds as \"\", \
               as MediaPathInfo() sets it)",
        date: "2026-11-14",
        divergences: &[
            "The 400 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Library/VirtualFolders/Paths",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "RemoveMediaPath",
        ferrofin: "handlers/library_structure.rs remove_media_path (the name and path 400s) → \
               finish_structure_change (after_structure_change: LibraryMonitor::restart, then \
               queue_library_scan when refreshLibrary, a RefreshLibrary task run through FerrofinTaskManager::queue_library_change, \
               QueueLibraryScan's QueueScheduledTask) → \
               ferrofin-core virtual_folder_manager.rs remove_media_path (LibraryManager.RemoveMediaPath: require_folder, \
               delete_shortcut_for (every match) over resolve_shortcut and the virtual-path \
               expansion, compared with the path ignoring case, the ordinal PathInfos filter, \
               both past trailing separators, save_options, record_changed_locations) → \
               library_monitor.rs restart and run (LibraryMonitor.Stop and Start)",
        date: "2026-11-20",
        divergences: &[
            "The path is compared with each shortcut's target and each PathInfos entry past \
         their trailing separators, and every matching shortcut is deleted, as every matching \
         entry is, so no shortcut outlives its entry: a folder added with a trailing slash and \
         removed with that stored path, as jellyfin-web sends it, loses its shortcut and its \
         entry; a path that differs from the stored one only by trailing slashes removes both; \
         a folder added twice loses both shortcuts. Upstream compares the raw path with both (a \
         shortcut's target loses one trailing separator) and deletes the first matching \
         shortcut, so the first case drops the entry but keeps the shortcut, and the folder is \
         still scanned; a path stored with a slash and requested without one loses only its \
         shortcut; one stored without and requested with one changes nothing; a folder added \
         twice keeps a shortcut. Jellyfin bug not ported (gl-1871).",
            "A request for a library that does not exist (404) restarts nothing and queues no \
         scan; upstream throws inside its try, so its finally still queues the requested full \
         scan, or restarts the monitor, for an unchanged library.",
            "Shortcuts are looked for in the library folder itself; upstream also searches its \
         subfolders (GetFilePaths with recursion), where neither server writes one.",
            "The monitor keeps watching while the shortcut is deleted and restarts after it, at \
         once; upstream stops it first and starts it again after 1000 ms (Task.Delay). The \
         shortcut lives under the libraries root, which is not a library location, so no event \
         of it reaches the monitor and there is nothing for the wait to let settle.",
            "With refreshLibrary the monitor is restarted as well as the full scan queued; upstream \
         leaves the restart to the scan's ValidateMediaLibraryInternal, and Ferrofin's scan does \
         not restart the monitor.",
            "A change the monitor was still settling when the restart came is refreshed after it; \
         upstream's Stop disposes its FileRefreshers. Jellyfin bug not ported.",
            "The 404 body is Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/Library/VirtualFolders/LibraryOptions",
        upstream_file: "Jellyfin.Api/Controllers/LibraryStructureController.cs",
        upstream_method: "UpdateLibraryOptions",
        ferrofin: "handlers/library_structure.rs update_library_options (Name, else Id resolved \
               against the listing's parsed ItemId; 400 for a missing, null or all-zero Id, as \
               GetItemById(Guid.Empty) throws; 404 for an Id naming no library; then 400 for a \
               missing or null LibraryOptions, before any write) → after_structure_change \
               (LibraryMonitor::restart) → ferrofin-core virtual_folder_manager.rs \
               update_library_options (CollectionFolder.UpdateLibraryOptions: an empty or blank \
               new path refused first, then create_shortcut and remove_content_type_overrides \
               for each path not already in PathInfos, then save_options of the posted options, \
               record_changed_locations) → library_monitor.rs restart and run; ferrofin-model \
               configuration.rs MediaPathInfo (a missing Path binds as \"\")",
        date: "2026-11-14",
        divergences: &[
            "The library monitor is asked to restart after the save, so an EnableRealtimeMonitor \
         toggle or a new location is watched at once; upstream's UpdateLibraryOptions does not \
         touch the monitor, so the dashboard's real-time monitoring checkbox applies only at the \
         next library scan. Jellyfin bug not ported.",
            "A body without LibraryOptions (or with null) is a 400, \
         {\"error\":\"bad request: LibraryOptions must not be null\"}, after the library lookup \
         and before any write; upstream's request.LibraryOptions! dereference throws a \
         NullReferenceException at the same point, a 500 having written nothing. A 400 names \
         the field the client must send; a 500 says the server failed.",
            "A new PathInfo whose Path is empty or blank is a 400 before any shortcut is written. \
         Upstream also answers 400 without saving the options, but it throws inside its \
         CreateShortcut loop (ManagedFileSystem.CreateShortcut on an empty target, \
         RemoveContentTypeOverrides on a blank path after writing its shortcut), so the \
         shortcuts of the new paths before it, and a blank path's own, stay in the library \
         folder and become its locations. Jellyfin bug not ported.",
            "A Name in the body is accepted and wins over Id; UpdateLibraryOptionsDto has no Name.",
            "The 400 and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/DisplayPreferences/{displayPreferencesId}",
        upstream_file: "Jellyfin.Api/Controllers/DisplayPreferencesController.cs",
        upstream_method: "GetDisplayPreferences",
        ferrofin: "handlers/display_preferences.rs get_display_preferences \
               (RequiredRouteString displayPreferencesId and Query: ConvertEmptyStringToNull, \
               then [Required], client from query/required.json; \
               effective_user_id: RequestHelpers.GetUserId; resolve_item_id: Guid.TryParse \
               else GetMD5; index_by_name, chromecast_name, home_section_name) → ferrofin-core \
               display_preferences_manager.rs (get_display_preferences, \
               get_item_display_preferences, list_custom_item_display_preferences, \
               list_home_sections) → ferrofin-db database.rs home_sections (Order, then Id: \
               the Include(HomeSections) load order); ferrofin-model \
               dto/display_preferences_dto.rs",
        date: "2026-10-30",
        divergences: &[
            "CustomPrefs members are written in hash order, not upstream's insertion order \
         (the home sections, the scalar keys, then the stored preferences); the members and \
         values are the same.",
            "The 403 for another user's id without the administrator role is Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/DisplayPreferences/{displayPreferencesId}",
        upstream_file: "Jellyfin.Api/Controllers/DisplayPreferencesController.cs",
        upstream_method: "UpdateDisplayPreferences",
        ferrofin: "handlers/display_preferences.rs update_display_preferences \
               (RequiredRouteString displayPreferencesId and Query: ConvertEmptyStringToNull, \
               then [Required], client from query/required.json; \
               JsonBody DisplayPreferencesDto, resolve_item_id: Guid.TryParse else GetMD5, \
               take_pref/take_nullable_pref, enum_try_parse for Enum.TryParse/Enum.Parse, \
               query_parse.rs parse_dotnet_int and parse_dotnet_bool for int.Parse/bool.Parse) \
               → ferrofin-core \
               display_preferences_manager.rs (get_display_preferences, \
               get_item_display_preferences, set_custom_item_display_preferences, \
               update_item_display_preferences, update_display_preferences, \
               set_home_sections) → ferrofin-db database.rs replace_home_sections; \
               ferrofin-model dto/display_preferences_dto.rs",
        date: "2026-10-30",
        divergences: &[
            "Values upstream fails on with a 500 take the defaults here: an \
         enableNextVideoInfoOverlay that is not true/false (bool.Parse) is true, a \
         non-numeric or overflowing skip length (int.Parse) is the fallback, a homesection \
         key with a non-numeric suffix is dropped, a bare homesection key stays a custom \
         pref, a negative order falls back to None instead of indexing defaults[-1], and a \
         chromecastVersion integer outside Int32 is a 400 (Enum.Parse's OverflowException \
         is a 500 there). Jellyfin bug not ported.",
            "Every save replaces the row's HomeSection children. Upstream clears the \
         collection of an entity loaded in a disposed context and attaches it to a new \
         one, so EF inserts the new sections but never deletes the old rows: they pile up, \
         and a save without any homesection key leaves the previous layout visible to GET. \
         Jellyfin bug not ported.",
            "An invalid landing-* ViewType is logged at warn, as bad client input \
         (docs/conventions/LOGGING.md), where upstream logs it at error.",
            "The 400 for a chromecastVersion Enum.Parse refuses, the 403 for another user's id \
             without the administrator role, and the error text of a body that does not bind are \
             Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Playlists",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "CreatePlaylist",
        ferrofin: "handlers/playlists.rs create_playlist (CreatePlaylistQuery, effective_user_id) \
               → ferrofin-model playlists.rs CreatePlaylistDto (Ids through \
               json::guid::comma_delimited, JsonCommaDelimitedCollectionConverterFactory) \
               → ferrofin-core \
               collection_manager.rs FerrofinPlaylistManager::create_playlist \
               (PlaylistManager.CreatePlaylist: playlists_folder → item_persistence_service \
               playlists_folder_by_type, GetPlaylistsFolder's by-type lookup; \
               infer_media_type (a folder through first_member_media_type, \
               GetRecursiveChildren's AddChildrenToList walk over get_folder_children \
               and the folder's LinkedChildren), require_user, \
               new_playlist_folder_and_id, its Path stored through \
               VirtualPathExpander::reverse as AddChild's save stores it, \
               %AppDataPath%/playlists/<name> (BaseItemMapper.Map → GetPathToSave → \
               ReverseVirtualPath), then report_item_added for AddChild's \
               ItemAdded; playlist_items for AddToPlaylistInternal and \
               Playlist.GetPlaylistItems; write_entries_in for the save's LinkedChildren \
               rows, an entry whose item row is gone by then skipped as the save's \
               existingChildIds check skips it (ItemPersistenceService); the ForceSave \
               refresh's save through \
               ferrofin-providers container_xml.rs ContainerXmlSaver, PlaylistXmlSaver: the \
               folder's playlist.xml with BaseXmlSaver's common nodes, OwnerUserId, the \
               PlaylistItems, the Shares and PlaylistMediaType, local_xml.rs \
               save_playlist_xml)",
        date: "2026-11-26",
        divergences: &[
            "A request with neither a body nor a name query is a 400; upstream's \
         GetValidFilename(null) throws a NullReferenceException (500). Jellyfin bug not \
         ported.",
            "An empty-GUID id (`\"Ids\":[null]` or all zeros) with a media type named is \
         dropped and the playlist is created (200); upstream's GetItemById throws \
         ArgumentException inside AddToPlaylistInternal after AddChild, so it answers 400 \
         and leaves an empty playlist behind. Jellyfin bug not ported.",
            "A folder name taken by a file, or whose derived id an existing row owns, moves on \
         to the next `1`-suffixed folder; upstream's GetTargetPath checks only \
         Directory.Exists, so a file makes CreateDirectory throw (500) and a row whose \
         folder went missing is saved over. Jellyfin bug not ported.",
            "The new playlist's directory is made in {data}/playlists, where upstream \
         combines the found folder's Path; they differ only for a folder found by type away \
         from that directory, since startup keeps the folder in use there \
         (AggregateFolderStore::ensure).",
            "With no media type named, a folder whose tree-order walk finds no playable \
         member (a box set of series or video folders, whose linked folders \
         GetRecursiveChildren never looks inside; a season whose episodes are stored under \
         the series, so its Children are empty) answers with the first member of its flat \
         recursive listing, read without a user; upstream moves on to the next id, and \
         types the playlist Audio when none answers, whatever its entries. Jellyfin bug \
         not ported.",
            "A malformed id in the ids query is a 400; upstream's \
         CommaDelimitedCollectionModelBinder drops it, so an all-malformed list falls back \
         to the body's Ids. Fix path: gl-884.",
            "A user named twice in Users keeps one share, at their first entry's place, that \
         can edit when any of their entries can: the permission upstream grants \
         (Shares.Any(s => s.CanEdit && …)). Upstream stores and lists every entry, so GET \
         /Playlists/{id}/Users lists such a user once here, GET \
         /Playlists/{id}/Users/{userId} answers the combined CanEdit where upstream's \
         FirstOrDefault answers the first entry's, and DELETE \
         /Playlists/{id}/Users/{userId} removes the user's one share where upstream \
         removes only the first entry (a second one keeps sharing). Fix path: gl-949.",
            "The 400 (no name, no playlists folder, an unknown id while the media type is \
         inferred, an API key that names no user) and 403 (another user's id without the \
         administrator role) bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Playlists/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "GetPlaylist",
        ferrofin: "handlers/playlists.rs get_playlist (User.GetUserId: a nil id, an API key \
               naming no user, is a 400 as GetUserById(Guid.Empty) throws) → ferrofin-core \
               collection_manager.rs FerrofinPlaylistManager::get_playlist_access \
               (GetPlaylistForUser: GetPlaylists(userId).Where(IsVisible), else 404), \
               get_playlist_shares (Playlist.Shares) and get_playlist_item_ids \
               (GetManageableItems().Select(t => t.Item2.Id): the manual links in SortOrder, \
               repeats kept, every member listed whoever may see it, read as ids alone)",
        date: "2026-11-09",
        divergences: &[
            "A user named twice in the shares is listed once, with the combined CanEdit; \
         upstream's Shares lists every stored entry. Fix path: gl-949.",
            "A member whose stored Type names no item kind (a removed plugin's item) is listed \
         in ItemIds; upstream's ResolveLinkedChildren drops it, as GET /Playlists/{id}/Items \
         does here. Fix path: gl-1967.",
            "The 404 (no playlist the caller can see) body is Ferrofin's error shape, not \
         upstream's \"Playlist not found\" string. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Playlists/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "UpdatePlaylist",
        ferrofin: "handlers/playlists.rs update_playlist (get_playlist_access + require_edit: \
               GetPlaylistForUser and the owner-or-editing-share check) → ferrofin-model \
               playlists.rs UpdatePlaylistDto (Ids through \
               json::guid::comma_delimited::option, the same converter), \
               entities_media.rs PlaylistUserPermissions \
               (constructor defaults) → ferrofin-core collection_manager.rs \
               FerrofinPlaylistManager::update_playlist (PlaylistManager.UpdatePlaylist: \
               playlist_items for the Ids' AddToPlaylistInternal, write_entries_in for \
               the save's LinkedChildren rows (an entry whose item row is gone by then \
               skipped, as the save's existingChildIds check skips it), rename_named_item_in, \
               OpenAccess, share_playlist_in, sync_container_data_in, queue_refresh; \
               announce_updated for UpdatePlaylistInternal's \
               UpdateToRepositoryAsync(MetadataEdit) through \
               ProviderManager::update_to_repository, whose ferrofin-providers \
               container_xml.rs ContainerXmlSaver rewrites the folder's playlist.xml, \
               PlaylistXmlSaver)",
        date: "2026-11-26",
        divergences: &[
            "An empty-GUID id in Ids (`\"Ids\":[null]` or all zeros) is dropped and the other \
         ids replace the entries (204); upstream's UpdatePlaylist clears the entries and \
         saves, then GetItemById throws ArgumentException inside AddToPlaylistInternal, so \
         it answers 400 and leaves the playlist empty. Jellyfin bug not ported.",
            "Ids, Name, Users and IsPublic are saved in one transaction with the Data sync; \
         upstream saves the cleared entries before it adds the new ones and then saves the \
         rest, so a failure part way leaves a partial update. Jellyfin bug not ported.",
            "An Ids entry naming a container that holds this playlist expands that container \
         with this playlist's entries from before the update; upstream clears them first, so \
         it expands without them. The playlist's own id expands to nothing on both.",
            "When the entries change, the members are re-rated before the refresh is queued; \
         upstream re-rates them in that refresh (MetadataService's UpdateRatingToItems). The \
         ratings end the same.",
            "SavePlaylistFile has no caller: a playlist file the scan found has no owner and \
         no editing share, so an update of it is a 403 here as upstream, and no update \
         reaches a file.",
            "A user named twice in Users keeps one share, at their first entry's place, that \
         can edit when any of their entries can: the permission upstream grants \
         (Shares.Any(s => s.CanEdit && …)). Upstream stores and lists every entry, so GET \
         /Playlists/{id}/Users lists such a user once here, GET \
         /Playlists/{id}/Users/{userId} answers the combined CanEdit where upstream's \
         FirstOrDefault answers the first entry's, and DELETE \
         /Playlists/{id}/Users/{userId} removes the user's one share where upstream \
         removes only the first entry (a second one keeps sharing). Fix path: gl-949.",
            "The 404 (no playlist the caller can see) and 403 (no editing share) bodies are \
         Ferrofin's error shape, not upstream's (a \"Playlist not found\" string and an \
         empty Forbid). Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Playlists/{itemId}/Items",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "GetPlaylistItems",
        ferrofin: "handlers/playlists.rs get_playlist_items (effective_user_id: \
               RequestHelpers.GetUserId) → ferrofin-core collection_manager.rs \
               FerrofinPlaylistManager::get_playlist_items (GetPlaylistForUser and \
               GetManageableItems: manual links, in order, missing items and items of an \
               unknown stored Type out, as ResolveLinkedChildren drops what GetItemList \
               cannot deserialize, each distinct member's row read once and its entries \
               pointing at it, as ResolveLinkedChildren's byId lookup shares one BaseItem \
               between repeats), \
               then LibraryManager::filter_visible_items_standalone over those rows \
               (ItemVisibility::visible, one answer per distinct id) before the paging, as \
               upstream filters before Skip and Take (the count taken first; a negative \
               startIndex skips nothing, a negative limit takes nothing), and the page's \
               entries through tv_shows::build_dto_options + get_linked_children_dtos + the \
               PlaylistItemId tag",
        date: "2026-11-26",
        divergences: &[
            "A member the caller may not open is left out with the standalone check, which also \
         walks its library, where upstream's IsVisible reads only its rating and tags and \
         lists a member from a library the caller was not granted. An accepted divergence \
         (owner decision 2026-10-31, gl-1092): only this read and Move's index change, so \
         the stored members, Add, Create and ItemIds stay as upstream has them. It is the \
         check GET /Items?ids= uses. GET /Items?ParentId=<playlist> takes \
         Folder.GetLinkedChildren(user)'s rule (item_visibility.rs folder_children), which \
         agrees on a member of a library the caller was or was not granted and differs at \
         the edges: a member of a disabled library or a file in no library is kept here and \
         dropped there, and a member whose parent fails the caller's rating limit is dropped \
         here and kept there. This list answers as GET /Items/{id} does.",
            "The 404 (no playlist the caller can see) and 403 (another user's id without the \
         administrator role) bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "delete",
        path: "/Playlists/{itemId}/Items",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "RemoveItemFromPlaylist",
        ferrofin: "handlers/playlists.rs remove_item_from_playlist (RequiredRouteString \
               playlistId: a blank one is the binder's 400, before the GUID parse; the \
               playlist id parses through DotnetGuid, Guid.Parse and GetItemById's new Guid; \
               a caller with a user goes through get_playlist_access + require_edit: \
               GetPlaylistForUser's 404 and the owner-or-editing-share check's 403; a nil \
               caller is an API key, the one caller RequireAuth admits without a user, which \
               upstream lets past (GetIsApiKey); entryIds through \
               query_parse::parse_csv_strings, which splits on commas, drops empty entries and \
               trims each, as CommaDelimitedCollectionModelBinder does with one value) → \
               ferrofin-core collection_manager.rs \
               FerrofinPlaylistManager::remove_item_from_playlist \
               (PlaylistManager.RemoveItemFromPlaylistAsync: require_playlist_argument's \
               InvalidInput for an id naming no playlist, which the handler answers with \
               NotFound()'s ProblemDetails as the controller's catch (ArgumentException) does; \
               every entry whose item id is requested in its N form goes, all occurrences, as \
               the compare with ItemId.ToString(\"N\") does, so any other GUID spelling \
               removes nothing; update_rating_to_items, whose rating save stamps DateLastSaved \
               and announces ItemUpdated whatever was removed, and announce_entries, which \
               writes the playlist.xml from which a refresh takes the entries, for \
               UpdatePlaylistInternal's \
               UpdateToRepositoryAsync(MetadataEdit); queue_refresh with ForceSave, as \
               QueueRefresh does)",
        date: "2026-12-23",
        divergences: &[
            "An entry id names an entry in its N form in either case, as MoveItemAsync's \
         compare ignoring case does; upstream's idList.Contains compares ordinally, so an \
         upper-case id removes nothing there and answers 204. Jellyfin bug not ported.",
            "With entryIds given more than once, a value holding several ids is split like any \
         other (entryIds=A,B&entryIds=C removes A, B and C); upstream's binder takes each \
         repeated value whole, so A,B names no entry and only C is removed. Kept, as for DELETE \
         /Items: matching it would remove less than the client named (owner decision \
         2026-11-11, gl-1662).",
            "An entry whose stored Type names no item kind (a removed plugin's item) stays unless \
         it is named; upstream saves back GetManageableItems, whose ResolveLinkedChildren drops \
         it whatever was named. Kept: a plugin installed again finds its items still listed \
         (gl-1967's fix leaves stored entries alone for that reason).",
            "When no entry is named, the linked children are not written again; upstream always \
         saves them. Apart from the entry above, they are the same after it.",
            "A playlist with no ownership row, or a NULL owner in it, takes every caller as its \
         owner; upstream answers a caller who is neither its owner nor an editing share with a \
         403, or a 404 when they cannot see it. A playlist the scan found is not one of these: \
         its owner is the empty GUID, which is nobody's.",
            "A malformed playlist id is a 400; upstream's Guid.Parse (a caller with a user) and \
         new Guid (an API key) throw FormatException, which ExceptionMiddleware answers with \
         a 500. Jellyfin bug not ported.",
            "The members are re-rated before the refresh is queued; upstream re-rates them in \
         that refresh (MetadataService's UpdateRatingToItems). The ratings end the same. The \
         playlist.xml of a playlist in the data directory, whose entries no refresh reads, is \
         written by the refresh's save alone, where upstream's UpdateToRepositoryAsync runs \
         the savers once before it.",
            "An API key removing entries from a playlist the scan read from a file (.m3u, .m3u8, \
         .pls, .wpl, .zpl) changes its stored entries alone, where UpdatePlaylistInternal's \
         SavePlaylistFile writes the file again with the entries left, whatever the library's \
         settings. Ferrofin leaves the media library as it is without the library's opt-in, the \
         rule for artwork and metadata files (owner decisions 2026-10-17 and 2026-11-19). Once \
         the file is modified, the next scan reads its entries again. No user reaches it on \
         either: such a playlist has no owner and no editing share. Whether a library that \
         opted in gets the file written is open: \
         https://github.com/mangoleaf/ferrofin/issues/1703.",
            "The 403 (no editing share) and the 404 for a caller with a user (no playlist they \
         can see) bodies are Ferrofin's error shape, not upstream's (an empty Forbid and a \
         \"Playlist not found\" string). Fix path: gl-666.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "post",
        path: "/Playlists/{itemId}/Items/{itemId}/Move/{newIndex}",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "MoveItem",
        ferrofin: "handlers/playlists.rs move_item (blank_route_values playlistId and \
               itemId: ConvertEmptyStringToNull, then [Required], both in one 400; \
               newIndex bound by bind_route_number's int rules (trimmed, the 0x, # and &h \
               hex forms), a malformed one the binder's 400; the playlist id parses through \
               DotnetGuid::parse, Guid.Parse and MoveItemAsync's new Guid; \
               get_playlist_access + require_edit: \
               GetPlaylistForUser and the owner-or-editing-share check) → ferrofin-core \
               collection_manager.rs FerrofinPlaylistManager::move_item \
               (PlaylistManager.MoveItemAsync: the item id names an entry only in its N \
               form, either case, as the string compare with ItemId.ToString(\"N\") \
               ignoring case does; the first occurrence moves, the index counts the \
               caller's list, no write when it is already there) and visible_entries; \
               announce_updated for UpdatePlaylistInternal's \
               UpdateToRepositoryAsync(MetadataEdit) through \
               ProviderManager::update_to_repository, whose ferrofin-providers \
               container_xml.rs ContainerXmlSaver rewrites the folder's playlist.xml in the \
               new order, PlaylistXmlSaver",
        date: "2026-11-26",
        divergences: &[
            "The index counts the members GET /Playlists/{id}/Items gave the caller, so the \
         standalone check, library included, where upstream's accessibleChildren take \
         IsVisible alone. An accepted divergence (owner decision 2026-10-31, gl-1092). A \
         hidden member named by its id still moves, as upstream: its id comes from ItemIds, \
         not the listing.",
            "Moving down past a member hidden from the caller lands at the index asked for; \
         upstream anchors on the list before the entry is taken out \
         (DetermineAdjustedIndex) and lands one place short. Jellyfin bug not ported.",
            "An entry moved behind another entry of the same item lands at the index asked \
         for; upstream looks the entry to put it behind up by its item id (children.FindIndex) \
         and finds the first of that item. So in [A, B, A, C, D] the first A moved to 3 gives \
         [B, A, A, C, D] there and [B, A, C, A, D] here. Jellyfin bug not ported.",
            "A negative index moves the entry to the start; upstream anchors on the caller's \
         first member (Math.Max(newIndex - 1, 0)) and, with every member visible, inserts the \
         entry at 1 (DetermineAdjustedIndex(0, -1)) once it is out of the list. So in \
         [A, B, C], C moved to -1 gives [A, C, B] there and A gives [B, A, C]; a playlist's \
         only entry throws (a 400), and so does the lowest int, whose newIndex - 1 wraps (a \
         500). Jellyfin bug not ported.",
            "An index beyond the length of the caller's list goes to the end; upstream's \
         accessibleChildren[newPriorItemIndex] throws (500), as it does at any index when \
         the caller's list is empty. It throws before it looks the entry up, so an item id \
         that names no entry is a 500 there at such an index, and a 204 that moves nothing \
         here. Jellyfin bug not ported.",
            "A malformed playlist id is a 400; upstream's Guid.Parse throws FormatException, \
         which ExceptionMiddleware answers with a 500. Jellyfin bug not ported.",
            "The 400 (a malformed index), 403 (no editing share) and 404 (no playlist the \
         caller can see) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Playlists/{itemId}/Users/{userId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaylistsController.cs",
        upstream_method: "UpdatePlaylistUser",
        ferrofin: "handlers/playlists.rs update_playlist_user (the body through \
               Option<JsonBody>, as [FromBody(EmptyBodyBehavior = EmptyBodyBehavior.Allow), \
               Required] binds it: an empty body whatever the content type, or null with a \
               JSON one, binds null and is [Required]'s 400 keyed \"\" before the action; \
               with a JSON content type a blank or malformed body is the binder's 400 with \
               the parameter's entry, and any non-empty body with another content type is \
               the 415; get_playlist_access: GetPlaylistForUser for the caller, a nil \
               caller id a 400; the owner check's Forbid) → ferrofin-model playlists.rs \
               UpdatePlaylistUserDto (CanEdit bool?) → ferrofin-core collection_manager.rs \
               FerrofinPlaylistManager::add_user_to_shares (PlaylistManager.AddUserToShares: \
               require_user, GetUserById(Guid.Empty)'s 400 for a nil target; \
               item_data::share_playlist_in removes the user's share and appends one with \
               CanEdit ?? false; the Data sync and announce_updated for \
               UpdateToRepositoryAsync(MetadataEdit) through \
               ProviderManager::update_to_repository, whose ferrofin-providers \
               container_xml.rs ContainerXmlSaver rewrites the folder's playlist.xml with the \
               new Shares, PlaylistXmlSaver. UpdatePlaylistInternal's SavePlaylistFile is \
               unreachable on both: a scanned playlist file has no owner, so the owner check \
               refuses it first)",
        date: "2026-11-20",
        divergences: &[
            "A target user the playlist is hidden from (a private playlist not shared with \
         them, a parental rating limit no member passes) or one that does not exist is given \
         the share. Upstream's AddUserToShares looks the playlist up for the target user \
         (GetPlaylistForUser(request.Id, userId)), finds none and throws \
         NullReferenceException, so it answers 500 and writes nothing: only a user who can \
         already see the playlist can be added there (measured on Jellyfin 12.4.0 for a \
         private playlist and an unknown id). Jellyfin bug not ported.",
            "A user named twice in the shares has one entry here, which a re-share replaces; \
         upstream removes only the first of their entries and appends the new one, so the \
         second keeps its permission. Fix path: gl-949.",
            "The 400 (a nil target user id, an API key naming no user), 403 (not the owner) \
         and 404 (no playlist the caller can see) bodies are Ferrofin's error shape, not \
         upstream's (\"Error processing request.\", an empty Forbid and a \"Playlist not \
         found\" string). Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Environment/DirectoryContents",
        upstream_file: "Jellyfin.Api/Controllers/EnvironmentController.cs",
        upstream_method: "GetDirectoryContents",
        ferrofin: "handlers/environment.rs get_directory_contents → ferrofin-core file_system.rs \
               try_get_file_system_entries",
        date: "2026-10-30",
        divergences: &[
            "The 404 (the path is no directory) and 500 (the listing failed) bodies are \
             Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Environment/ValidatePath",
        upstream_file: "Jellyfin.Api/Controllers/EnvironmentController.cs",
        upstream_method: "ValidatePath",
        ferrofin: "handlers/environment.rs validate_path → ferrofin-core file_system.rs \
               file_exists, directory_exists, validate_writable",
        date: "2026-10-30",
        divergences: &[
            "The 400 (no body) and the writable check's 404 and 500 bodies are Ferrofin's error \
         shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Environment/Drives",
        upstream_file: "Jellyfin.Api/Controllers/EnvironmentController.cs",
        upstream_method: "GetDrives",
        ferrofin: "handlers/environment.rs get_drives → ferrofin-core file_system.rs get_drives, \
               drive_probe.rs, mount_table.rs (read_mount_table for DriveInfo.GetDrives(): \
               /proc/mounts, or on Windows GetLogicalDrives' roots with GetDriveTypeW; IsReady \
               as Directory.Exists(Name); disk_space for TotalSize, statvfs or \
               GetDiskFreeSpaceExW; Name and FullName the mount point or C:\\)",
        date: "2026-11-15",
        divergences: &[
            "A mount that does not answer in time (drive_probe.rs DRIVE_PROBE_TIMEOUT) is left \
         out of that listing, a hung one and one merely that slow, where upstream's request \
         waits for it for as long as the mount takes. Deliberate (gl-26): upstream's thread \
         pool grows, and a hung statvfs cannot be cancelled.",
            "With no readable mount table, or no mount that qualifies, the list is `/`; \
         upstream's is empty.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Environment/ParentPath",
        upstream_file: "Jellyfin.Api/Controllers/EnvironmentController.cs",
        upstream_method: "GetParentPath",
        ferrofin: "handlers/environment.rs get_parent_path (FirstTimeSetupOrElevated; path \
               [Required], so absent or blank is the query binder's 400) → ferrofin-util \
               dotnet_path.rs get_directory_name (Path.GetDirectoryName as .NET 10 has it, \
               under the host's rules: PathInternal.GetRootLength, GetDirectoryNameOffset, \
               NormalizeDirectorySeparators: /a/b/ is /a/b, a bare name \"\") and the \
               UNC-share fallback when that is null or empty; a null answer is 200 null, \
               measured on 12.4: its JSON profile formatters come before \
               HttpNoContentOutputFormatter",
        date: "2026-12-23",
        divergences: &[],
        refs: &["query-binding"],
    },
    Verified {
        method: "get",
        path: "/System/Logs",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetServerLogs",
        ferrofin: "handlers/system.rs get_server_logs → ferrofin-core file_system.rs get_files",
        date: "2026-10-30",
        divergences: &[],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/System/Logs/Log",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetLogFile",
        ferrofin: "handlers/system.rs get_log_file → ferrofin-core file_system.rs get_files, \
               open_file → handlers/streaming.rs opened_file_response",
        date: "2026-10-30",
        divergences: &[
            "A log that grows while it is read stops at the length the headers declared; \
         upstream copies to the end of the stream, past that length, which Kestrel aborts. \
         Jellyfin bug not ported.",
            "The 400 (no name), 404 (no such log, or one gone before it was opened) and 500 (one \
         that cannot be opened) bodies are Ferrofin's error shape, not upstream's (a \
         \"Log file not found.\" string for the first 404). Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/System/Endpoint",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetEndpointInfo",
        ferrofin: "handlers/system.rs get_endpoint_info (auth.rs RequireAuth) → state.rs \
               client_address (GetNormalizedRemoteIP after ForwardedHeadersMiddleware) → \
               ip_access.rs is_local_connection (HttpContextExtensions.IsLocal), state.rs \
               is_in_local_network (NetworkManager.IsInLocalNetwork)",
        date: "2026-11-10",
        divergences: &[
            "IsLocal compares the connection's local address and the client's with \
         IPv4-mapped IPv6 addresses unmapped, as the IP gate does; upstream's Equals compares \
         them as given, so a dual-stack listener's mapped local address never equals a plain \
         IPv4 client that a known proxy forwarded. Jellyfin bug not ported.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/System/Restart",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "RestartApplication",
        ferrofin: "handlers/system.rs restart_application (auth.rs RequireAdmin) → ferrofin-core \
               system_manager.rs restart → apps/ferrofin-server state.rs \
               FerrofinLifecycleController stop (SystemManager.ShutdownInternal: the restart \
               decision, ShouldRestart, with HasPendingRestart left alone), lib.rs \
               announce_shutdown (SessionManager.OnApplicationStopping), tear_down_host \
               (HlsStreamManager::shutdown, AttachmentExtractor::shutdown, \
               LiveTvManager::shutdown: Program.cs disposes the host, RecordingsManager.Dispose, \
               AttachmentExtractor.Dispose, MediaSourceManager.Dispose)",
        date: "2026-11-15",
        divergences: &[
            "The host teardown goes further than upstream's disposal (gl-141). It does five things. \
         It kills every transcode: upstream's TranscodeManager.Dispose kills no job, and each \
         dies at its own kill timer, into a transcode cache the next host has already purged. \
         It kills every attachment extraction still running and deletes the outputs it names \
         (gl-1517; a batch dump names none, as its files are named by the media): \
         upstream's AttachmentExtractor.Dispose only disposes its locks, and an extraction, \
         which runs with a token nothing cancels, finishes under the next host, whose fresh \
         locks let a request serve the half-written file or start a second ffmpeg onto it. \
         It closes every open live stream: MediaSourceManager.Dispose releases one consumer \
         per stream. It stops the pending recording timers: upstream does not dispose its \
         TimerManager. And it waits for the recordings RecordingsManager.Dispose cancels to \
         settle, which upstream does not, because here they settle into a database the host \
         closes next. No client can tell: the drain has already disconnected them all.",
            "Stricter than upstream by owner decision (gl-1103), not a gap to port: an \
         administrator or API key is required whatever the source address, as on \
         /System/Shutdown. Upstream's LocalAccessOrRequiresElevation also admits any caller \
         on the local network, with or without a token; here that caller gets 401 without \
         a token and 403 without the administrator role.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/System/Info",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetSystemInfo",
        ferrofin: "handlers/system.rs get_system_info (auth.rs FirstTimeSetupOrAuth: \
               FirstTimeSetupOrIgnoreParentalControl, FirstTimeSetupHandler then \
               DefaultAuthorizationHandler with no parental schedule: anonymous while the \
               startup wizard is incomplete, where a valid token is still held to its user's \
               remote access, and once complete 401 without a valid token or for a disabled \
               user and 403 for a user without remote access from outside the LAN) → \
               context_from_parts (the scheme and Host ForwardedHeadersMiddleware gives the \
               request, and its client address) → ferrofin-core system_manager.rs \
               get_system_info (SystemManager.GetSystemInfo) → application_host.rs \
               get_smart_api_url (GetSmartApiUrl(HttpRequest): EnablePublishedServerUriByRequest \
               read live, the request's Host with no port for the scheme's own default; else \
               the startup published URL, then ferrofin-networking manager.rs \
               get_bind_address_for_peer, GetBindAddress: the subnet overrides, the address a \
               listener pinned at startup is bound to, as the one interface a \
               LocalNetworkAddresses bind leaves upstream, then the interfaces) and \
               format_api_url (GetLocalApiUrl's UriBuilder, which writes any port it is given \
               and escapes the base URL as UriBuilder.Path does, a backslash aside: \
               ferrofin-networking escape_base_url, checked against 12.4's discovery Address; \
               its default scheme from listen_with_https, ListenWithHttps: the certificate \
               this lifetime loaded and the saved EnableHttps, read on every call), \
               friendly_name (FriendlyName: the saved ServerName unless empty, else the \
               server_name setting, whose default, config.rs default_server_name, is \
               application_host.rs machine_name for Environment.MachineName: gethostname cut at \
               its first dot, the computer name (its COMPUTERNAME variable) on Windows, \
               ferrofin when there is none), the \
               emulated version, PRODUCT_NAME (Name), the system id (DeviceId), the \
               startup-wizard flag, the lifecycle's restart-pending and shutting-down flags \
               (HasPendingRestart, NotifyPendingRestart's flag, raised by a change that \
               takes a restart, among them backup.rs schedule_restore before it restarts, and \
               by no stop; IsShuttingDown, ApplicationStopping, set by a stop or by a SIGTERM \
               or SIGINT in lib.rs announce_shutdown), the bound HTTP \
               port (HttpPort), CompletedInstallations from plugin_manager.rs \
               completed_installations (InstallationManager.CompletedInstallations: the \
               InstallationInfo GetCompatibleVersions built for each package install_package \
               staged since the boot, by POST /Packages/Installed/{name} or the Update Plugins \
               task, a failed one left out, in install order where upstream's ConcurrentBag \
               keeps none), the paths (ProgramDataPath, WebPath, LogDirectoryPath, \
               InternalMetadataPath for both ItemsByNamePath and InternalMetadataPath, \
               CachePath) and the live transcode path prepared as GetTranscodePath's \
               CreateAndCheckMarker (a 500 when it cannot be), CastReceiverApplications \
               (seeded with AddDefaultCastReceivers' two receivers, an adopted system.xml's \
               kept), SupportsLibraryMonitor true and the obsolete members' fixed values. \
               Probed on Jellyfin 12.4: LocalAddress for a published override naming port 80, \
               ServerName with no name saved, the body with the wizard incomplete",
        date: "2026-11-15",
        divergences: &[
            "Version is the Jellyfin release Ferrofin emulates (openapi.rs \
         JELLYFIN_API_VERSION, 12.4.0), not Ferrofin's own release version, which upstream's \
         field would carry. Deliberate: clients gate on it (jellyfin-web refuses a server \
         below 10.10.0, the Kotlin SDK flags one below 12.0.0).",
            "PackageName is the constant ferrofin-server; upstream reports its --package-name \
         startup option and omits the member without one. Fix path: gl-1755, whose default \
         awaits an owner decision.",
            "With no server name saved, ServerName falls back to the server_name setting \
         (FERROFIN_SERVER_NAME), whose default is upstream's Environment.MachineName; another \
         value diverges, as upstream has no such setting. Like every bootstrap setting it is \
         resolved when the server starts or restarts (the settings page's Applies: Restart), \
         where upstream reads the machine name on every call, and a host name that leaves no \
         name before its first dot gives ferrofin where upstream answers an empty name.",
            "LocalAddress is chosen for the client address with an IPv4-mapped IPv6 address \
         unmapped, as GetNormalizedRemoteIP gives it; upstream's GetSmartApiUrl passes \
         Connection.RemoteIpAddress as given, so behind a dual-stack listener an IPv4 client \
         in no interface's subnet is matched by address family to an IPv6 interface. \
         Jellyfin bug not ported.",
            "An Id adopted from Jellyfin's device.txt is trimmed; upstream's DeviceId keeps \
         the whitespace Guid.TryParse accepts around the GUID, and clients receive it. \
         Jellyfin bug not ported.",
            "LocalAddress carries the base URL this lifetime serves under; upstream's \
         GetLocalApiUrl reads a saved BaseUrl at once, while its mount keeps the old one \
         (owner decision on gl-555).",
            "A backslash in the base URL is escaped (%5C) in LocalAddress; upstream's \
         UriBuilder.Path turns it into a /, an address its mount does not answer (12.4's \
         discovery Address, probed). Jellyfin bug not ported.",
            "After a save that turns HTTPS on, LocalAddress stays http until the restart; \
         upstream's ListenWithHttps, over a certificate it loaded at startup with HTTPS off, \
         advertises https on a port that listens only after the restart. Jellyfin bug not \
         ported.",
            "A transcode path that cannot be prepared answers 500 whatever the cause; upstream's \
         status follows the exception its ExceptionMiddleware maps (an ArgumentException 400, \
         a DirectoryNotFoundException 404), describing a server misconfiguration as the \
         client's error. Jellyfin bug not ported.",
            "The 401 (no or bad token, a disabled user), 403 (no remote access) and 500 (a \
         transcode path that cannot be prepared) bodies are Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/System/Info/Storage",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetSystemStorage",
        ferrofin: "handlers/system.rs get_system_storage (auth.rs RequireAdmin: RequiresElevation, \
               an API key or an administrator, else 403) → ferrofin-core system_manager.rs \
               get_system_storage_info (SystemManager.GetSystemStorageInfo: the program-data, \
               web, image-cache, cache, log and internal-metadata paths and the live transcode \
               path prepared as GetTranscodePath, then each library's locations from \
               apps/ferrofin-server state.rs VirtualFolderStorage, GetVirtualFolders with an \
               empty ItemId left out and the locations in Locations.Order()) → FsStorageProbe \
               probe_all (StorageHelper.GetFreeSpaceOf: resolve_path for ResolvePath, each link \
               component replaced by its final target and a missing component the catch arm, \
               which reports the path as given with -1 and no type or id; mount_table.rs \
               read_mount_table for DriveInfo.GetDrives(), /proc/mounts or, on Windows, \
               GetLogicalDrives' roots with GetDriveTypeW; mount_for_path for bestMatch, the \
               deepest drive holding the resolved path; disk_space on that drive's Name for \
               AvailableFreeSpace and TotalSize, statvfs's f_bavail and f_blocks or \
               GetDiskFreeSpaceExW's caller and total bytes; DeviceId the drive's Name, a mount \
               point or C:\\) → ferrofin-model \
               system_info_dtos.rs SystemStorageDto::from_system_storage_info \
               (FromSystemStorageInfo, without ResolvedPath)",
        date: "2026-11-15",
        divergences: &[
            "A folder no drive holds (no readable mount table, as on macOS; a chroot that hides \
         `/`; a Windows UNC path no drive letter maps) reports its own filesystem's free and \
         used bytes with StorageType Unknown and no DeviceId, where upstream's \
         bestMatch-is-null throw reports -1 and neither.",
            "The drive match is component-wise, so a mount at /mnt/media never holds \
         /mnt/media2, and case-sensitive outside Windows; upstream's StartsWith is a raw prefix \
         that ignores case everywhere.",
            "ResolvePath resolves a relative path from the working directory, and a `..` from \
         the folder resolved so far on Unix (on Windows std::path::absolute folds it first, as \
         Win32 does), where upstream keeps both as written and then no drive root prefixes the \
         path.",
            "A link is resolved with canonicalize, which also resolves links inside its target \
         and fails on a dangling one (the catch arm), where .NET's GetFinalLinkTarget follows \
         only the chain of links and returns a missing last target, whose drive upstream \
         reports.",
            "A library whose ItemId is not a GUID is left out, where upstream's Guid.Parse throws \
         and the request fails.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/System/Info/Public",
        upstream_file: "Jellyfin.Api/Controllers/SystemController.cs",
        upstream_method: "GetPublicSystemInfo",
        ferrofin: "handlers/system.rs get_public_system_info (no authorization, as the action \
               has no [Authorize]: a token, valid or not, changes nothing) → context_from_parts \
               → ferrofin-core system_manager.rs get_public_system_info \
               (SystemManager.GetPublicSystemInfo): the LocalAddress, ServerName, Version, \
               ProductName, Id and StartupWizardCompleted of the get /System/Info row, and \
               OperatingSystem's fixed empty string. Probed on Jellyfin 12.4 as that row was",
        date: "2026-11-15",
        divergences: &[
            "Version is the Jellyfin release Ferrofin emulates (openapi.rs \
         JELLYFIN_API_VERSION, 12.4.0), not Ferrofin's own release version, which upstream's \
         field would carry. Deliberate: clients gate on it (jellyfin-web refuses a server \
         below 10.10.0, the Kotlin SDK flags one below 12.0.0).",
            "With no server name saved, ServerName falls back to the server_name setting \
         (FERROFIN_SERVER_NAME), whose default is upstream's Environment.MachineName; another \
         value diverges, as upstream has no such setting. Like every bootstrap setting it is \
         resolved when the server starts or restarts (the settings page's Applies: Restart), \
         where upstream reads the machine name on every call, and a host name that leaves no \
         name before its first dot gives ferrofin where upstream answers an empty name.",
            "LocalAddress is chosen for the client address with an IPv4-mapped IPv6 address \
         unmapped, as GetNormalizedRemoteIP gives it; upstream's GetSmartApiUrl passes \
         Connection.RemoteIpAddress as given, so behind a dual-stack listener an IPv4 client \
         in no interface's subnet is matched by address family to an IPv6 interface. \
         Jellyfin bug not ported.",
            "An Id adopted from Jellyfin's device.txt is trimmed; upstream's DeviceId keeps \
         the whitespace Guid.TryParse accepts around the GUID, and clients receive it. \
         Jellyfin bug not ported.",
            "LocalAddress carries the base URL this lifetime serves under; upstream's \
         GetLocalApiUrl reads a saved BaseUrl at once, while its mount keeps the old one \
         (owner decision on gl-555).",
            "A backslash in the base URL is escaped (%5C) in LocalAddress; upstream's \
         UriBuilder.Path turns it into a /, an address its mount does not answer (12.4's \
         discovery Address, probed). Jellyfin bug not ported.",
            "After a save that turns HTTPS on, LocalAddress stays http until the restart; \
         upstream's ListenWithHttps, over a certificate it loaded at startup with HTTPS off, \
         advertises https on a port that listens only after the restart. Jellyfin bug not \
         ported.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Videos/{itemId}/Subtitles/{index}",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "DeleteSubtitle",
        ferrofin: "handlers/subtitles.rs delete_subtitle (RequireAdmin, the RequiresElevation \
               policy; the index bound by bind_route_number's int rules (trimmed, the 0x, # \
               and &h hex forms), a malformed one the binder's 400; a nil itemId is \
               GetItemById's ArgumentException; require_item, \
               GetItemById<BaseItem>(itemId, User.GetUserId()): a missing or hidden item is \
               NotFound()'s ProblemDetails 404; every other failure answered as \
               ExceptionMiddleware answers a throw, its status with text/plain \"Error \
               processing request.\" (error.rs into_exception_response); the delete and the \
               refresh on handlers.rs run_detached's task, in the request's span and culture, \
               as upstream finishes them for a client that hangs up, logging a failure no \
               answer carries) → ferrofin-core subtitle_manager.rs delete_subtitles \
               (SubtitleManager.DeleteSubtitles: GetMediaStreams for the subtitle stream at \
               index, none or one with no or an empty path the 400; a row not marked \
               external is skipped too, which changes no answer, since neither server stores \
               a path on one, and keeps a stray path from deleting the media file; the file \
               deleted inside the self-write bracket as File.Delete does on Linux: a file \
               already gone ignored while its folder exists, else, and for ENOTDIR (a folder \
               in the path is a file; read in dotnet/runtime's FileSystem.Unix DeleteFile \
               and Interop.GetExceptionForIoErrno, not measured), the \
               DirectoryNotFoundException 404 before any refresh; an http(s) row, which \
               Path.GetFullPath resolves against the working directory (from /, \
               http://h/a.srt → /http:/h/a.srt, a missing folder), is that 404 without \
               touching the disk; on a read-only mount, where unlink answers EROFS before \
               it looks the file up, the file is already gone when an lstat of the path \
               fails with ENOENT, and anything else is the 500 (DeleteFile's EROFS arm over \
               FileSystem.Exists.Unix FileExists, dotnet/runtime issue 22382; read on \
               release/10.0, not measured on 12.4)) → \
               handlers.rs run_item_refresh (the awaited \
               item.RefreshMetadata, whose re-probe drops the stream and renumbers the rest; \
               queued instead for an item with no TopParentId, as for the lyrics delete) → \
               subtitle_manager.rs drop_missing_subtitle_rows (the item's external subtitle \
               rows whose absolute path is gone dropped, the rest kept with their indexes; \
               nothing to drop after a refresh that probed; when it drops one, \
               media_stream_repository.rs sync_has_subtitles stores Data's HasSubtitles from \
               the rows left, the rule FFProbeVideoInfo.cs:270 applies to the streams it \
               saves). \
               The parity sweep's request (the corpus movie's stream 0, its video) expects \
               the 400. Measured on 12.4: an embedded, a \
               missing and a video stream's index, a nil id, an unknown id and an external \
               sidecar's index; and that sidecar's row pointed at a missing file (204), a \
               missing folder (404, row kept) and an http URL (404, row kept)",
        date: "2026-11-26",
        divergences: &[
            "The 400 for an itemId or index the route binder cannot convert (upstream's \
         ValidationProblemDetails), and the 401 and 403 bodies, are Ferrofin's error shape, \
         not upstream's. Fix path: gl-666.",
            "Every relative path is the folder-missing 404, without touching the disk, as \
         the item delete refuses one (item_deletion.rs delete_item_path). Upstream \
         resolves one against its working directory, so a relative row whose folder exists \
         there answers 204 and deletes the file it names beside the server process (gl-1723). \
         A Jellyfin bug, deliberately not ported.",
            "After the refresh, the item's external subtitle rows whose absolute path is gone \
         are dropped, the other rows keeping their indexes; upstream leaves every row to the \
         refresh. The refresh rewrites the rows only when it probes the file, so on a server \
         without ffprobe, or after a failed probe, the deleted subtitle stayed listed \
         (gl-1875); the indexes keep the gap until a refresh that probes renumbers them. \
         After a refresh that probed there is nothing to drop and the rows are upstream's. \
         Upstream keeps the row after a failed probe (read in FFProbeVideoInfo.ProbeVideo, \
         not measured), and the video's stored HasSubtitles with it; here the flag follows \
         the rows left: a Jellyfin bug, deliberately not ported.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/FallbackFont/Fonts",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "GetFallbackFontList",
        ferrofin: "handlers/subtitles.rs get_fallback_font_list → ferrofin-core file_system.rs \
               get_files",
        date: "2026-10-30",
        divergences: &[
            "With no FallbackFontPath, upstream also sets EnableFallbackFont to false on the \
         cached EncodingOptions object, unsaved, so that a later read of the configuration \
         reports false until the next restart. Jellyfin bug not ported: a GET does not \
         change the configuration here.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/FallbackFont/Fonts/{name}",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "GetFallbackFont",
        ferrofin: "handlers/subtitles.rs get_fallback_font (RequiredRouteString name: \
               ConvertEmptyStringToNull, then [Required]) → ferrofin-core file_system.rs \
               get_files, open_file → handlers/streaming.rs opened_file_response, \
               physical_file_precondition; the type from ferrofin-model mime_types.rs \
               get_mime_type (GetMimeType(fontFile.FullName), compared 2026-11-14)",
        date: "2026-10-30",
        divergences: &[
            "A precondition date outside HTTP's three formats or before 1970 is ignored; \
         ASP.NET's date parser takes both (a numeric offset, for one). No client sends one, \
         short of echoing the Last-Modified of a font dated before 1970, which then gets a \
         200 where upstream sends a 304.",
            "The EnableFallbackFont side effect of a missing FallbackFontPath is not ported, as \
         on GET /FallbackFont/Fonts.",
            "The 404 and 500 of a font that cannot be opened have Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "SearchRemoteSubtitles",
        ferrofin: "handlers/subtitles.rs search_remote_subtitles (RequireSubtitleManagement, the \
               SubtitleManagement policy's UserPermissionRequirement; RequiredRouteString \
               language: ConvertEmptyStringToNull, then [Required]; require_video, \
               GetItemById<Video>(itemId, User.GetUserId()): a missing, hidden or non-video \
               item is a 404; isPerfectMatch) → ferrofin-core subtitle_manager.rs \
               search_subtitles and enrich (SubtitleManager.SearchSubtitles, both overloads: \
               the language's two-letter code from FindLanguageInfo; [] unless the video's \
               VideoType is VideoFile; the request filled from \
               a Movie or an Episode and [] for any other kind; every enabled provider (a \
               disabled plugin's is dropped at once, upstream's at the restart: \
               PLUGINS_TOGGLE_AT_ONCE) that supports the content type \
               searched, results in provider order, a failing provider \
               contributing none; Normalize's MD5 provider-name prefix on each id; \
               isPerfectMatch's hash-match filter applied to every provider's results, \
               where upstream leaves it to the provider, as the plugin's MatchFilter does) → \
               ferrofin-providers opensubtitles.rs search (the OpenSubtitles plugin's Search, \
               jellyfin-plugin-opensubtitles master @ 3e1ea64: [] at \
               once after OpenSubtitles answered 426 (_backoff.UpgradeRequired); \
               OpenSubtitlesAuthenticator's GetLoginAsync first, sharing the downloads' login, the token reused until 5 \
               minutes before its exp, or for 23 hours when that is not more than 5 minutes \
               away; no login with an account marked CredentialsInvalid or within a failed \
               login's backoff; OnLoginFailed: a 401, or a 400 for an e-mail username, saves \
               CredentialsInvalid to the plugin's settings and logs at error, a 426 changes \
               nothing, any other failure or a reply without a token waits 1 minute << \
               min(failures - 1, 10), at most an hour, logged at error; ConfigurationChanged's \
               Reset on every save of the settings; an automated search's [] without a login \
               (logged at debug) or with the quota spent, a manual one searching without a \
               login; the [] for an episode without its numbers or series name and for \
               a video without a path; \
               the movie hash, and for an isPerfectMatch search without one [] (logged at \
               debug) before the language is looked up; \
               GetLanguage's zh-CN and pt-PT checked against the /infos/languages list, read \
               once, a regioned code falling back to its language and no search for a language \
               the list or the culture lacks; type, then imdb_id or else, unless \
               isPerfectMatch, the file name as query with an episode's numbers; \
               AddQueryString's sorted, lowercased query; every page of SearchSubtitlesAsync, \
               and [] for a 429 on any page (the API's or the handler's own), warned at most \
               once a minute (_lastSearchRatelimitLog); BadSubtitleFilter, with the files a \
               download found empty, MediaFilter and MatchFilter; the order by hash match, \
               downloads, rating and trusted uploader; one candidate per result, its first \
               file's id, with ProviderName \"Open Subtitles\" (the plugin's Name, also the \
               fetcher name DisabledSubtitleFetchers and SubtitleFetcherOrder hold), Release, \
               Comments, Ratings, UploadDate, Fps and the machine and AI translation flags; every request, the link's GET included, through \
               client_side_rate_limiter.rs (ClientSideRateLimitedHandler and ApiBackoff: 5 a \
               second, up to 1000 waiting; a 429's backoff, shared by every request, waited \
               out up to 10 s and otherwise a 429 never sent; Retry-After, else \
               ratelimit-reset, else 1, 2, 4 … s by the 429s in a row, at most 15 minutes; at \
               most 3 tries on a 429 or a 502, POSTs included, a 502's after 500 ms × the try; \
               a 426 latched until restart and logged once at error)",
        date: "2026-12-17",
        divergences: &[
            "With an OpenSubtitles API key and no account, a manual search still searches; \
         the plugin's Login throws without an account, so it finds nothing. Fix path: gl-808 \
         (owner decision).",
            LEGACY_LANGUAGE_CODES_DIVERGENCE,
            OPENSUBTITLES_MARKED_ACCOUNT,
            OPENSUBTITLES_CHECK_CLEARS_MARK,
            "The 401 (no or bad token), 403 (no subtitle management) and 404 bodies are \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/RemoteSearch/Subtitles/{language}",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "DownloadRemoteSubtitles",
        ferrofin: "handlers/subtitles.rs download_remote_subtitles (RequireSubtitleManagement, the \
               SubtitleManagement policy's UserPermissionRequirement; require_video, \
               GetItemById<Video>(itemId, User.GetUserId()): a missing, hidden or non-video \
               item is a 404; the download and the refresh queued after it share one try, \
               whose failure is logged at error as \"Error downloading subtitles\" and still \
               answered 204; the try runs on handlers.rs run_detached's task, so for a client \
               that hangs up both still finish and a failure is still logged, as \
               DownloadSubtitles gets CancellationToken.None) → ferrofin-core \
               subtitle_manager.rs download_subtitles, route_enabled (an enabled provider \
               only: a disabled plugin's is dropped at once, upstream's at the restart) and \
               attach \
               (SubtitleManager.DownloadSubtitles, GetProvider and GetRemoteSubtitles' \
               Split('_', 2): an id naming no provider fails the download; TrySaveSubtitle and \
               TrySaveToFiles: the library's SaveSubtitlesWithMedia picks \
               Video.ContainingFolderPath (LibraryManager containing_folder_path: a DVD or \
               Blu-ray folder rip's own folder, else the media file's) or the item's \
               internal-metadata folder, \
               {stem}.{language}[.forced][.sdh].{format} with the language lowercased and a \
               path separator refused, the format checked against \
               NamingOptions.SubtitleFileExtensions, a taken name moved to {name}.{n}.{format}, \
               the name written bracketed as a self-write, and no stream recorded; a failed \
               fetch or save, but a \
               RateLimitExceeded, raises SubtitleDownloadFailure, which \
               SubtitleDownloadFailureLogger records: SubtitleDownloadFailureFromForItem with \
               the provider's name and GetItemName, type SubtitleDownloadFailure, no user, the \
               item id, the error message as ShortOverview) → handlers.rs \
               queue_high_priority_refresh (QueueRefresh at RefreshPriority.High, whose \
               probe records the new file as a stream) → \
               ferrofin-providers opensubtitles.rs get_subtitles and download_link (the \
               OpenSubtitles plugin's GetSubtitles and GetSubtitlesInternal, \
               jellyfin-plugin-opensubtitles master @ 3e1ea64: a blank id's ArgumentException, \
               a 400; after OpenSubtitles answered 426, the HttpRequestException \
               \"This version of Ferrofin is no longer supported by OpenSubtitles, please \
               update Ferrofin\", a 500, with nothing sent; the quota first, a spent one RateLimitExceeded until its reset time has \
               passed and a fresh read shows downloads left; Split('-'), fewer than three parts \
               a FormatException and the file id int.Parse's FormatException or \
               OverflowException, 500s; no account GetLoginAsync's AuthenticationException, a \
               401, and GetLoginAsync's null (as on the subtitle search: credentials marked \
               invalid, a backoff, a failed login) \"Unable to login to OpenSubtitles\", a \
               401; POST /download with file_id and sub_format, the \
               Api-Key, the bearer token and Accept */*, sent again once after a 401 with a \
               fresh login, logged at info, the rejected token dropped unless a newer one \
               replaced it, and a second 401 saving CredentialsInvalid and failing \
               \"OpenSubtitles rejected the login, please check the credentials in the plugin \
               settings\", a 401 (SendAuthenticatedAsync); the quota's reset time kept on the \
               login, so a fresh login reads it again; a 406 with no downloads left \
               RateLimitExceeded with \
               the quota spent; any other failure \"Invalid response for file {id}: {code}\" \
               with the HttpStatusCode name and the reply, [html] for a page, the x-reason \
               header for a blank one; a reply that does not parse ApiResponse's \
               \"Failed to parse response\"; UpdateResetTime's two seconds; the int Remaining \
               stored on the login's account, an absent one as 0, and logged at info; a blank \
               link \"Failed to obtain download link\"; DownloadSubtitleAsync's GET of the \
               link with RequestHandler's Api-Key (the key POST /download sent), kept on \
               every redirect hop as HttpClient keeps it, any status but 200 or a blank \
               file \"Subtitle with Id {id} could not be \
               downloaded: {code}\", a blank 200 also skipped by later automated searches \
               (_badSubtitleIds); the file read as ReadAsStringAsync reads it, its charset, \
               else its byte-order mark, else UTF-8, and handed on as UTF-8 \
               (Encoding.UTF8.GetBytes); format, language, IsForced (-forced) and \
               IsHearingImpaired (-sdh) from the id; every request, the link's GET included, through \
               client_side_rate_limiter.rs (ClientSideRateLimitedHandler and ApiBackoff: 5 a \
               second, up to 1000 waiting; a 429's backoff, shared by every request, waited \
               out up to 10 s and otherwise a 429 never sent; Retry-After, else \
               ratelimit-reset, else 1, 2, 4 … s by the 429s in a row, at most 15 minutes; at \
               most 3 tries on a 429 or a 502, POSTs included, a 502's after 500 ms × the try; \
               a 426 latched until restart and logged once at error)",
        date: "2026-12-18",
        divergences: &[
            MALFORMED_ACTIVITY_TEMPLATE,
            "OpenSubtitles: the plugin's ApiResponse reads no data from a failed /download \
         reply, so its 406 branch never runs: a spent quota fails as a generic Invalid \
         response (an activity log entry, and the next download asks again). Ferrofin reads the \
         406 reply as the plugin means it: RateLimitExceeded, no entry, no request until the \
         reset time. Plugin bug not ported.",
            "OpenSubtitles: past the reset time, a spent session whose token has expired, or \
         whose quota read is refused, is dropped and the download logs in afresh; the plugin \
         reads the quota again with the token it holds and, if that read fails, refuses \
         downloads until the next login. Plugin bug not ported.",
            "OpenSubtitles: a /download reply that does not parse leaves its body out of the \
         message, which the plugin's JsonException quotes: it may hold the one-time link \
         (docs/conventions/LOGGING.md, no secrets).",
            "OpenSubtitles: a /download reply whose remaining is null (read as 0) or whose \
         reset_time_utc is not a date (ignored) is still read; the plugin's System.Text.Json \
         fails the whole reply, so the download fails (owner rule 2026-11-11: parity never \
         removes working behaviour; the quota only informs downloads).",
            "OpenSubtitles: a subtitle file whose bytes are not valid in its charset (or in \
         UTF-8) is handed on as sent, for the subtitle reader's charset detection; \
         ReadAsStringAsync writes U+FFFD for them (owner rule 2026-11-11: parity never removes \
         working behaviour). Its UTF-32 is not read (no encoding_rs decoder), and a declared \
         ISO-8859-1 or us-ascii reads as windows-1252 (WHATWG labels), where .NET reads \
         0x80-0x9F as C1 controls (ISO-8859-1) and a high byte as ? (us-ascii).",
            OPENSUBTITLES_MARKED_ACCOUNT,
            OPENSUBTITLES_CHECK_CLEARS_MARK,
            OPENSUBTITLES_UPDATE_FERROFIN,
            "The entry names the OpenSubtitles provider opensubtitles; the plugin's Name, which \
         upstream's entry shows, is Open Subtitles. Fix path: gl-1704.",
            "A nil itemId is a 404, not GetItemById's 400. Fix path: gl-1695.",
            "A whitespace-only subtitleId is taken (a logged failed download and a 204, or a \
         404 for a missing or hidden item); upstream's model validation answers 400 before \
         the action runs. Fix path: gl-1061.",
            "The 400 (a malformed itemId), 401 (no or bad token), 403 (no subtitle \
         management) and 404 bodies are Ferrofin's error shape, not upstream's. Fix path: \
         gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Providers/Subtitles/Subtitles/{subtitleId}",
        upstream_file: "Jellyfin.Api/Controllers/SubtitleController.cs",
        upstream_method: "GetRemoteSubtitles",
        ferrofin: "handlers/subtitles.rs get_remote_subtitles (RequireSubtitleManagement, the \
               SubtitleManagement policy's UserPermissionRequirement; RequiredRouteString \
               subtitleId: ConvertEmptyStringToNull, then [Required]) → ferrofin-core \
               subtitle_manager.rs get_remote_subtitles and route_enabled (an enabled \
               provider only: a disabled plugin's is dropped at once, upstream's at the \
               restart; SubtitleManager.\
               GetRemoteSubtitles and GetProvider: Split('_', 2), the first provider whose MD5 \
               name id equals the prefix, ordinally, handed the rest of the id, or the whole id \
               when it holds no _) → ferrofin-providers opensubtitles.rs get_subtitles and \
               download_link (the \
               OpenSubtitles plugin's GetSubtitles and GetSubtitlesInternal, \
               jellyfin-plugin-opensubtitles master @ 3e1ea64: a blank id's ArgumentException, \
               a 400; after OpenSubtitles answered 426, the HttpRequestException \
               \"This version of Ferrofin is no longer supported by OpenSubtitles, please \
               update Ferrofin\", a 500, with nothing sent; the quota first, a spent one RateLimitExceeded until its reset time has \
               passed and a fresh read shows downloads left; Split('-'), fewer than three parts \
               a FormatException and the file id int.Parse's FormatException or \
               OverflowException, 500s; no account GetLoginAsync's AuthenticationException, a \
               401, and GetLoginAsync's null (as on the subtitle search: credentials marked \
               invalid, a backoff, a failed login) \"Unable to login to OpenSubtitles\", a \
               401; POST /download with file_id and sub_format, the \
               Api-Key, the bearer token and Accept */*, sent again once after a 401 with a \
               fresh login, logged at info, the rejected token dropped unless a newer one \
               replaced it, and a second 401 saving CredentialsInvalid and failing \
               \"OpenSubtitles rejected the login, please check the credentials in the plugin \
               settings\", a 401 (SendAuthenticatedAsync); the quota's reset time kept on the \
               login, so a fresh login reads it again; a 406 with no downloads left \
               RateLimitExceeded with \
               the quota spent; any other failure \"Invalid response for file {id}: {code}\" \
               with the HttpStatusCode name and the reply, [html] for a page, the x-reason \
               header for a blank one; a reply that does not parse ApiResponse's \
               \"Failed to parse response\"; UpdateResetTime's two seconds; the int Remaining \
               stored on the login's account, an absent one as 0, and logged at info; a blank \
               link \"Failed to obtain download link\"; DownloadSubtitleAsync's GET of the \
               link with RequestHandler's Api-Key (the key POST /download sent), kept on \
               every redirect hop as HttpClient keeps it, any status but 200 or a blank \
               file \"Subtitle with Id {id} could not be \
               downloaded: {code}\", a blank 200 also skipped by later automated searches \
               (_badSubtitleIds); the file read as ReadAsStringAsync reads it, its charset, \
               else its byte-order mark, else UTF-8, and handed on as UTF-8 \
               (Encoding.UTF8.GetBytes); format, language, IsForced (-forced) and \
               IsHearingImpaired (-sdh) from the id; every request, the link's GET included, through \
               client_side_rate_limiter.rs (ClientSideRateLimitedHandler and ApiBackoff: 5 a \
               second, up to 1000 waiting; a 429's backoff, shared by every request, waited \
               out up to 10 s and otherwise a 429 never sent; Retry-After, else \
               ratelimit-reset, else 1, 2, 4 … s by the 429s in a row, at most 15 minutes; at \
               most 3 tries on a 429 or a 502, POSTs included, a 502's after 500 ms × the try; \
               a 426 latched until restart and logged once at error) → subtitle_mime (File(result.Stream, \
               MimeTypes.GetMimeType(\"file.\" + result.Format)): ferrofin-model \
               mime_types::get_mime_type, application/octet-stream for a format the table \
               does not name; the body whole, no Range, no Content-Disposition)",
        date: "2026-12-18",
        divergences: &[
            "OpenSubtitles: the plugin's ApiResponse reads no data from a failed /download \
         reply, so its 406 branch never runs: a spent quota fails as a generic Invalid \
         response (an activity log entry, and the next download asks again). Ferrofin reads the \
         406 reply as the plugin means it: RateLimitExceeded, no entry, no request until the \
         reset time. Plugin bug not ported.",
            "OpenSubtitles: past the reset time, a spent session whose token has expired, or \
         whose quota read is refused, is dropped and the download logs in afresh; the plugin \
         reads the quota again with the token it holds and, if that read fails, refuses \
         downloads until the next login. Plugin bug not ported.",
            "OpenSubtitles: a /download reply that does not parse leaves its body out of the \
         message, which the plugin's JsonException quotes: it may hold the one-time link \
         (docs/conventions/LOGGING.md, no secrets).",
            "OpenSubtitles: a /download reply whose remaining is null (read as 0) or whose \
         reset_time_utc is not a date (ignored) is still read; the plugin's System.Text.Json \
         fails the whole reply, so the download fails (owner rule 2026-11-11: parity never \
         removes working behaviour; the quota only informs downloads).",
            "OpenSubtitles: a subtitle file whose bytes are not valid in its charset (or in \
         UTF-8) is handed on as sent, for the subtitle reader's charset detection; \
         ReadAsStringAsync writes U+FFFD for them (owner rule 2026-11-11: parity never removes \
         working behaviour). Its UTF-32 is not read (no encoding_rs decoder), and a declared \
         ISO-8859-1 or us-ascii reads as windows-1252 (WHATWG labels), where .NET reads \
         0x80-0x9F as C1 controls (ISO-8859-1) and a high byte as ? (us-ascii).",
            OPENSUBTITLES_MARKED_ACCOUNT,
            OPENSUBTITLES_CHECK_CLEARS_MARK,
            OPENSUBTITLES_UPDATE_FERROFIN,
            "An id naming no provider is a 400; upstream's GetProvider (First) throws \
         InvalidOperationException, a 500. Jellyfin bug not ported.",
            "The 400, 401 (no or bad token) and 403 (no subtitle management) bodies are \
         Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/File",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetFile",
        ferrofin: "handlers/library.rs get_file (RequireAuth, the default policy; \
               get_item_by_id_for_user, GetItemById<BaseItem>(itemId, User.GetUserId()): a \
               missing item or one the user cannot see is a 404, an API key sees any item; an \
               item with no path is a 400, MimeTypes.GetMimeType's ArgumentException) → \
               handlers/streaming.rs physical_file_path (IsFileProtocol, then \
               FileSystemHelper.ResolveLinkTarget(filePath, returnFinalTarget: true): a link \
               whose final target exists is served as that target, any other path as given; \
               a directory or a link to one is PhysicalFile's \
               FileNotFoundException, a 404) → serve_physical_file (PhysicalFile(filePath, \
               MimeTypes.GetMimeType(filePath), true): serve_static_file, a missing file a 404, \
               typed by ferrofin-model mime_types::get_mime_type)",
        date: "2026-11-16",
        divergences: &[
            "A nil itemId is a 404, not GetItemById's 400. Fix path: gl-1695.",
            STATIC_FILE_CONDITIONAL_DIVERGENCE,
            "The 400 (no path), 401 (no or bad token), 403 (remote access or the access \
         schedule refused) and 404 bodies are Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &["access-filtering", "static-file-ranges"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Download",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetDownload",
        ferrofin: "handlers/videos.rs get_download (RequireDownload, the Download policy's \
               UserPermissionRequirement: an API key passes; get_item_by_id_for_user, \
               GetItemById<BaseItem>(itemId, user): a missing item or one the user cannot see \
               is a 404; CanDownload(user) for a user, CanDownload() for an API key: \
               EnableContentDownloading, then ferrofin-core dto_service.rs can_download_file, \
               a 400 when either fails; an item with no path is a 400, \
               MimeTypes.GetMimeType's ArgumentException; attachment_disposition over \
               Path.GetFileName(item.Path) with every \" removed, SetHttpFileName's two forms \
               (filename= sanitized per UTF-16 code unit, filename* RFC 5987 encoded), \
               on a 200, 206 or 416 only, as SetHeadersAndLog sets it past its 304/412 short \
               cut and a missing file's 404 never reaches it) → handlers/streaming.rs \
               physical_file_path (IsFileProtocol, then \
               FileSystemHelper.ResolveLinkTarget(filePath, returnFinalTarget: true): a link \
               whose final target exists is served as that target, any other path as given; \
               a directory or a link to one is PhysicalFile's \
               FileNotFoundException, a 404) → serve_physical_file (PhysicalFile(filePath, \
               MimeTypes.GetMimeType(filePath), filename, true): serve_static_file, a missing \
               file a 404, typed by ferrofin-model mime_types::get_mime_type)",
        date: "2026-11-16",
        divergences: &[
            "LogDownloadAsync is not ported: a user's download writes no \
         UserDownloadingContent activity entry. Fix path: gl-430.",
            "A nil itemId is a 404, not GetItemById's 400. Fix path: gl-1695.",
            STATIC_FILE_CONDITIONAL_DIVERGENCE,
            "The 400 (an item that cannot be downloaded, or no path), 401 (no or bad token), \
         403 (no download permission) and 404 bodies are Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering", "static-file-ranges"],
    },
    Verified {
        method: "get",
        path: "/Videos/{itemId}/{container}/Attachments/{index}",
        upstream_file: "Jellyfin.Api/Controllers/VideoAttachmentsController.cs",
        upstream_method: "GetAttachment",
        ferrofin: "handlers/hls.rs get_video_attachment (RequiredRouteString mediaSourceId, \
               registered as {container}: ConvertEmptyStringToNull, then [Required], before \
               the item is read; the index bound by bind_route_number's int rules (trimmed, \
               the 0x, # and &h hex forms), a malformed one the binder's 400) → \
               ferrofin-mediaencoding \
               attachments/extractor.rs get_attachment, run_to_completion (the extraction \
               on a task of its own: upstream passes CancellationToken.None), \
               extract_attachment (AttachmentExtractor.GetAttachment, GetAttachmentStream, \
               ExtractAttachment, ExtractAttachmentInternal; extract_individually, \
               ExtractAllAttachmentsIndividuallyInternal's run, while another attachment \
               is missing) → apps/ferrofin-server \
               media_encoding.rs MediaSourceManagerResolver (GetPlaybackMediaSources(item, \
               null, true, false): ferrofin-core media_source_manager.rs \
               get_playback_media_sources, playback_sources over static_sources \
               (GetStaticMediaSources: an item that is not IHasMediaSources, a series or a \
               genre, is its ArgumentException, a 400), playback_probe_path: a .strm \
               item, or one whose first non-placeholder source lacks its main stream, is \
               refreshed through item_refresh_remote_probe, EnableRemoteContentProbe and a \
               FullRefresh, before its sources are read again; resolve_symlink_paths, \
               ResolveSymlinkPaths: a file source's link to an existing file is read from \
               its final target), FfmpegAttachmentIo open_file, \
               run_ffmpeg → handlers/streaming.rs opened_file_response (FileStreamResult)",
        date: "2026-12-18",
        divergences: &[
            "A nil videoId is a 404, not GetItemById's 400. Fix path: gl-1695.",
            "A miss while another attachment of the source is missing too dumps every \
         missing one in one ffmpeg run (ExtractAllAttachmentsIndividuallyInternal's \
         arguments, mjpeg skipped) instead of ExtractAttachmentInternal's run for the one \
         requested: a client rendering ASS asks for every font at once, and each run opens \
         the whole file. The paths are the same, and so are the bytes served, except \
         where two attachments share a file name and so a cache path: the first one in \
         the run fills it, not the first one requested. When that run fails, the \
         requested attachment is then dumped alone. gl-2178.",
            "A mediaSourceId selects its source in any GUID spelling; upstream compares the N \
         form, ignoring case. Clients echo the id they were given, and an adopted database \
         may hold the hyphenated form.",
            "An attachment MIME type that MediaTypeHeaderValue.Parse refuses (FileStreamResult \
         parses it) is a 500 upstream. Here it is sent as stored, or as \
         application/octet-stream, as a missing one is, when no header can carry it (a \
         control or non-ASCII character). Jellyfin bug not ported.",
            "The 400, 404 and 500 bodies have Ferrofin's error shape, not upstream's: a missing \
         item is NotFound()'s problem details there, an item that cannot have media sources \
         (GetStaticMediaSources' ArgumentException) and a cached file gone before it is \
         opened the exception middleware's text. Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "delete",
        path: "/Videos/ActiveEncodings",
        upstream_file: "Jellyfin.Api/Controllers/HlsSegmentController.cs",
        upstream_method: "StopEncodingProcess",
        ferrofin: "handlers/hls.rs stop_encoding_process (RequireAuth: [Authorize]; Query: \
               deviceId and playSessionId from query/required.json) → ferrofin-hls \
               hls_stream_manager.rs stop_encoding → ferrofin-mediaencoding \
               transcoding/manager.rs stop_transcoding_jobs and kill_matching \
               (TranscodeManager.KillTranscodingJobs, not awaited: the jobs of that \
               playSessionId, ignoring ASCII case, each stopped before the 204, as \
               KillTranscodingJob runs up to its first await), remove_and_tear_down and \
               tear_down (KillTranscodingJob: out of the registry, \
               TranscodingJob.Stop, the live stream left open), then on a task of its own \
               delete_partial_stream_files and FsFileCleaner (DeletePartialStreamFiles and \
               DeleteHlsPartialStreamFiles: 1500 ms before the first of at most ten attempts, \
               500 ms before each retry, which only an IOException earns); here, unlike \
               upstream, an attempt is skipped once a registered job has the output path",
        date: "2026-11-17",
        divergences: &[
            "A job started on the stopped job's output path while the deletion waits (the same \
         stream asked for again) keeps its files: the deletion ends at the first attempt that \
         finds it registered, and the job's own deletion takes them when it is stopped, else \
         the transcode-directory cleanup. Upstream deletes them, the new job's playlist and \
         segments with them. Jellyfin bug not ported (gl-1876).",
            "A killed progressive job's files go by the HLS rule, every file in its directory \
         whose name holds its stem, so its trimmed subtitle copy goes with its output; \
         upstream deletes the output file alone and makes no such copy.",
            "Access denied on one file does not end the attempt, so the job's other files are \
         still deleted; upstream's UnauthorizedAccessException leaves its loop at that file. \
         A directory the server may not list is logged as an error; upstream's \
         IgnoreInaccessible lists it as empty and logs nothing. A file is the job's when its \
         name holds the stem; upstream matches the whole path, so a directory whose own path \
         holds the stem would give up every file in it. Jellyfin bugs not ported.",
            "A file left behind is logged at debug, and each failed attempt once with the count \
         left, a warning while it will be retried and an error at the last; upstream logs \
         each file and each attempt at Error (LOGGING.md: nothing above debug that grows \
         with the segments, an error logged once).",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/Root",
        upstream_file: "Jellyfin.Api/Controllers/UserLibraryController.cs",
        upstream_method: "GetRootFolder",
        ferrofin: "handlers/user_library.rs get_root_folder (resolve_user: \
               RequestHelpers.GetUserId, then GetUserById) → ferrofin-core library_manager.rs \
               get_user_root_folder → user_root_folder.rs UserRootFolderStore::ensure, once \
               per process (LibraryManager.GetUserRootFolder: the directory created, the row \
               read by its derived id and created when missing, its Path reset when it \
               differs ordinally, as after a program data move) → dto_service.rs \
               get_base_item_dto with DtoOptions::default() (new DtoOptions())",
        date: "2026-11-15",
        divergences: &[
            "A created or reset row is saved at once; upstream keeps it in memory until the \
         root's next saving refresh (LibraryManager.cs:1449-1452). Both answer the same row.",
            "A missing row is created already named Media Folders; upstream's is named after \
         its directory (default) until its first refresh renames it \
         (UserRootFolder.BeforeMetadataRefresh), so only a new database's root differs.",
            "The 400 (an API key with no userId), 403 (another user's id without the \
             administrator role) and 404 (a userId naming no account) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "user-data"],
    },
    Verified {
        method: "get",
        path: "/Items/Latest",
        upstream_file: "Jellyfin.Api/Controllers/UserLibraryController.cs",
        upstream_method: "GetLatestMedia",
        ferrofin: "handlers/user_library.rs get_latest_media → ferrofin-core \
               user_view_manager.rs get_latest_items, items_for_latest_items, latest_parents \
               (UserViewManager.GetItemsForLatestItems, LibraryManager.GetLatestItemList, \
               SetTopParentIdsOrAncestors) → item_repository.rs get_latest_item_list, \
               latest_movie_items, latest_tv_repository.rs \
               (BaseItemRepository.GetLatestItemList, GetLatestMovieItems, GetLatestTvShowItems; \
               each row through mapped_rows, as DeserializeBaseItem: a row of an unknown \
               stored Type is skipped)",
        date: "2026-11-26",
        divergences: &[
            "The plain query over-fetches 10.11.8's limit * 5 where v12 fetches limit * 2, so \
         a request answered by it can reach containers upstream's cut leaves out. Fix path: \
         gl-303.",
            "A Channel parent answers empty: upstream's channel manager reads plugin channels, \
         and Ferrofin has none (native .NET plugin loading is out of scope).",
            "The 400 (an API key with no userId), 403 (another user's id without the \
             administrator role) and 404 (a userId naming no account) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/UserViews/GroupingOptions",
        upstream_file: "Jellyfin.Api/Controllers/UserViewsController.cs",
        upstream_method: "GetGroupingOptions",
        ferrofin: "handlers/user_views.rs get_grouping_options → ferrofin-core \
               user_view_manager.rs get_user_root_children",
        date: "2026-10-31",
        divergences: &[
            "The 400 (an API key with no userId), 403 (another user's id without the \
             administrator role) and 404 (a userId naming no account) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Devices",
        upstream_file: "Jellyfin.Api/Controllers/DevicesController.cs",
        upstream_method: "GetDevices",
        ferrofin: "handlers/devices.rs get_devices (RequireAdmin, Policies.RequiresElevation, \
               which an API key passes as its Administrator role claim does upstream; userId as \
               Guid? through empty_as_none_uuid: trimmed, an empty value null, a malformed one \
               the query binder's 400; undeclared parameters ignored) → items.rs effective_user_id \
               (RequestHelpers.GetUserId: an absent or nil userId is the caller, the nil id for \
               an API key; another account's id is admitted for the elevated caller) → \
               ferrofin-core device_manager.rs get_devices_for_user (DeviceManager.\
               GetDevicesForUser: every Devices row, DateLastActivity descending, then DeviceId \
               in the current culture as Comparer<string>.Default; a nil or absent id filters \
               nothing, as !userId.IsNullOrEmpty(); any other id must name an account, else \
               404 as ResourceNotFoundException, and keeps the devices resolve_access and \
               access_allows admit, as CanAccessDevice: an empty DeviceId is 400 first, then \
               EnableAllDevices or IsAdministrator, else EnabledDevices ignoring case or a device \
               not reporting SupportsPersistentIdentifier) → device_infos_for (ToDeviceInfo: the \
               DeviceOptions CustomName, a device whose user is gone a 404, raised in device \
               order with that 400) → to_device_info_dto (ToDeviceInfoDto; AccessToken is never \
               set) → QueryResult::from_items. Live on a scratch server (gl-1578): an API key \
               with no or a nil userId lists every device, an unknown userId is 404",
        date: "2026-11-24",
        divergences: &[
            "Capabilities carries what the device last reported (SaveCapabilities); upstream's \
         ToDeviceInfo never assigns it, so Jellyfin always answers a new ClientCapabilities \
         (empty lists, SupportsPersistentIdentifier true) beside the reported top-level \
         IconUrl. Kept: a parity fix does not remove data Ferrofin answers (owner, gl-1662, \
         2026-11-11).",
            "The 400 (an empty device id), 401 (no or bad token), 403 (not an administrator) and \
             404 (a userId naming no account, a device whose user is gone) bodies are Ferrofin's \
             error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Devices",
        upstream_file: "Jellyfin.Api/Controllers/DevicesController.cs",
        upstream_method: "DeleteDevice",
        ferrofin: "handlers/devices.rs delete_devices (RequireAdmin, Policies.RequiresElevation; \
               query.rs collection_values for [FromQuery] string[] id, which has no \
               CommaDelimitedCollectionModelBinder, so CollectionModelBinder: every id key \
               matched ignoring case, each value whole and form-decoded; without one the \
               indexed keys, id[0] up to the first index missing or those id.index names, and \
               with nothing under id the same under the empty name (an index named twice counts \
               once, where upstream looks the same device up again, to the same effect); no id an empty list and a \
               204; a blank value or a named index without one is null, whose GetDevice throws \
               ArgumentNullException, the exception middleware's 400; each form measured on \
               12.4) → ferrofin-core device_manager.rs get_device for \
               every id before any logout (DeviceManager.GetDevice: the DeviceId's row most \
               recently active, to_device_info as the GET /Devices row has it; one naming no \
               device is the 400 of devices.Any(f => f is null)) → get_devices by DeviceId \
               (GetDevices: DeviceId compared ordinally) → session_manager.rs logout_device for \
               each (SessionManager.Logout(Device): delete_device, then report_session_ended \
               for every session whose DeviceId matches ignoring case, an error logged; it \
               closes the session's sockets as the POST /Sessions/Logout row has it)",
        date: "2026-12-23",
        divergences: &[
            "The 400 (a blank or unknown id), 401 (no or bad token) and 403 (not an \
             administrator) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Devices/Options",
        upstream_file: "Jellyfin.Api/Controllers/DevicesController.cs",
        upstream_method: "UpdateDeviceOptions",
        ferrofin: "handlers/devices.rs update_device_options (RequireAdmin, \
               Policies.RequiresElevation; a missing or blank id and an empty body are 400) → \
               ferrofin-core device_manager.rs update_device_options (DeviceManager.\
               UpdateDeviceOptions: one upsert of CustomName, null when the body has none) → \
               session_manager.rs on_device_options_updated (the DeviceOptionsUpdated handler \
               SessionManager.OnDeviceManagerDeviceOptionsUpdated: every live session of the \
               device takes a non-blank name as its DeviceName with HasCustomDeviceName, a \
               blank one only clears HasCustomDeviceName)",
        date: "2026-11-10",
        divergences: &[
            "The 401 (no or bad token) and the 403 (not an administrator) bodies are Ferrofin's \
             error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/ScheduledTasks",
        upstream_file: "Jellyfin.Api/Controllers/ScheduledTasksController.cs",
        upstream_method: "GetTasks",
        ferrofin: concat!(
            "handlers/scheduled_tasks.rs get_tasks (RequireAdmin, Policies.RequiresElevation; \
             isHidden and isEnabled as bool?) → ferrofin-core scheduled_tasks.rs list_filtered \
             (ScheduledTasks.OrderBy(o => o.Name) in the current culture; the two filters only \
             on an IConfigurableScheduledTask) → ",
            scheduled_task_info!()
        ),
        date: "2026-11-15",
        divergences: &[
            ADOPTED_TRIGGER_FILE_DIVERGENCE,
            ADOPTED_FILE_LENIENCY_DIVERGENCE,
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["guide-refresh-progress"],
    },
    Verified {
        method: "get",
        path: "/ScheduledTasks/{taskId}",
        upstream_file: "Jellyfin.Api/Controllers/ScheduledTasksController.cs",
        upstream_method: "GetTask",
        ferrofin: concat!(
            "handlers/scheduled_tasks.rs get_task (RequireAdmin, Policies.RequiresElevation; \
             RequiredRouteString taskId: ConvertEmptyStringToNull, then [Required]) → \
             ferrofin-core scheduled_tasks.rs get_task (the Id matched ignoring case, as \
             OrdinalIgnoreCase; none is the 404) → ",
            scheduled_task_info!()
        ),
        date: "2026-11-15",
        divergences: &[
            ADOPTED_TRIGGER_FILE_DIVERGENCE,
            ADOPTED_FILE_LENIENCY_DIVERGENCE,
            "The 401 (no or bad token), 403 (not an administrator) and 404 (no task has that \
         id) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["guide-refresh-progress"],
    },
    Verified {
        method: "delete",
        path: "/ScheduledTasks/Running/{taskId}",
        upstream_file: "Jellyfin.Api/Controllers/ScheduledTasksController.cs",
        upstream_method: "StopTask",
        ferrofin: "handlers/scheduled_tasks.rs stop_task (RequireAdmin, \
               Policies.RequiresElevation; RequiredRouteString taskId: ConvertEmptyStringToNull, \
               then [Required]) → ferrofin-core scheduled_tasks.rs cancel_task (the Id matched \
               ignoring case, as OrdinalIgnoreCase; none is the 404) → cancel → \
               Registration::request_stop (ScheduledTaskWorker.Cancel/CancelIfRunning: the \
               run's token cancelled, State Cancelling until the run returns) → \
               execute_contained and finish (ExecuteInternal: the run records Cancelled when \
               its body stopped for it, else its own outcome, then ExecuteQueuedTasks)",
        date: "2026-11-27",
        divergences: &[
            "Stopping a task that is idle or already stopping answers 204 and changes nothing; \
         upstream's Cancel throws InvalidOperationException there, a 500. Jellyfin bug not \
         ported.",
            "A body still running STOP_WAIT (2 s) after the stop is dropped and recorded \
         Cancelled; upstream waits for ExecuteAsync however long it takes. The ferrofin-core \
         bodies check their token where upstream's do (gl-129, gl-1709, gl-2004, gl-2013, \
         gl-2017), but work running when the wait ends is still cut off mid-item. The \
         Keyframe Extractor, the five library bodies, Update Plugins and Migrate Trickplay \
         Image Location hand their per-item work no token, and Optimize database checks only \
         before its first statement (gl-2006). The guide refresh writes a tuner's channels, \
         and a listings provider's airings, as one write each and checks before it, where \
         upstream checks before each channel (gl-2006). The compiled-in extensions check \
         where their plugins do (gl-2005): LDAP-Auth's profile image task nowhere, so its \
         run is cut off after the wait where upstream's goes on to its end and is recorded \
         Completed. Fix path: gl-2006, after which the wait can go; the value is a candidate \
         setting (gl-1710).",
            "Optimize database records a run stopped before its optimisation Cancelled; \
         upstream's catch (Exception) around RunScheduledOptimisation swallows the \
         cancellation, logs it as an error and records the run Completed. Jellyfin bug not \
         ported.",
            "The 401 (no or bad token), 403 (not an administrator) and 404 (no task has that \
         id) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/ScheduledTasks/Running/{taskId}",
        upstream_file: "Jellyfin.Api/Controllers/ScheduledTasksController.cs",
        upstream_method: "StartTask",
        ferrofin: "handlers/scheduled_tasks.rs start_task (RequireAdmin, \
               Policies.RequiresElevation; RequiredRouteString taskId: ConvertEmptyStringToNull, \
               then [Required]; the task looked up first, none is the 404) → ferrofin-core \
               scheduled_tasks.rs start_task (the Id matched ignoring case, as \
               OrdinalIgnoreCase) → queue (TaskManager.Execute → ScheduledTaskWorker.Execute \
               with new TaskOptions(): no max runtime, the run started on its own task and not \
               awaited, so the request answers 204 at once; a task already running or stopping \
               keeps its one run and the request still answers 204, as ExecuteInternal's \
               InvalidOperationException goes unobserved) → execute_contained and finish \
               (ExecuteInternal: the run's result recorded, then ExecuteQueuedTasks)",
        date: "2026-11-27",
        divergences: &[
            "While the server shuts down, a start of an idle task answers 503 and starts \
         nothing: the task registry refuses new runs once its shutdown begins, a state \
         upstream's TaskManager.Execute has no check for. A task still running or stopping \
         answers 204 then, as at any other time.",
            "The 401 (no or bad token), 403 (not an administrator) and 404 (no task has that \
         id) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/ScheduledTasks/{taskId}/Triggers",
        upstream_file: "Jellyfin.Api/Controllers/ScheduledTasksController.cs",
        upstream_method: "UpdateTask",
        ferrofin: "handlers/scheduled_tasks.rs update_task_triggers (RequireAdmin, \
               Policies.RequiresElevation; RequiredRouteString taskId: ConvertEmptyStringToNull, \
               then [Required]; JsonSeqBody for [FromBody, Required] TaskTriggerInfo[], its null \
               entries dropped as the Triggers setter's Where(i => i is not null)) → \
               ferrofin-core scheduled_tasks.rs update_triggers (the Id matched ignoring case; \
               none is the 404) → set_triggers (GetTrigger's ArgumentException for an unnamed \
               trigger type, a daily or weekly trigger with no TimeOfDayTicks, a weekly one \
               with no DayOfWeek and an interval one with no IntervalTicks, and the \
               ArgumentOutOfRangeException WeeklyTrigger.Start throws for a weekday no member \
               names: each the 400 ExceptionMiddleware answers, text/plain, \"Error processing \
               request.\", as a failed SaveTriggers is its 500; then SaveTriggers, a failed \
               write keeping the old triggers, and the new list in place of the old, daily and \
               weekly ones re-armed for their next occurrence as ReloadTriggerEvents(false) \
               re-arms them)",
        date: "2026-11-27",
        divergences: &[
            "A list holding a trigger upstream cannot build is refused before anything is \
         saved. Upstream's setter runs SaveTriggers first and throws after (for a weekday no \
         member names, after the new list is also in place), so the file it refused is the \
         one it loads at its next start, and Jellyfin does not start. Jellyfin bug not \
         ported.",
            "The triggers are saved to Ferrofin's trigger store, not to an adopted Jellyfin's \
         {ConfigurationDirectoryPath}/ScheduledTasks/{id}.js, which is only read.",
            "A saved interval trigger is anchored on the task's last completion, not re-armed at \
         now + 1 minute + interval: an interval that has already passed since the last run \
         starts the task at the next scheduler sweep, and on a task that has never \
         completed, a save once the first-run delay since startup has passed does too, where \
         upstream arms now + 1 hour on every save (the accepted divergence recorded at \
         trigger_due in ferrofin-core scheduled_tasks.rs).",
            "An IntervalTicks of zero or less is saved and never fires. Upstream checks only \
         that it is set: a zero interval re-arms a minute after each run, and a negative one \
         of more than a minute throws from the timer once the task has a result, a 400 after the \
         list is saved. jellyfin-web offers neither. Jellyfin bug not ported.",
            "The 401 (no or bad token), 403 (not an administrator) and 404 (no task has that \
         id) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Library/Refresh",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "RefreshLibrary",
        ferrofin: "handlers/library.rs refresh_library (RequireAdmin, \
               Policies.RequiresElevation) → TaskManager::cancel_if_running_and_queue on the \
               RefreshLibrary task's wire id (LibraryManager.ValidateMediaLibrary → \
               TaskManager.CancelIfRunningAndQueue<RefreshMediaLibraryTask>) → ferrofin-core \
               scheduled_tasks.rs cancel (CancelIfRunning) and queue_scheduled \
               (QueueScheduledTask with new TaskOptions(): started when Idle, else queued \
               until the cancelled run has ended, which RefreshLibraryTask::execute does \
               once the scan its stop cancelled has: LibraryManager::stopped_scan_ended, as \
               RefreshMediaLibraryTask.ExecuteAsync returns when \
               ValidateMediaLibraryInternal does; a scan another request joined while it \
               was queued is not cancelled and runs on for that request); a failure is \
               logged as \"Error refreshing library\" and the answer is 204 either way, as \
               the controller's catch",
        date: "2026-11-27",
        divergences: &[
            "A Scan Media Library run the refresh cancels waits for its scan to end for \
         STOP_WAIT (2 s) at most, then is recorded Cancelled while the scan finishes its item \
         (or the refresh it is serving, a whole folder's at most); upstream's run stays \
         Cancelling until \
         ValidateMediaLibraryInternal returns, however long. The scan queue still starts the \
         new scan after the stopping one. Fix path: the wait goes once every task body \
         whose upstream passes its token to its work does so too (gl-2006); its value is a \
         candidate setting (gl-1710).",
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "post",
        path: "/Library/Series/Added",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "PostUpdatedSeries",
        ferrofin: SERIES_UPDATED_FERROFIN,
        date: "2026-12-20",
        divergences: SERIES_UPDATED_DIVERGENCES,
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Library/Series/Updated",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "PostUpdatedSeries",
        ferrofin: SERIES_UPDATED_FERROFIN,
        date: "2026-12-20",
        divergences: SERIES_UPDATED_DIVERGENCES,
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Apply/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "ApplySearchCriteria",
        ferrofin: "handlers/item_lookup.rs apply_search_criteria (RequireAdminWithDefault: \
               Policies.RequiresElevation under the controller's default policy; the item by \
               GetItemById(itemId, User.GetUserId()), a 404 when it is missing or the caller \
               cannot see it; replaceAllImages defaults to true; the body is the chosen \
               RemoteSearchResult, logged with its provider ids; GetItemById's 400 for a nil \
               id) → MetadataRefreshOptions \
               with FullRefresh for metadata and images, ReplaceAllMetadata, \
               RemoveOldMetadata, ReplaceAllImages = replaceAllImages and SearchResult = the \
               body → LibraryManager::refresh_full_item (RefreshFullItem) awaited on \
               handlers.rs run_detached's task (CancellationToken.None; the request's span \
               and culture, a failure after a hang-up logged), routed by ferrofin-core \
               library_manager/item_refresh.rs identify_target: an item with a path \
               through run_refresh_scan of scan_target in the scan queue's priority lane \
               (RefreshItem: the item, then ValidateChildren with the same options, so a \
               folder's children refresh under the chosen result too; a scan running then \
               leaves the folder to it, library_scan.rs hand_over, or, while it still lists \
               the libraries, lists the folder's library again, plan_libraries, as \
               upstream's validation lists each folder when it comes to it; nothing is refused: \
               an item whose path no library location covers is planned outside every \
               library, library_scan.rs libraries_outside and outside_library, under the \
               folder below the AggregateFolder its parents lead to, which \
               GetCollectionFolders walks up to and finds in no library's \
               PhysicalLocations, so it refreshes with GetLibraryOptions' new \
               LibraryOptions(), keeps that folder as its parent and top parent and names \
               no collection folder in its ancestors, GetAncestorIds; a folder there \
               validates its subtree, adding and removing children, as in a library, \
               and nothing is removed while its directory cannot be listed), an artist \
               known only \
               by name through the scanner's ScanTarget::Artist, any other item (a file \
               with no TopParentId too) through ProviderManager::refresh_full_item; the \
               chosen ids replace the item's \
               (item.SetProviderIds) with the refresh's save of it, a path-less item's \
               before its providers run → 204. A refresh stopped by the server shutting \
               down answers 503.",
        date: "2026-11-27",
        divergences: &[
            "A folder's Identify that does not replace the images or regenerate the trickplay \
         tiles, served inside a scan that does once that scan has listed the libraries, \
         leaves the scan's older listing of the folder in force, so a file deleted in \
         between is stored again until the next scan; upstream lists and saves one folder at a time. Fix path: gl-2294.",
            "A media file with no TopParentId refreshes through the provider manager, \
         without the probe and local readers upstream's metadata service runs, and an \
         item outside every library location is not refreshed when its stored parents \
         lead to no folder under the AggregateFolder, when its path holds a location a \
         library still lists, or when that folder holds a path of the same refresh a \
         library holds, and Apply still answers 204; upstream refreshes each in full. \
         Fix path: gl-2030.",
            "An item whose path no library location covers refreshes at once as in no \
         library: with new LibraryOptions(), no collection folder in its ancestors (so \
         a series' presentation key names no library), and a folder's children \
         resolved with the library type of its own kind or, for a plain folder, of \
         what is stored under it (untyped, a mixed library's walk, when that names \
         several), so they keep their kinds; upstream still finds the \
         item in its old library, with that library's type (and its options while the \
         library exists), until the library's cached \
         CollectionFolder.PhysicalLocationsList is read again (its own refresh, \
         ValidateTopLibraryFolders, the next scan), and resolves the children with no \
         content type after, under which a music folder's albums become plain folders, \
         its books are dropped and home or music videos change kind. Fix path: gl-2031, \
         an owner decision.",
            "The 400 (an itemId or body the binder cannot read, or the nil id), 401 (no or bad \
             token), 403 (not an administrator, or a remote caller the user's remote-access \
             restriction refuses) and 404 bodies are Ferrofin's error shape, not upstream's. Fix \
             path: gl-666.",
        ],
        refs: &[
            "metadata-refresh",
            "metadata-providers",
            "images",
            "access-filtering",
            "scan-failure-isolation",
            "trickplay",
        ],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/Refresh",
        upstream_file: "Jellyfin.Api/Controllers/ItemRefreshController.cs",
        upstream_method: "RefreshItem",
        ferrofin: "handlers/item_update.rs refresh_item (RequireAdmin, \
               Policies.RequiresElevation; the item by GetItemById(itemId, \
               User.GetUserId()), a 404 when it is missing or the caller cannot see it and \
               a 400 for a nil id; metadataRefreshMode and imageRefreshMode default to None \
               and replaceAllMetadata, replaceAllImages and regenerateTrickplay to false; \
               MetadataRefreshOptions::for_item_refresh: ForceSave for a FullRefresh of \
               either kind or either replace, RemoveOldMetadata = replaceAllMetadata, \
               IsAutomated false, RegenerateTrickplay) → \
               LibraryManager::queue_item_refresh, routed by ferrofin-core \
               library_manager/item_refresh.rs refresh_target (QueueRefresh at High \
               priority, then the queue's RefreshItem or RefreshArtist): a \
               CollectionFolder's physical folders \
               (RefreshCollectionFolderChildren), every library for either root (the \
               user root's refresh draws its image after the library tiles; the \
               AggregateFolder's, a request of its own (ScanRequest::aggregate), draws its \
               own image and the user root's and then refreshes its virtual \
               PlaylistsFolder child and every playlist in it with the same options \
               through ProviderManager::refresh_single_item, unless the folder's \
               directory is empty or gone, library_scan.rs refresh_folder_playlists: \
               LibraryManager.CreateRootFolder, AggregateFolder.GetNonCachedChildren, \
               Folder.RefreshChildMetadata and IsLibraryFolderAccessible), another \
               folder's subtree (the folder, then ValidateChildren with the same options) \
               and a file's own path (RefreshSingleItem's metadata service), each as a scan \
               through queue_refresh_scan but the AggregateFolder's, which \
               queue_item_refresh spawns itself (spawn_scan); a file's, an artist's and a \
               folder's run ahead of queued scans, one after another, and inside a running \
               one (library_scan.rs serve_walk; a folder's only in a plain library \
               validation, which leaves the folder to it, hand_over); the scan plans an item whose \
               path no library location covers outside every library as the Identify row \
               says (library_scan.rs libraries_outside: new LibraryOptions(), no collection \
               folder in its ancestors); a music artist by artist_target \
               (RefreshArtist: the artist folders above its credited albums, found from \
               one read of the ancestors per album folder as MusicAlbum.GetMusicArtist \
               walks them, validate their children, then the artist refreshes); a box set, \
               playlist, view, virtual season, person, genre, studio or channel (and a \
               file with no TopParentId) through ProviderManager::queue_refresh at High \
               priority → 204 without waiting for the refresh.",
        date: "2026-11-27",
        divergences: &[
            "A media file with no TopParentId refreshes through the provider manager, \
         without the probe and local readers upstream's metadata service runs, and an \
         item outside every library location is not refreshed when its stored parents \
         lead to no folder under the AggregateFolder, when its path holds a location a \
         library still lists, or when that folder holds a path of the same refresh a \
         library holds; upstream refreshes each in full. Fix path: gl-2030.",
            "An item whose path no library location covers refreshes at once as in no \
         library: with new LibraryOptions(), no collection folder in its ancestors (so \
         a series' presentation key names no library), and a folder's children \
         resolved with the library type of its own kind or, for a plain folder, of \
         what is stored under it (untyped, a mixed library's walk, when that names \
         several), so they keep their kinds; upstream still finds the \
         item in its old library, with that library's type (and its options while the \
         library exists), until the library's cached \
         CollectionFolder.PhysicalLocationsList is read again (its own refresh, \
         ValidateTopLibraryFolders, the next scan), and resolves the children with no \
         content type after, under which a music folder's albums become plain folders, \
         its books are dropped and home or music videos change kind. Fix path: gl-2031, \
         an owner decision.",
            "Upstream runs every queued item refresh on one queue, started at once and one \
         after another, beside a library validation. Ferrofin runs a file's and a folder's \
         refresh in the scan queue's priority lane: ahead of queued scans, and inside a \
         running one, which stands still meanwhile. A folder's waits while the running scan \
         lists the libraries or removes what is gone, and until it ends when it is not a plain library \
         validation or the request refreshes less than a default scan does; a \
         file's refresh asked for meanwhile runs first. \
         A whole library's or the root's queues like a scan, behind the running and the \
         queued ones, and an item no scan covers (a box set, playlist, view, virtual season, \
         person, genre, studio or channel) refreshes on the provider manager's queue, so \
         refreshes on the two queues can run at once or in another order. Fix path: gl-2266.",
            "The 400 (an itemId the route binder cannot read, or the nil id), 401 (no or bad \
             token), 403 (not an administrator) and 404 bodies are Ferrofin's error shape, not \
             upstream's. Fix path: gl-666.",
        ],
        refs: &[
            "metadata-refresh",
            "metadata-providers",
            "images",
            "access-filtering",
            "scan-failure-isolation",
            "trickplay",
        ],
    },
    Verified {
        method: "get",
        path: "/Libraries/AvailableOptions",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetLibraryOptionsInfo",
        ferrofin: "handlers/library.rs get_available_options (FirstTimeSetupOrAuth, \
               Policies.FirstTimeSetupOrDefault; representative_item_types, \
               GetRepresentativeItemTypes; the media segment providers for a Video or an \
               Audio type only, MediaSegmentManager.GetSupportedProviders, as ferrofin-core \
               media_segment_manager.rs enabled_segment_providers lists them) → \
               ferrofin-providers provider_manager.rs get_library_options_info (a disabled \
               plugin's named metadata source left out) → \
               library_options.rs library_options_info (GetAllMetadataPlugins' summaries as \
               the providers() registry: each list from the representative types' own \
               providers, once by name; default_enabled_for: IsSaverEnabledByDefault, \
               IsMetadataFetcherEnabledByDefault and IsImageFetcherEnabledByDefault; the \
               fetchers and the readers in GetMetadataProvidersInternal's and \
               GetImageProvidersInternal's order over new LibraryOptions(): the server-wide \
               MetadataOptions order, IHasOrder, registration; fetched_image_types in the image \
               fetchers' order, the extractors last; the similarity providers \
               remote first, only the local ones ticked) → ferrofin-model configuration.rs \
               default_image_options (TypeOptions.DefaultImageOptions). The image fetchers \
               and image types of a movie, a box set, a music video, an artist and an album \
               compared live on 12.4 with Fanart 15.0.0.0 installed",
        date: "2026-12-24",
        divergences: &[
            "TheTVDB (series, seasons and episodes), fanart.tv (movies, box sets, music videos, \
             series, seasons, artists and albums), Open Subtitles, LrcLib Lyrics and Intro \
             Skipper are listed, and the image types the first two supply are supported, \
             without a plugin installed: Ferrofin compiles them in (CLAUDE.md, Current scope), \
             where stock v12.4 lists them only with their plugins.",
            "TheTVDB plugin's movie providers and its Missing Episode Fetcher (series) are not \
             ported, so neither is listed where Jellyfin with the plugin lists them. Fix \
             paths: gl-1405 (movies), gl-2254 (missing episodes).",
            "fanart.tv is named FanArt, where the Fanart plugin's providers are named Fanart. \
             Fix path: gl-1990.",
            "A season's fanart.tv and TheMovieDb providers, which tie on IHasOrder (1), are \
             listed TheMovieDb first, and the season's SupportedImageTypes in that order; \
             Jellyfin registers plugin assemblies first, so with the Fanart plugin it lists \
             Fanart first (seen on 12.4 with Fanart 15). Fix path: gl-2001.",
            "A WASM plugin's metadata source is listed as an image fetcher of its types too, \
             and adds nothing to SupportedImageTypes: its interface names no image types. Fix \
             path: gl-1992.",
            "A disabled plugin's subtitle, media segment and metadata providers are dropped at \
             once, upstream's at the restart. Fix path: gl-729.",
            "The 401 (no or bad token, a disabled user) and 403 (a user without remote access, \
             from outside the LAN) bodies are Ferrofin's error shape, not upstream's. Fix \
             path: gl-666.",
            "HEAD is answered as GET is, where the [HttpGet]-only action answers 405. Fix \
             path: gl-1840.",
        ],
        refs: &["query-binding"],
    },
    Verified {
        method: "get",
        path: "/Library/MediaFolders",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetMediaFolders",
        ferrofin: "handlers/library.rs get_media_folders (RequireAdmin, \
               Policies.RequiresElevation; no user read, so an API key is served; isHidden \
               keeps the folders whose IsHidden equals it, true only for PlaylistsFolder \
               under either stored spelling) → ferrofin-core user_view_manager.rs \
               get_media_folders (root_children for GetUserRootFolder().Children and \
               RootFolder.VirtualChildren, the Live TV view left out; item_visibility.rs \
               without_disabled_libraries for GetLibraryOptions(i).Enabled, which the \
               playlists folder always passes; OrderBy(i => i.SortName) as a stable sort \
               of the libraries then the playlists folder by item_repository.rs \
               folder_sort_name under the request culture's comparer) → \
               DtoService get_base_item_dtos with DtoOptions::default() and no user (new \
               DtoOptions(), no UserData) → QueryResult::from_items",
        date: "2026-11-13",
        divergences: &[
            "The 401 and 403 bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images"],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/MusicAlbum",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetMusicAlbumRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs music_album_remote_search (RequireAuth; JsonBody for \
               the [Required] body; to_request: AlbumInfo's AlbumArtists, ArtistProviderIds and \
               SongInfos ride along) → ferrofin-providers provider_manager.rs remote_search \
               (ProviderManager.GetRemoteSearchResults: the reference item's library options, \
               or none for no ItemId; CanRefreshMetadata: IncludeDisabledProviders first, then \
               a locked item or an extra (ExtraType set) refuses every provider, then the \
               fetcher checkboxes; SearchProviderName ignoring case; the configured then \
               default order; the server's language and country for blank ones; each \
               provider's results stamped with its name and merged by a shared provider id, \
               ImageUrl filled; a failing provider logged and skipped. The providers run \
               together and merge in provider order, which gives the C# loop's list) → \
               MusicBrainzAlbumSearchProvider \
               (MusicBrainzAlbumProvider.GetSearchResults: album_id_or_song_id and \
               album_artist_mbid are AlbumInfoExtensions' GetReleaseId, GetReleaseGroupId and \
               GetMusicBrainzArtistId, each id through IsValidProviderId; or_failed fails the \
               provider on any failed request, as the C# HttpError does, except a by-id \
               lookup's 404 (NotFoundAsNullAsync), so a 404 or malformed release id falls to \
               the release group and an unknown group to the arid:/artist: search; \
               GetReleaseGroupResultAsync's \
               walk in musicbrainz.rs release_group_releases skips a release that answers 404 \
               and stops at one that fails otherwise, keeping the releases before it, as \
               GetRemoteSearchResults keeps what it added before the exception) and \
               AudioDbSearchProvider (AudioDbAlbumProvider: no results)",
        date: "2026-11-14",
        divergences: &[
            "The search by album and artist name drops the stray `c` the C# appends after the \
         artist phrase (`artist:\"…\"c`), a typo that adds a bare term to the lucene query.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/MusicArtist",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetMusicArtistRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs music_artist_remote_search (RequireAuth; JsonBody for \
               the [Required] body; to_request: ArtistInfo's SongInfos ride along) → \
               ferrofin-providers provider_manager.rs remote_search (as for MusicAlbum: \
               ProviderManager.GetRemoteSearchResults) → MusicBrainzArtistSearchProvider \
               (MusicBrainzArtistProvider.GetSearchResults, Order 0: artist_mbid is \
               AlbumInfoExtensions.GetMusicBrainzArtistId(ArtistInfo) through \
               IsValidProviderId; or_failed fails the provider on any failed request, as the \
               C# HttpError does, except the lookup's 404 (NotFoundAsNullAsync), so a 404 or \
               malformed id falls to the name search; a blank name finds nothing; the phrase \
               search, then artistaccent: for a name with diacritics) and \
               AudioDbSearchProvider (AudioDbArtistProvider.GetSearchResults, Order 1: \
               audiodb.rs search_artists asks artist.php?i= for a non-blank AudioDbArtist \
               id, else artist-mb.php?i= for artist_mbid, else search.php?s= for a \
               non-blank name, each answer whole and none falling through to the next; \
               the artist-mb.php answer is read from the copy the metadata and the images \
               share, kept on disk for 2 days as EnsureArtistInfo keeps it, and the other \
               two are asked every time, as FetchArtists (compared 2026-12-24); \
               a failed request fails the provider, as EnsureSuccessStatusCode does, and \
               a 404 is no artists, where upstream's throw is logged, the same empty \
               contribution; \
               audiodb_artist_result is ToRemoteSearchResult: strArtist, strArtistThumb as \
               given, the strBiographyEN text HTML-stripped or \"\", the non-empty \
               idArtist and strMusicBrainzID ids, intFormedYear through \
               NumberStyles.Integer)",
        date: "2026-11-26",
        divergences: &[
            "TheAudioDB's answer to a MusicBrainz id is kept only when it is a success that \
         parses as an artist answer and the id is only ASCII letters, digits and hyphens, \
         and a kept file that does not parse is asked for again; upstream keeps any success, \
         puts any id in the path, and fails on such a file for 2 days. Jellyfin bug not \
         ported.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Movie",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetMovieRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs movie_remote_search (RequireAuth, the controller's \
               [Authorize]; JsonBody for the [Required] body, MovieInfo adding nothing to \
               ItemLookupInfo; to_request) → ferrofin-providers provider_manager.rs \
               remote_search (as for MusicAlbum: ProviderManager.GetRemoteSearchResults) → \
               TmdbSearchProvider for TmdbKind::Movie (TmdbMovieProvider.GetSearchResults, \
               Order 1: a Tmdb id pins the title through tmdb.rs details_for_locale \
               (GetMovieAsync: Title ?? OriginalTitle, the poster, the overview, PremiereDate \
               and ProductionYear from the release date, the Tmdb id and the Imdb id TMDb \
               knows), a failed lookup going on; else an Imdb, then a Tvdb id through \
               find_by_external_id (FindByExternalIdAsync with GetImageLanguagesParam, which it \
               passes through NormalizeLanguage once more), whose \
               movie_results answer even when empty, a failed request going on; else the name \
               search with Year (SearchMovieAsync, include_adult from the plugin settings), \
               each row with its Tmdb id only) and OmdbSearchProvider for OmdbKind::Movie \
               (OmdbItemProvider.GetSearchResults, Order 2: a non-blank Imdb id asks i= for \
               the one record; else the name through ParseName, whose year fills a missing \
               Year, asks s= with type=movie; each row's Title, Imdb id, ProductionYear from \
               Year's first four characters, PremiereDate from Released, the poster unless \
               N/A, and the lookup's IndexNumber and ParentIndexNumber)",
        date: "2026-11-15",
        divergences: &[
            "A TMDb id with surrounding whitespace or a leading sign (` 603 `, `+603`) pins \
         the title, where v12.4's TryParseTmdbId (NumberStyles.None) reads it as no id and \
         goes on to the IMDb and TVDB ids and the name search; and a padded IMDb or TVDB id \
         is trimmed before TMDb's /find and OMDb's i=, where v12.4 sends it as typed. Fix \
         path: gl-1774.",
            "A TMDb result's PremiereDate is the release date at UTC midnight; upstream's \
         ToUniversalTime reads it as the server's local midnight, so on a host not on UTC \
         the instant differs by the offset, and on one east of UTC a 1 January release's \
         ProductionYear is the year before. Fix path: gl-490.",
            "TheTVDB's movie search (jellyfin-plugin-tvdb TvdbMovieProvider.GetSearchResults) \
         is not ported, so a movie Identify lists no TheTVDB candidates where Jellyfin with the \
         plugin does. Fix path: gl-1405.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Trailer",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetTrailerRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs trailer_remote_search (RequireAuth, the controller's \
               [Authorize]; JsonBody for the [Required] body, TrailerInfo adding nothing to \
               ItemLookupInfo; to_request) → ferrofin-providers provider_manager.rs \
               remote_search (as for MusicAlbum: ProviderManager.GetRemoteSearchResults) → \
               OmdbSearchProvider::for_trailers, the one trailer provider (OmdbItemProvider's \
               IRemoteMetadataProvider<Trailer, TrailerInfo>, Order 2: GetSearchResultsInternal's \
               `_ => \"movie\"` arm, so type=movie, the search otherwise as Movie's OMDb one)",
        date: "2026-11-14",
        divergences: &[
            "A padded IMDb id is trimmed before OMDb's i=; v12.4 sends it as typed. Fix \
         path: gl-1774.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/MusicVideo",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetMusicVideoRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs music_video_remote_search (RequireAuth, the \
               controller's [Authorize]; JsonBody for the [Required] body; to_request carries \
               MusicVideoInfo's Artists) → ferrofin-providers provider_manager.rs \
               remote_search (as for MusicAlbum: ProviderManager.GetRemoteSearchResults), where \
               no registered provider supports MusicVideo, so the answer is []: v12.4 has no \
               IRemoteSearchProvider<MusicVideoInfo>",
        date: "2026-11-14",
        divergences: &[
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Series",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetSeriesRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs series_remote_search (RequireAuth, the controller's \
               [Authorize]; JsonBody for the [Required] body, SeriesInfo adding nothing to \
               ItemLookupInfo; to_request) → ferrofin-providers provider_manager.rs \
               remote_search (as for MusicAlbum: ProviderManager.GetRemoteSearchResults) → \
               TmdbSearchProvider for TmdbKind::Series (TmdbSeriesProvider.GetSearchResults, \
               Order 1: a Tmdb id pins the series through tmdb.rs details_for_locale \
               (GetSeriesAsync, MapTvShowToRemoteSearchResult: Name ?? OriginalName, the \
               poster, the overview, the Tmdb id and the Imdb and Tvdb ids from external_ids, \
               PremiereDate and ProductionYear from the first air date), a failed lookup going \
               on; else an Imdb, then a Tvdb id through find_by_external_id with the bare \
               normalized language, whose tv_results answer even when empty, each row stamped \
               with the id searched by; else the name search with no year, SearchSeriesAsync's \
               year left at 0), OmdbSearchProvider for OmdbKind::Series (as for Movie, \
               type=series) and the compiled-in TvdbSearchProvider (jellyfin-plugin-tvdb \
               5c4592f TvdbSeriesProvider.GetSearchResults, no IHasOrder so 50: a Tvdb id, \
               else an Imdb, Zap2It or Tmdb id resolved through /search/remoteid, pins the \
               series' extended record; else tvdb.rs search, the parsed comparable name, five \
               results ranked as FindSeriesInternal ranks them and kept within a year of Year)",
        date: "2026-11-15",
        divergences: &[
            "TheTVDB's results are listed too (SearchProviderName TheTVDB, ProviderIds.Tvdb): \
         Ferrofin compiles its remote providers in (CLAUDE.md, Current scope), where stock \
         v12.4 lists TheTVDB only with jellyfin-plugin-tvdb installed.",
            "TheTVDB's search differs from the plugin's: a lookup whose only id is Tmdb is \
         resolved by that id instead of searched by name, a non-numeric or zero Tvdb id is \
         passed over where the plugin's search fails, a remote id pins the first series among \
         its hits where the plugin reads only the first hit, the pinned result has the \
         record's own-language name and overview, no PremiereDate, the first poster artwork \
         and Tmdb and Zap2It ids, and name-search hits carry an overview but no Imdb, Zap2It \
         or Tmdb id, so none merges into TheMovieDb's row for the same show. Fix path: \
         gl-1775.",
            "A TMDb id with surrounding whitespace or a leading sign (` 1396 `, `+1396`) pins \
         the series, where v12.4's TryParseTmdbId (NumberStyles.None) reads it as no id and \
         goes on to the IMDb and TVDB ids and the name search. A padded IMDb or TVDB id is \
         trimmed before TMDb's /find, an IMDb one before OMDb's i=, and an IMDb, Zap2It or \
         TMDb one before TheTVDB's remote-id search, where v12.4 and the plugin send them as \
         typed; the /find rows are stamped with the id untrimmed, where SetProviderId trims. \
         Fix path: gl-1774.",
            "A TMDb result's PremiereDate is the first air date at UTC midnight; upstream's \
         ToUniversalTime reads it as the server's local midnight, so on a host not on UTC \
         the instant differs by the offset. Fix path: gl-490.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/RemoteImages",
        upstream_file: "Jellyfin.Api/Controllers/RemoteImageController.cs",
        upstream_method: "GetRemoteImages",
        ferrofin: "handlers/remote_images.rs get_remote_images (RequireAuth, the controller's \
               [Authorize]; type, startIndex, limit, providerName and includeAllLanguages, \
               false by default; require_item, GetItemById(itemId, User.GetUserId()): a \
               missing item, or one a signed-in user cannot see, is a 404, and an API key's \
               caller is not checked; RemoteImageQuery with IncludeDisabledProviders; the \
               provider list GetRemoteImageProviderInfo filtered to those whose \
               SupportedImages hold type, its names Distinct(OrdinalIgnoreCase); \
               TotalRecordCount before paging, then Skip(startIndex) and Take(limit), a \
               negative skip skipping none and a negative take taking none) → \
               ferrofin-providers provider_manager.rs get_available_remote_images → \
               available_images_for (ProviderManager.GetAvailableRemoteImages: \
               ordered_image_sources, GetRemoteImageProviders through \
               GetImageProvidersInternal: image_sources_for's Supports per kind in \
               registration order (a season's fanart.tv and TheMovieDb tie excepted, see the \
               divergences), then the library's TypeOptions ImageFetcherOrder, else the \
               server's, matched exactly, \
               then library_options.rs default_image_order's IHasOrder, a stable sort; \
               providerName matched OrdinalIgnoreCase; type matched against \
               GetSupportedImages; IncludeDisabledProviders, so CanRefreshImages' lock, extra \
               and enabled-fetcher checks do not apply; GetPreferredMetadataLanguage through \
               preferred_metadata_language; every provider asked together, Task.WhenAll, and \
               their blocks joined in provider order; per provider GetImages' type filter, \
               its language filter unless includeAllLanguages (no language, the preferred \
               one, or en, when the preferred language is not blank) and ferrofin-model \
               extensions.rs order_by_language_descending, OrderByLanguageDescending) → \
               images_from, each provider's GetImages: tmdb_images through tmdb.rs \
               all_images, season_images, episode_images, collection_images and \
               person_images (TmdbMovieImageProvider, Order 0, a Tmdb id else an Imdb id \
               through /find; TmdbSeriesImageProvider, 2, a Tmdb id alone; \
               TmdbSeasonImageProvider and \
               TmdbEpisodeImageProvider, 1, by the series' Tmdb id and the season and \
               episode numbers, an episode with no season number in season 1, an episode's \
               numbers mapped through the series' episode group of its DisplayOrder, asked \
               with no language as GetEpisodeAsync asks it, tmdb.rs episode_group (the \
               metadata-providers row), a failed group request offering nothing; \
               TmdbBoxSetImageProvider and TmdbPersonImageProvider, 0, a Tmdb id alone; none \
               searches by name; \
               ConvertToRemoteImageInfo: the size setting per family, the ThumbnailSizes \
               preview, the dimensions only at the original size, vote average and count, \
               GetImageLanguage with the region added only when it contradicts the request \
               and \"\" for an untagged image, a languaged backdrop as a Thumb, RatingType \
               Score), tvdb_images and tvdb.rs (jellyfin-plugin-tvdb v24 \
               TvdbSeriesImageProvider, TvdbSeasonImageProvider and TvdbEpisodeImageProvider, \
               a season or an episode by its own Tvdb id, else by its numbers in the series' \
               display order, a season's art else the aired season's; a series' and a \
               season's artwork typed by the name /artwork/types lists its type id under, \
               GetImageType; no IHasOrder so 50; \
               tvdb_image_language, NormalizeToJellyfin's culture match and its zhtw, pt and \
               por overrides), fanart_images and fanart_season_images through fanart.rs \
               (jellyfin-plugin-fanart 15, the release Jellyfin 12.4's plugin catalogue \
               installs: MovieProvider for a movie, a box set by its TMDb collection id and \
               a music video, SeriesProvider, SeasonProvider, ArtistProvider and \
               AlbumProvider, their Order 1, 1, 1, 0 and 1; each array's fixed width and \
               height, a series or season thumb added before 2016-01-08 at 500x281, the \
               series leg's season filter, the URL as given and its /bigpreview/ twin as \
               the thumbnail, likes read as int.TryParse reads them, 00 as no language, \
               the album matched by its release or release-group id, the plugin's \
               width-first sort; RatingType Likes), keyed_images (AudioDbArtistImageProvider, \
               Order 1, and AudioDbAlbumImageProvider, 2, through audiodb.rs: the artist by \
               its MusicBrainz id, else by its AudioDbArtist id, and its thumb, logo, banner \
               and three fanart, the album's thumb and CD art, each answer kept on disk for 2 \
               days as EnsureArtistInfo, EnsureArtistInfoByAudioDbId and EnsureInfo keep it, \
               compared 2026-12-24; \
               OmdbImageProvider, 90, the Imdb id's Poster, N/A as none; \
               StudiosImageProvider through studios.rs, GetComparableName against the \
               repository's thumbs.txt, kept a day). Compared at the pinned v12.4 tag, and \
               live on 12.4 with Fanart 15.0.0.0 installed",
        date: "2026-12-24",
        divergences: REMOTE_IMAGES_DIVERGENCES,
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/RemoteImages/Providers",
        upstream_file: "Jellyfin.Api/Controllers/RemoteImageController.cs",
        upstream_method: "GetRemoteImageProviders",
        ferrofin: "handlers/remote_images.rs get_remote_image_providers (RequireAuth; \
               require_item's 404, as for GET /Items/{itemId}/RemoteImages) → \
               ferrofin-providers provider_manager.rs get_remote_image_provider_info \
               (ProviderManager.GetRemoteImageProviderInfo: GetRemoteImageProviders(item, \
               true) in ordered_image_sources' order, each provider's Name and \
               GetSupportedImages, RemoteImageSource::supported_images, each list verbatim \
               from the C# provider). Compared at the pinned v12.4 tag, and live on 12.4 \
               with Fanart 15.0.0.0 installed",
        date: "2026-12-24",
        divergences: REMOTE_IMAGE_PROVIDERS_DIVERGENCES,
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/BoxSet",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetBoxSetRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs box_set_remote_search (RequireAuth, the controller's \
               [Authorize]; JsonBody for the [Required] body, BoxSetInfo adding nothing to \
               ItemLookupInfo; to_request) → ferrofin-providers provider_manager.rs \
               remote_search (as for MusicAlbum: ProviderManager.GetRemoteSearchResults) → \
               TmdbBoxSetSearchProvider (TmdbBoxSetProvider.GetSearchResults, no IHasOrder so \
               50: a Tmdb id above 0 pins the collection through tmdb.rs collection \
               (GetCollectionAsync with GetImageLanguagesParam): its Name, the poster_path \
               poster and its Tmdb id, or nothing when TMDb has no such collection; else \
               search_collection by name in the normalized language (SearchCollectionAsync), \
               each row's Name, poster and Tmdb id, with no Overview)",
        date: "2026-11-14",
        divergences: &[
            "A TMDb id with surrounding whitespace or a leading `+` (` 119 `, `+119`) pins \
         the collection, and one past the 32-bit range answers nothing; v12.4's \
         TryParseTmdbId (NumberStyles.None into an int) reads both as no id and searches by \
         name. Fix path: gl-1774.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Person",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetPersonRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs person_remote_search (RequireAdminWithDefault: the \
               controller's [Authorize] and the action's Policies.RequiresElevation; JsonBody \
               for the [Required] body, PersonLookupInfo adding nothing to ItemLookupInfo; \
               to_request) → ferrofin-providers provider_manager.rs remote_search (as for \
               MusicAlbum: ProviderManager.GetRemoteSearchResults) → TmdbPersonSearchProvider \
               (TmdbPersonProvider.GetSearchResults, no IHasOrder so 50: a Tmdb id pins the \
               person through tmdb.rs person_lookup (GetPersonAsync in the normalized \
               language: Name, Biography as Overview, the first profile image, the Tmdb id and \
               the Imdb id TMDb knows), a failed lookup going on; else search_person by name \
               with no language (SearchPersonAsync, include_adult from the plugin settings), \
               each row's Name, profile image and Tmdb id)",
        date: "2026-11-15",
        divergences: &[
            "A TMDb id with surrounding whitespace or a leading sign (` 31 `, `+31`) pins the \
         person; v12.4's TryParseTmdbId (NumberStyles.None) reads it as no id and searches by \
         name. Fix path: gl-1774.",
            "TheTVDB's person search (jellyfin-plugin-tvdb TvdbPersonProvider.GetSearchResults) \
         is not ported, so a person Identify lists no TheTVDB candidates where Jellyfin with \
         the plugin does. Fix path: gl-1124.",
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
         error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Items/RemoteSearch/Book",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetBookRemoteSearchResults",
        ferrofin: "handlers/item_lookup.rs book_remote_search (RequireAuth, the controller's \
               [Authorize]; JsonBody for the [Required] body; to_request carries BookInfo's \
               SeriesName) → ferrofin-providers provider_manager.rs remote_search (as for \
               MusicAlbum: ProviderManager.GetRemoteSearchResults), where no registered \
               provider supports Book, so the answer is []: v12.4's book providers \
               (MediaBrowser.Providers/Books) are local readers, with no \
               IRemoteSearchProvider<BookInfo>",
        date: "2026-11-14",
        divergences: &[
            "A body with no SearchInfo is searched as an empty lookup (200); upstream \
         dereferences the null SearchInfo and answers 500.",
            "The 401 (no or bad token) body is Ferrofin's error shape, not upstream's. Fix \
         path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Playback/BitrateTest",
        upstream_file: "Jellyfin.Api/Controllers/MediaInfoController.cs",
        upstream_method: "GetBitrateTestBytes",
        ferrofin: "handlers/media_info.rs get_bitrate_test (RequireAuth, the controller's \
               [Authorize]; crate::query::Query binds size case-insensitively, an empty value \
               refused as for the non-nullable int) → size defaults to 102400 and must be in \
               [1, 100000000] ([Range]), else 400 → size random bytes (rand::fill, \
               Random.Shared.NextBytes) as application/octet-stream \
               (MediaTypeNames.Application.Octet), which the response compression skips as \
               ResponseCompressionDefaults.MimeTypes does",
        date: "2026-11-13",
        divergences: &[
            "The body is exactly size bytes. Upstream sends the whole buffer it rents from \
         ArrayPool<byte>.Shared, which is rounded up to a power of two (about 131072 bytes \
         for the default 102400), so a client dividing the requested size by the download \
         time under-reports its bandwidth. Jellyfin bug not ported.",
            "Upstream returns that buffer to the pool in a finally before the File result is \
         written, so a concurrent request can rent and overwrite it mid-response. Ferrofin's \
         buffer belongs to its response. Jellyfin bug not ported.",
            "The 400 for a size out of range (upstream's [Range] ValidationProblemDetails), and \
         the 401 body, are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Startup/User",
        upstream_file: "Jellyfin.Api/Controllers/StartupController.cs",
        upstream_method: "UpdateStartupUser",
        ferrofin: "handlers/startup.rs update_startup_user (FirstTimeSetupOrElevated, the \
               controller's [Authorize]; JsonBody binds StartupUserDto, a missing or null Name \
               as None) → get_first_user, NotFound()'s ProblemDetails 404 when there is none → \
               403 when its password is neither null nor empty (Forbid) → 400 for a missing or \
               whitespace password (IsNullOrWhiteSpace) → ferrofin-core user_manager.rs \
               update_user (UpdateUserAsync) → rename_user (RenameUser, announcing \
               UserUpdated) only when the sent name differs from the stored one under \
               ferrofin-util string_extensions.rs equals_invariant_ignore_case \
               (InvariantCultureIgnoreCase) → change_password (ChangePassword, and the \
               UserPasswordChanged activity entry of UserPasswordChangedLogger) → 204",
        date: "2026-11-26",
        divergences: &[
            "The 403 (a password already set), 400 (no password, or a name the rename refuses \
         as invalid or taken) and, once the wizard is complete, 401 (no or bad token) and 403 \
         (not an administrator) bodies are Ferrofin's error shape, where upstream sends an \
         empty 401 and 403, the JSON string \"Password must not be empty\", and its exception \
         middleware's text/plain \"Error processing request.\" for the rename's 400. Fix \
         path: gl-666.",
            "A name ending in a newline (\"alice\\n\") is refused as invalid. Upstream's \
         ValidUsernameRegex ends in $, which .NET also matches before a final newline, so it \
         saves the name. Jellyfin bug not ported.",
            "A rename moves a profile image stored in the old name's directory to the new \
         name's directory, and a move that fails answers 500 and rolls the rename back. \
         Upstream's RenameUser leaves the file where it is, and a later user given the old \
         name then overwrites the renamed user's image. Jellyfin bug not ported.",
            "Names that differ only in character width or kana type (ｂｏｂ and bob, あき \
         and アキ) compare equal, so the stored name is kept, where .NET's ICU tailoring \
         tells them apart and upstream renames. Fix path: gl-1793.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/Startup/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/StartupController.cs",
        upstream_method: "UpdateInitialConfiguration",
        ferrofin: "handlers/startup.rs update_initial_configuration (FirstTimeSetupOrElevated, \
               the controller's [Authorize]: anyone while the wizard is not complete; once it \
               is, an administrator or an API key; JsonBody<StartupConfigurationDto>, \
               [FromBody, Required], member names matched ignoring case, a number or bool \
               value its raw text (JsonStringConverter), an empty or null body a 400) → on \
               handlers.rs run_detached's task, so the synchronous action's save finishes for \
               a client that hangs up → ferrofin-core configuration_manager.rs \
               edit_configuration (the four assignments, a member that is null or left out \
               saved empty, on the document read under the save lock) → commit \
               (SaveConfiguration, as POST /Startup/Complete's row traces it) → that row's \
               listeners → 204. Compared live with Jellyfin 12.4 (sixteen bodies: member \
               casing, null, omitted, number, bool, object and list members, empty, null, \
               list, string and truncated bodies, and the content type)",
        date: "2026-12-23",
        divergences: &[
            "The four members are set on the document read under the save lock, so a server \
         configuration save that lands while this one waits is kept with them; upstream sets \
         them one by one on the live document and then saves whatever document is live, so a \
         ReplaceConfiguration between its statements loses those set before it. Jellyfin bug \
         not ported.",
            SERVER_CONFIGURATION_FOLDERS,
            SERVER_CONFIGURATION_PORT_AUTHORIZED,
            SERVER_CONFIGURATION_LISTENERS_FIRST,
            SERVER_CONFIGURATION_RESTART_PENDING,
            "The 400 for a body or a member that does not bind has the binder's shape and keys \
         with Ferrofin's wording. Once the wizard is complete, the 401 (no or bad token) and \
         403 (not an administrator) bodies, and the 500 of a save that fails, are Ferrofin's \
         error shape, where upstream sends an empty 401 and 403 and its exception middleware's \
         text/plain \"Error processing request.\". Fix path: gl-666.",
        ],
        refs: &["body-limits"],
    },
    Verified {
        method: "post",
        path: "/Startup/Complete",
        upstream_file: "Jellyfin.Api/Controllers/StartupController.cs",
        upstream_method: "CompleteWizard",
        ferrofin: "handlers/startup.rs complete_wizard (FirstTimeSetupOrElevated, the \
               controller's [Authorize]: anyone while the wizard is not complete; once it is, \
               an administrator or an API key) → on handlers.rs run_detached's task, so the \
               synchronous action's save finishes for a client that hangs up → ferrofin-core \
               configuration_manager.rs edit_configuration \
               (Configuration.IsStartupWizardCompleted = true, on the document read under the \
               save lock) → commit (SaveConfiguration: the folders and the write as POST \
               /System/Configuration's row traces them, MetadataPath and CachePath validated \
               only when changed, which they are not here, as SaveConfiguration validates \
               neither) → that row's listeners, among them lib.rs wizard_change_scan_listener, \
               whose QueueLibraryScan scans the libraries the web wizard added without a \
               refresh → 204. The boot's ensure_startup_wizard_integrity completes the wizard \
               before the listener is registered, so its change scans nothing; upstream's \
               queued handler for it races TaskManager.AddTasks, logging that \
               QueueScheduledTask found no task when it runs first and scanning when it runs \
               after",
        date: "2026-12-23",
        divergences: &[
            "The flag is set on the document read under the save lock, so a server \
         configuration save that lands while the completion waits is kept with it; upstream's \
         CompleteWizard sets the flag on the live document and then saves whatever document \
         is live, so a ReplaceConfiguration between its two statements is stored without the \
         flag. Jellyfin bug not ported.",
            SERVER_CONFIGURATION_FOLDERS,
            SERVER_CONFIGURATION_PORT_AUTHORIZED,
            SERVER_CONFIGURATION_LISTENERS_FIRST,
            SERVER_CONFIGURATION_RESTART_PENDING,
            "Once the wizard is complete, the 401 (no or bad token) and 403 (not an \
         administrator) bodies, and the 500 of a save that fails, are Ferrofin's error shape, \
         where upstream sends an empty 401 and 403 and its exception middleware's text/plain \
         \"Error processing request.\". Fix path: gl-666.",
        ],
        refs: &["task-queue"],
    },
    Verified {
        method: "get",
        path: "/Videos/{itemId}/hls/{playlistId}/{segmentId}",
        upstream_file: "Jellyfin.Api/Controllers/HlsSegmentController.cs",
        upstream_method: "GetHlsVideoSegmentLegacy",
        ferrofin: concat!(
            "handlers/hls.rs get_hls_video_segment_legacy (anonymous, as the action's \
             [Authenticated] is commented out; {segmentId}.{segmentContainer} split at its \
             last ., an empty side an empty 404 as no route matches upstream, before \
             blank_route_values' 400 naming every blank itemId, playlistId, segmentId and \
             segmentContainer; the file name the whole captured value, \
             string.Concat(segmentId, Path.GetExtension(Request.Path)), and both it and \
             playlistId through kestrel_route_value, which keeps an encoded slash as %2F as \
             Kestrel does) → ferrofin-hls hls_stream_manager.rs resolve_transcode_file → \
             resolve_in_transcode_dir (ValidateTranscodePath: a name that escapes the \
             transcode folder is a 400) → find_legacy_playlist (GetFilePaths(transcodePath) \
             with IgnoreInaccessible: the first file at the folder's top, in the order it \
             lists them, whose extension is .segmentContainer or .m3u8 and whose path \
             contains playlistId, OrdinalIgnoreCase; none is NotFound(\"Hls segment not \
             found.\")) → ",
            legacy_hls_tail!()
        ),
        date: "2026-11-15",
        divergences: &[
            LEGACY_HLS_BODIES,
            "The job kept active is the one whose playlist's file stem prefixes the found \
             file's, so a segment the folder happens to list before its playlist finds the job \
             too; upstream's OnTranscodeBeginRequest(playlistPath) finds one only when the first \
             match is a job's playlist itself. Response-invisible, and kept: a download is never \
             reaped either way the folder lists.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Videos/{itemId}/hls/{playlistId}/stream.m3u8",
        upstream_file: "Jellyfin.Api/Controllers/HlsSegmentController.cs",
        upstream_method: "GetHlsPlaylistLegacy",
        ferrofin: concat!(
            "handlers/hls.rs get_hls_playlist_legacy (RequireAuth, the action's [Authorize], \
             before the binder; {itemId} and {playlistId} through RequiredRouteString, the \
             binder's 400 for a blank one; the file name the whole playlistId through \
             kestrel_route_value and .m3u8) → ferrofin-hls hls_stream_manager.rs \
             resolve_transcode_file → resolve_in_transcode_dir (ValidateTranscodePath and the \
             .m3u8 check, a 400; GetFileResult(file, file)) → ",
            legacy_hls_tail!()
        ),
        date: "2026-11-15",
        divergences: &[
            LEGACY_HLS_BODIES,
            "The 401 (no or bad token) body is Ferrofin's error shape, where upstream sends an \
             empty 401. Fix path: gl-666.",
            "The job kept active is the one whose playlist's file stem prefixes the requested \
             playlist's, where upstream's OnTranscodeBeginRequest takes the job whose playlist \
             is that path exactly; they differ only when one job's name begins with another's. \
             Response-invisible.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Audio/{itemId}/hls/{segmentId}/stream.aac",
        upstream_file: "Jellyfin.Api/Controllers/HlsSegmentController.cs",
        upstream_method: "GetHlsAudioSegmentLegacy",
        ferrofin: concat!(
            "handlers/hls.rs get_hls_audio_segment_legacy (anonymous, as the action's \
             [Authenticated] is commented out; {itemId} and {segmentId} through \
             RequiredRouteString, the binder's 400 for a blank one; the file name the whole \
             segmentId through kestrel_route_value and the path's extension, .aac) → \
             ferrofin-hls hls_stream_manager.rs resolve_transcode_file → \
             resolve_in_transcode_dir (ValidateTranscodePath, a 400) → ",
            legacy_hls_tail!()
        ),
        date: "2026-11-15",
        divergences: &[LEGACY_HLS_BODIES, LEGACY_HLS_AUDIO_KEEP_ALIVE],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Audio/{itemId}/hls/{segmentId}/stream.mp3",
        upstream_file: "Jellyfin.Api/Controllers/HlsSegmentController.cs",
        upstream_method: "GetHlsAudioSegmentLegacy",
        ferrofin: concat!(
            "handlers/hls.rs get_hls_audio_segment_legacy (anonymous, as the action's \
             [Authenticated] is commented out; {itemId} and {segmentId} through \
             RequiredRouteString, the binder's 400 for a blank one; the file name the whole \
             segmentId through kestrel_route_value and the path's extension, .mp3) → \
             ferrofin-hls hls_stream_manager.rs resolve_transcode_file → \
             resolve_in_transcode_dir (ValidateTranscodePath, a 400) → ",
            legacy_hls_tail!()
        ),
        date: "2026-11-15",
        divergences: &[LEGACY_HLS_BODIES, LEGACY_HLS_AUDIO_KEEP_ALIVE],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Plugins",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "GetPlugins",
        ferrofin: concat!(
            "handlers/plugins.rs get_plugins (",
            plugins_elevation!(),
            ") → ferrofin-core plugin_manager.rs list_plugins (the registry the composition \
             root builds: the five in-tree providers, OpenSubtitles, the compiled-in extensions \
             (only Ferrofin Settings with FERROFIN_DISABLE_EXTENSIONS, the benchmark's switch) \
             and the WASM plugins loaded at the boot, less those uninstalled since, as \
             DeletePlugin's _plugins.Remove; enabled is the persisted override, else the \
             descriptor's) → \
             sorted by Name with current_culture's comparer (OrderBy(p => p.Name), \
             string.CompareTo in the request's culture) → to_plugin_info \
             (LocalPlugin.GetPluginInfo over the instance's GetPluginInfo: Name, Version, \
             Description, Id, CanUninstall, false for an in-tree provider and true for the \
             rest as for a plugin outside the server's directory, ConfigurationFileName, \
             BasePlugin<T>'s and the in-tree providers' overrides such as \
             Jellyfin.Plugin.Tmdb.xml, HasImage, a WASM plugin's stored repository image, and \
             Status: Restart while restart_required, RestartRequired, else Active or Disabled)"
        ),
        date: "2026-12-12",
        divergences: &[
            "Status is Active, Disabled, or Restart after an enable that turned the plugin on \
             since the boot, and only the plugins loaded at the boot are listed. Upstream also \
             lists a plugin installed or updated since the boot as an entry of its own reported \
             Restart (RestartRequired), a plugin that failed to load as Malfunctioned or \
             NotSupported and a replaced version as Superseded, and reports Restart after every \
             toggle (ProcessAlternative), a disable included. It also persists \
             Malfunctioned and NotSupported, so a plugin that failed once stays unloaded until \
             it is enabled again, where Ferrofin tries the file at every boot and lists it \
             Active once it loads. Fix path: gl-729.",
            "The in-tree providers report HasImage false, where the ImageResourceName of their \
             IHasEmbeddedImage makes it true upstream. Fix path: gl-487.",
            "The compiled-in plugins that are repository plugins on Jellyfin (Intro Skipper, \
             LDAP-Auth, File Transformation, Merge Versions, JavaScript Injector, OpenSubtitles) \
             report HasImage false, where the ImagePath PopulateManifest stores from the \
             catalog's imageUrl makes it true there. Fix path: gl-2023.",
            "Stock 12.4 also lists its in-tree ListenBrainz plugin. Ferrofin runs its \
             similar-artist provider with the default settings but does not register it as a \
             plugin yet, so it has no entry, configuration or page. Fix path: gl-220.",
            "The compiled-in plugins (Intro Skipper, LDAP-Auth, File Transformation, Merge \
             Versions, JavaScript Injector, OpenSubtitles) are listed beside the in-tree \
             providers, as on a Jellyfin with those plugins installed, and so are Ferrofin's own \
             Ferrofin Settings and Single Sign-On and the WASM plugins (the plugin tiers, \
             docs/EXTENSIONS.md). Those two and every WASM plugin report no \
             ConfigurationFileName, where an upstream BasePlugin<T> always names its XML file, \
             and a WASM plugin reports its semantic version as it is, which a .NET Version \
             cannot print when it has a prerelease or build suffix: none of them is a Jellyfin \
             plugin with a file name or a Version to report.",
            PLUGINS_HEAD,
            "The 401 (no or bad token) and 403 (not an administrator) bodies are Ferrofin's \
             error shape, where upstream sends both empty. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Plugins/{pluginId}/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "GetPluginConfiguration",
        ferrofin: concat!(
            "handlers/plugins.rs get_plugin_configuration (",
            plugins_elevation!(),
            "; pluginId through DotnetGuid, Guid.Parse's spellings) → ferrofin-core \
             plugin_manager.rs get_plugin_configuration (GetPlugin(pluginId) and its \
             IHasPluginConfiguration test: the registered plugin, a 404 when there is none or \
             it was uninstalled since the boot; the stored {config}/plugins/{id}/config.json \
             overlaid on the plugin's default document by merge_config at every depth outside \
             a list, a nested default of {} taken as stored, as LoadConfiguration's typed read \
             keeps a member the file lacks at its default, else the default document; for a \
             compiled-in plugin, a fraction stored in an int setting read rounded by \
             round_stored_fractions) → without_nulls (JsonDefaults' WhenWritingNull leaves out \
             a null property at every depth and keeps array elements) as application/json"
        ),
        date: "2026-12-18",
        divergences: &[
            "A fraction stored in a compiled-in plugin's int setting (an integer default), \
             which v1.6.0 and v1.6.1 saved (Intro Skipper's page steps its offsets by 0.5) and a \
             save refuses since (gl-2159), is answered rounded to the nearest whole number, \
             halves away from zero, with a warning naming the setting once per boot; the file is \
             not rewritten, and the next save stores the whole number (owner decision, gl-2163). \
             Upstream never stores one: its save refuses it, and LoadConfiguration replaces a \
             document XmlSerializer cannot read with the defaults.",
            PLUGINS_CONFIGURATION_DISABLED_AT_BOOT,
            PLUGINS_CONFIGURATION_FERROFIN_SETTINGS,
            PLUGINS_CONFIGURATION_STORAGE,
            PLUGINS_HEAD,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Plugins/{pluginId}/Configuration",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "UpdatePluginConfiguration",
        ferrofin: concat!(
            "handlers/plugins.rs update_plugin_configuration (",
            plugins_elevation!(),
            "; DotnetGuid; get_plugin's 404 when there is none or it was uninstalled since the \
             boot, GetPlugin(pluginId) before the body is read; then the body as it arrives, \
             whatever its Content-Type, as Request.Body, up to Kestrel's default \
             MaxRequestBodySize of 30,000,000 bytes (upload_body_limit; past it a 413), which \
             upstream never lowers here) \
             → ferrofin-core plugin_manager.rs set_plugin_configuration (the same 404; a JSON \
             null is the action's null-configuration no-op, still a 204; an object goes to \
             project_config, which binds it onto the plugin's default document as \
             JsonSerializer.DeserializeAsync(Request.Body, ConfigurationType, \
             JsonDefaults.Options) binds it into the configuration type: members matched by \
             their exact name, an undeclared top-level member dropped and an omitted one at its \
             default, a number or a bool read into a string field as its text \
             (JsonStringConverter), a string holding a number into a number field \
             (AllowReadingFromString), a fraction refused for an int, which a compiled-in \
             plugin's default writes as an integer and a double with a fraction \
             (compiled_in_defaults_write_a_double_with_a_fraction pins each against the \
             plugin's C#; a WASM plugin's number field takes any number), and a nested \
             object's members and a list's elements bound against the default's) → the \
             plugin's config_save, where a compiled-in extension declares one (Single \
             Sign-On drops a provider's ClientSecret, which the plugin never stores in its \
             configuration, D16; JavaScript Injector runs its \
             entries' setters, XmlSanitizer.Sanitize, and their initializers for an omitted \
             member) → \
             config.json written whole (UpdateConfiguration's SaveConfiguration) → \
             PLUGIN_CONFIGURATION_CHANGED announced (ConfigurationChanged) → 204"
        ),
        date: "2026-12-17",
        divergences: &[
            "A body that does not bind (not JSON, empty, an array or a scalar, a member of \
             the wrong kind, or a fraction for an int) is a 400. Upstream's JsonException \
             reaches ExceptionMiddleware, which maps no JsonException, so it answers 500 \
             \"Error processing request.\". Jellyfin bug not ported.",
            PLUGINS_CONFIGURATION_DISABLED_AT_BOOT,
            "A field whose default is null takes any JSON kind, where its C# property's type \
             refuses the wrong one. Fix path: gl-1735.",
            "A body past Kestrel's 30,000,000-byte default (MAX_UPLOAD_BODY_BYTES, the same \
             cap) is a 413; upstream's ExceptionMiddleware maps no BadHttpRequestException, so \
             Kestrel's \"request body too large\" reaches the client as a plain-text 500. \
             Jellyfin bug not ported.",
            "A built-in plugin's C# property setters are not run on the save (save for those a \
             config_save ports, JavaScript Injector's), an enum member \
             takes any string, and an int field a whole number past its range or one written \
             with a fraction or an exponent (2.0, \"2.0\", 1e1, stored as the integer), which \
             upstream's typed deserialize settles or refuses. Fix path: gl-1978.",
            "A null is stored for any field, then left out of every later GET, a restart's \
             included; upstream refuses it for a non-nullable value type (an int, a bool, an \
             enum) with its JsonException's 500, and the default document cannot tell those \
             apart. Upstream also reads a null it stored in a string back from the XML at the \
             property's default after a restart. Fix path: gl-1735.",
            "The default document is the only schema, and it cannot tell a map from a class. \
             So a nested object refills the members a save omits from its default and keeps \
             those its default lacks, where upstream refills and drops them for a nested class \
             and replaces a Dictionary whole, keeping its keys (gl-1872); and a default of {} \
             has no schema, so what is posted there is stored as it arrives: the rule \
             docs/EXTENSIONS.md gives plugin authors. Accepted by the owner, the default \
             document staying the only schema (gl-1878).",
            "A list's elements are bound against its default's first element but their \
             omitted members are not filled, on a save or a read (save for those a config_save \
             fills, JavaScript Injector's), and a list whose default is empty keeps its \
             elements as posted, unbound; upstream builds each element of the \
             element type, its omitted members at their defaults. Fix path: gl-1735.",
            PLUGINS_CONFIGURATION_FERROFIN_SETTINGS,
            PLUGINS_CONFIGURATION_STORAGE,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Plugins/{pluginId}/{version}/Enable",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "EnablePlugin",
        ferrofin: concat!(
            "handlers/plugins.rs enable_plugin (",
            plugins_elevation!(),
            "; DotnetGuid; ",
            plugins_version_gate!(),
            ") → ferrofin-core plugin_manager.rs enable_plugin → set_enabled (the enabled \
             override persisted to state.json, ChangePluginState(plugin, Active)'s manifest \
             save; restart_required set when it turned the plugin on, ProcessAlternative's \
             memory-only RestartRequired; a 404 for a plugin uninstalled since the boot) → 204"
        ),
        date: "2026-12-12",
        divergences: &[
            PLUGINS_TOGGLE_AT_ONCE,
            PLUGINS_TOGGLE_IN_TREE,
            PLUGINS_UNLISTED_ENTRIES,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Plugins/{pluginId}/{version}/Disable",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "DisablePlugin",
        ferrofin: concat!(
            "handlers/plugins.rs disable_plugin (",
            plugins_elevation!(),
            "; DotnetGuid; ",
            plugins_version_gate!(),
            ") → ferrofin-core plugin_manager.rs disable_plugin → set_enabled (the enabled \
             override persisted to state.json, ChangePluginState(plugin, Disabled)'s manifest \
             save; restart_required cleared; a 404 for a plugin uninstalled since the boot) → \
             204"
        ),
        date: "2026-12-12",
        divergences: &[
            PLUGINS_TOGGLE_AT_ONCE,
            PLUGINS_TOGGLE_IN_TREE,
            PLUGINS_UNLISTED_ENTRIES,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Plugins/{pluginId}",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "UninstallPlugin",
        ferrofin: concat!(
            "handlers/plugins.rs uninstall_plugin (",
            plugins_elevation!(),
            "; DotnetGuid) → ferrofin-core plugin_manager.rs remove_plugin \
             (InstallationManager.UninstallPlugin: a WASM plugin's file, whatever its name, and \
             an install's staged {id}.wasm are deleted with its {config}/plugins/{id} \
             directory, KV state, segment cache, offered-items record and enabled override, it \
             leaves every lookup until the restart, DeletePlugin's _plugins.Remove, and the \
             restart is flagged, NotifyPendingRestart → 204; a file that cannot be deleted is \
             logged at warn and marked in {config}/plugins/state.json, RemovePlugin's \
             ChangePluginState(plugin, PluginStatus.Deleted), and the uninstall goes on as \
             above, a mark that cannot be saved answering 500 as SaveManifest's failed write \
             does; each start then runs delete_plugins_marked_deleted before the WASM host \
             loads the directory, LoadAssemblies' Deleted loop: a marked file is deleted and \
             forgotten, one it still cannot delete stays marked and is not loaded, and an \
             install writing the file again forgets its mark, as PopulateManifest writes the \
             new status over Deleted; a plugin reporting CanUninstall false, an in-tree \
             provider, is logged at warn and answered 204, the \"Attempt to delete non \
             removable plugin\" return; no plugin is a 404)"
        ),
        date: "2026-12-24",
        divergences: &[
            PLUGINS_UNINSTALL_COMPILED_IN,
            "With an update staged since the boot, the running version and the staged one are \
             removed together; upstream removes the entry with no Instance, the staged one, \
             first and keeps the running version. A plugin whose file failed to load is removed \
             when that file is the {id}.wasm an install staged and is a 404 under any other \
             name, where upstream removes its Malfunctioned or NotSupported entry. Fix path: \
             gl-729.",
            PLUGINS_UNINSTALL_CONFIGURATION,
            PLUGINS_UNINSTALL_MARKED_DELETED,
            PLUGINS_UNINSTALL_EVENT,
            PLUGINS_UNINSTALL_NO_HOOK,
            PLUGINS_UNINSTALL_RUNNING,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Plugins/{pluginId}/{version}",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "UninstallPluginByVersion",
        ferrofin: concat!(
            "handlers/plugins.rs uninstall_plugin_by_version (",
            plugins_elevation!(),
            "; DotnetGuid; blank_route_values, [Required]'s 400 for a blank version; for a \
             registered plugin, ",
            plugins_version_gate!(),
            "; an id the registry does not know goes on to a staged {id}.wasm, and when there \
             is none, VersionConverter's 400 for a version that is no Version, else the 404) \
             → remove_plugin, as on DELETE /Plugins/{pluginId} \
             (InstallationManager.UninstallPlugin)"
        ),
        date: "2026-12-24",
        divergences: &[
            PLUGINS_UNINSTALL_COMPILED_IN,
            "A WASM plugin installed since the boot is removed whatever version is sent, one \
             that is no Version included, where upstream matches its staged entry's own \
             version. With an update staged since the boot, the running version's number \
             removes the staged one too, where upstream removes only the running entry, and the \
             staged update's own number is a 404, where upstream removes that entry. A plugin \
             whose file failed to load is removed by any version when that file is the \
             {id}.wasm an install staged and is a 404 under any other name, where upstream \
             removes its Malfunctioned or NotSupported entry. Fix path: gl-729.",
            PLUGINS_UNINSTALL_CONFIGURATION,
            PLUGINS_UNINSTALL_MARKED_DELETED,
            PLUGINS_UNINSTALL_EVENT,
            PLUGINS_UNINSTALL_NO_HOOK,
            PLUGINS_UNINSTALL_RUNNING,
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "get",
        path: "/Plugins/{pluginId}/{version}/Image",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "GetPluginImage",
        ferrofin: concat!(
            "handlers/plugins.rs get_plugin_image (anonymous, the action's [AllowAnonymous] \
             over the class's RequiresElevation; DotnetGuid; ",
            plugins_version_gate!(),
            ") → ferrofin-core plugin_manager.rs plugin_image (the image the boot found: a \
             repository plugin's, stored in {config}/plugins/{id}/ by the install or a catalog \
             fetch, PopulateManifest's ImagePath, served by serve_static_file_without_ranges \
             and typed by mime_types, PhysicalFile(imagePath, MimeTypes.GetMimeType(imagePath)): \
             a Range ignored, no Accept-Ranges, the file's Last-Modified and a 304 for an \
             If-Modified-Since at it; or bytes registered with the plugin, which no plugin is \
             today, as File(stream, MimeTypes.GetMimeType(resourceName))), a 404 when there is \
             none → \
             Content-Disposition: attachment on either answer, the 304's included"
        ),
        date: "2026-11-27",
        divergences: &[
            "The in-tree providers have no image here and answer 404, where upstream serves \
             the embedded resource their ImageResourceName names. Fix path: gl-487.",
            "The compiled-in plugins that are repository plugins on Jellyfin (Intro Skipper, \
             LDAP-Auth, File Transformation, Merge Versions, JavaScript Injector, OpenSubtitles) \
             have no image here and answer 404, where upstream serves the one PopulateManifest \
             stored from the catalog's imageUrl. Fix path: gl-2023.",
            PLUGINS_UNLISTED_ENTRIES,
            "A stored image answers conditional requests as tower-http's ServeFile does: an \
             ETag on the answer, If-Match and If-None-Match honoured, and an If-Modified-Since \
             or If-Unmodified-Since after now counted; upstream's PhysicalFile sends no ETag and \
             evaluates neither tag header nor a future date. Fix path: gl-1823.",
            PLUGINS_HEAD,
            "The 404 bodies and the 400 for a pluginId that is no Guid are Ferrofin's error \
             shape, where upstream sends NotFound()'s ProblemDetails and the binder's \
             ValidationProblemDetails. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/Plugins/{pluginId}/Manifest",
        upstream_file: "Jellyfin.Api/Controllers/PluginsController.cs",
        upstream_method: "GetPluginManifest",
        ferrofin: concat!(
            "handlers/plugins.rs get_plugin_manifest (",
            plugins_elevation!(),
            "; DotnetGuid) → ferrofin-core plugin_manager.rs get_plugin (GetPlugin(pluginId): \
             the registered plugin, a 404 when there is none or it was uninstalled since the \
             boot) → ferrofin-model plugins.rs PluginManifest::manifestless, the camelCase \
             PluginManifest (guid for Id) of the record CreatePluginInstance makes for an \
             in-tree provider: guid, name, version and status (Manifest.Status, Active or \
             Disabled, never Restart), the strings empty, timestamp DateTime.MinValue, \
             autoUpdate true, no imagePath and an empty assemblies list"
        ),
        date: "2026-11-27",
        divergences: &[
            "A WASM plugin and a compiled-in extension answer that record too. Upstream answers \
             a repository plugin's meta.json as PopulateManifest writes it, the package's \
             category, description, overview and owner, the version's changelog, targetAbi and \
             timestamp, and its imagePath, and a plugin dropped in without one the record \
             LoadManifest makes (autoUpdate false, targetAbi the server's version) with the \
             instance's description. Fix path: gl-2023.",
            "A plugin installed since the boot, or one that failed to load, is a 404, where \
             upstream answers the manifest of its staged, Malfunctioned or NotSupported entry \
             (a plugin with an update staged answers the running version's here, as upstream \
             prefers the entry with an Instance). Fix path: gl-729.",
            PLUGINS_ERROR_BODIES,
        ],
        refs: &[],
    },
    Verified {
        method: "delete",
        path: "/Packages/Installing/{packageId}",
        upstream_file: "Jellyfin.Api/Controllers/PackageController.cs",
        upstream_method: "CancelPackageInstallation",
        ferrofin: concat!(
            "handlers/plugins.rs cancel_package_installation (",
            plugins_elevation!(),
            "; DotnetGuid; 204 whether or not an install runs) → ferrofin-core \
             plugin_manager.rs cancel_installation (InstallationManager.CancelInstallation: \
             the first running install of the package in track_installation's list, \
             _currentInstallations, whether POST /Packages/Installed/{name} or the Update \
             Plugins task started it) → install_package, which until the artifact has proved \
             valid stops where it stands (the token PerformPackageInstallation passes to the \
             download and the checksum), closes the download's connection, stages nothing, \
             flags no restart, logs the cancel at info and publishes \
             PluginInstallationCancelled with the InstallationInfo, sent to the \
             administrators' sessions as PackageInstallationCancelled \
             (PluginInstallationCancelledNotifier); the cancelled request answers 500, \
             ExceptionMiddleware's status for the OperationCanceledException, and the Update \
             Plugins task goes on with its next package (PluginUpdateTask's catch)"
        ),
        date: "2026-12-23",
        divergences: &[
            "A cancelled install leaves the plugins directory as it was, and a cancel once the \
             artifact has proved valid does nothing: the staging is one file, renamed into \
             place. Upstream deletes the version's folder and then extracts into it under the \
             same token, so a cancel during the extraction leaves part of the plugin's files in \
             it. Jellyfin bug not ported.",
            "The 401 (no or bad token) and 403 (not an administrator) bodies, the 400 for a \
             packageId that is no Guid and the cancelled request's 500 body are Ferrofin's error \
             shape, where upstream sends an empty 401 and 403, the binder's \
             ValidationProblemDetails and ExceptionMiddleware's text. Fix path: gl-666.",
        ],
        refs: &[],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/New",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayCreateGroup",
        ferrofin: concat!(
            "handlers/sync_play.rs new_group (",
            sync_play_auth!("CreateGroup"),
            "; the [StringLength(200)] GroupName in UTF-16 units on \
               the name as sent, ValidationProblemDetails; sync_play_session for \
               RequestHelpers.GetSession; now_playing: the session's FullNowPlayingItem as \
               the library item, its PlayState and NowPlayingQueue) → ferrofin-core \
               sync_play_manager.rs new_group (SyncPlayManager.NewGroup: the run times off \
               the registry lock, leave_locked_with_notices for a session already in a \
               group, the trimmed name, the active_users count; Group.CreateGroup: \
               seed_from_now_playing for a playing creator, GroupJoined to the creator, \
               session_joined, then the GetInfo the response carries)"
        ),
        date: "2026-11-27",
        divergences: &[
            NOW_PLAYING_ITEM_BUILT_ON_READ,
            SYNC_PLAY_AUTH_BODIES,
            SYNC_PLAY_BODY_BINDING,
        ],
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Join",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayJoinGroup",
        ferrofin: concat!(
            "handlers/sync_play.rs join_group (",
            sync_play_auth!("JoinGroup"),
            ") → ferrofin-core sync_play_manager.rs join_group \
               (SyncPlayManager.JoinGroup: require_user for GetUserById; \
               has_access_to_queue for HasAccessToPlayQueue, off the registry lock in rounds \
               until no queued item is unchecked, LibraryAccessDenied to the caller; \
               GroupDoesNotExist with a nil id and empty data; a session already in the group \
               restored without leaving or being counted again; leave_locked_with_notices \
               for another group; Group.SessionJoin: GroupJoined to the caller, UserJoined \
               to the others, session_joined)"
        ),
        date: "2026-11-27",
        divergences: &[
            SYNC_PLAY_AUTH_BODIES,
            SYNC_PLAY_NO_USER_BODY,
            SYNC_PLAY_BODY_BINDING,
        ],
        refs: &["sync-play-groups", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Leave",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayLeaveGroup",
        ferrofin: concat!(
            "handlers/sync_play.rs leave_group (",
            sync_play_auth!("IsInGroup"),
            ") → ferrofin-core sync_play_manager.rs leave_group (SyncPlayManager.LeaveGroup: \
               leave_locked_with_notices, unmapped and uncounted first, session_leaving for \
               the state's SessionLeaving while the leaver is still a member, remove_member, \
               an empty group dropped; deliver_leave: the hook's messages, GroupLeft with the \
               dashed group id, UserLeft to the others; NotInGroup to a session in no group)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES],
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "get",
        path: "/SyncPlay/List",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayGetGroups",
        ferrofin: concat!(
            "handlers/sync_play.rs list_groups (",
            sync_play_auth!("JoinGroup"),
            ") → ferrofin-core sync_play_manager.rs list_groups (SyncPlayManager.ListGroups: require_user; \
               each group's GetInfo, kept when visible_subset shows the user every item of \
               its queue (HasAccessToPlayQueue), one batched check for all of them; sorted \
               by group id, where upstream's ConcurrentDictionary order is unspecified)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES, SYNC_PLAY_NO_USER_BODY],
        refs: &["sync-play-groups", "access-filtering"],
    },
    Verified {
        method: "get",
        path: "/SyncPlay/{id}",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayGetGroup",
        ferrofin: concat!(
            "handlers/sync_play.rs get_group (GuidRoute: the {id:guid} route constraint, \
             an id Guid.TryParse refuses matching no route, a bodiless 404 before \
             authentication; then ",
            sync_play_auth!("JoinGroup"),
            ") → \
               ferrofin-core sync_play_manager.rs get_group (SyncPlayManager.GetGroup: \
               require_user; the group's GetInfo when has_access_to_queue lets the user see \
               its queue) → NotFound()'s ProblemDetails 404 for a group that does not exist \
               or whose queue the user may not see"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES, SYNC_PLAY_NO_USER_BODY],
        refs: &["sync-play-groups", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/SetNewQueue",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySetNewQueue",
        ferrofin: sync_play_request_path!(
            "set_new_queue",
            "handle_play (every state hands the PlayGroupRequest to WaitingGroupState: \
             SetPlayQueue refuses an empty queue or an out-of-range position, and before \
             the lock handle_request's all_members_have_access refuses a queue a member may \
             not see (AllUsersHaveAccessToQueue), checking in rounds whoever joins \
             meanwhile; refuse_play then sends nothing and leaves a Playing or Paused group \
             in a fresh state of the same type and a Waiting or Idle one Idle, and a refused \
             requester that left or moved to another group during the check is dropped, as \
             upstream drops a request whose session left its group while it waited for the \
             lock; otherwise the queue is reset with its shuffle and repeat modes, the \
             start position and LastActivity set, NewPlaylist to the group, every member \
             buffering)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES, SYNC_PLAY_QUEUE_BODIES],
        refs: &["sync-play-groups", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/SetPlaylistItem",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySetPlaylistItem",
        ferrofin: sync_play_request_path!(
            "set_playlist_item",
            "handle_set_playlist_item (AbstractGroupState hands it to WaitingGroupState: \
             SetPlayingItem, nothing playing for an id not queued, the item restarted either \
             way; SetCurrentItem to the group and every member buffering, or the previous \
             state's fallback)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/RemoveFromPlaylist",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayRemoveFromPlaylist",
        ferrofin: sync_play_request_path!(
            "remove_from_playlist",
            "handle_remove_from_playlist (AbstractGroupState: ClearPlayQueue, which keeps the \
             playing item unless ClearPlayingItem, or PlayQueue::remove, the item before a \
             removed playing one; RemoveItems to the group; Idle and the Stop when the \
             playing item went and nothing is left playing)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/MovePlaylistItem",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayMovePlaylistItem",
        ferrofin: sync_play_request_path!(
            "move_playlist_item",
            "handle_move_playlist_item (AbstractGroupState: PlayQueue::move_item in the \
             active list, the index clamped to the list's length once the item is lifted \
             out; MoveItem to the group, nothing \
             for an item not queued)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Queue",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayQueue",
        ferrofin: sync_play_request_path!(
            "queue",
            "the Queue arm (AbstractGroupState: AddToPlayQueue refuses an empty list and, \
             before the lock in handle_request, items a member may not see; \
             PlayQueue::enqueue at the end or after the playing item, in both lists while \
             shuffled; Queue or QueueNext to the group)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES, SYNC_PLAY_QUEUE_BODIES],
        refs: &["sync-play-groups", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Unpause",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayUnpause",
        ferrofin: sync_play_request_path!(
            "unpause",
            "handle_unpause (Idle: Waiting, the item restarted, NewPlaylist and every member \
             buffering; Waiting: the forced start with IgnoreBuffering, or ResumePlaying \
             armed; Playing: the caller re-told; Paused: Playing at now plus twice the \
             highest ping, at least DefaultPing)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES],
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Pause",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayPause",
        ferrofin: sync_play_request_path!(
            "pause",
            "handle_pause (Idle: the caller's Stop; Playing: Paused with the elapsed time \
             banked; Paused: the caller re-told; Waiting: ResumePlaying disarmed)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES],
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Stop",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayStop",
        ferrofin: sync_play_request_path!(
            "stop",
            "send_stop_command (every state goes Idle through IdleGroupState.SendStopCommand: \
             the Stop to the caller when the group was Idle, else to the group, at the last \
             activity)"
        ),
        date: "2026-11-27",
        divergences: &[SYNC_PLAY_AUTH_BODIES],
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Seek",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySeek",
        ferrofin: sync_play_request_path!(
            "seek",
            "handle_seek (Idle: the caller's Stop; any other state: Waiting with \
             ResumePlaying by the previous state, sanitize_position_ticks, the Seek to the \
             group, every member buffering, the state update)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Buffering",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayBuffering",
        ferrofin: sync_play_request_path!(
            "buffering",
            "handle_buffer (Idle: the caller's Stop; Playing after a forced start: dropped; \
             otherwise Waiting: the wrong item's SetCurrentItem to the caller, with \
             ResumePlaying false for a group that was Playing or Paused, as the fresh \
             WaitingGroupState has it; or by the previous state the AllReady Pause with the \
             elapsed time banked, the caller's Pause, or the caller marked buffering; then \
             the state update)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Ready",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayReady",
        ferrofin: sync_play_request_path!(
            "ready",
            "handle_ready (Idle: Stop, Playing: Unpause, Paused: Pause, to the caller; \
             Waiting: the wrong item's SetCurrentItem, the client's clock trusted within \
             TimeSyncOffset while it plays, MaxCatchUpOffset for a playing member with no \
             position jump, the Seek correction, the pause when ready, the start of a ready \
             group, or the settle into Paused by InitialState)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/SetIgnoreWait",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySetIgnoreWait",
        ferrofin: sync_play_request_path!(
            "set_ignore_wait",
            "handle_ignore_wait, after handle_request has set the member's IgnoreGroupWait \
             and the group-wait deadline (SetIgnoreGroupWait) (WaitingGroupState: a group \
             no longer waiting on anyone resumes or settles into Paused)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/NextItem",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayNextItem",
        ferrofin: sync_play_request_path!(
            "next_item",
            "handle_queue_step (every state hands it to WaitingGroupState: a stale \
             PlaylistItemId dropped with the group Waiting; PlayQueue::next by the repeat \
             mode; NextItem to the group and every member buffering, or the previous state's \
             fallback)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/PreviousItem",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayPreviousItem",
        ferrofin: sync_play_request_path!(
            "previous_item",
            "handle_queue_step (every state hands it to WaitingGroupState: a stale \
             PlaylistItemId dropped with the group Waiting; PlayQueue::previous by the \
             repeat mode; PreviousItem to the group and every member buffering, or the \
             previous state's fallback)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/SetRepeatMode",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySetRepeatMode",
        ferrofin: sync_play_request_path!(
            "set_repeat_mode",
            "the SetRepeatMode arm (AbstractGroupState: the mode, RepeatOne for a body \
             without one and an unnamed value kept, then RepeatMode to the group)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/SetShuffleMode",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlaySetShuffleMode",
        ferrofin: sync_play_request_path!(
            "set_shuffle_mode",
            "the SetShuffleMode arm (AbstractGroupState: PlayQueue::set_shuffle_mode, \
             ShufflePlaylist around the playing item or RestoreSortedPlaylist; ShuffleMode \
             to the group)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "post",
        path: "/SyncPlay/Ping",
        upstream_file: "Jellyfin.Api/Controllers/SyncPlayController.cs",
        upstream_method: "SyncPlayPing",
        ferrofin: concat!(
            "handlers/sync_play.rs ping (",
            sync_play_auth!("HasAccess"),
            " alone, as the action carries no policy of its own; JsonBody for [FromBody, \
             Required]) → dispatch → ferrofin-core sync_play_manager.rs \
               handle_request (SyncPlayManager.HandleRequest: NotInGroup to a session in no \
               group; AbstractGroupState's UpdatePing, the member's ping clamped to 0 through \
               MaxPing, which GetHighestPing hands the scheduled resume times)"
        ),
        date: "2026-11-27",
        divergences: SYNC_PLAY_BODY_DIVERGENCES,
        refs: &["sync-play-groups"],
    },
    Verified {
        method: "get",
        path: "/UserItems/{itemId}/UserData",
        upstream_file: "Jellyfin.Api/Controllers/ItemsController.cs",
        upstream_method: "GetItemUserData",
        ferrofin: "handlers/user_library.rs get_item_user_data (RequireAuth for the \
               controller's [Authorize]; UserIdQuery; resolve_user: RequestHelpers.GetUserId's \
               403 for another user without the administrator role, GetUserById's 400 for no \
               effective user and 404 for none; users.rs assert_can_update_user \
               (AssertCanUpdateUser(User, user, true): an administrator or API key, else the \
               caller itself with EnableUserPreferenceAccess, a 403); reject_nil_item_id, the \
               400 GetItemById(Guid.Empty) throws; LibraryManager::get_item_by_id_for_user \
               (GetItemById<BaseItem>(itemId, user): IsVisibleStandalone, the user root folder \
               always), a 404 when missing or hidden) → ferrofin-core user_data_manager.rs \
               get_user_data_dto (GetUserDataDto(item, user): read_or_unwritten_row for \
               GetUserData, an unwritten row keyed by the item's first key; \
               fill_user_data_dto_values by UserDataFill for FillUserDataDtoValues: a leaf's \
               PlayedPercentage from its position over RunTimeTicks, then apply_version_resume \
               for GetResumeUserData(user, item)?.ApplyTo; a Folder that \
               SupportsUserDataFromChildren and SupportsPlayedStatus its UnplayedItemCount, \
               PlayedPercentage and Played from container_counts)",
        date: "2026-12-20",
        divergences: &[USER_ITEM_DATA_ERROR_BODIES],
        refs: &["user-data", "access-filtering", "query-binding"],
    },
    Verified {
        method: "post",
        path: "/UserItems/{itemId}/UserData",
        upstream_file: "Jellyfin.Api/Controllers/ItemsController.cs",
        upstream_method: "UpdateItemUserData",
        ferrofin: "handlers/user_library.rs update_item_user_data (the GET path's RequireAuth, \
               resolve_user, assert_can_update_user, reject_nil_item_id and item lookup, in \
               UpdateItemUserData's order; JsonBody for the [FromBody, Required] \
               UpdateUserItemDataDto: 415 for a content type the JSON formatter does not read, \
               400 for an empty or null body or a member that does not bind, every member \
               nullable so an omitted one is not written, a LastPlayedDate with no offset read as \
               server-local time by json::datetime::server_local_option, as EF's \
               DateTimeKindValueConverter stores it) → save_and_return → ferrofin-core \
               user_data_manager.rs save_user_data_with_reason with UpdateUserData \
               (SaveUserData(user, item, dto, reason): the 0 to 10 Rating check before any \
               write, as UserItemData.Rating's setter throws; PlaybackPositionTicks, PlayCount, \
               IsFavorite, Likes (Rating 10 or 1), Played, LastPlayedDate and Rating applied in \
               that order to the row mutate_row resolves, Likes read back as Rating >= 6.5; \
               PlayedPercentage, UnplayedItemCount, Key and ItemId ignored; notify_saved for \
               UserDataSaved) → get_user_data_dto (GetUserDataDto, as GET)",
        date: "2026-12-24",
        divergences: &[
            "The 400 (no effective user, an API key naming no userId, a nil itemId, or a Rating \
             outside 0 to 10: ArgumentException and ArgumentOutOfRangeException, upstream's \
             text/plain), 403 (another user's userId without the administrator role, \
             RequestHelpers.GetUserId's SecurityException; or AssertCanUpdateUser refusing, \
             upstream's JSON string) and 404 (user or item; upstream's NotFound() \
             ProblemDetails) bodies, and the error text of the 400 for a body that does not \
             bind, are Ferrofin's, not upstream's. Fix path: gl-666.",
        ],
        refs: &["user-data", "access-filtering", "query-binding"],
    },
    Verified {
        method: "post",
        path: "/UserPlayedItems/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "MarkPlayedItem",
        ferrofin: "handlers/playstate.rs mark_played_item (RequireAuth for the controller's \
               [Authorize]; MarkPlayedQuery, datePlayed through query_date_time.rs \
               deserialize_optional_legacy_date_time (LegacyDateTimeModelBinder: exactly \
               yyyyMMddHHmmss as UTC, else DateTimeModelBinder's rules, blank as null), \
               declared single-valued (query.rs SINGLE_VALUED: a repeated key binds null, the \
               binder's Values.Count == 1); resolve_user (GetUserId, GetUserById), no \
               AssertCanUpdateUser, as upstream; assert_item_exists: reject_nil_item_id and \
               GetItemById<BaseItem>(itemId, user)'s 404) → update_played_status (session_ctx.rs \
               user_session for RequestHelpers.GetSession(…, userId), after the item check and \
               before any mark: \
               LogSessionActivity with the request's client and device and the requested user, \
               so a caller acting for another user opens that user's session on its device) → \
               ferrofin-core user_data_manager.rs mark_played (UpdatePlayedStatus → \
               MarkPlayed(user, datePlayed, resetPosition: true): container_members and \
               mark_container for a Folder (Folder.MarkPlayed, container_dto for \
               GetUserDataDto), else mark_item_played (BaseItem.MarkPlayed: mark_row_played, \
               notify_saved with TogglePlayed, Video.PropagatePlayedState, then read_dto: \
               GetUserDataDto read again after the propagation, as UpdatePlayedStatus reads \
               it)); then that session's AdditionalUsers in turn: GetUserById, a 404 at the \
               first that is gone with those before it marked, and mark_played",
        date: "2026-12-20",
        divergences: &[USER_PLAYED_ITEMS_ERROR_BODIES],
        refs: &["user-data", "access-filtering", "query-binding"],
    },
    Verified {
        method: "delete",
        path: "/UserPlayedItems/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/PlaystateController.cs",
        upstream_method: "MarkUnplayedItem",
        ferrofin: "handlers/playstate.rs mark_unplayed_item (RequireAuth; UserIdQuery; \
               resolve_user; assert_item_exists, as POST) → update_played_status (user_session, as \
               POST) → ferrofin-core user_data_manager.rs \
               mark_unplayed (UpdatePlayedStatus → MarkUnplayed(user): mark_container for a \
               Folder (Folder.MarkUnplayed), else mark_item_unplayed (BaseItem.MarkUnplayed: \
               mark_row_unplayed for ResetPlayedState, notify_saved with TogglePlayed, \
               Video.PropagatePlayedState(user, false, true), then read_dto, as POST)); then \
               the session's AdditionalUsers in turn and mark_unplayed for each, as POST",
        date: "2026-12-20",
        divergences: &[USER_PLAYED_ITEMS_ERROR_BODIES],
        refs: &["user-data", "access-filtering", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Shows/{itemId}/Seasons",
        upstream_file: "Jellyfin.Api/Controllers/TvShowsController.cs",
        upstream_method: "GetSeasons",
        ferrofin: "handlers/tv_shows.rs get_seasons (items.rs resolve_user_opt: \
               RequestHelpers.GetUserId's 403 for another user without the administrator role, \
               then GetUserById, a userId naming no account run with no user; a 400 for a nil \
               seriesId after that, as GetItemById<Series>(Guid.Empty) throws; \
               get_item_by_id_for_user and the Series type, GetItemById<Series>(seriesId, \
               user)'s 404; build_dto_options for new DtoOptions { Fields \
               }.AddAdditionalDtoOptions; Folder.GetItemList → Series.GetItemsInternal's query: \
               the user, IsSpecialSeason (translate_query.rs: IndexNumber = 0, else IS NOT 0, \
               which keeps a season with no number as EF Core's C# null semantics for \
               IndexNumber != 0 do) and AdjacentTo, then SetSeasonQueryOptions' \
               SeriesPresentationUniqueKey (presentation_key, GetPresentationUniqueKey), \
               Season, SortName ascending, and season_is_missing: IsMissing = false for a user \
               who hides missing episodes, else isMissing) → ferrofin-core library_manager.rs \
               get_item_list (LibraryManager.GetItemsResult with AddUserToQuery; \
               item_repository.rs adjacent_ids_resolved for ApplyAdjacencyFilter) → \
               dto_service.rs get_base_item_dtos with skip_visibility_check, the query's rating \
               and tag filters standing for GetBaseItemDtos' IsVisible(user) (no repro of a \
               difference: the tag filters read the ancestors' tags as GetInheritedTags does; \
               the rating filter reads the stored InheritedParentalRatingValue, which every edit \
               keeps with OnMetadataChanged and cascades to seasons and episodes, and a rating \
               raised on the series hides the series first, a 404; not checked: a refresh that \
               changes a season's rating and leaves its episodes' stored one); \
               QueryResult(items): StartIndex 0, TotalRecordCount the item count",
        date: "2026-12-20",
        divergences: &[
            "The 400 (a nil series id), 403 (another user's id without the administrator role) \
             and 404 (no series the user can see) bodies are Ferrofin's error shape, not \
             upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "access-filtering", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Shows/{itemId}/Episodes",
        upstream_file: "Jellyfin.Api/Controllers/TvShowsController.cs",
        upstream_method: "GetEpisodes",
        ferrofin: "handlers/tv_shows.rs get_episodes (resolve_user_opt as the seasons row; \
               build_dto_options; shouldIncludeMissingEpisodes as an API key or the user's \
               DisplayMissingEpisodes; DisplaySpecialsWithinSeasons from the server \
               configuration. With seasonId: a 400 for a nil seasonId, \
               get_item_by_id_for_user_with_chain and the Season type for \
               GetItemById<BaseItem>(seasonId, user)'s 404, the route's seriesId not read; \
               Season.Series by SeriesId, else ParentId, read with no user, an orphan season or \
               one whose series is gone an empty page. Else a 400 for a nil seriesId and \
               GetItemById(seriesId, user)'s Series 404. Then a 400 for a nil startItemId, \
               GetItemById<Video>(Guid.Empty)'s throw, before any empty answer) → ferrofin-core \
               library_manager.rs get_episode_order_rows (Series.GetEpisodes' and \
               GetSeasonEpisodes' query: the series' SeriesPresentationUniqueKey, Episode and \
               Season, SortName, IsMissing = false unless missing episodes are included); the \
               season by number, the first by SortName (GetSeasons(user).FirstOrDefault) under \
               SetSeasonQueryOptions' missing rule (season_is_missing): among those seasons \
               when the two rules agree, else from get_item_list's seasons query; then \
               ferrofin-db series_episodes.rs series_episode_rows: each episode's season by \
               SeasonId, else ParentId, else, stored under the series, by ParentIndexNumber \
               (Episode.Season, FindSeasonId); season_episode_rows (FilterEpisodesBySeason: \
               AiredSeasonNumber for a numbered non-zero season with \
               DisplaySpecialsWithinSeasons on, the virtual-season and presentation-key arms, \
               and with it off the season ancestry GetSeasonEpisodes' \
               AncestorWithPresentationUniqueKey query imposes; LibraryManager.Sort's \
               AiredEpisodeOrder as a stable sort, and for season 0 its SortName \
               (SortNameComparer, OrdinalIgnoreCase, stable; the narrow read carries SortName)); \
               for all episodes every season's list \
               flattened keeping a special's last appearance (Reverse, DistinctBy(Id), \
               Reverse); isMissing on LocationType Virtual; startItemId through its \
               PrimaryVersionId, then SkipWhile; FilterForAdjacency; sortBy=Random through the \
               repository's random order (Shuffle); TotalRecordCount before paging; paginate \
               (ApplyPaging: Skip, then Take, which takes nothing for a negative limit); the \
               page's rows read by id → dto_service.rs get_base_item_dtos \
               with skip_visibility_check, as the seasons row; QueryResult(startIndex, the \
               count, the DTOs)",
        date: "2026-12-20",
        divergences: &[
            "The 400 (a nil seriesId, seasonId or startItemId), 403 (another user's id without \
             the administrator role) and 404 (no series, no season) bodies are Ferrofin's error \
             shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "user-data", "access-filtering", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Ancestors",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "GetAncestors",
        ferrofin: "handlers/items.rs get_ancestors (resolve_user_opt: GetUserId's 403, \
               GetUserById, a userId naming no account run with no user; a 400 for a nil itemId, \
               as GetItemById(Guid.Empty) throws; require_visible_item, \
               GetItemById<BaseItem>(itemId, user)'s 404) → ferrofin-core library_manager.rs \
               get_ancestors → item_repository.rs get_ancestor_chain (GetParent() by ParentId, \
               nearest first, ended by a row of no known type); with a user each hop through \
               translate_parent_item (TranslateParentItem: a hop whose parent is the \
               AggregateFolder becomes the first library by SortName whose locations hold its \
               path, of those the user can open (is_item_visible, GetChildren(user, true)'s \
               IsVisible(user)), an aggregate virtual child, the playlists folder, matches \
               itself, no match ends the walk) and the walk continued from the view's own \
               parents; dto_service.rs get_base_item_dtos with the all-fields DtoOptions and no \
               IsVisible pass (GetBaseItemDto per parent) → the DTOs as an array",
        date: "2026-12-20",
        divergences: &[
            "The 400 (a nil id), 403 (another user's id without the administrator role) and 404 \
             (no item the user can see) bodies are Ferrofin's error shape, not upstream's. Fix \
             path: gl-666.",
        ],
        refs: &["images", "access-filtering", "query-binding"],
    },
    Verified {
        method: "delete",
        path: "/Items/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "DeleteItem",
        ferrofin: concat!(
            "handlers/items.rs delete_item (RequireAuth for [Authorize]; a 404 when the token \
             has no user and is no API key; run_detached, as the action does not read \
             RequestAborted) → ",
            item_delete_tail!(),
            " → 204"
        ),
        date: "2026-12-23",
        divergences: &[
            ITEM_DELETE_PROTECTED_DIVERGENCE,
            ITEM_DELETE_PROTECTED_TARGET_DIVERGENCE,
            ITEM_DELETE_UNSCANNED_DIVERGENCE,
            ITEM_DELETE_RECORDING_DIVERGENCE,
            ITEM_DELETE_API_KEY_ROOTS_DIVERGENCE,
            ITEM_DELETE_BY_NAME_FOLDER_DIVERGENCE,
            ITEM_DELETE_VERSION_SAVE_DIVERGENCE,
            "The 400 (a nil id), 401 and 404 bodies are Ferrofin's error shape, not upstream's. \
             Fix path: gl-666.",
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "delete",
        path: "/Items",
        upstream_file: "Jellyfin.Api/Controllers/LibraryController.cs",
        upstream_method: "DeleteItems",
        ferrofin: concat!(
            "handlers/items.rs delete_items (RequireAuth; a 401 when the token has no user and \
             is no API key; parse_csv_uuids for the CommaDelimitedCollectionModelBinder Guid[] \
             ids, each trimmed, empty entries dropped; run_detached; each id in order, so the ids \
             before the first 400, 401, 404 or failed delete are already deleted and a repeated \
             id is a 404 once it is gone) → ",
            item_delete_tail!(),
            " → 204"
        ),
        date: "2026-12-23",
        divergences: &[
            "A malformed id in ids is a 400 before anything is deleted; upstream's \
             CommaDelimitedCollectionModelBinder drops it and deletes the rest. Fix path: gl-884.",
            "With ids given more than once, a value holding several ids is split like any other \
             (ids=A,B&ids=C deletes A, B and C); upstream's binder takes each repeated value \
             whole, so A,B does not convert and is dropped and only C is deleted (measured on \
             12.4 through GET /Items). Kept: matching it would delete less than the client named \
             (owner decision 2026-11-11, gl-1662).",
            ITEM_DELETE_PROTECTED_DIVERGENCE,
            ITEM_DELETE_PROTECTED_TARGET_DIVERGENCE,
            ITEM_DELETE_UNSCANNED_DIVERGENCE,
            ITEM_DELETE_RECORDING_DIVERGENCE,
            ITEM_DELETE_API_KEY_ROOTS_DIVERGENCE,
            ITEM_DELETE_BY_NAME_FOLDER_DIVERGENCE,
            ITEM_DELETE_VERSION_SAVE_DIVERGENCE,
            "The 400 (a nil or malformed id), 401 and 404 bodies are Ferrofin's error shape, not \
             upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Songs/{itemId}/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromSong",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_song (RequireAuth, the class's [Authorize]; \
             Path<DotnetGuid> itemId, GuidConverter's trim and formats; Query<InstantMixQuery>, \
             every member the action declares) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Albums/{itemId}/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromAlbum",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_album (RequireAuth, the class's [Authorize]; \
             Path<DotnetGuid> itemId, GuidConverter's trim and formats; Query<InstantMixQuery>, \
             every member the action declares) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Playlists/{itemId}/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromPlaylist",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_playlist (RequireAuth, the class's [Authorize]; \
             Path<DotnetGuid> itemId, GuidConverter's trim and formats; Query<InstantMixQuery>, \
             every member the action declares; require_kind Playlist, GetItemById<Playlist>'s \
             null for another type, a 404 after the visibility check) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-21",
        divergences: &[INSTANT_MIX_ERROR_BODIES],
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Artists/{itemId}/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromArtists",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_artist (RequireAuth, the class's [Authorize]; \
             Path<DotnetGuid> itemId, GuidConverter's trim and formats; Query<InstantMixQuery>, \
             every member the action declares; GetItemById<BaseItem>, so any item kind seeds \
             it) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromItem",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_item (RequireAuth, the class's [Authorize]; \
             Path<DotnetGuid> itemId, GuidConverter's trim and formats; Query<InstantMixQuery>, \
             every member the action declares) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Artists/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromArtists2",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_artist_by_id (",
            instant_mix_id_binding!(),
            "; GetInstantMixFromArtists2 hands id to GetInstantMixFromArtists) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/MusicGenres/InstantMix",
        upstream_file: "Jellyfin.Api/Controllers/InstantMixController.cs",
        upstream_method: "GetInstantMixFromMusicGenreById",
        ferrofin: concat!(
            "handlers/instant_mix.rs from_music_genre_by_id (",
            instant_mix_id_binding!(),
            "; a MusicGenre seed filters on its own id, as the tail says) → ",
            instant_mix_tail!()
        ),
        date: "2026-12-25",
        divergences: INSTANT_MIX_DIVERGENCES,
        refs: &["access-filtering", "images", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/Images",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "GetItemImageInfos",
        ferrofin: "handlers/images.rs get_item_image_infos (RequireAuth for [Authorize]; \
               reject_nil_item_id, GetItemById(Guid.Empty)'s 400; get_item_by_id_for_user, \
               GetItemById(itemId, User.GetUserId()): a missing item or one a signed-in user \
               cannot see is a 404; LibraryManager::get_item_images for item.ImageInfos, none \
               answered at once as the action's short-circuit; then \
               ProviderManager::update_outdated_images, ferrofin-providers provider_manager.rs \
               update_images not forced (UpdateImagesAsync(item): each local image \
               image_metadata.rs image_needs_refresh flags, its size or blurhash missing or its \
               file's write time more than a second away or the file gone, checked on the \
               blocking pool, measured by fill_image_metadata and dated by its file, one whose \
               file is gone dropped, a guide programme's left alone), and when it saved the rows \
               are read again and each row read before it taken as measured, matched by type and \
               path, so a dropped one is listed this once with its stored values, as the action \
               lists the itemImages it read before the update; a Live TV item's rows \
               live_tv_image_is_servable refuses left out but keeping their place in the \
               numbering) → project_image_infos (the two passes: each type \
               AllowsMultipleImages refuses with a null ImageIndex in stored order, then Backdrop \
               and Chapter numbered from 0) → image_info_dto (GetImageInfo: Size the file's \
               length for a local file, else 0; Width and Height null unless both are above 0; \
               ImageTag GetImageCacheTag(item, info) through ferrofin-drawing processor.rs \
               get_image_cache_tag; Path and BlurHash as stored)",
        date: "2026-12-21",
        divergences: &[
            "Width and Height are read from the file whenever update_images measures an image \
             (fill_image_metadata), so a file replaced in place answers its new size at once and \
             its blurhash is computed at it. UpdateImagesAsync measures through \
             GetImageDimensions(item, info), which keeps a positive stored size until the item's \
             next metadata refresh (ItemImageProvider.MergeImages resets it when the file's write \
             time moves), so upstream answers the old Width and Height meanwhile (measured on \
             12.4: 200x300 kept for a 400x600 file). Kept: the size shown and the card shape \
             follow the file served (owner decision 2026-12-23, gl-2233).",
            "A remote row is not downloaded into a local file first (UpdateImagesAsync's \
             ConvertImageToLocal), so it stays listed as its URL, where upstream lists it so this \
             once and as the downloaded file after; as the images row's first divergence says.",
            ITEM_ID_ERROR_BODIES,
        ],
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/Images/{imageType}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "SetItemImage",
        ferrofin: concat!(
            "handlers/images.rs set_item_image (RequireAdmin, as RequiresElevation; {imageType} \
             through parse_image_type, the binder's 400; no query member is declared, so none is \
             read; the body under upload_body_limit; ",
            item_image_upload_tail!(),
            ")"
        ),
        date: "2026-12-21",
        divergences: ITEM_IMAGE_UPLOAD_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "SetItemImageByIndex",
        ferrofin: concat!(
            "handlers/images.rs set_item_image_by_index (RequireAdmin, as RequiresElevation; \
             the route's imageIndex bound by bind_route_number's int rules (trimmed, the 0x, # \
             and &h hex forms), a malformed one the binder's 400, then dropped, as the action \
             passes SaveImage null; {imageType} through parse_image_type; no query member is \
             read; the body under upload_body_limit; ",
            item_image_upload_tail!(),
            ")"
        ),
        date: "2026-12-21",
        divergences: ITEM_IMAGE_UPLOAD_DIVERGENCES,
        refs: &["images", "access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Items/{itemId}/Images/{imageType}/{imageIndex}/Index",
        upstream_file: "Jellyfin.Api/Controllers/ImageController.cs",
        upstream_method: "UpdateItemImageIndex",
        ferrofin: "handlers/images.rs update_item_image_index (RequireAdmin, as \
               RequiresElevation; the route's imageIndex bound by bind_route_number's int rules, \
               {imageType} by parse_image_type, newIndex, the action's only query member, a \
               [FromQuery, Required] int through UpdateImageIndexQuery; reject_nil_item_id, \
               GetItemById(Guid.Empty)'s 400; require_item, a missing item or one a signed-in \
               user cannot see a 404) → the swap and the item's save on handlers.rs \
               run_detached's task, as upstream finishes them for a client that hangs up \
               (UpdateToRepositoryAsync is passed CancellationToken.None), and a failure a throw, \
               answered as ExceptionMiddleware answers it, its status with text/plain \"Error \
               processing request.\" (error.rs into_exception_response) → ferrofin-core \
               library_manager.rs swap_images (SwapImagesAsync: a type AllowsMultipleImages \
               refuses is the ArgumentException's 400, after the item is found; a Chapter through \
               swap_chapter_images: GetImageInfo(Chapter, index) through chapter_repository.rs \
               get_chapter by ChapterIndex, as ChapterManager.GetChapter reads it, a missing \
               chapter or image path nothing to do, a URL on either side nothing to do, the two \
               files exchanged through item_repository.rs swap_image_files_dated, and each \
               chapter's ImageDateModified, so its tag, left as it was, since upstream dates only \
               the infos it read, which nothing saves) → item_repository.rs swap_item_images \
               (GetImageInfo(type, index) over the type's rows in get_image_infos' order, a \
               missing or negative index nothing to do; a URL on either side nothing to do; \
               SwapFiles through swap_image_files_dated and swap_image_files, a file or folder \
               that is gone File.Copy's FileNotFoundException or DirectoryNotFoundException, a \
               404; both rows' Width and Height 0, the blurhash cleared, DateModified from each \
               file) → when swapped, the local versions and provider_manager.rs \
               update_to_repository(ImageUpdate), SwapImagesAsync's UpdateToRepositoryAsync → 204",
        date: "2026-12-21",
        divergences: &[
            "An exchange that fails part-way puts the first file back (and keeps its temporary \
             copy, named in the error, when that fails too); upstream's SwapFiles leaves a file \
             it already overwrote as it is. Jellyfin bug not ported.",
            "The 400 (the route's binder, newIndex, a nil item id) and the missing item's 404 \
             bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
        ],
        refs: &["images", "access-filtering", "query-binding"],
    },
    Verified {
        method: "get",
        path: "/MediaSegments/{itemId}",
        upstream_file: "Jellyfin.Api/Controllers/MediaSegmentsController.cs",
        upstream_method: "GetItemSegments",
        ferrofin: "handlers/media_segments.rs get_item_segments (RequireAuth for the \
               controller's [Authorize]; reject_nil_item_id, GetItemById(Guid.Empty)'s 400; \
               get_item_by_id_for_user, GetItemById(itemId, User.GetUserId()): a missing item or \
               one a signed-in user cannot see is a 404; includeSegmentTypes from every value of \
               the key, matched ignoring case, or its indexed keys, or with neither the same \
               under the empty name, through query.rs collection_values (CollectionModelBinder) \
               and parse_csv_enums_lenient; an index named without a value is the enum's default, \
               Unknown, and no value every type, as upstream's empty-handed binding lists every \
               segment) → \
               ferrofin-core media_segment_manager.rs get_item_segments \
               (GetSegmentsAsync with filterByProvider: GetLibraryOptions(item) through options \
               and owning_library; the registered providers DisabledMediaSegmentProviders does \
               not name, OrdinalIgnoreCase, none an empty answer; the rows whose \
               SegmentProviderId is one of theirs, GetProviderId or a provider's legacy id, by \
               StartTicks through media_segment_repository.rs ITEM_ROWS; to_dto for Map) → the \
               Intro Skipper extension's MediaSegmentsFirstEpisodeFilter (hides_intros) → \
               QueryResult(items): StartIndex 0, TotalRecordCount the count",
        date: "2026-12-23",
        divergences: &[
            "includeSegmentTypes is split at commas and a value that names no MediaSegmentType \
             is dropped, so ?includeSegmentTypes=Intro,Outro asks for both, and a value that \
             names none, or a blank one, for every type. Upstream binds the \
             IEnumerable<MediaSegmentType> one EnumTypeModelBinder conversion per value: Foo, a \
             blank value and Outro,Recap are the model state's 400, and Intro,Outro is one \
             Enum.Parse ORed to Intro alone (measured on 12.4); repeated keys, which jellyfin-web \
             and the Android clients send, bind alike. Kept: matching it would answer Intro,Outro \
             with Intro alone and refuse values Ferrofin answers today (owner decision \
             2026-11-11, gl-1662).",
            ITEM_ID_ERROR_BODIES,
        ],
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/ExternalIdInfos",
        upstream_file: "Jellyfin.Api/Controllers/ItemLookupController.cs",
        upstream_method: "GetExternalIdInfos",
        ferrofin: "handlers/item_lookup.rs get_external_id_infos (RequireAdminWithDefault: the \
               controller's [Authorize] and the action's RequiresElevation; reject_nil_item_id, \
               GetItemById(Guid.Empty)'s 400; get_item_by_id_for_user, a missing item or one the \
               caller cannot see a 404) → ferrofin-providers provider_manager.rs \
               get_external_id_infos (the item's kind from its stored Type) → external_ids.rs \
               external_id_infos (EXTERNAL_IDS: v12.4's 25 IExternalId classes, each \
               Supports(item) as a kind list, is_kind taking an AudioBook as the Audio it is, so \
               it lists a song's eight ids; ProviderManager's OrderBy(ProviderName) through \
               compare_provider_names, stable, so the MusicBrainz and TheAudioDb entries keep the \
               export order measured on 12.4)",
        date: "2026-12-20",
        divergences: external_id_info_divergences!(ITEM_ID_ERROR_BODIES),
        refs: &["access-filtering"],
    },
    Verified {
        method: "get",
        path: "/Items/{itemId}/MetadataEditor",
        upstream_file: "Jellyfin.Api/Controllers/ItemUpdateController.cs",
        upstream_method: "GetMetadataEditorInfo",
        ferrofin: "handlers/item_update.rs get_metadata_editor (RequireAdmin for the \
               controller's RequiresElevation; reject_nil_item_id, GetItemById(Guid.Empty)'s 400; \
               get_item_by_id_for_user, a missing item or one the caller cannot see a 404): \
               ParentalRatingOptions from ferrofin-core localization_manager.rs \
               get_parental_ratings (GetParentalRatings: the MetadataCountryCode's table in file \
               order with a repeated string's last score, then Unrated, Approved, 10, 13, 14, 21, \
               XXX and Banned where missing, stably by Score then SubScore, null first); \
               ExternalIdInfos by the GET /Items/{itemId}/ExternalIdInfos row's path; Countries \
               by the GET /Localization/Countries row's; Cultures through handlers/localization.rs \
               distinct_ordered_cultures (DistinctBy(DisplayName, OrdinalIgnoreCase), \
               OrderBy(DisplayName)) over load_culture_data (LoadCultures); content_type_editor \
               (offers_content_type for the guard: not virtual, an ICollectionFolder, a UserView, \
               the AggregateFolder, a Live TV channel, an IItemByName, or outside \
               SourceType.Library (a Live TV programme, a channel or its item, a recording still \
               written); get_inherited_content_type and get_configured_content_type for \
               GetInheritedContentType and GetConfiguredContentType; GetContentTypeOptions(true), \
               localized, narrowed to Inherit, Movies and Shows where the inherited type is none, \
               tvshows or movies)",
        date: "2026-12-20",
        divergences: external_id_info_divergences!(ITEM_ID_ERROR_BODIES),
        refs: &["access-filtering"],
    },
    Verified {
        method: "delete",
        path: "/Videos/{itemId}/AlternateSources",
        upstream_file: "Jellyfin.Api/Controllers/VideosController.cs",
        upstream_method: "DeleteAlternateSources",
        ferrofin: "handlers/videos.rs delete_alternate_sources (RequireAdmin, as \
               RequiresElevation; reject_nil_item_id, GetItemById(Guid.Empty)'s 400; \
               require_visible_item and is_video for GetItemById<Video>(itemId, \
               User.GetUserId()): a missing item, one a signed-in user cannot see, or one that is \
               not a video is a 404) → run_detached, as CancellationToken.None → ferrofin-core \
               library_manager.rs remove_alternate_sources (an item with no linked versions of \
               its own and a PrimaryVersionId stands for its primary, and a primary that is \
               missing or not a video is GetItemById<Video>'s null, a 404 before anything \
               changes; item_repository.rs get_merged_version_ids for \
               GetLinkedAlternateVersions, the primary's LinkedAlternateVersion rows and any \
               other video naming it as PrimaryVersionId that is not one of its local versions; \
               each, then the primary, through item_persistence_service.rs \
               set_primary_version_id(None): SetPrimaryVersionId(null)'s PresentationUniqueKey \
               and the version's link rows removed; local versions stay grouped; then each, and \
               last the primary, also with nothing to split, through \
               item_persistence_service.rs touch_item_updated for \
               UpdateToRepositoryAsync(MetadataEdit): DateLastSaved and ItemUpdated, which \
               LibraryChangedNotifier sends as ItemsUpdated) → 204",
        date: "2026-12-23",
        divergences: &[VERSION_LINK_SAVE_DIVERGENCE, ITEM_ID_ERROR_BODIES],
        refs: &["access-filtering"],
    },
    Verified {
        method: "post",
        path: "/Videos/MergeVersions",
        upstream_file: "Jellyfin.Api/Controllers/VideosController.cs",
        upstream_method: "MergeVersions",
        ferrofin: "handlers/videos.rs merge_versions (RequireAdmin, as RequiresElevation; ids \
               through parse_csv_uuids, split, trimmed and without empty entries as \
               CommaDelimitedCollectionModelBinder takes them; reject_nil_item_id on each, \
               GetItemById(Guid.Empty)'s 400 wherever the nil id stands, before anything \
               changes; get_item_by_id_for_user and is_video for GetItemById<BaseItem>(id, \
               userId) and OfType<Video>: a missing item, one the caller cannot see and one that \
               is no video are left out, and a repeated id is kept each time it is named; fewer \
               than two is the 400) → run_detached, as CancellationToken.None → ferrofin-core \
               library_manager.rs merge_versions (OrderBy(i => i.Id), counted before repeats are \
               dropped, so one video named twice is only saved, as the primary with nothing to \
               link; the primary is the first that has versions and is no version itself, \
               MediaSourceCount > 1 && !PrimaryVersionId.HasValue, as \
               get_items_by_primary_version_batch finds the rows naming it, else \
               item_data::preferred_primary_version: plain files before 3D and disc videos, then \
               the widest by the Width column, which the probe writes from the first video \
               stream as FFProbeVideoInfo does, the first of equals; a primary so picked that \
               is a version of a video heading its group in the same library, by owning_library \
               or, with neither in a configured library, TopParentId, gives way to that video \
               (version_head_in_library); each other video through \
               item_persistence_service.rs set_primary_version_id(primary): SetPrimaryVersionId's \
               PresentationUniqueKey and its LinkedAlternateVersion row under the primary; \
               reroute_linked_children for RerouteLinkedChildReferencesAsync; its own versions' \
               rows moved under the primary; then each video that changed, and last the primary, \
               through item_persistence_service.rs touch_item_updated for \
               UpdateToRepositoryAsync(MetadataEdit): DateLastSaved and ItemUpdated, which \
               LibraryChangedNotifier sends as ItemsUpdated) → 204",
        date: "2026-12-23",
        divergences: &[
            VERSION_LINK_SAVE_DIVERGENCE,
            "Each video is saved once: one that had versions of its own is not saved a second \
         time, one linked to the primary already is saved only when versions move off it or \
         when no link was left to write (then with every merged version of the primary), and the \
         versions that move to the primary are saved too. Upstream saves every video named, one with versions of its own twice, and \
         announces no version that moves (owner decision 2026-12-23).",
            "A malformed id is a 400; upstream's CommaDelimitedCollectionModelBinder drops it. \
         Fix path: gl-884.",
            "A primary picked by width that is itself a version of another video gives way to \
         that video when it heads its group in the same library: the merged videos join that \
         group, and it is saved last as the primary. Otherwise (the head in another library, \
         by owning_library or, with neither in a configured library, by TopParentId; a head \
         that is missing, no video or a version itself), the version leaves the head's group \
         (its PrimaryVersionId cleared) and heads the merged videos. Upstream keeps the \
         version's PrimaryVersionId and links the merged videos under it, so they hang off a \
         version: they drop out of every listing and out of the head's versions (owner \
         decision 2026-12-25, gl-2245).",
            "The versions a merged video had take the new primary as their PrimaryVersionId and \
         PresentationUniqueKey. Upstream moves their link rows under the primary but leaves both \
         naming the video they were merged into, so they count as a title of their own in Next \
         Up and the resume rows. Jellyfin bug not ported.",
            "A merged video's version that is the new primary itself stays out of the primary's \
         versions; upstream adds it (alternateVersionsOfPrimary.Add(linkedItem)), a link from \
         the primary to itself. Jellyfin bug not ported.",
            "The 400 bodies (a nil id, fewer than two videos) are Ferrofin's error shape, not \
         upstream's. Fix path: gl-666.",
        ],
        refs: &["access-filtering", "query-binding"],
    },
];

/// What the saves of a version merge and split leave out.
const VERSION_LINK_SAVE_DIVERGENCE: &str = "The saves come after every link is written and only \
     stamp DateLastSaved and announce the video. Upstream's UpdateToRepositoryAsync(MetadataEdit) \
     also runs the metadata savers, opens every local image to measure and hash it again \
     (UpdateImagesAsync), and saves the video's local versions with its details; a version link \
     changes none of what these write, so an NFO is left as it is. Parity at the cost of speed is \
     not the goal (owner decision 2026-12-23).";

/// How a box set's collection.xml dates differ, for the rows whose save writes it.
const BOX_SET_XML_DATES_DIVERGENCE: &str = "collection.xml writes <Added> and <PremiereDate> in \
     UTC and reads both <Taglines> and <TagLines>; upstream writes the dates in the server's \
     local time and reads them back as UTC, which shifts them on every round trip on a server \
     outside UTC, and reads only the <TagLines> it never writes. On a UTC server both write the \
     same dates. Jellyfin bug not ported (owner decision 2026-11-14).";

/// How a box set's refresh treats its display order, for the rows that refresh it.
const BOX_SET_DISPLAY_ORDER_DIVERGENCE: &str = "A box set's refresh takes the <DisplayOrder> its \
     collection.xml carries, and no refresh resets the display order. Upstream starts the \
     provider result from a new BoxSet, whose DisplayOrder defaults to PremiereDate, so the \
     file's value never applies and every refresh a provider answered resets the box set's \
     display order to PremiereDate. Jellyfin bug not ported (owner decision 2026-11-14).";

/// The legacy language codes `FindLanguageInfo` knows, for the rows whose language goes through it.
const LEGACY_LANGUAGE_CODES_DIVERGENCE: &str = "The legacy codes pob and pb, pop and es-mx are \
     read as pt-br, pt-pt and es-419 (_legacyLanguageAliases of jellyfin/jellyfin#18072, merged \
     after v12.4 and in no release yet); v12.4's FindLanguageInfo knows none of them.";

/// Where a box set's collection.xml is written, for the rows whose save writes it.
const BOX_SET_SAVE_LOCAL_DIVERGENCE: &str = "The always-true BoxSet.IsSaveLocalMetadataEnabled \
     holds only for a box set whose folder is in the server's own directories (owner decision \
     2026-10-17); one in a media library is written only when that library lists the Emby Xml \
     saver or, with no saver list, saves into its media folders, and otherwise an edit or member \
     change never rewrites a collection.xml already there, where upstream, in a library with no \
     saver list, writes a box set's file whatever SaveLocalMetadata says (owner decision \
     2026-11-19).";

/// How an add takes the box set's members' rating.
const BOX_SET_RATING_LOCK_DIVERGENCE: &str = "A locked OfficialRating field keeps the box set's \
     rating; upstream's direct UpdateRatingToItems overwrites it. Jellyfin bug not ported.";

/// The two scheduled-task read rows: an adopted trigger file upstream cannot
/// load.
const ADOPTED_TRIGGER_FILE_DIVERGENCE: &str = "An adopted trigger file upstream's LoadTriggers \
     throws on does not stop Ferrofin: an empty file, malformed JSON (a syntax error, or a \
     value of the wrong shape), or a trigger type or weekday no enum member names leaves the task on its default triggers \
     (with a warning, except for an empty file), and a trigger without the time of day, \
     weekday or interval its type needs is kept and never fires; Jellyfin fails to start. \
     Jellyfin bug not ported.";

/// The two scheduled-task read rows: the System.Text.Json leniencies a file
/// read here does not mirror.
const ADOPTED_FILE_LENIENCY_DIVERGENCE: &str = "An adopted task file that leans on \
     System.Text.Json's leniency (a trigger without Type, a numeric Status, a number written \
     as a string) is skipped as unreadable, where upstream reads it; Jellyfin never writes \
     one. Fix path: gl-1845.";

/// What `/Artists` and `/Artists/AlbumArtists` do differently from v12's
/// `ArtistsController` + `BaseItemRepository.GetItemValues`.
const BY_NAME_DIVERGENCES_ARTISTS: &[&str] = &[
    "`studios` names resolve without writing: v12's LibraryManager.GetStudio CREATES a row \
     for an unknown name on this GET; Ferrofin's lookup creates none and gives the name a \
     no-match id (by_name::resolve_by_name_ids), the same empty answer.",
    NO_USER_USER_DATA_FILTER_DIVERGENCE,
    "A `userId` naming no user: v12's GetUserById returns null and the query runs with no \
     user — unscoped, every library on the server; Ferrofin answers 404. Jellyfin bug not \
     ported.",
    "With `filters=IsPlayed`/`IsUnplayed` and counts requested, a listed row whose carriers \
     are all on the other side of the played filter gets the ten count fields as 0 where v12 \
     omits them (its `ItemCounts?` is null for a name the count scope never saw). \
     Un-defer path: make `ItemWithCounts.counts` an `Option` in ferrofin-traits.",
    "`person`, `personIds`, `personTypes` and a valid `minCommunityRating` are accepted \
     and ignored, exactly as v12 — GetItemValues copies none of them onto either filter; a \
     `minCommunityRating` that is not a double is the binder's 400 in both.",
    "The 400 (a parentId naming no item, or a conflicting `filters` pair) and 403 (another user's \
     id without the administrator role) bodies are Ferrofin's error shape, not upstream's. Fix \
     path: gl-666.",
    SEARCH_TERM_ORIGINAL_TITLE_DIVERGENCE,
];

/// What `/Genres`, `/MusicGenres` and `/Studios` do differently from their v12
/// controllers + `GetItemValues`. They bind only the parameters those
/// controllers declare (`by_name.rs` `ValueListQuery`).
const BY_NAME_DIVERGENCES_GENRES_STUDIOS: &[&str] = &[
    "The 400 (a parentId naming no item) and 403 (another user's id without the administrator \
     role) bodies are Ferrofin's error shape, not upstream's. Fix path: gl-666.",
    "A `userId` naming no user: v12's GetUserById returns null and the query runs with no \
     user — unscoped, every library on the server; Ferrofin answers 404. Jellyfin bug not \
     ported.",
    NO_USER_USER_DATA_FILTER_DIVERGENCE,
    SEARCH_TERM_ORIGINAL_TITLE_DIVERGENCE,
];

/// `searchTerm`'s `OriginalTitle` arm (`translate_query::push_search_term`),
/// shared by a browse and the by-name lists (gl-957). Otherwise the predicate
/// is v12.4's, checked against a stock 12.4's `/Genres` for `%`, `_`, `^`,
/// `[`/`]`, a whitespace-only term, terms that clean to nothing and an
/// `OriginalTitle` match.
const SEARCH_TERM_ORIGINAL_TITLE_DIVERGENCE: &str = "`searchTerm`'s OriginalTitle arm \
     lower-cases both sides (Unicode); v12.4 TranslateQuery matches the raw term with SQLite \
     LIKE, which folds ASCII case only, so an OriginalTitle whose non-ASCII letters differ in \
     case from the term matches here and not upstream (a Name match folds them on both, \
     through CleanName). Jellyfin bug not ported (gl-957).";

/// `searchTerm`'s `OriginalTitle` arm on the search provider's path
/// (`translate_query::build_search_provider_query`, for `GET /Items` and `GET
/// /Search/Hints`; gl-2065).
const SEARCH_PROVIDER_ORIGINAL_TITLE_DIVERGENCE: &str = "searchTerm's OriginalTitle arm \
     matches the term with its diacritics as well as without them, and lower-cases both sides \
     (Unicode); v12.4 SqlSearchProvider matches only the term stripped of its diacritics, with \
     SQLite LIKE, which folds ASCII case only. So \"élodie\" finds an OriginalTitle \"Élodie\" \
     here and not upstream, where the term has lost the accents the stored title keeps (both \
     find \"Elodie\", and a Name match through CleanName). Jellyfin bug not ported (gl-2065).";

/// Included in the divergence lists of the five by-name VERIFIED rows: an API
/// key with no `userId` lists them with no user.
const NO_USER_USER_DATA_FILTER_DIVERGENCE: &str = "A user-data filter (`isFavorite`, or on \
     /Artists a user-data `filters` flag: IsFavorite, IsFavoriteOrLikes, Likes, Dislikes, \
     IsPlayed, IsUnplayed) with no user (an API key without userId) is ignored and the list is \
     unfiltered (200); upstream's TranslateQuery dereferences the null User for the user-data \
     subqueries and fails (500). Jellyfin bug not ported.";

/// Which live streams the playback reports register the session as a holder of
/// (owner decision 2026-12-23, gl-1490).
const LIVE_STREAM_HOLDERS_OF_OPEN_STREAMS: &str = "A LiveStreamId is registered as held by the \
     session only while the server has that stream open, and a stream's holders are dropped \
     once it is closed (by the release that closes it, else within a minute); upstream's \
     UpdateLiveStreamActiveSessionMappings registers any id a report names and keeps it until \
     a release names it, so one signed-in client can grow _activeLiveStreamSessions until a \
     restart. The report's answer and the PlayState.LiveStreamId that GET /Sessions shows are \
     upstream's. Owner decision (gl-1490, 2026-12-23).";

/// The divergences of the two playback-start reports (`POST /Sessions/Playing`,
/// `POST /PlayingItems/{itemId}`).
const PLAYBACK_START_DIVERGENCES: &[&str] = &[
    NOW_PLAYING_ITEM_BUILT_ON_READ,
    AUTOMATIC_PROGRESS,
    LIVE_STREAM_HOLDERS_OF_OPEN_STREAMS,
    "The 400 bodies (a body member that does not bind) are Ferrofin's error shape. Fix path: \
     gl-666.",
];

/// The divergences of the two playback-progress reports.
const PLAYBACK_PROGRESS_DIVERGENCES: &[&str] = &[
    NOW_PLAYING_ITEM_BUILT_ON_READ,
    AUTOMATIC_PROGRESS,
    LIVE_STREAM_HOLDERS_OF_OPEN_STREAMS,
    "The 400 bodies (a body member that does not bind) are Ferrofin's error shape. Fix path: \
     gl-666.",
];

/// The divergences of the two playback-stop reports.
const PLAYBACK_STOP_DIVERGENCES: &[&str] = &[
    MALFORMED_ACTIVITY_TEMPLATE,
    "The live stream is released and the stop published even when the user-data save fails, \
     and the item is always read again rather than taken from the session, so an item deleted \
     mid-play saves nothing; upstream skips the release when the save throws and throws on the \
     deleted item. Jellyfin bug not ported.",
    "The 400 bodies (a negative position, or a body member that does not bind) are Ferrofin's \
     error shape. Fix path: gl-666.",
    "A job started on a stopped job's output path while that job's partial-file deletion \
     waits keeps its files, as on DELETE /Videos/ActiveEncodings; upstream deletes them. \
     Jellyfin bug not ported (gl-1876).",
];

/// The OpenSubtitles login's divergences, on the search and both download rows.
const OPENSUBTITLES_MARKED_ACCOUNT: &str = "OpenSubtitles: an account the API refuses is \
     marked CredentialsInvalid only while the plugin's settings still name it; the plugin marks \
     whatever its settings hold by then, so a refusal answered after a save naming another \
     account marks that one. Plugin race not ported.";

/// The OpenSubtitles 426 messages' divergence, on both download rows.
const OPENSUBTITLES_UPDATE_FERROFIN: &str = "OpenSubtitles: after a 426 Upgrade \
     Required, the failed download, the login check and the log line say to update Ferrofin, \
     which carries the provider; the plugin's say to update the plugin from the catalog \
     (milestone \"Sync plugin ports with upstream\", 2026-12-16).";

/// See [`OPENSUBTITLES_MARKED_ACCOUNT`].
const OPENSUBTITLES_CHECK_CLEARS_MARK: &str = "OpenSubtitles: a login check \
     (POST /Jellyfin.Plugin.OpenSubtitles/ValidateLoginInfo) that works clears CredentialsInvalid \
     while the plugin's settings name the account it checked, as it cleared Ferrofin's refusal \
     before the mark was saved; the plugin's check leaves the mark to its settings page's save \
     (owner rule 2026-11-11: parity never removes working behaviour).";

/// An activity entry whose template is malformed in the server UI culture
/// (gl-429), on the rows of the routes whose entries use one: the sign-in
/// (its AuthenticationFailed, SessionStarted and AuthenticationSucceeded
/// entries), the logout (its SessionEnded entry), the playback stop and the
/// subtitle download. The other writers it reaches (`POST /Users/New`, the
/// account an LDAP-Auth or Single Sign-On sign-in creates,
/// `DELETE /Users/{userId}`, the Single Sign-On extension's refusal) have
/// no `VERIFIED` row yet; it applies to them too.
const MALFORMED_ACTIVITY_TEMPLATE: &str = "An activity entry whose template is malformed in \
     the server's UICulture (Cornish LabelIpAddressValue and \
     SubtitleDownloadFailureFromForItem; Malayalam SubtitleDownloadFailureFromForItem, \
     UserCreatedWithName, UserDeletedWithName and UserStoppedPlayingItemWithValues; Maltese \
     AuthenticationSucceededWithUserName, which names an argument upstream does not pass; Pirate \
     UserStoppedPlayingItemWithValues, whose last item is unclosed) is \
     written from the en-US template; upstream's string.Format throws FormatException there and \
     the entry is never written, as a live 12.4 set to kw shows. Jellyfin bug not ported.";

/// Where a session's `NowPlayingItem` is built (owner decision 2026-11-04,
/// gl-1242): shared by the playback reports, `GET /Sessions` and the Sessions
/// stream.
const NOW_PLAYING_ITEM_BUILT_ON_READ: &str = "A playback report keeps the item it names, as its \
     row read, and the first GET /Sessions, Sessions stream push or SyncPlay group creation \
     that shows it builds the NowPlayingItem, which later ones copy; upstream builds it before the report returns. The \
     item's own fields are those of the row the report read, and its streams, images and \
     chapters are those the first listing finds. Owner decision (gl-1242, 2026-11-04).";

/// How a session's position advances between two reports: shared by the start
/// and progress reports and `GET /Sessions`.
const AUTOMATIC_PROGRESS: &str = "Automatic progress changes the session in one step, under the \
     lock a stop takes, and only while the session plays an item. Upstream's timer callback \
     running as the stop arrives shows the item as playing again, and its timer has no end for \
     an item the library no longer has. Jellyfin bugs not ported. Until a listing has built the \
     NowPlayingItem, the position is bounded by its library row's runtime, not by its media \
     source's.";

/// How much of the authorization header's client strings is kept (owner
/// decision 2026-12-23, gl-1491), on the rows of the routes that store or show
/// them.
const CLIENT_STRINGS_CUT: &str = "The Authorization header's DeviceId is cut at 1,024 bytes and \
     its Client, Device and Version at 256 bytes each, on a character boundary, when the header \
     is parsed (authorization_context.rs AuthorizationParts::set), so the session, the Devices \
     row and the Quick Connect request hold the cut value; upstream keeps them as sent, up to \
     Kestrel's 32 KB of headers. No request is refused for it. A Devices row stored with a \
     longer id keeps it and its token, so until that client signs in again its WebSocket (the \
     stored id) and its requests (the cut one) are two sessions. Owner decision (gl-1491, \
     2026-12-23).";

/// The accepted divergences of `GET /Sessions`.
const SESSIONS_DIVERGENCES: &[&str] = &[
    NOW_PLAYING_ITEM_BUILT_ON_READ,
    AUTOMATIC_PROGRESS,
    CLIENT_STRINGS_CUT,
    "A NowPlayingItem whose media source lookup fails is shown without its streams, and one \
     whose build fails is not shown, while the report itself has succeeded and saved the \
     user's progress; the first listing after the next report naming the item builds it \
     again. Upstream fails the report, which keeps the session's previous NowPlayingItem.",
    "A non-administrator's response carries the hardware accelerator blanked, and only that \
     response; upstream blanks it on the stored session's TranscodingInfo, so every later \
     reader, an administrator included, sees it blanked until the next transcoding report \
     replaces it (the websocket-streams row records the Sessions stream's side). Jellyfin \
     bug not ported.",
    "The 403 (controllableByUserId naming another user without the administrator role) body is \
     Ferrofin's error shape, not upstream's. Fix path: gl-666.",
    "A session with no WebSocket that plays nothing is ended once it has made no request for \
     longer than the session_idle_hours setting (24 by default, 1 to 168), through the path a \
     closed socket takes (SessionEnded and its activity-log entry); upstream keeps such a \
     session until the server restarts. A client that returns gets a new session with the \
     same id and its device's capabilities (the map is never pruned, as upstream's \
     _capabilitiesMap), so only what the ended session held (AdditionalUsers, NowViewingItem, \
     the last NowPlayingQueue, PlaylistItemId and pause, LastPlaybackCheckIn) starts over. \
     Owner decision (gl-1267, 2026-11-05).",
];

/// `GET /Users`, `/Users/Public` and `/Users/{userId}` leave other accounts'
/// private fields out (handlers/users.rs strip_other_accounts).
const USER_FIELDS_STRIPPED: &str = "Policy and Configuration are left out of every row but the \
     caller's own, unless the caller is an administrator or an API key, and out of every row \
     for an anonymous caller. Upstream sends both to every caller. Owner decision (gl-1102, \
     2026-10-31).";

/// `UserManager.GetUserDto` never copies this permission into its `UserPolicy`.
const USER_LYRIC_MANAGEMENT: &str = "Policy.EnableLyricManagement reads the stored permission. \
     Upstream's GetUserDto leaves it out, so it always reads false, and a client saving the \
     policy it read clears the permission. Jellyfin bug not ported.";

/// What `/UserItems/Resume` — and its legacy twin `/Users/{userId}/Items/Resume`,
/// the same handler with the user from the route, which is hidden from the
/// contract (`[ApiExplorerSettings(IgnoreApi = true)]`) and so has no row —
/// does differently from v12's `ItemsController.GetResumeItems` +
/// `TranslateQuery`'s `IsResumable` block.
const RESUME_DIVERGENCES: &[&str] = &[
    "BuildHasDescendantFilter's LinkedChildren arm is not emitted: the only folder kinds \
     the resumable rule applies to are Series and Season (_resumableFolderKinds), which \
     never have linked children, so the arm can never match.",
    SEARCH_TERM_ORIGINAL_TITLE_DIVERGENCE,
    "The 400 (an API key with no userId), 403 (another user's id without the administrator role) \
     and 404 (a userId naming no account) bodies are Ferrofin's error shape, not upstream's. Fix \
     path: gl-666.",
];

/// Compile-time `str` equality (`==` on `&str` isn't const).
const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Every [`EXTENSION_ROUTES`] entry must name a real route — a moved or
/// renamed route fails the BUILD, so the ownership manifest can't drift.
const fn extension_routes_all_real() -> bool {
    let mut i = 0;
    while i < EXTENSION_ROUTES.len() {
        let (m, p, _ext) = EXTENSION_ROUTES[i];
        let mut found = false;
        let mut j = 0;
        while j < REAL_ROUTES.len() {
            let (rm, rp) = REAL_ROUTES[j];
            if str_eq(m, rm) && str_eq(p, rp) {
                found = true;
                break;
            }
            j += 1;
        }
        if !found {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(
    extension_routes_all_real(),
    "EXTENSION_ROUTES contains an entry that is not in REAL_ROUTES"
);

/// Mounts every real handler onto `router`.
///
/// Called by [`create_router`](crate::router::create_router) after its stub
/// loop, which skips the `501` stub for each [`REAL_ROUTES`] row, so a real
/// handler is the sole route for its `(method, path)`. A path outside the
/// contract is listed in [`UNLISTED_ROUTES`] (or [`PLUGIN_ROUTES`]), so it
/// matches ignoring case.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    let router = users::register(router);
    let router = user_views::register(router);
    let router = items::register(router);
    let router = item_update::register(router);
    let router = media_info::register(router);
    let router = videos::register(router);
    let router = audio::register(router);
    let router = hls::register(router);
    let router = images::register(router);
    let router = genres::register(router);
    let router = music_genres::register(router);
    let router = studios::register(router);
    let router = persons::register(router);
    let router = artists::register(router);
    let router = years::register(router);
    let router = filter::register(router);
    let router = suggestions::register(router);
    let router = instant_mix::register(router);
    let router = intro_skipper::register(router);
    let router = movies::register(router);
    let router = trailers::register(router);
    let router = user_library::register(router);
    let router = playstate::register(router);
    let router = session::register(router);
    let router = startup::register(router);
    let router = quick_connect::register(router);
    let router = playlists::register(router);
    let router = collection::register(router);
    let router = tv_shows::register(router);
    let router = remote_images::register(router);
    let router = media_segments::register(router);
    let router = trickplay::register(router);
    let router = lyrics::register(router);
    let router = subtitles::register(router);
    let router = devices::register(router);
    let router = api_key::register(router);
    let router = client_log::register(router);
    let router = search::register(router);
    let router = channels::register(router);
    let router = backup::register(router);
    // Batch 13 — system admin / configuration / branding / localization /
    // display preferences / activity log / dashboard / environment / time sync.
    let router = config::register(router);
    let router = branding::register(router);
    let router = localization::register(router);
    let router = display_preferences::register(router);
    let router = activity_log::register(router);
    let router = dashboard::register(router);
    let router = environment::register(router);
    let router = time_sync::register(router);
    // Batch 14 — library reads/serve/scan + item external-id descriptors.
    let router = library::register(router);
    // Batch 1 — library admin / virtual folders (LibraryStructureController).
    let router = library_structure::register(router);
    let router = item_lookup::register(router);
    let router = system::register(router);
    // Batch 15 — ScheduledTasks read/run.
    let router = scheduled_tasks::register(router);
    // Batch 6 — portable extras: TMDb client config (TmdbController).
    let router = tmdb::register(router);
    // Similar items (`LibraryController.GetSimilarItems` and its aliases).
    let router = similar::register(router);
    // MergeVersions plugin — bulk merge/split of duplicate versions.
    let router = merge_versions::register(router);
    // Plugins Tier 1 — plugin-manager surface over the compile-time registry.
    let router = plugins::register(router);
    // The Ferrofin plugin's settings page — not a contract operation, so in
    // neither REAL_ROUTES nor EXTENSION_ROUTES.
    let router = ferrofin_settings::register(router);
    // The LDAP-Auth plugin's own controller — not a contract operation, so
    // listed in PLUGIN_ROUTES.
    let router = ldap::register(router);
    // The JavaScript Injector plugin's own controller — not a contract
    // operation, so listed in PLUGIN_ROUTES.
    let router = javascript_injector::register(router);
    // The Single Sign-On plugin's own routes — not contract operations, so
    // listed in PLUGIN_ROUTES.
    let router = sso::register(router);
    // Live TV over the `LiveTvManager`; with nothing configured the reads answer
    // the empty state jellyfin-web shows as "not configured".
    let router = live_tv::register(router);
    // SyncPlay — synchronized group playback over the session WebSocket.
    let router = sync_play::register(router);
    // The session WebSocket (`/socket`) — not in the OpenAPI contract; jellyfin-web
    // needs it to establish a connection or it reports "Connection Failure".
    websocket::register(router)
}

#[cfg(test)]
mod tests {
    use super::run_detached;

    /// The detached work runs inside the request's span, so its logs and
    /// spans stay under `http_request` (LOGGING.md §4), and under the
    /// request's culture.
    #[tokio::test]
    async fn detached_work_keeps_the_requests_span_and_culture() {
        use tracing::Instrument as _;
        let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry());
        let span = tracing::info_span!("http_request");
        let seen = ferrofin_util::current_culture::scope(
            "sv".to_owned(),
            run_detached(async {
                let span = tracing::Span::current()
                    .metadata()
                    .map(tracing::Metadata::name);
                Ok::<_, crate::error::ApiError>((span, ferrofin_util::current_culture::capture()))
            }),
        )
        .instrument(span)
        .await
        .expect("ran");
        assert_eq!(seen, (Some("http_request"), "sv".to_owned()));
    }

    /// The request awaits it, so its statements are the request's.
    #[tokio::test]
    async fn detached_work_counts_as_the_requests_database_time() {
        let db = ferrofin_db::test_support::test_db().await;
        let request = run_detached(async move {
            let answer = db.can_connect().await;
            answer.map_err(|error| crate::error::ApiError::ServiceUnavailable(error.to_string()))
        });
        let (answer, time) = ferrofin_db::request_time::measure(request).await;
        answer.expect("ran");
        assert!(time.query > std::time::Duration::ZERO, "{time:?}");
    }
}
