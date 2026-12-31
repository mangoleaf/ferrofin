//! Subtitle-layer manager trait — search, download, upload, delete subtitles.
//!
//! Port of `MediaBrowser.Controller.Subtitles.ISubtitleManager`.
//!
//! Port rules applied:
//! - The C# `Video` / `BaseItem` receivers become [`uuid::Uuid`] identity
//!   arguments; a downloaded/uploaded subtitle references the item by id.
//! - Overloaded `SearchSubtitles` (a `Video` form and a request form) collapse
//!   to one method taking a [`SubtitleSearchRequest`]; overloaded
//!   `DownloadSubtitles` collapse to one `download_subtitles`.
//! - The `.NET` `SubtitleDownloadFailure` event becomes
//!   [`SubtitleManager::report_download_failure`], which
//!   [`SubtitleManager::download_subtitles`] raises for its own failures.
//! - Remote subtitle candidates reuse the [`RemoteSubtitleInfo`] wire DTO;
//!   provider descriptors reuse [`SubtitleProviderInfo`]. The raw subtitle
//!   payload returned by `GetRemoteSubtitles` surfaces as a [`SubtitleResponse`]
//!   value type defined here (the C# `SubtitleResponse` lives under
//!   `MediaBrowser.Model.Providers` but is a service-layer stream envelope).
//! - `Task<T>` → `async fn -> Result<T, ServiceError>`; `CancellationToken` is
//!   dropped for v1.
//!
//! The trait is object-safe and carries a `_assert_object_safe_*` assertion.

use async_trait::async_trait;
use ferrofin_model::providers::{RemoteSubtitleInfo, SubtitleProviderInfo};
use uuid::Uuid;

use crate::error::ServiceError;

/// The kind of media a subtitle search targets (C# `VideoContentType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitleMediaType {
    /// A movie (or any non-episodic video).
    #[default]
    Movie,
    /// A TV episode (uses `series_name` + season/episode numbers).
    Episode,
}

/// A request to search remote providers for subtitles matching an item.
///
/// Port of Jellyfin's `SubtitleSearchRequest`. The [`SubtitleManager`] enriches
/// it from the resolved item (name/year/imdb/season/episode/media path) before
/// fanning it out to the providers, which need that metadata to query — the thin
/// `(item_id, language)` form the API layer builds is filled in by the manager.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubtitleSearchRequest {
    /// The item the subtitles are being searched for.
    pub item_id: Uuid,
    /// The desired subtitle language (a three-letter ISO code).
    pub language: String,
    /// The ISO 639-1 code of the culture `language` names, which the
    /// [`SubtitleManager`] fills in (C# `TwoLetterISOLanguageName`): empty for
    /// a culture with no such code (`und`), `None` when no culture matches.
    pub two_letter_iso_language_name: Option<String>,
    /// When set, require a perfect match; when `None`, accept any match.
    pub is_perfect_match: Option<bool>,
    /// Whether the request was triggered automatically (vs. user-initiated).
    pub is_automated: bool,
    /// Whether to search every eligible provider. `None` uses Jellyfin's
    /// default (`true`); automatic downloads explicitly request `Some(false)`.
    /// This is independent of whether the request is automated.
    pub search_all_providers: Option<bool>,
    /// The kind of media (movie vs. episode).
    pub content_type: SubtitleMediaType,
    /// The item's display name / title.
    pub name: Option<String>,
    /// The series name, for episodes.
    pub series_name: Option<String>,
    /// The production year.
    pub production_year: Option<i32>,
    /// The season number, for episodes.
    pub parent_index_number: Option<i32>,
    /// The episode number, for episodes.
    pub index_number: Option<i32>,
    /// The last episode number when a video contains an episode range.
    pub index_number_end: Option<i32>,
    /// All external provider IDs recorded for the item, retaining their keys.
    pub provider_ids: std::collections::HashMap<String, String>,
    /// The item's runtime, in ticks (helps rank matches).
    pub runtime_ticks: Option<i64>,
    /// The on-disk media path (enables hash-based matching).
    pub media_path: Option<String>,
    /// The IMDb id (e.g. `tt1234567`), when known.
    pub imdb_id: Option<String>,
    /// Providers disabled for this search, compared case-insensitively.
    pub disabled_subtitle_fetchers: Vec<String>,
    /// Preferred provider order for this search, using exact display names.
    pub subtitle_fetcher_order: Vec<String>,
}

/// What a provider's login check reports on success: the plugin "validate
/// login" action's answer (OpenSubtitles' `ValidateLoginInfo` returns
/// `{ Downloads }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderLogin {
    /// The account's allowed downloads per day, `0` when the provider does not
    /// say (upstream's `AllowedDownloads ?? 0`).
    pub allowed_downloads: i32,
}

/// The subtitle formats a provider may hand over, which are the extensions they
/// are saved with: `NamingOptions.SubtitleFileExtensions` at the pinned upstream
/// revision.
pub const SUBTITLE_FORMATS: &[&str] = &[
    "ass", "mks", "sami", "smi", "srt", "ssa", "sub", "sup", "vtt",
];

/// The raw content of a downloaded subtitle.
///
/// Port of `SubtitleResponse` — the C# stream-plus-metadata envelope returned by
/// `GetRemoteSubtitles`. The C# `Stream` becomes owned bytes so the value stays
/// `Send`-safe across the trait boundary.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubtitleResponse {
    /// The subtitle language (a three-letter ISO code).
    pub language: String,
    /// The subtitle format (e.g. `srt`, `ass`).
    pub format: String,
    /// Whether the subtitle is forced.
    pub is_forced: bool,
    /// Whether the subtitle is hearing-impaired (SDH).
    pub is_hearing_impaired: bool,
    /// The raw subtitle file bytes.
    pub content: Vec<u8>,
}

/// A provider refused a download because its quota is spent (C#
/// `MediaBrowser.Common.Extensions.RateLimitExceededException`). Providers
/// return it as a [`ServiceError::BackendSource`], so callers can tell it from
/// other failures with [`is_rate_limit_exceeded`].
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RateLimitExceeded(pub String);

/// Whether `error` is a provider's [`RateLimitExceeded`].
#[must_use]
pub fn is_rate_limit_exceeded(error: &ServiceError) -> bool {
    matches!(error, ServiceError::BackendSource(source) if source.is::<RateLimitExceeded>())
}

/// Searches, downloads, uploads and deletes subtitles for library items.
///
/// Port of `ISubtitleManager`.
#[async_trait]
pub trait SubtitleManager: Send + Sync {
    /// Searches remote providers for subtitles matching the request.
    async fn search_subtitles(
        &self,
        request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError>;

    /// Downloads a remote subtitle and saves it beside the item. Like
    /// upstream's `TrySaveSubtitle`, no stream is recorded: the caller refreshes
    /// the item, whose probe records it.
    async fn download_subtitles(
        &self,
        item_id: Uuid,
        subtitle_id: &str,
    ) -> Result<(), ServiceError>;

    /// Uploads a caller-supplied subtitle for the item, saved as
    /// [`download_subtitles`](Self::download_subtitles) saves one.
    async fn upload_subtitle(
        &self,
        item_id: Uuid,
        response: &SubtitleResponse,
    ) -> Result<(), ServiceError>;

    /// Fetches the raw content of a remote subtitle by id.
    async fn get_remote_subtitles(&self, id: &str) -> Result<SubtitleResponse, ServiceError>;

    /// Raises C# `SubtitleDownloadFailure` for a failed download of the remote
    /// subtitle `subtitle_id` to the item: the activity entry
    /// `SubtitleDownloadFailureLogger` writes for it.
    /// [`download_subtitles`](Self::download_subtitles) raises it itself; a
    /// caller that fetches with [`get_remote_subtitles`](Self::get_remote_subtitles)
    /// and saves with [`upload_subtitle`](Self::upload_subtitle) raises it for
    /// either step's failure. A [`RateLimitExceeded`] or an id naming no
    /// provider raises nothing. The default raises nothing: a manager with no
    /// activity log has no consumer for it.
    async fn report_download_failure(
        &self,
        item_id: Uuid,
        subtitle_id: &str,
        error: &ServiceError,
    ) {
        let _ = (item_id, subtitle_id, error);
    }

    /// Deletes the file of the item's external subtitle stream at `index`
    /// (`SubtitleManager.DeleteSubtitles`). The stream itself is left to the
    /// item refresh the caller runs next, and then to
    /// [`drop_missing_subtitle_rows`](Self::drop_missing_subtitle_rows).
    ///
    /// # Errors
    ///
    /// - [`ServiceError::InvalidInput`] when no subtitle stream has that index
    ///   or it has no file (an embedded stream): upstream's `ArgumentException`.
    /// - [`ServiceError::NotFound`] when the file's folder is missing, a folder
    ///   in its path is a file, or the path is relative (a URL): the
    ///   `DirectoryNotFoundException` of `File.Delete`, before any refresh. A
    ///   file already gone from a folder that exists is no error.
    /// - [`ServiceError::Backend`] for any other failure to delete the file.
    async fn delete_subtitles(&self, item_id: Uuid, index: i32) -> Result<(), ServiceError>;

    /// Drops the item's external subtitle stream rows whose absolute path
    /// surely no longer exists, the other rows keeping their indexes; a
    /// relative or URL row, or one whose path cannot be checked, stays. The
    /// subtitle delete runs it after the item's refresh: a refresh that probes
    /// the file has already rewritten the rows from the files on disk, as
    /// upstream's does, but one that cannot (no ffprobe, a failed probe)
    /// leaves them, and the deleted subtitle would stay listed. When it drops
    /// one, it stores the item's `HasSubtitles` from the rows left
    /// ([`MediaStreamRepository::sync_has_subtitles`]).
    ///
    /// [`MediaStreamRepository::sync_has_subtitles`]: crate::persistence::MediaStreamRepository::sync_has_subtitles
    ///
    /// # Errors
    ///
    /// Propagates a storage failure reading or saving the rows, or writing
    /// the flag.
    async fn drop_missing_subtitle_rows(&self, item_id: Uuid) -> Result<(), ServiceError>;

    /// Lists the subtitle providers that support the item.
    async fn get_supported_providers(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<SubtitleProviderInfo>, ServiceError>;

    /// Validates a candidate configuration for the named provider — the plugin
    /// "validate login" action (e.g. OpenSubtitles' `ValidateLoginInfo`). Routes
    /// `config_json` (opaque provider config bytes) to the provider's
    /// [`SubtitleProvider::validate_login`]. The default rejects, so a manager
    /// with no matching provider surfaces an error.
    async fn validate_provider_login(
        &self,
        provider_name: &str,
        config_json: &[u8],
    ) -> Result<ProviderLogin, ServiceError> {
        let _ = (provider_name, config_json);
        Err(ServiceError::invalid_input(
            "login validation is not supported",
        ))
    }

    /// The names of the providers that take part, or `None` when the manager
    /// does not filter: the subtitle fetchers `GET /Libraries/AvailableOptions`
    /// lists. A provider a disabled plugin supplies is left out, as upstream
    /// never loads a disabled plugin. The default filters nothing.
    async fn enabled_provider_names(&self) -> Option<Vec<String>> {
        None
    }
}

fn _assert_object_safe_subtitle_manager(_: &dyn SubtitleManager) {}

/// A single subtitle provider — the `ISubtitleProvider` strategy (OpenSubtitles,
/// et al.).
///
/// The [`SubtitleManager`] owns a registry of these: it fans
/// [`search_subtitles`](SubtitleManager::search_subtitles) out across every
/// provider, and routes [`download_subtitles`](SubtitleManager::download_subtitles)
/// / [`get_remote_subtitles`](SubtitleManager::get_remote_subtitles) back to the
/// owning provider. Following Jellyfin, a [`RemoteSubtitleInfo::id`] is namespaced
/// as `"{provider_name}_{provider_local_id}"`, so the manager selects the provider
/// by the id's prefix and hands it the remainder via [`get_subtitles`](SubtitleProvider::get_subtitles).
///
/// [`RemoteSubtitleInfo::id`]: ferrofin_model::providers::RemoteSubtitleInfo
#[async_trait]
pub trait SubtitleProvider: Send + Sync {
    /// The provider's stable display name; also the id namespace prefix.
    fn name(&self) -> &str;

    /// The media kinds this provider supports. Existing providers serve both
    /// movies and episodes; providers with narrower support override this.
    fn supported_media_types(&self) -> &'static [SubtitleMediaType] {
        &[SubtitleMediaType::Movie, SubtitleMediaType::Episode]
    }

    /// The provider's intrinsic registration order (`IHasOrder.Order`). Saved
    /// library order takes precedence; equal ranks retain this stable order.
    fn order(&self) -> i32 {
        0
    }

    /// Searches this provider for subtitles matching `request`. Each returned
    /// [`RemoteSubtitleInfo::id`](ferrofin_model::providers::RemoteSubtitleInfo) must
    /// be namespaced with `name()`.
    async fn search(
        &self,
        request: &SubtitleSearchRequest,
    ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError>;

    /// Fetches the raw subtitle content for `provider_local_id` (the id with the
    /// `"{name}_"` prefix already stripped by the manager).
    async fn get_subtitles(
        &self,
        provider_local_id: &str,
    ) -> Result<SubtitleResponse, ServiceError>;

    /// Whether the provider takes part at all. One a disabled plugin supplies
    /// answers `false`, so it is gone from searches, downloads and the lists
    /// of providers, as upstream's `PluginManager.LoadAssemblies` never loads a
    /// disabled plugin's `ISubtitleProvider`. The default is `true`.
    async fn is_enabled(&self) -> bool {
        true
    }

    /// Validates a candidate configuration (e.g. account login) — backs the
    /// plugin "validate login" action. Providers that need no auth accept any
    /// config (the default). `config_json` is the provider's opaque config bytes.
    /// A rejected login is [`ServiceError::Unauthorized`] carrying the
    /// provider's own explanation.
    async fn validate_login(&self, config_json: &[u8]) -> Result<ProviderLogin, ServiceError> {
        let _ = config_json;
        Ok(ProviderLogin::default())
    }
}

fn _assert_object_safe_subtitle_provider(_: &dyn SubtitleProvider) {}

#[cfg(test)]
mod tests {
    use super::{
        RateLimitExceeded, ServiceError, SubtitleResponse, SubtitleSearchRequest,
        is_rate_limit_exceeded,
    };

    #[test]
    fn only_a_rate_limit_source_is_a_rate_limit() {
        assert!(is_rate_limit_exceeded(&ServiceError::backend_source(
            RateLimitExceeded("spent".to_owned())
        )));
        assert!(!is_rate_limit_exceeded(&ServiceError::backend_source(
            std::io::Error::other("spent")
        )));
        assert!(!is_rate_limit_exceeded(&ServiceError::backend("spent")));
    }

    #[test]
    fn search_request_default_is_empty() {
        let r = SubtitleSearchRequest::default();
        assert_eq!(r.language, "");
        assert!(r.is_perfect_match.is_none());
        assert!(!r.is_automated);
        assert!(r.search_all_providers.is_none());
    }

    #[test]
    fn response_default_is_empty() {
        let r = SubtitleResponse::default();
        assert!(r.content.is_empty(), "{:?}", r.content);
        assert!(!r.is_forced);
        assert!(!r.is_hearing_impaired);
    }
}
