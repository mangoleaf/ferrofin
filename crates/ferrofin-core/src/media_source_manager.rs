//! [`FerrofinMediaSourceManager`] — the concrete [`MediaSourceManager`].
//!
//! Port of `Emby.Server.Implementations.Library.MediaSourceManager` (the
//! API-facing subset). Responsibilities that carry over to this seam:
//! - **streams/attachments as DTOs:** read the persisted
//!   [`MediaStreamInfoEntity`]
//!   / attachment rows through the injected persistence repositories and map them
//!   to the wire [`MediaStream`]/[`MediaAttachment`] DTOs;
//! - **static + playback media sources:** assemble a [`MediaSourceInfo`] for a
//!   playable item from its stored path/container/runtime plus its streams;
//! - **live streams:** hold the open-live-stream table in memory, opening via the
//!   injected [`MediaEncoder`] probe.
//!
//! The injected sibling (`Arc<dyn MediaEncoder>`, for probing) is taken by
//! dependency injection, never constructed here — it lands at the Wave 8
//! composition root.

use ferrofin_model::configuration::{PathSubstitution, path_after_network_substitution};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use ferrofin_db::entities::base_items::{
    AttachmentStreamInfoEntity, BaseItemEntity, MediaStreamInfoEntity,
};
use ferrofin_model::dto::{MediaSourceInfo, MediaSourceType};
use ferrofin_model::entities::MediaStreamType;
use ferrofin_model::entities_media::{MediaAttachment, MediaStream};
use ferrofin_model::media_info::{LiveStreamRequest, MediaProtocol, TransportStreamTimestamp};
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::held_live_stream::HeldLiveStream;
use ferrofin_traits::library::{LibraryManager, MediaSourceManager, ScanTarget};
use ferrofin_traits::media_encoding::MediaEncoder;
use ferrofin_traits::persistence::{
    ItemRepository, MediaAttachmentQuery, MediaAttachmentRepository, MediaStreamQuery,
    MediaStreamRepository,
};
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use ferrofin_util::directory_path::DirectoryPath;

use crate::db_error::media_stream_type_from_disc;
use crate::scheduled_tasks::maintenance::CACHE_FILE_MAX_AGE;

/// The concrete media-source manager.
///
/// Holds injected persistence repositories plus the sibling `MediaEncoder`
/// (by `Arc<dyn _>`), and the in-memory open-live-stream table keyed by the
/// live-stream id.
#[derive(Clone)]
pub struct FerrofinMediaSourceManager {
    items: Arc<dyn ItemRepository>,
    streams: Arc<dyn MediaStreamRepository>,
    attachments: Arc<dyn MediaAttachmentRepository>,
    encoder: Arc<dyn MediaEncoder>,
    /// Live TV manager, when configured — lets playback resolve a Live TV channel
    /// id (which is not a `BaseItems` row) to its tuner stream.
    live_tv: Option<Arc<dyn ferrofin_traits::stubs::LiveTvManager>>,
    /// User-data manager, when configured — the source of the per-user playback
    /// permissions `GetStaticMediaSources`/`GetPlaybackMediaSources` overwrite
    /// `SupportsTranscoding`/`SupportsDirectStream` from. `None` (unit tests)
    /// leaves every source exactly as it was built, which is upstream's
    /// `user is null` path.
    user_data: Option<Arc<dyn ferrofin_traits::library::UserDataManager>>,
    /// The user manager, when configured — resolves the requesting user, whose
    /// access decides which of a video's versions are sources for them
    /// (`GetStaticMediaSources`' per-user filter). `None` (unit tests) lists
    /// every version.
    users: Option<Arc<dyn ferrofin_traits::library::UserManager>>,
    /// The standalone item-visibility evaluator the per-user version filter
    /// runs ([`Self::visible_versions`]). With a resolved user and none
    /// configured the filter fails closed, as the library's lookups do.
    visibility: Option<Arc<crate::item_visibility::ItemVisibility>>,
    /// The server configuration whose `PathSubstitutions` a source's path
    /// goes through when the caller asks for path substitution
    /// (`BaseItem.GetMappedPath`). Without it, paths are served as stored.
    configuration: Option<Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
    /// Localization for the `MediaStream.Localized*` labels re-stamped on
    /// every read (the C# `MediaStreamRepository.Map` does the same — they are
    /// not persisted). `None` (unit tests) leaves them unset.
    localization: Option<Arc<dyn ferrofin_traits::localization::LocalizationManager>>,
    /// Open live streams keyed by [`stream_key`] of their live-stream id
    /// (upstream's `_openStreams` is an `OrdinalIgnoreCase` dictionary, so a
    /// client that echoes the id back in another case still finds its stream).
    /// Guarded by a `std::sync::Mutex` because the guard never spans an
    /// `.await`.
    open_streams: Arc<Mutex<HashMap<String, MediaSourceInfo>>>,
    /// Refreshes an item's file with the remote content probe on
    /// (`GetPlaybackMediaSources`' forced `FullRefresh`), awaiting the result.
    remote_probe: Option<RemoteProbe>,
    /// Where what a live stream's probe found is kept, one file per open
    /// token: `LiveStreamHelper`'s `{cache}/mediainfo/{md5(cacheKey)}.json`.
    ///
    /// Probing costs a 3 s wait plus an ffprobe against a live stream, and
    /// without the cache every channel change, every extra viewer and every
    /// restart pays it again. The daily "Clean Cache Directory" deletes a file
    /// once it is more than [`CACHE_FILE_MAX_AGE`] old; one past that age is
    /// not read either, with that task late or disabled. `None` (unit tests)
    /// keeps nothing.
    probe_cache_dir: Option<DirectoryPath>,
}

impl std::fmt::Debug for FerrofinMediaSourceManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinMediaSourceManager")
            .finish_non_exhaustive()
    }
}

impl FerrofinMediaSourceManager {
    /// Creates a media-source manager over the injected repositories and media
    /// encoder.
    #[must_use]
    pub fn new(
        items: Arc<dyn ItemRepository>,
        streams: Arc<dyn MediaStreamRepository>,
        attachments: Arc<dyn MediaAttachmentRepository>,
        encoder: Arc<dyn MediaEncoder>,
    ) -> Self {
        Self {
            items,
            streams,
            attachments,
            encoder,
            live_tv: None,
            user_data: None,
            users: None,
            visibility: None,
            localization: None,
            configuration: None,
            open_streams: Arc::new(Mutex::new(HashMap::new())),
            probe_cache_dir: None,
            remote_probe: None,
        }
    }

    /// The path of the item a playback must refresh with the remote probe
    /// first (`GetPlaybackMediaSources`): a `.strm`, or a video/audio item whose
    /// first source (never a placeholder) has no stream of its main type.
    /// Works from the item's row when the caller has read it (`known`).
    async fn playback_probe_path(
        &self,
        item_id: Uuid,
        known: Option<&BaseItemEntity>,
        sources: &[MediaSourceInfo],
    ) -> Result<Option<String>, ServiceError> {
        let Some(first) = sources
            .first()
            .filter(|source| source.type_ != MediaSourceType::Placeholder)
        else {
            return Ok(None);
        };
        let read;
        let item = match known {
            Some(item) => item,
            None => match self.items.retrieve_item(item_id).await? {
                Some(row) => {
                    read = row;
                    &read
                }
                None => return Ok(None),
            },
        };
        let Some(path) = item.path.clone().filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        // An active recording's own sources are `Placeholder` upstream.
        if self.is_active_recording(&path).await? {
            return Ok(None);
        }
        let lacks = |wanted: MediaStreamType| {
            first
                .media_streams
                .iter()
                .all(|stream| stream.stream_type != wanted)
        };
        let probe = crate::shortcut::is_strm(&path)
            || (item.media_type.as_deref() == Some("Video") && lacks(MediaStreamType::Video))
            || (item.media_type.as_deref() == Some("Audio") && lacks(MediaStreamType::Audio));
        Ok(probe.then_some(path))
    }

    /// Wires the refresh a playback with a probe allowed forces on a `.strm`
    /// shortcut or an item with no main stream: given the item's path it
    /// refreshes it with `EnableRemoteContentProbe` and a `FullRefresh`, and
    /// returns once the new probe is stored.
    #[must_use]
    pub fn with_remote_probe(mut self, probe: RemoteProbe) -> Self {
        self.remote_probe = Some(probe);
        self
    }

    /// Sets the directory the live-stream probes are kept in
    /// (`{cache}/mediainfo`), so a stream is probed once and not on each open.
    #[must_use]
    pub fn with_probe_cache_dir(mut self, dir: DirectoryPath) -> Self {
        self.probe_cache_dir = Some(dir);
        self
    }

    /// Wires the Live TV manager so playback can resolve channel ids to their
    /// tuner streams. Without it, an unknown id yields no media sources as before.
    #[must_use]
    pub fn with_live_tv(mut self, live_tv: Arc<dyn ferrofin_traits::stubs::LiveTvManager>) -> Self {
        self.live_tv = Some(live_tv);
        self
    }

    /// Wires the user-data manager, so a media source's `SupportsTranscoding`
    /// and `SupportsDirectStream` reflect the requesting user's policy.
    ///
    /// Without it the per-user overwrite in
    /// `MediaSourceManager.GetStaticMediaSources` / `GetPlaybackMediaSources`
    /// (v10.11.8 MediaSourceManager.cs:355-372 and :204-217) cannot run, and
    /// every source is reported as the builder left it — which is what
    /// upstream does when it has no user.
    #[must_use]
    pub fn with_user_data(
        mut self,
        user_data: Arc<dyn ferrofin_traits::library::UserDataManager>,
    ) -> Self {
        self.user_data = Some(user_data);
        self
    }

    /// Wires the user manager, so a user is offered only the versions they may
    /// see (`Self::visible_versions`).
    #[must_use]
    pub fn with_users(mut self, users: Arc<dyn ferrofin_traits::library::UserManager>) -> Self {
        self.users = Some(users);
        self
    }

    /// Installs the standalone item-visibility evaluator the per-user version
    /// filter runs (`Self::visible_versions`).
    #[must_use]
    pub fn with_visibility(
        mut self,
        visibility: Arc<crate::item_visibility::ItemVisibility>,
    ) -> Self {
        self.visibility = Some(visibility);
        self
    }

    /// `GetPlaybackMediaSources(item, user, …)` over the item's and the user's rows when the
    /// caller has read them already (`known`, `user`); a probed item is read again.
    async fn playback_sources(
        &self,
        item_id: Uuid,
        known: Option<&BaseItemEntity>,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
        user_id: Uuid,
        allow_media_probe: bool,
        enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        // A nil id is upstream's null `User`: nothing per-user is read.
        let user_id = Some(user_id).filter(|id| !id.is_nil());
        // Playback sources build on the user's static sources, which already
        // carry the per-user stream defaults (`SetDefaultAudioAndSubtitleStreamIndices`,
        // over `MediaStreamSelector`) and the playback permissions.
        let mut sources = self
            .static_sources(
                item_id,
                known,
                enable_path_substitution,
                user_id,
                user,
                true,
            )
            .await?;
        // `GetPlaybackMediaSources`: a `.strm` shortcut, or an item whose main
        // stream is missing, is refreshed in full with the remote probe on
        // before it is played, and its sources are read again.
        if allow_media_probe
            && let Some(probe) = &self.remote_probe
            && let Some(path) = self.playback_probe_path(item_id, known, &sources).await?
        {
            probe(path).await?;
            sources = self
                .static_sources(item_id, None, enable_path_substitution, user_id, None, true)
                .await?;
        }
        resolve_symlink_paths(&mut sources, enable_path_substitution).await;
        // `preferredId`: the first static source's id when it is a `Guid` —
        // the queried version's own file — else the item's id
        // (`MediaSourceManager.cs:232-234`).
        let preferred = sources
            .first()
            .and_then(|s| s.id.as_deref())
            .and_then(|id| Uuid::parse_str(id).ok())
            .unwrap_or(item_id);
        sort_media_sources(&mut sources, preferred);
        Ok(sources)
    }

    /// `GetStaticMediaSources(item, enablePathSubstitution, user)`: the trait's
    /// [`get_static_media_sources`](MediaSourceManager::get_static_media_sources), over the
    /// item's row and the user's row when the caller has read them already (`known`, `user`).
    /// `read_timestamps` (the playback sources only: the session and DTO paths
    /// take the stored value alone) reads, from its file, the `Timestamp` of
    /// each local TS/M2TS source whose row holds no `Timestamp` key, one no
    /// completed probe has answered; PlaybackInfo reports it.
    /// shortcut: the stream, subtitle and attachment routes read the playback
    /// sources too, so they pay for one header read per such file and ignore
    /// the value; pass the flag through if that read ever shows on slow storage.
    #[allow(clippy::too_many_lines)] // the Live TV branches, then `GetStaticMediaSources`' steps
    async fn static_sources(
        &self,
        item_id: Uuid,
        known: Option<&BaseItemEntity>,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
        read_timestamps: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let read;
        let stored = if known.is_some() {
            known
        } else {
            read = self.items.retrieve_item(item_id).await?;
            read.as_ref()
        };
        // The Live TV branch is chosen by what the id IS, not by whether a row
        // was found. A channel is a real `BaseItems` row (the guide refresh
        // mirrors the lineup, exactly as `GuideManager.GetChannel` stores each
        // channel item), yet its playable sources still come from the tuner:
        // upstream reaches them through `LiveTvMediaSourceProvider`, which
        // `MediaSourceManager.GetPlaybackMediaSources` selects on the item's
        // type. Keying on "the row was missing" instead would have made every
        // channel report an unplayable static source the moment the rows
        // started existing.
        let is_channel = stored
            .as_ref()
            .and_then(|row| crate::item_type_lookup::kind_from_type_name(&row.type_))
            .is_some_and(|kind| {
                matches!(
                    kind,
                    ferrofin_model::data::BaseItemKind::LiveTvChannel
                        | ferrofin_model::data::BaseItemKind::TvChannel
                )
            });
        if stored.is_none() || is_channel {
            let mut sources = self.channel_media_source(item_id).await?;
            if sources.is_empty() {
                return Ok(sources);
            }
            // `GetPlaybackMediaSources`' per-user overwrite over the DYNAMIC
            // sources (v10.11.8 MediaSourceManager.cs:204-217), applied AFTER
            // the `SupportsDirectStream(Path, Protocol)` validation the
            // channel path already ran — that order is upstream's, and it is
            // why an HDHomeRun channel (Protocol Udp, so the validation says
            // false) is still reported direct-streamable to a user who has
            // `EnablePlaybackRemuxing`.
            self.apply_playback_permissions(&mut sources, item_id, None, user_id)
                .await?;
            if enable_path_substitution {
                self.substitute_paths(&mut sources).await?;
            }
            return Ok(sources);
        }
        let Some(item) = stored else {
            return Ok(Vec::new());
        };
        if let Some(sources) = self
            .active_recording_sources(item, item_id, enable_path_substitution, user_id)
            .await?
        {
            return Ok(sources);
        }
        // `hasMediaSources.GetMediaSources(...)` on the item itself
        // (`BaseItem.GetMediaSources`, `BaseItem.cs:1156-1189`): every version
        // in its group, each once, its own source first — so playing an
        // alternate (or a part) by its own id defaults to that file, and a
        // version's sources list the whole group.
        let item_id = Uuid::parse_str(&item.id).unwrap_or(item_id);
        // `item is not IHasMediaSources`: a container or a by-name item a
        // client asked to play has no sources, and upstream refuses it with an
        // `ArgumentException`, a 400 (`MediaSourceManager.cs:387-393`).
        if !crate::item_type_lookup::kind_from_type_name(&item.type_)
            .is_some_and(crate::kinds::implements_has_media_sources)
        {
            let type_name = item.type_.rsplit('.').next().unwrap_or_default();
            return Err(ServiceError::invalid_input(format!(
                "{type_name} {item_id} has no media sources and cannot be played."
            )));
        }
        let versions = crate::video_versions::VersionRows::load(
            &crate::video_versions::RepositoryVersionReader(self.items.as_ref()),
            &[item],
        )
        .await?;
        let group = versions.items_for_media_sources(item);
        let mut built = self.version_sources(&group).await?;
        let mut sources = versions.media_sources(item, |row| {
            Uuid::parse_str(&row.id)
                .ok()
                .and_then(|id| built.remove(&id))
                .unwrap_or_else(|| Self::static_source(row, Vec::new(), Vec::new()))
        });
        // `GetStaticMediaSources(item, …, user)`: a version the user may not
        // open is no source for them (`MediaSourceManager.cs:397-403`); the
        // queried item itself always is.
        if sources.len() > 1 {
            let others: Vec<Uuid> = group
                .iter()
                .filter_map(|(row, _)| Uuid::parse_str(&row.id).ok())
                .filter(|id| *id != item_id)
                .collect();
            if let Some(visible) = self.visible_versions(others, user_id, user).await? {
                sources.retain(|s| {
                    s.id.as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok())
                        .is_none_or(|id| id == item_id || visible.contains(&id))
                });
            }
        }
        // `SetDefaultAudioAndSubtitleStreamIndices` (MediaSourceManager.cs:407):
        // when a user was supplied, each source gets per-user audio/subtitle
        // defaults based on their preferences and remembered selections.
        if let Some(uid) = user_id {
            self.set_default_audio_and_subtitle_stream_indices(item, &mut sources, uid, user)
                .await?;
        }
        // `GetStaticMediaSources(item, enablePathSubstitution, user)`'s tail
        // (v10.11.8 MediaSourceManager.cs:355-372): when a user was supplied,
        // the policy decides `SupportsTranscoding` and (for video)
        // `SupportsDirectStream`. `user` is null on the anonymous paths
        // (`GET /Videos/{id}/stream`), and there the sources stay as built.
        self.apply_playback_permissions(&mut sources, item_id, item.media_type.as_deref(), user_id)
            .await?;
        // `SetAlternateVersionResumeStates` (`MediaSourceManager.cs:420`), for
        // a user, when there are versions: one batched user-data read.
        if let (Some(user_id), Some(user_data)) = (user_id, self.user_data.as_ref())
            && sources.len() > 1
            && item.primary_version_id.is_none()
        {
            let ids: Vec<Uuid> = sources
                .iter()
                .filter_map(|s| s.id.as_deref().and_then(|id| Uuid::parse_str(id).ok()))
                .collect();
            let data = user_data.get_user_data_batch(&ids, user_id).await?;
            crate::video_versions::put_resumed_version_first(item, &mut sources, |id| {
                data.get(&id)
            });
        }
        // Before path substitution rewrites the paths it reads.
        if read_timestamps {
            read_source_timestamps(item_id, &group, &mut sources).await;
        }
        if enable_path_substitution {
            self.substitute_paths(&mut sources).await?;
        }
        Ok(sources)
    }

    /// Each of `group`'s rows' static source by id, the whole group's streams
    /// and attachments read in one statement each.
    async fn version_sources(
        &self,
        group: &[(&BaseItemEntity, MediaSourceType)],
    ) -> Result<HashMap<Uuid, MediaSourceInfo>, ServiceError> {
        let ids: Vec<Uuid> = group
            .iter()
            .filter_map(|(row, _)| Uuid::parse_str(&row.id).ok())
            .collect();
        let mut streams = self.get_media_streams_batch(&ids).await?;
        let mut attachments = self.get_media_attachments_batch(&ids).await?;
        let mut built = HashMap::with_capacity(group.len());
        for (row, _) in group {
            let Ok(row_id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            let row_streams = streams.remove(&row_id).unwrap_or_default();
            let row_attachments = attachments.remove(&row_id).unwrap_or_default();
            built.insert(
                row_id,
                Self::static_source(row, row_streams, row_attachments),
            );
        }
        Ok(built)
    }

    /// The versions among `ids` the user may open — `GetStaticMediaSources`'
    /// per-user filter (`MediaSourceManager.cs:397-403`: `GetItemById(id,
    /// user) is not null`, i.e. `IsVisibleStandalone`), as one batched
    /// visibility pass. `None` when there is no user (or no user manager),
    /// which keeps every version.
    async fn visible_versions(
        &self,
        ids: Vec<Uuid>,
        user_id: Option<Uuid>,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<Option<std::collections::HashSet<Uuid>>, ServiceError> {
        let (Some(user_id), Some(users)) = (user_id, self.users.as_ref()) else {
            return Ok(None);
        };
        let read;
        let user = match user {
            Some(user) => user,
            None => match users.get_user_by_id(user_id).await? {
                Some(row) => {
                    read = row;
                    &read
                }
                None => return Ok(None),
            },
        };
        let visibility = self
            .visibility
            .as_ref()
            .ok_or_else(|| ServiceError::backend("item visibility is not configured"))?;
        let rows = self.items.retrieve_items(&ids).await?;
        let visible = visibility.visible(&rows, user, true).await?;
        Ok(Some(
            rows.iter()
                .zip(visible)
                .filter(|(_, visible)| *visible)
                .filter_map(|(row, _)| Uuid::parse_str(&row.id).ok())
                .collect(),
        ))
    }

    /// Sets the server configuration whose `PathSubstitutions` map a source's
    /// path when path substitution is asked for.
    #[must_use]
    pub fn with_configuration(
        mut self,
        configuration: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.configuration = Some(configuration);
        self
    }

    /// `BaseItem.GetMappedPath` over each source, the `enablePathSubstitution`
    /// arm of `GetVersionInfo`. Without a configuration installed, nothing is
    /// mapped.
    async fn substitute_paths(&self, sources: &mut [MediaSourceInfo]) -> Result<(), ServiceError> {
        let Some(configuration) = &self.configuration else {
            return Ok(());
        };
        let configuration = configuration.configuration().await?;
        for source in sources {
            map_source_path(source, &configuration.path_substitutions);
        }
        Ok(())
    }

    /// Sets the localization the read-back `Localized*` stream labels come from.
    #[must_use]
    pub fn with_localization(
        mut self,
        localization: Arc<dyn ferrofin_traits::localization::LocalizationManager>,
    ) -> Self {
        self.localization = Some(localization);
        self
    }

    /// Maps a persisted stream row to its DTO and stamps the localized labels.
    fn row_to_dto(&self, row: MediaStreamInfoEntity) -> MediaStream {
        let mut stream = stream_to_dto(row);
        if let Some(localization) = &self.localization {
            localize_stream(&mut stream, localization.as_ref());
        }
        stream
    }

    /// The media sources for a Live TV channel id, or empty when Live TV is
    /// unconfigured or the id is not a known channel.
    ///
    /// Port of `MediaSourceManager.GetDynamicMediaSources` over the Live TV
    /// provider: the tuner source is handed back **unopened** (the tuner is not
    /// touched, and nothing is probed) carrying `RequiresOpening` and the
    /// provider-prefixed `OpenToken` a client redeems at
    /// `POST /LiveStreams/Open`.
    async fn channel_media_source(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let Some(live_tv) = &self.live_tv else {
            return Ok(Vec::new());
        };
        let mut sources = live_tv.get_channel_media_sources(item_id).await?;
        for source in &mut sources {
            source.infer_total_bitrate(false);
            // Every dynamic source is checked before it reaches PlaybackInfo
            // (C# `GetDynamicMediaSources` → the `SupportsDirectStream` gate),
            // so an `.m3u8` channel is never advertised as direct-streamable.
            if source.supports_direct_stream {
                source.supports_direct_stream =
                    supports_direct_stream(source.path.as_deref(), source.protocol);
            }
            set_live_tv_key_properties(source);
            // Unopened, so never probed: the tuner's own streams still carry
            // the C# serialization-time getters (`DisplayTitle`, `VideoRange`).
            derive_stream_getters(&mut source.media_streams);
        }
        Ok(sources)
    }

    /// Resolves the inherited original language for an item.
    ///
    /// Port of `BaseItem.GetInheritedOriginalLanguage`: episodes and seasons
    /// inherit from their series when their own `original_language` is `None`.
    async fn inherited_original_language(
        &self,
        item: &BaseItemEntity,
    ) -> Result<Option<String>, ServiceError> {
        if item.original_language.is_some() {
            return Ok(item.original_language.clone());
        }
        let kind = item
            .type_
            .as_str()
            .strip_prefix("Jellyfin.Data.Entities.")
            .or_else(|| {
                item.type_
                    .as_str()
                    .strip_prefix("MediaBrowser.Controller.Entities.TV.")
            })
            .unwrap_or(item.type_.as_str());
        let is_episode_or_season =
            kind.eq_ignore_ascii_case("Episode") || kind.eq_ignore_ascii_case("Season");
        if !is_episode_or_season {
            return Ok(None);
        }
        if let Some(series_id) = item
            .series_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            && let Some(series) = self.items.retrieve_item(series_id).await?
        {
            return Ok(series.original_language);
        }
        Ok(None)
    }

    /// Port of `MediaSourceManager.SetDefaultAudioAndSubtitleStreamIndices`,
    /// over each of the item's `sources`.
    ///
    /// Upstream calls it once per source with the same item and user, so what
    /// the selection needs — the user, their remembered stream indices and the
    /// item's inherited original language — is read once here and handed to
    /// [`StreamDefaults::apply`] for every source. Only a video reads anything:
    /// an audio item's default is its first audio stream whoever asks.
    async fn set_default_audio_and_subtitle_stream_indices(
        &self,
        item: &BaseItemEntity,
        sources: &mut [MediaSourceInfo],
        user_id: Uuid,
        known_user: Option<&ferrofin_db::entities::users::UserEntity>,
    ) -> Result<(), ServiceError> {
        let media_type = item.media_type.as_deref().unwrap_or("Video");

        if media_type == "Video" {
            let Some(users) = &self.users else {
                return Ok(());
            };
            let read;
            let user = match known_user {
                Some(user) => user,
                None => match users.get_user_by_id(user_id).await? {
                    Some(user) => {
                        read = user;
                        &read
                    }
                    None => return Ok(()),
                },
            };
            let remembered = if let Some(user_data) = &self.user_data {
                let item_id = Uuid::parse_str(&item.id).unwrap_or_else(|_| Uuid::nil());
                user_data.get_stream_default_data(item_id, user_id).await?
            } else {
                (None, None)
            };

            let original_language = self.inherited_original_language(item).await?;
            for source in sources {
                StreamDefaults::apply(
                    Some(media_type),
                    source,
                    user,
                    remembered,
                    original_language.as_deref(),
                );
            }
        } else if media_type == "Audio" {
            for source in sources {
                StreamDefaults::set_first_audio_default(source);
            }
        }
        Ok(())
    }

    /// Overwrites `SupportsTranscoding`/`SupportsDirectStream` on `sources`
    /// from the requesting user's policy.
    ///
    /// Port of the `if (user is not null)` block upstream runs twice — over the
    /// STATIC sources in `GetStaticMediaSources` (v10.11.8
    /// Emby.Server.Implementations/Library/MediaSourceManager.cs:355-372) and
    /// over the DYNAMIC ones in `GetPlaybackMediaSources` (:204-217). Both
    /// branch on `item.MediaType`: audio sets `SupportsTranscoding` from
    /// `EnableAudioPlaybackTranscoding`, video sets it from
    /// `EnableVideoPlaybackTranscoding` and `SupportsDirectStream` from
    /// `EnablePlaybackRemuxing`, and anything else is untouched.
    ///
    /// `media_type` is the item's, when the caller has an item row. `None`
    /// means "a Live TV id", and the Live TV manager is asked for it — a
    /// channel and a recording are not `BaseItems` rows here, so there is no
    /// entity to read it off.
    ///
    /// No user, no user-data manager, or no policy for that user all leave every
    /// source exactly as built: upstream's null-user path, not a default of
    /// "everything permitted" (which would over-promise) nor "nothing
    /// permitted" (which would break playback for an id we simply failed to
    /// resolve).
    async fn apply_playback_permissions(
        &self,
        sources: &mut [MediaSourceInfo],
        item_id: Uuid,
        media_type: Option<&str>,
        user_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        let (Some(user_id), Some(user_data)) = (user_id, self.user_data.as_ref()) else {
            return Ok(());
        };
        let Some(permissions) = user_data.get_playback_permissions(user_id).await? else {
            return Ok(());
        };
        let resolved;
        let media_type = match (media_type, self.live_tv.as_ref()) {
            (Some(t), _) => Some(t),
            (None, Some(live_tv)) => {
                resolved = live_tv.live_tv_media_type(item_id).await?;
                resolved.as_deref()
            }
            (None, None) => None,
        };
        for source in sources.iter_mut() {
            permissions.apply(media_type, source);
        }
        Ok(())
    }

    /// The sources of `item` while a live capture writes its file, `None`
    /// otherwise. `Video.SourceType` is `LiveTV` then, so
    /// `LiveTvMediaSourceProvider` serves it: the growing file, read through the
    /// capture's stream, in place of the item's own sources (upstream makes
    /// those `Placeholder`, which `SortMediaSources` drops), with
    /// `GetPlaybackMediaSources`' per-user overwrite of a dynamic source.
    async fn active_recording_sources(
        &self,
        item: &BaseItemEntity,
        item_id: Uuid,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Option<Vec<MediaSourceInfo>>, ServiceError> {
        let Some(path) = item.path.as_deref() else {
            return Ok(None);
        };
        if !self.is_active_recording(path).await? {
            return Ok(None);
        }
        let mut sources = self.recording_media_source(path).await?;
        for source in &mut sources {
            // Validate that this is actually possible.
            if source.supports_direct_stream {
                source.supports_direct_stream =
                    supports_direct_stream(source.path.as_deref(), source.protocol);
            }
        }
        self.apply_playback_permissions(&mut sources, item_id, item.media_type.as_deref(), user_id)
            .await?;
        if enable_path_substitution {
            self.substitute_paths(&mut sources).await?;
        }
        Ok(Some(sources))
    }

    /// `Video.IsActiveRecording`: whether a live capture is writing `path`.
    async fn is_active_recording(&self, path: &str) -> Result<bool, ServiceError> {
        match &self.live_tv {
            Some(live_tv) => live_tv.is_active_recording(path).await,
            None => Ok(false),
        }
    }

    /// The media source of the capture writing `path`, or empty when none is.
    ///
    /// Port of `LiveTvMediaSourceProvider.GetMediaSources`' active-recording
    /// branch → `MediaSourceManager.GetRecordingStreamMediaSources`: the Live
    /// TV manager knows the capture (and so the `EncoderPath` to hand out),
    /// and the probe happens here, where the encoder is.
    async fn recording_media_source(
        &self,
        path: &str,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let Some(live_tv) = &self.live_tv else {
            return Ok(Vec::new());
        };
        let mut sources = live_tv.get_recording_media_sources(path).await?;
        for source in &mut sources {
            // `AddMediaInfoWithProbe(stream, false, false, ct)`: no cache key
            // and no probe delay — the file already has bytes in it.
            if !self.add_media_info_with_probe(source, None, false).await {
                // A failed probe serves the source as built; its streams still
                // carry the C# serialization-time getters.
                derive_stream_getters(&mut source.media_streams);
            }
        }
        Ok(sources)
    }

    /// Probes an opened live stream for its real container/streams, reporting
    /// whether the probe produced anything.
    ///
    /// Port of `LiveStreamHelper.AddMediaInfoWithProbe`: a result kept for
    /// this `cache_key` short-circuits everything; otherwise wait for the tuner
    /// to produce something worth probing (`add_probe_delay`), probe with a
    /// bounded analyze duration, and — when the call has a cache key, which the
    /// Live TV open always does — keep only the first video + audio stream with
    /// unknown indexes. The tail (`IsAVC = null`, the width-derived bitrate,
    /// the forced total-bitrate estimate) is upstream's, verbatim.
    async fn add_media_info_with_probe(
        &self,
        source: &mut MediaSourceInfo,
        cache_key: Option<&str>,
        add_probe_delay: bool,
    ) -> bool {
        let cache_file = cache_key.and_then(|key| {
            let name = ferrofin_common::extensions::get_md5(key).simple();
            Some(self.probe_cache_dir.as_ref()?.join(format!("{name}.json")))
        });
        if let Some(path) = &cache_file
            && let Some(kept) = kept_probe(path).await
        {
            apply_probed_media_info(source, &kept, cache_key.is_some());
            return true;
        }

        if add_probe_delay {
            // ffprobe on a stream with nothing in it yet reports nothing.
            let delay = u64::from(LIVE_STREAM_PROBE_DELAY_MS).max(
                source
                    .analyze_duration_ms
                    .and_then(|ms| u64::try_from(ms).ok())
                    .unwrap_or(0),
            );
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        source.analyze_duration_ms = Some(LIVE_STREAM_ANALYZE_DURATION_MS);
        let request = ferrofin_traits::media_encoding::MediaInfoRequest {
            media_source: source.clone(),
            extract_chapters: false,
            media_is_audio: false,
        };
        let probed = match self.encoder.get_media_info(&request).await {
            Ok(probed) => probed,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "live tv: probing the live stream failed; using the tuner's own info"
                );
                return false;
            }
        };
        if let Some(path) = &cache_file
            && found_streams(&probed)
            && let Err(error) = keep_probe(path, &probed).await
        {
            tracing::warn!(
                %error,
                path = %path.display(),
                "live tv: the stream's probe could not be kept; its next open probes it again"
            );
        }
        apply_probed_media_info(source, &probed, cache_key.is_some());
        true
    }

    /// Reads an item's media streams as DTOs.
    async fn streams_dto(&self, item_id: Uuid) -> Result<Vec<MediaStream>, ServiceError> {
        let rows = self
            .streams
            .get_media_streams(&MediaStreamQuery {
                item_id,
                ..Default::default()
            })
            .await?;
        Ok(rows.into_iter().map(|row| self.row_to_dto(row)).collect())
    }

    /// Builds the static [`MediaSourceInfo`] for a resolved item row and its
    /// streams (C# `GetStaticMediaSources` inner assembly).
    ///
    /// `pub(crate)` so the DTO service can assemble a list item's media source
    /// from the row it already holds plus prefetched streams, skipping the
    /// per-item `retrieve_item` + `streams_dto` round-trips.
    pub(crate) fn static_source(
        item: &BaseItemEntity,
        streams: Vec<MediaStream>,
        attachments: Vec<MediaAttachment>,
    ) -> MediaSourceInfo {
        // A video item's source reports its `VideoType`, `IsoType` and
        // `Video3DFormat` (`BaseItem.GetVersionInfo`, `BaseItem.cs:1231-1237`),
        // read off `Data` — `VideoFile` when it names none, `Video.VideoType`'s
        // default; audio/other sources leave them unset.
        let format = source_video_format(item);

        // User-agnostic audio fallback: the default-flagged audio stream,
        // else the first. `SetDefaultAudioAndSubtitleStreamIndices` overwrites
        // this later with the per-user selection when a user is available.
        let default_audio_stream_index = streams
            .iter()
            .filter(|s| s.stream_type == MediaStreamType::Audio)
            .find(|s| s.is_default)
            .or_else(|| {
                streams
                    .iter()
                    .find(|s| s.stream_type == MediaStreamType::Audio)
            })
            .map(|s| s.index);

        // C# `BaseItem.GetVersionInfo` (behind `Video.GetMediaSources`) reports
        // the source id as `item.Id.ToString("N")` — the dashless form; clients
        // key the trickplay manifest (and echo `MediaSourceId`) with exactly
        // this string.
        let id =
            Uuid::parse_str(&item.id).map_or_else(|_| item.id.clone(), |u| u.simple().to_string());
        let mut source = MediaSourceInfo {
            id: Some(id),
            path: item.path.clone(),
            // A lone source's name (`BaseItem.GetMediaSourceName` with no
            // common prefix); a version group renames its sources
            // (`VersionRows::media_sources`).
            name: Some(match format {
                Some(format) => {
                    crate::video_versions::media_source_name_of(None, item, None, format)
                }
                None => crate::video_versions::media_source_name(None, item, None),
            }),
            container: container_of(item),
            size: item.size,
            run_time_ticks: item.run_time_ticks,
            media_streams: streams,
            media_attachments: attachments,
            protocol: MediaProtocol::File,
            type_: MediaSourceType::Default,
            supports_direct_play: true,
            supports_direct_stream: true,
            supports_transcoding: true,
            video_type: format.map(|f| f.video_type),
            iso_type: format.and_then(|f| f.iso_type),
            video3d_format: format.and_then(|f| f.video3d_format),
            // `info.Timestamp = video.Timestamp` (`BaseItem.cs:1261`).
            timestamp: format
                .and_then(|_| crate::item_data::stored_timestamp(item.data.as_deref())),
            default_audio_stream_index,
            e_tag: Some(source_etag(item)),
            // `BaseItem.GetVersionInfo` seeds the source bitrate from the item's
            // persisted `TotalBitrate` before inferring
            // (v10.11.8 `BaseItem.cs:1218-1219`); `InferTotalBitrate()` is a
            // no-op when it is already set.
            bitrate: item.total_bitrate.and_then(|b| i32::try_from(b).ok()),
            ..Default::default()
        };
        apply_remote_shortcut(&mut source, item);
        // `info.SupportsDirectStream = MediaSourceManager.SupportsDirectStream(
        // info.Path, info.Protocol)` for any source that still has a path.
        if source.supports_direct_stream && source.path.as_deref().is_some_and(|p| !p.is_empty()) {
            source.supports_direct_stream =
                supports_direct_stream(source.path.as_deref(), source.protocol);
        }
        // Sum the internal streams' bit rates into the source total
        // (`MediaSourceInfo.InferTotalBitrate`).
        source.infer_total_bitrate(false);
        source
    }
}

/// `BaseItem.GetVersionInfo`'s shortcut arm: a video `.strm` whose
/// `ShortcutPath` names a remote target is served from that target (remote,
/// over its own protocol, with the container the remote probe found). A target
/// on the local file protocol is never followed — a `.strm` could otherwise
/// name any file the server can read — so the source keeps the `.strm` path.
fn apply_remote_shortcut(source: &mut MediaSourceInfo, item: &BaseItemEntity) {
    let Some(remote) = remote_shortcut(item) else {
        return;
    };
    source.is_remote = true;
    source.path = Some(remote.target);
    source.protocol = remote.protocol;
    if let Some(container) = remote.container {
        source.container = Some(container);
    }
}

/// The `VideoType`, `IsoType` and `Video3DFormat` `item`'s media source
/// reports (`BaseItem.GetVersionInfo`, `BaseItem.cs:1231-1237`): a video's, read
/// off `Data`; `None` for audio and other items.
pub(crate) fn source_video_format(item: &BaseItemEntity) -> Option<crate::item_data::VideoFormat> {
    (item.media_type.as_deref() == Some("Video"))
        .then(|| crate::item_data::video_format(item.data.as_deref()))
}

/// Whether `item`'s media source is remote (`MediaSourceInfo.IsRemote`): a
/// video `.strm` whose `ShortcutPath` names a remote target
/// ([`apply_remote_shortcut`]).
pub(crate) fn is_remote_shortcut(item: &BaseItemEntity) -> bool {
    remote_shortcut(item).is_some()
}

/// The remote target a video `.strm` is served from.
struct RemoteShortcut {
    target: String,
    protocol: MediaProtocol,
    /// The container the remote probe stored, if any.
    container: Option<String>,
}

/// `item`'s [`RemoteShortcut`], when it is a video `.strm` naming a target
/// off the local file protocol. A `Data` blob that never names `IsShortcut`
/// is not parsed.
fn remote_shortcut(item: &BaseItemEntity) -> Option<RemoteShortcut> {
    if item.media_type.as_deref() != Some("Video") {
        return None;
    }
    let text = item
        .data
        .as_deref()
        .filter(|t| t.contains("\"IsShortcut\""))?;
    let data = crate::item_data::parse_data(Some(text));
    if data.get("IsShortcut").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let target = crate::item_data::read_data_string(&data, "ShortcutPath")
        .filter(|target| !target.is_empty())?;
    let protocol = ferrofin_model::media_info::path_protocol(&target);
    if protocol == MediaProtocol::File {
        return None;
    }
    let container =
        crate::item_data::read_data_string(&data, "Container").filter(|c| !c.is_empty());
    Some(RemoteShortcut {
        target,
        protocol,
        container,
    })
}

/// Refreshes the item at a path with the remote content probe enabled.
pub type RemoteProbe = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ServiceError>> + Send>>
        + Send
        + Sync,
>;

/// The [`RemoteProbe`] the server wires: `GetPlaybackMediaSources`'
/// `item.RefreshMetadata(FullRefresh, EnableRemoteContentProbe)` of the one
/// file (`MediaSourceManager.cs:182-194`), as `library`'s item refresh
/// ([`LibraryManager::run_refresh_scan`] over [`ScanTarget::Items`]).
///
/// The item-refresh lane runs inside a running scan between two of its items,
/// never beside it, as every scan writer relies on; and an item refresh removes
/// no item, so a shortcut whose file is gone is left to the next scan, as
/// upstream's single-item refresh leaves it. Like upstream's `RefreshMetadata`,
/// it finds the item's extras again (`RefreshExtras`) and, this being a
/// FullRefresh, refreshes them, removing the ones whose files are gone. The
/// library manager is held weakly: the media source manager never keeps it
/// alive.
#[must_use]
pub fn item_refresh_remote_probe(library: Weak<dyn LibraryManager>) -> RemoteProbe {
    Arc::new(move |path: String| {
        let library = library.clone();
        Box::pin(async move {
            let Some(library) = library.upgrade() else {
                return Err(ServiceError::backend(
                    "the library manager has shut down; nothing can refresh the item",
                ));
            };
            let options = MetadataRefreshOptions {
                metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
                enable_remote_content_probe: true,
                ..MetadataRefreshOptions::default()
            };
            library
                .run_refresh_scan(ScanTarget::Items(vec![path]), &options)
                .await
                .map(|_| ())
        })
    })
}

/// The C# type name whose MD5 prefixes every Live TV `OpenToken` and
/// `LiveStreamId`.
///
/// Port of `MediaSourceManager.SetKeyProperties`'
/// `provider.GetType().FullName.GetMD5()`.
const LIVE_TV_MEDIA_SOURCE_PROVIDER_TYPE: &str = "Jellyfin.LiveTv.LiveTvMediaSourceProvider";

/// The separator between the keys of an open token / live-stream id (C#
/// `MediaSourceManager.LiveStreamIdDelimiter`).
const LIVE_STREAM_ID_DELIMITER: char = '_';

/// How long to let a freshly-opened live stream fill before probing it, in
/// milliseconds (C# `LiveStreamHelper.AddMediaInfoWithProbe`'s `addProbeDelay`
/// floor of 3000 ms). ffprobe on a stream with nothing in it yet reports
/// nothing.
const LIVE_STREAM_PROBE_DELAY_MS: u32 = 3000;

/// The `-analyzeduration` a live-stream probe is given, in milliseconds (C#
/// `mediaSource.AnalyzeDurationMs = 3000`) — a live stream never ends, so the
/// probe must be bounded.
const LIVE_STREAM_ANALYZE_DURATION_MS: i32 = 3000;

/// The MD5 of the Live TV media-source provider's C# type name, in `"N"` form.
fn live_tv_provider_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        ferrofin_common::extensions::get_md5(LIVE_TV_MEDIA_SOURCE_PROVIDER_TYPE)
            .simple()
            .to_string()
    })
}

/// Prefixes a Live TV source's `OpenToken`/`LiveStreamId` with the provider key
/// that routes them back to the Live TV provider.
///
/// Port of `MediaSourceManager.SetKeyProperties`; already-prefixed values are
/// left alone, so it is idempotent.
fn set_live_tv_key_properties(source: &mut MediaSourceInfo) {
    let prefix = format!("{}{LIVE_STREAM_ID_DELIMITER}", live_tv_provider_key());
    for value in [&mut source.open_token, &mut source.live_stream_id] {
        if let Some(current) = value.as_deref()
            && !current.is_empty()
            && !current.starts_with(prefix.as_str())
        {
            *value = Some(format!("{prefix}{current}"));
        }
    }
}

/// Orders (and filters) the sources `GetPlaybackMediaSources` hands back.
///
/// Port of `MediaSourceManager.SortMediaSources` (v10.11.8
/// Emby.Server.Implementations/Library/MediaSourceManager.cs:479-497), which is
/// the very last thing `GetPlaybackMediaSources` does (`return
/// SortMediaSources(list).ToArray()`, :223) and the ONLY place it is applied —
/// `GetStaticMediaSources` returns the builders' order untouched, and so does
/// Ferrofin.
///
/// The source of the queried item first (`OrderByDescending(id ==
/// preferredId)`, `MediaSourceManager.cs:617-642`, so resuming a 1080p
/// alternate is not handed the wider 4K primary), then
/// `ThenBy(VideoType == VideoFile ? 0 : 1)`, then `ThenBy(Video3DFormat is
/// null ? 0 : 1)`, then `ThenByDescending(VideoStream?.Width ?? 0)`, dropping
/// `MediaSourceType.Placeholder`. LINQ's `OrderBy` is a STABLE sort and so is
/// [`slice::sort_by_key`], which is load-bearing here: an HDHomeRun EXTEND
/// offers `heavy` and `native` at the same 1920 width, and only stability keeps
/// them in the order `GetChannelStreamMediaSources` appended them.
///
/// Skipping this left an HDHomeRun channel's seven profiles in append order
/// (heavy, internet540/480/360/240, mobile, native) where Jellyfin answers them
/// widest-first (heavy, native, mobile, internet540/480/360/240) — a client
/// picking `MediaSources[0]` got a different stream from each server.
fn sort_media_sources(sources: &mut Vec<MediaSourceInfo>, preferred: Uuid) {
    let preferred = preferred.simple().to_string();
    sources.retain(|s| s.type_ != MediaSourceType::Placeholder);
    sources.sort_by_key(|s| {
        (
            !s.id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(&preferred)),
            u8::from(s.video_type != Some(ferrofin_model::entities::VideoType::VideoFile)),
            u8::from(s.video3d_format.is_some()),
            std::cmp::Reverse(s.video_stream().and_then(|v| v.width).unwrap_or(0)),
        )
    });
}

/// Parses a Live TV `OpenToken` into the channel id and media-source id it
/// names, or `None` when it is not one.
///
/// Port of `MediaSourceManager.GetProvider` (`Split('_', 2)` — the provider key
/// and its own key) followed by `LiveTvMediaSourceProvider.OpenMediaSource`
/// (`Split('_', 3)` — item type, item id, media-source id).
fn parse_live_tv_open_token(token: &str) -> Option<(Uuid, Option<String>)> {
    let (prefix, key) = token.split_once(LIVE_STREAM_ID_DELIMITER)?;
    if !prefix.eq_ignore_ascii_case(live_tv_provider_key()) {
        return None;
    }
    let mut keys = key.splitn(3, LIVE_STREAM_ID_DELIMITER);
    if !keys.next()?.eq_ignore_ascii_case("LiveTvChannel") {
        return None;
    }
    let channel_id = Uuid::parse_str(keys.next()?).ok()?;
    Some((channel_id, keys.next().map(ToOwned::to_owned)))
}

/// The `_openStreams` key for a live-stream id.
///
/// Upstream's dictionary is `StringComparer.OrdinalIgnoreCase`; the ids are
/// generated hex, so lower-casing is the whole of that comparison and a client
/// that echoes the id back in another case still resolves its stream. The
/// session manager keys the streams' holders by it too.
pub(crate) fn stream_key(id: &str) -> String {
    id.to_ascii_lowercase()
}

/// Strips the Live TV provider prefix `SetKeyProperties` adds, leaving the key
/// the Live TV manager itself minted. An id without the prefix is its own key.
fn strip_provider_key(id: &str) -> &str {
    id.strip_prefix(live_tv_provider_key())
        .and_then(|rest| rest.strip_prefix(LIVE_STREAM_ID_DELIMITER))
        .unwrap_or(id)
}

/// Whether a live stream's probe found something to play. One that names a
/// container and no video or audio (a tuner sending no programme yet) is not
/// kept: upstream keeps it, and plays the channel by it until the file ages out.
fn found_streams(probe: &MediaSourceInfo) -> bool {
    probe.media_streams.iter().any(|s| {
        matches!(
            s.stream_type,
            MediaStreamType::Video | MediaStreamType::Audio
        )
    })
}

/// The probe kept in the file at `path`, Ferrofin's or one Jellyfin wrote.
/// `None`, a miss, for a file that is missing, past [`CACHE_FILE_MAX_AGE`] or
/// not such a probe.
async fn kept_probe(path: &std::path::Path) -> Option<MediaSourceInfo> {
    let body = ferrofin_util::file_helper::read_cache_file(path, CACHE_FILE_MAX_AGE).await?;
    let kept = serde_json::from_slice(&body).ok().filter(found_streams);
    if kept.is_none() {
        tracing::debug!(path = %path.display(), "the kept live stream probe is not one; probing again");
    }
    kept
}

/// Keeps in the file at `path` what [`apply_probed_media_info`] reads of a
/// probe, and nothing else. Upstream writes the whole probe, whose `Path` is
/// the tuner's URL, and so often the provider's credentials, when the stream
/// is not shared.
async fn keep_probe(path: &std::path::Path, probe: &MediaSourceInfo) -> std::io::Result<()> {
    let kept = MediaSourceInfo {
        bitrate: probe.bitrate,
        container: probe.container.clone(),
        formats: probe.formats.clone(),
        media_streams: probe.media_streams.clone(),
        run_time_ticks: probe.run_time_ticks,
        size: probe.size,
        timestamp: probe.timestamp,
        video3d_format: probe.video3d_format,
        video_type: probe.video_type,
        ..MediaSourceInfo::default()
    };
    ferrofin_util::file_helper::write_cache_file(path, serde_json::to_vec(&kept)?).await
}

/// Folds a probe result into the live source it was taken for.
///
/// Port of the second half of `LiveStreamHelper.AddMediaInfoWithProbe`: the
/// probed container/streams replace the tuner's placeholders, a cache key means
/// only one video and one audio stream survive (with unknown indexes, because
/// the next open of the same channel may lay them out differently), an infinite
/// stream keeps no runtime, and the video bitrate is estimated from the width
/// when the probe reported none.
fn apply_probed_media_info(
    source: &mut MediaSourceInfo,
    probed: &MediaSourceInfo,
    reduce_streams: bool,
) {
    let original_runtime = source.run_time_ticks;
    let mut streams = probed.media_streams.clone();
    if reduce_streams {
        let mut reduced: Vec<ferrofin_model::entities_media::MediaStream> = Vec::new();
        reduced.extend(
            streams
                .iter()
                .find(|s| s.stream_type == MediaStreamType::Video)
                .cloned(),
        );
        reduced.extend(
            streams
                .iter()
                .find(|s| s.stream_type == MediaStreamType::Audio)
                .cloned(),
        );
        for stream in &mut reduced {
            stream.index = -1;
            // MediaSourceManager.cs:863-867 clears only `Language`; the probe's
            // `LocalizedLanguage`/`LocalizedOriginal` stay, as upstream.
            stream.language = None;
        }
        streams = reduced;
    }

    source.bitrate = probed.bitrate;
    source.container.clone_from(&probed.container);
    source.formats.clone_from(&probed.formats);
    source.media_streams = streams;
    source.run_time_ticks = probed.run_time_ticks;
    source.size = probed.size;
    source.timestamp = probed.timestamp;
    source.video3d_format = probed.video3d_format;
    source.video_type = probed.video_type;

    source.default_subtitle_stream_index = None;
    // A source that had no runtime is a live stream, and stays one.
    if original_runtime.is_none() {
        source.run_time_ticks = None;
    }
    source.default_audio_stream_index = source
        .media_streams
        .iter()
        .find(|s| s.stream_type == MediaStreamType::Audio)
        .map(|s| s.index)
        .filter(|index| *index != -1);

    if let Some(video) = source
        .media_streams
        .iter_mut()
        .find(|s| s.stream_type == MediaStreamType::Video)
    {
        if video.bit_rate.is_none() {
            video.bit_rate = estimated_video_bitrate(video.width.unwrap_or(DEFAULT_PROBE_WIDTH));
        }
        // "This is coming up false and preventing stream copy" — upstream's own
        // comment. Leaving it set costs live TV its video stream copy.
        video.is_avc = None;
    }

    source.analyze_duration_ms = Some(LIVE_STREAM_ANALYZE_DURATION_MS);
    // Forced: the probe's own total is for a fragment of an endless stream.
    source.infer_total_bitrate(true);

    // After the reduce above cleared `Language`: a reduced original audio
    // track reads "AAC - Stereo - Original", with no language part, as C#.
    derive_stream_getters(&mut source.media_streams);
}

/// Materializes the `MediaStream` members C# computes in getters
/// (`DisplayTitle`, `MediaStream.cs:265-331`; `VideoRange`/`VideoRangeType`/
/// `VideoDoViTitle`/`AudioSpatialFormat`/`IsTextSubtitleStream`/`ReferenceFrameRate`) for
/// streams that are served without passing through [`stream_to_dto`] — probe
/// output and tuner info for unopened Live TV channels, recordings and opened
/// live streams.
/// Upstream evaluates the getters at serialization, so this runs last,
/// against each stream's final state.
fn derive_stream_getters(streams: &mut [MediaStream]) {
    for stream in streams {
        stream.display_title = stream.display_title();
        stream.populate_computed_fields();
    }
}

/// Port of `BaseItem.GetMappedPath` for a source: a path on the file protocol
/// after the configured `PathSubstitutions`
/// (`LibraryManager.GetPathAfterNetworkSubstitution`); a remote source keeps
/// its URL.
pub(crate) fn map_source_path(source: &mut MediaSourceInfo, substitutions: &[PathSubstitution]) {
    if source.protocol == MediaProtocol::File
        && let Some(path) = source.path.as_mut()
    {
        *path = path_after_network_substitution(path, substitutions);
    }
}

/// Whether a source can be direct-streamed from its path.
///
/// Port of `MediaSourceManager.SupportsDirectStream`: a file always can, an
/// HTTP source can unless it is an `.m3u`/`.m3u8` playlist, anything else
/// cannot.
fn supports_direct_stream(path: Option<&str>, protocol: MediaProtocol) -> bool {
    match protocol {
        MediaProtocol::File => true,
        MediaProtocol::Http => path.is_some_and(|p| !p.to_ascii_lowercase().contains(".m3u")),
        _ => false,
    }
}

/// Fills in the stream defaults a live stream needs once it is open.
///
/// Port of `MediaSourceManager.AddMediaInfo`: no default subtitle, no runtime
/// for an infinite stream, a default audio index only when the index is known,
/// and a video bitrate estimated from the width when the probe reported none.
fn add_media_info(source: &mut MediaSourceInfo) {
    source.default_subtitle_stream_index = None;

    // Null this out so that it will be treated like a live stream.
    if source.is_infinite_stream {
        source.run_time_ticks = None;
    }

    source.default_audio_stream_index = source
        .media_streams
        .iter()
        .find(|s| s.stream_type == MediaStreamType::Audio)
        .map(|s| s.index)
        .filter(|index| *index != -1);

    if let Some(video) = source
        .media_streams
        .iter_mut()
        .find(|s| s.stream_type == MediaStreamType::Video)
        && video.bit_rate.is_none()
    {
        video.bit_rate = estimated_video_bitrate(video.width.unwrap_or(DEFAULT_PROBE_WIDTH));
    }

    // Try to estimate this.
    source.infer_total_bitrate(false);
    derive_stream_getters(&mut source.media_streams);
}

/// The width assumed for a live video stream whose probe reported none (C#
/// `videoStream.Width ?? 1920`).
const DEFAULT_PROBE_WIDTH: i32 = 1920;

/// The bitrate `AddMediaInfo` assumes for a live video stream of a given width,
/// or `None` below the smallest band (C# leaves the bitrate unset there).
///
/// The bands are `MediaSourceManager.AddMediaInfo`'s verbatim.
fn estimated_video_bitrate(width: i32) -> Option<i32> {
    match width {
        w if w >= 3000 => Some(30_000_000),
        w if w >= 1900 => Some(20_000_000),
        w if w >= 1200 => Some(8_000_000),
        w if w >= 700 => Some(2_000_000),
        _ => None,
    }
}

/// `GetPlaybackMediaSources`' `ResolveSymlinkPaths`: without path substitution, a
/// file source whose path is a link to an existing file is read from the link's
/// final target (`FileSystemHelper.ResolveLinkTarget(path, returnFinalTarget: true)`).
async fn resolve_symlink_paths(sources: &mut [MediaSourceInfo], enable_path_substitution: bool) {
    if enable_path_substitution {
        return;
    }
    for source in sources {
        let Some(path) = source.path.as_deref() else {
            continue;
        };
        if source.protocol != MediaProtocol::File
            || !tokio::fs::symlink_metadata(path)
                .await
                .is_ok_and(|meta| meta.is_symlink())
        {
            continue;
        }
        // shortcut: canonicalize also resolves linked parent directories and `..`,
        // which upstream's FullName keeps; only an ffmpeg input path differs, so
        // port the link walk if a caller ever shows the path.
        if let Ok(target) = tokio::fs::canonicalize(path).await
            && tokio::fs::metadata(&target)
                .await
                .is_ok_and(|meta| meta.is_file())
            && let Ok(target) = target.into_os_string().into_string()
        {
            source.path = Some(target);
        }
    }
}

/// `GetVersionInfo`'s `Timestamp = video.Timestamp` for a source whose row
/// holds no `Timestamp` key: the probe stores it in `Data`
/// (`FFProbeVideoInfo.cs:247`, which [`FerrofinMediaSourceManager::static_source`]
/// copies), a JSON null for a header it could not read, so a row without the
/// key is one no completed probe has answered. The playback sources read such a
/// local TS/M2TS source's value from its file (PlaybackInfo reports it; the
/// stream, subtitle and attachment routes, which read them too, ignore it).
/// The container is the probed one (`BaseItem.Container`), as upstream's
/// guard sees it, else the extension.
///
/// The next library scan re-probes a row probed before the store (gl-2040,
/// `library_scan.rs` `timestamp_unprobed`) once, and this read never reaches it
/// again. It stays for the rows no completed probe has answered yet: not
/// scanned since the upgrade, never probed, or their probe failed or could not
/// run (no ffmpeg). There the header gives the value the probe would store,
/// where reading the stored value alone would answer none.
///
/// TODO(parity, gl-2040): the owner's decision has PlaybackInfo read the stored
/// value only, as `GetVersionInfo` does. That stays open while a row can lack
/// the key with a readable header, since dropping this read would change its
/// answer from the file's value to none; it goes once the owner accepts that
/// answer for those rows, as upstream gives for a video it never probed.
async fn read_source_timestamps(
    item_id: Uuid,
    group: &[(&BaseItemEntity, MediaSourceType)],
    sources: &mut [MediaSourceInfo],
) {
    for source in sources
        .iter_mut()
        .filter(|source| source.timestamp.is_none())
    {
        let row = group
            .iter()
            .find(|(row, _)| row.path == source.path)
            .map(|(row, _)| *row);
        // A completed probe's answer stands, a null for an unreadable header too.
        if row.is_some_and(|row| {
            row.data
                .as_deref()
                .is_some_and(|data| data.contains("\"Timestamp\""))
        }) {
            continue;
        }
        let container = row
            .and_then(|row| crate::item_data::stored_container(row.data.as_deref()))
            .or_else(|| source.container.clone());
        if TransportStreamTimestamp::applies_to(
            source.video_type,
            source.protocol,
            container.as_deref(),
        ) && let Some(path) = source.path.as_deref()
        {
            source.timestamp = read_mpeg_timestamp(item_id, path).await;
        }
    }
}

/// `ExtractTimestamp`'s read: `GetMpegTimestamp` over the file's first bytes.
/// Any read failure, a file shorter than the header included (`ReadExactly`
/// throws), leaves the timestamp null; it is logged at debug, since this runs
/// per read of the playback sources (PlaybackInfo, stream, subtitle and
/// attachment requests) and the playback itself reports a missing file.
async fn read_mpeg_timestamp(item_id: Uuid, path: &str) -> Option<TransportStreamTimestamp> {
    match ferrofin_util::file_helper::read_head(path).await {
        Ok(packet) => Some(TransportStreamTimestamp::from_mpeg_header(&packet)),
        Err(error) => {
            tracing::debug!(%item_id, path, %error, "error extracting timestamp info");
            None
        }
    }
}

/// The container of an item, derived from its stored path extension when present.
fn container_of(item: &BaseItemEntity) -> Option<String> {
    item.path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).extension())
        .and_then(|ext| ext.to_str())
        .map(str::to_lowercase)
        .filter(|ext| !ext.is_empty())
}

/// The `ETag` of a static (file) media source.
///
/// Port of `BaseItem.GetVersionInfo` (v12.2 `BaseItem.cs:1226-1229`):
/// `DateModified.Ticks.ToString(InvariantCulture).GetMD5().ToString("N")`, the
/// MD5 of the UTF-16LE decimal tick count in .NET `Guid` byte order, as 32
/// dashless hex digits. An unset `DateModified` is `DateTime.MinValue`, 0 ticks.
/// This is not the DTO `Etag` (`BaseItem.GetEtag`, over `DateLastSaved`).
fn source_etag(item: &BaseItemEntity) -> String {
    let ticks = crate::chapter_image_extractor::date_modified_ticks(item.date_modified);
    ferrofin_common::extensions::get_md5(&ticks.to_string())
        .simple()
        .to_string()
}

/// Maps a persisted media-stream row to the wire [`MediaStream`] DTO. Fields the
/// entity does not carry are left at their [`Default`].
pub(crate) fn stream_to_dto(row: MediaStreamInfoEntity) -> MediaStream {
    let mut stream = MediaStream {
        index: i32::try_from(row.stream_index).unwrap_or(0),
        stream_type: media_stream_type_from_disc(row.stream_type),
        codec: row.codec,
        codec_tag: row.codec_tag,
        language: row.language,
        title: row.title,
        comment: row.comment,
        time_base: row.time_base,
        codec_time_base: row.codec_time_base,
        nal_length_size: row.nal_length_size,
        profile: row.profile,
        aspect_ratio: row.aspect_ratio,
        path: row.path,
        channel_layout: row.channel_layout,
        pixel_format: row.pixel_format,
        color_space: row.color_space,
        color_transfer: row.color_transfer,
        color_primaries: row.color_primaries,
        is_interlaced: row.is_interlaced.unwrap_or(false),
        is_avc: row.is_avc,
        is_default: row.is_default,
        is_forced: row.is_forced,
        is_external: row.is_external,
        is_hearing_impaired: row.is_hearing_impaired.unwrap_or(false),
        is_original: row.is_original,
        is_anamorphic: row.is_anamorphic,
        bit_rate: row.bit_rate.and_then(|v| i32::try_from(v).ok()),
        bit_depth: row.bit_depth.and_then(|v| i32::try_from(v).ok()),
        channels: row.channels.and_then(|v| i32::try_from(v).ok()),
        sample_rate: row.sample_rate.and_then(|v| i32::try_from(v).ok()),
        ref_frames: row.ref_frames.and_then(|v| i32::try_from(v).ok()),
        height: row.height.and_then(|v| i32::try_from(v).ok()),
        width: row.width.and_then(|v| i32::try_from(v).ok()),
        rotation: row.rotation.and_then(|v| i32::try_from(v).ok()),
        level: row.level,
        // Frame rates are stored as f64 but the wire DTO is f32; the precision
        // loss on a frame-rate value (e.g. 23.976) is immaterial.
        #[allow(clippy::cast_possible_truncation)]
        average_frame_rate: row.average_frame_rate.map(|v| v as f32),
        #[allow(clippy::cast_possible_truncation)]
        real_frame_rate: row.real_frame_rate.map(|v| v as f32),
        // Dolby Vision / HDR10+ metadata — the wire DTO carries the present flags
        // as 0/1 ints; the entity stores booleans. Required so playback's
        // `video_range_type` sees DOVI/HDR10+ and negotiates copy-vs-transcode
        // correctly.
        dv_version_major: row.dv_version_major.and_then(|v| i32::try_from(v).ok()),
        dv_version_minor: row.dv_version_minor.and_then(|v| i32::try_from(v).ok()),
        dv_profile: row.dv_profile.and_then(|v| i32::try_from(v).ok()),
        dv_level: row.dv_level.and_then(|v| i32::try_from(v).ok()),
        dv_bl_signal_compatibility_id: row
            .dv_bl_signal_compatibility_id
            .and_then(|v| i32::try_from(v).ok()),
        rpu_present_flag: row.rpu_present_flag.map(i32::from),
        bl_present_flag: row.bl_present_flag.map(i32::from),
        el_present_flag: row.el_present_flag.map(i32::from),
        hdr10_plus_present_flag: row.hdr10_plus_present_flag,
        ..Default::default()
    };
    // Compose the display title from the now-populated codec/language/channel
    // fields so clients don't fall back to "Undefined".
    stream.display_title = stream.display_title();
    // Materialize the computed-property fields (VideoRange/VideoRangeType/
    // VideoDoViTitle/AudioSpatialFormat/IsTextSubtitleStream/ReferenceFrameRate) Jellyfin serializes
    // as getters — derived on every load, not persisted.
    stream.populate_computed_fields();
    // Port of `MediaSourceManager.StreamSupportsExternalStream`: stamp whether a
    // subtitle can be delivered as a separate stream (external file, extractable
    // text, or PGS/VobSub). Not persisted — derived on every load, like C#.
    // Without it the StreamBuilder's External+conversion match always fails and
    // every embedded text subtitle silently falls back to Encode with no URL.
    if stream.stream_type == MediaStreamType::Subtitle {
        stream.supports_external_stream = stream.is_external
            || stream.is_text_subtitle_stream()
            || stream.is_pgs_subtitle_stream()
            || stream.is_vob_sub_subtitle_stream();
    }
    stream
}

/// Port of the read-time parts of `MediaStreamRepository.Map(MediaStreamInfo)`
/// (`MediaStreamRepository.cs:115-124`, `:168-190`): the stored ISO 639-2/B
/// language is rewritten to its /T code for every stream type, then the
/// `Localized*` labels are derived — never persisted. Audio and subtitle
/// streams get `Default`/`External` (+ the language display name); audio adds
/// `Original`; subtitles add `Undefined`/`Forced`/`HearingImpaired`.
/// Runs after `display_title` so the title is recomputed with the labels, as
/// the C# getter evaluates them lazily.
fn localize_stream(
    stream: &mut MediaStream,
    localization: &dyn ferrofin_traits::localization::LocalizationManager,
) {
    // MediaStreamRepository.cs:115-124 — "choose the first as that is the
    // ISO 639-2/T code we're needing".
    if let Some(iso_t) = stream
        .language
        .as_deref()
        .and_then(|language| localization.try_get_iso6392_t_from_b(language))
    {
        stream.language = Some(iso_t);
    }
    if !matches!(
        stream.stream_type,
        MediaStreamType::Audio | MediaStreamType::Subtitle
    ) {
        return;
    }
    stream.localized_default = Some(localization.get_localized_string("Default"));
    stream.localized_external = Some(localization.get_localized_string("External"));
    if let Some(language) = stream.language.as_deref().filter(|l| !l.is_empty()) {
        // MediaStreamRepository.cs:173-176.
        stream.localized_language = localization.get_language_display_name(language);
    }
    if stream.stream_type == MediaStreamType::Audio {
        // MediaStreamRepository.cs:178-181 — on every audio stream, whether or
        // not it is flagged `IsOriginal`.
        stream.localized_original = Some(localization.get_localized_string("Original"));
    }
    if stream.stream_type == MediaStreamType::Subtitle {
        stream.localized_undefined = Some(localization.get_localized_string("Undefined"));
        stream.localized_forced = Some(localization.get_localized_string("Forced"));
        stream.localized_hearing_impaired =
            Some(localization.get_localized_string("HearingImpaired"));
    }
    stream.display_title = stream.display_title();
}

/// Maps a probed wire [`MediaStream`] back to a persistable
/// [`MediaStreamInfoEntity`] — the inverse of [`stream_to_dto`], used to store the
/// streams a scan probe returned. Codec/geometry plus the HDR/Dolby-Vision
/// metadata (present flags stored as booleans) are mapped so the persisted row
/// round-trips the video-range information playback negotiation relies on.
pub(crate) fn stream_dto_to_entity(item_id: &str, s: &MediaStream) -> MediaStreamInfoEntity {
    MediaStreamInfoEntity {
        item_id: item_id.to_owned(),
        stream_index: i64::from(s.index),
        stream_type: crate::db_error::media_stream_type_to_disc(s.stream_type),
        codec: s.codec.clone(),
        codec_tag: s.codec_tag.clone(),
        language: s.language.clone(),
        title: s.title.clone(),
        comment: s.comment.clone(),
        time_base: s.time_base.clone(),
        codec_time_base: s.codec_time_base.clone(),
        profile: s.profile.clone(),
        aspect_ratio: s.aspect_ratio.clone(),
        path: s.path.clone(),
        channel_layout: s.channel_layout.clone(),
        pixel_format: s.pixel_format.clone(),
        color_space: s.color_space.clone(),
        color_transfer: s.color_transfer.clone(),
        color_primaries: s.color_primaries.clone(),
        nal_length_size: s.nal_length_size.clone(),
        is_interlaced: Some(s.is_interlaced),
        is_avc: s.is_avc,
        is_default: s.is_default,
        is_forced: s.is_forced,
        is_external: s.is_external,
        is_hearing_impaired: Some(s.is_hearing_impaired),
        is_original: s.is_original,
        is_anamorphic: s.is_anamorphic,
        bit_rate: s.bit_rate.map(i64::from),
        bit_depth: s.bit_depth.map(i64::from),
        channels: s.channels.map(i64::from),
        sample_rate: s.sample_rate.map(i64::from),
        ref_frames: s.ref_frames.map(i64::from),
        height: s.height.map(i64::from),
        width: s.width.map(i64::from),
        level: s.level,
        rotation: s.rotation.map(i64::from),
        average_frame_rate: s.average_frame_rate.map(f64::from),
        real_frame_rate: s.real_frame_rate.map(f64::from),
        // Dolby Vision / HDR10+ metadata — load-bearing for the HDR video-range
        // derivation (`MediaStream::video_range_type`) that drives the transcode
        // copy-vs-encode decision. The DTO carries the present flags as 0/1 ints;
        // the entity stores them as booleans.
        dv_version_major: s.dv_version_major.map(i64::from),
        dv_version_minor: s.dv_version_minor.map(i64::from),
        dv_profile: s.dv_profile.map(i64::from),
        dv_level: s.dv_level.map(i64::from),
        dv_bl_signal_compatibility_id: s.dv_bl_signal_compatibility_id.map(i64::from),
        rpu_present_flag: s.rpu_present_flag.map(|v| v != 0),
        bl_present_flag: s.bl_present_flag.map(|v| v != 0),
        el_present_flag: s.el_present_flag.map(|v| v != 0),
        hdr10_plus_present_flag: s.hdr10_plus_present_flag,
        ..Default::default()
    }
}

/// A probed attachment as the row the scan persists (C# `SaveMediaAttachments`);
/// the inverse of [`attachment_to_dto`].
pub(crate) fn attachment_dto_to_entity(
    item_id: &str,
    a: &MediaAttachment,
) -> AttachmentStreamInfoEntity {
    AttachmentStreamInfoEntity {
        item_id: item_id.to_owned(),
        index: i64::from(a.index),
        codec: a.codec.clone(),
        codec_tag: a.codec_tag.clone(),
        comment: a.comment.clone(),
        filename: a.file_name.clone(),
        mime_type: a.mime_type.clone(),
    }
}

/// Maps a persisted media-attachment row to the wire [`MediaAttachment`] DTO.
fn attachment_to_dto(row: &AttachmentStreamInfoEntity) -> MediaAttachment {
    MediaAttachment {
        index: i32::try_from(row.index).unwrap_or(0),
        codec: row.codec.clone(),
        codec_tag: row.codec_tag.clone(),
        comment: row.comment.clone(),
        file_name: row.filename.clone(),
        mime_type: row.mime_type.clone(),
        delivery_url: None,
    }
}

/// `MediaSourceManager.SetDefaultAudioAndSubtitleStreamIndices` once its
/// reads are done.
///
/// Pure over the source, the user, the remembered `(audio, subtitle)`
/// indices of the item's user data and the item's inherited original
/// language, so a caller that read those for a whole page at once (the item
/// DTO's `MediaSources`, `DtoService.cs:410`) selects exactly as
/// `PlaybackInfo` does without a per-item read.
pub(crate) struct StreamDefaults;

impl StreamDefaults {
    /// Port of `SetDefaultAudioAndSubtitleStreamIndices`' body for an item of
    /// `media_type` (`item?.MediaType ?? MediaType.Video`).
    ///
    /// `remembered` is the item's `UserData.AudioStreamIndex` and
    /// `SubtitleStreamIndex`, `(None, None)` when the user has no row.
    pub(crate) fn apply(
        media_type: Option<&str>,
        source: &mut MediaSourceInfo,
        user: &ferrofin_db::entities::users::UserEntity,
        remembered: (Option<i32>, Option<i32>),
        original_language: Option<&str>,
    ) {
        match media_type.unwrap_or("Video") {
            "Video" => {
                Self::set_default_audio_stream_index(source, remembered.0, user, original_language);
                Self::set_default_subtitle_stream_index(source, remembered.1, user);
            }
            "Audio" => Self::set_first_audio_default(source),
            _ => {}
        }
    }

    /// An audio item's default stream: its first audio stream.
    pub(crate) fn set_first_audio_default(source: &mut MediaSourceInfo) {
        let first_audio = source
            .media_streams
            .iter()
            .find(|s| s.stream_type == MediaStreamType::Audio);
        if let Some(audio) = first_audio {
            source.default_audio_stream_index = Some(audio.index);
        }
    }

    /// Port of `MediaSourceManager.NormalizeLanguage`: the codes a stream in
    /// `language` can be tagged with; none for no preference.
    fn normalize_language(language: &str) -> Vec<String> {
        if language.is_empty() {
            return Vec::new();
        }
        crate::localization_manager::media_stream_language_codes(language)
    }

    /// Port of `MediaSourceManager.SetDefaultAudioStreamIndex`.
    fn set_default_audio_stream_index(
        source: &mut MediaSourceInfo,
        saved_audio: Option<i32>,
        user: &ferrofin_db::entities::users::UserEntity,
        original_language: Option<&str>,
    ) {
        use ferrofin_model::media_info::AudioIndexSource;

        if let Some(index) = saved_audio
            && user.remember_audio_selections
            && source
                .media_streams
                .iter()
                .any(|s| s.stream_type == MediaStreamType::Audio && s.index == index)
        {
            source.default_audio_stream_index = Some(index);
            source.default_audio_index_source = AudioIndexSource::USER;
            return;
        }

        let audio_pref = user.audio_language_preference.as_deref().unwrap_or("");
        let is_original_language = audio_pref.eq_ignore_ascii_case("OriginalLanguage");

        if is_original_language {
            if user.play_default_audio_track {
                let lang = original_language.unwrap_or("");
                source.default_audio_stream_index =
                    crate::media_stream_selector::get_default_audio_stream_index(
                        &source.media_streams,
                        &Self::normalize_language(lang),
                        user.play_default_audio_track,
                    );
                return;
            }

            let original_index = source
                .media_streams
                .iter()
                .position(|s| s.stream_type == MediaStreamType::Audio && s.is_original);

            if let Some(orig_idx) = original_index {
                let orig_stream = &source.media_streams[orig_idx];
                if let Some(orig_lang) = original_language.filter(|l| !l.is_empty()) {
                    let media_language = orig_stream.language.as_deref().unwrap_or("");
                    let normalized_media = Self::normalize_language(media_language);
                    let normalized_orig = Self::normalize_language(orig_lang);
                    if normalized_orig.first().is_some_and(|first| {
                        normalized_media
                            .iter()
                            .any(|m| m.eq_ignore_ascii_case(first))
                    }) {
                        source.default_audio_stream_index = Some(orig_stream.index);
                        return;
                    }
                } else {
                    source.default_audio_stream_index = Some(orig_stream.index);
                    return;
                }
            }
        }

        let preferred_audio =
            if is_original_language && original_language.is_some_and(|l| !l.is_empty()) {
                Self::normalize_language(original_language.unwrap_or(""))
            } else {
                Self::normalize_language(audio_pref)
            };

        source.default_audio_stream_index =
            crate::media_stream_selector::get_default_audio_stream_index(
                &source.media_streams,
                &preferred_audio,
                user.play_default_audio_track,
            );
        if user.play_default_audio_track {
            source.default_audio_index_source |= AudioIndexSource::DEFAULT;
        }
        if !preferred_audio.is_empty() {
            source.default_audio_index_source |= AudioIndexSource::LANGUAGE;
        }
    }

    /// Port of `MediaSourceManager.SetDefaultSubtitleStreamIndex`.
    ///
    /// Includes the v12.2 forced-only override fix (`e17ff69`).
    fn set_default_subtitle_stream_index(
        source: &mut MediaSourceInfo,
        saved_subtitle: Option<i32>,
        user: &ferrofin_db::entities::users::UserEntity,
    ) {
        use ferrofin_model::configuration::SubtitlePlaybackMode;
        use ferrofin_model::json::enums::JsonEnum as _;

        let subtitle_mode = SubtitlePlaybackMode::from_discriminant(user.subtitle_mode);

        if let Some(index) = saved_subtitle
            && user.remember_subtitle_selections
            && subtitle_mode != SubtitlePlaybackMode::None
        {
            if index == -1 {
                source.default_subtitle_stream_index = Some(-1);
                return;
            }
            let saved_stream = source
                .media_streams
                .iter()
                .find(|s| s.stream_type == MediaStreamType::Subtitle && s.index == index);
            if let Some(stream) = saved_stream
                && (subtitle_mode != SubtitlePlaybackMode::OnlyForced || stream.is_forced)
            {
                source.default_subtitle_stream_index = Some(index);
                return;
            }
        }

        let preferred_subs =
            Self::normalize_language(user.subtitle_language_preference.as_deref().unwrap_or(""));

        let audio_language = source
            .default_audio_stream_index
            .and_then(|idx| {
                source
                    .media_streams
                    .iter()
                    .find(|s| s.stream_type == MediaStreamType::Audio && s.index == idx)
            })
            .and_then(|s| s.language.clone());

        source.default_subtitle_stream_index =
            crate::media_stream_selector::get_default_subtitle_stream_index(
                &source.media_streams,
                &preferred_subs,
                subtitle_mode,
                audio_language.as_deref(),
            );

        crate::media_stream_selector::set_subtitle_stream_scores(
            &mut source.media_streams,
            &preferred_subs,
            subtitle_mode,
            audio_language.as_deref(),
        );
    }
}

#[async_trait]
impl MediaSourceManager for FerrofinMediaSourceManager {
    async fn get_media_streams(&self, item_id: Uuid) -> Result<Vec<MediaStream>, ServiceError> {
        self.streams_dto(item_id).await
    }

    async fn get_media_streams_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<MediaStream>>, ServiceError> {
        // One `ItemId IN (…)` query for the whole page, then map each item's rows
        // to DTOs — the batch form used by list projection to avoid an N+1.
        let rows = self.streams.get_media_streams_batch(item_ids).await?;
        Ok(rows
            .into_iter()
            .map(|(id, streams)| {
                (
                    id,
                    streams
                        .into_iter()
                        .map(|row| self.row_to_dto(row))
                        .collect(),
                )
            })
            .collect())
    }

    async fn get_item_ids_with_subtitles(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<Uuid>, ServiceError> {
        // Delegate to the repository's ids-only query (no stream rows load).
        self.streams.get_item_ids_with_subtitles(item_ids).await
    }

    async fn get_item_ids_with_lyrics(&self, item_ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        // Same ids-only delegation as the subtitle probe.
        self.streams.get_item_ids_with_lyrics(item_ids).await
    }

    async fn get_media_attachments_batch(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<MediaAttachment>>, ServiceError> {
        let rows = self
            .attachments
            .get_media_attachments_batch(item_ids)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, rows)| (id, rows.iter().map(attachment_to_dto).collect()))
            .collect())
    }

    async fn get_media_attachments(
        &self,
        item_id: Uuid,
    ) -> Result<Vec<MediaAttachment>, ServiceError> {
        let rows = self
            .attachments
            .get_media_attachments(&MediaAttachmentQuery {
                item_id,
                ..Default::default()
            })
            .await?;
        Ok(rows.iter().map(attachment_to_dto).collect())
    }

    async fn get_playback_media_sources(
        &self,
        item_id: Uuid,
        user_id: Uuid,
        allow_media_probe: bool,
        enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        self.playback_sources(
            item_id,
            None,
            None,
            user_id,
            allow_media_probe,
            enable_path_substitution,
        )
        .await
    }

    async fn get_playback_media_sources_for(
        &self,
        item: &BaseItemEntity,
        user: Option<&ferrofin_db::entities::users::UserEntity>,
        user_id: Uuid,
        allow_media_probe: bool,
        enable_path_substitution: bool,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let item_id = Uuid::parse_str(&item.id)
            .map_err(|_| ServiceError::invalid_input("the item's id is not a GUID"))?;
        self.playback_sources(
            item_id,
            Some(item),
            user,
            user_id,
            allow_media_probe,
            enable_path_substitution,
        )
        .await
    }

    async fn get_alternate_versions_batch(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<ferrofin_db::entities::base_items::BaseItemEntity>>, ServiceError>
    {
        self.items
            .get_items_by_primary_version_batch(primary_ids)
            .await
    }

    async fn get_alternate_versions_batch_flagged(
        &self,
        primary_ids: &[Uuid],
    ) -> Result<
        HashMap<Uuid, Vec<(ferrofin_db::entities::base_items::BaseItemEntity, bool)>>,
        ServiceError,
    > {
        self.items
            .get_items_by_primary_version_batch_flagged(primary_ids)
            .await
    }

    async fn get_static_media_sources(
        &self,
        item_id: Uuid,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        self.static_sources(
            item_id,
            None,
            enable_path_substitution,
            user_id,
            None,
            false,
        )
        .await
    }

    async fn get_static_media_sources_for(
        &self,
        item: &BaseItemEntity,
        enable_path_substitution: bool,
        user_id: Option<Uuid>,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let item_id = Uuid::parse_str(&item.id)
            .map_err(|_| ServiceError::invalid_input("the item's id is not a GUID"))?;
        self.static_sources(
            item_id,
            Some(item),
            enable_path_substitution,
            user_id,
            None,
            false,
        )
        .await
    }

    async fn open_live_stream(
        &self,
        request: &LiveStreamRequest,
    ) -> Result<MediaSourceInfo, ServiceError> {
        // Port of `MediaSourceManager.OpenLiveStreamInternal`: the open token
        // names the provider and the key it opens, the provider opens (or
        // joins) the stream, and the result is probed and registered.
        let token = request
            .open_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        if let (Some(live_tv), Some(token)) = (self.live_tv.as_ref(), token)
            && let Some((channel_id, media_source_id)) = parse_live_tv_open_token(token)
        {
            // On a task of its own: a connect dropped halfway would leave the
            // tuner to nobody. The hold closes the stream for a caller that
            // stops waiting, now or during the probe; upstream registers it
            // before the probe too.
            let (this, live_tv) = (self.clone(), Arc::clone(live_tv));
            let opening = async move {
                let mut source = live_tv
                    .open_channel_stream(channel_id, media_source_id.as_deref())
                    .await?;
                set_live_tv_key_properties(&mut source);
                let live_id = source.live_stream_id.clone().ok_or_else(|| {
                    ServiceError::backend("the opened channel has no live stream id")
                })?;
                this.open_streams
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(stream_key(&live_id))
                    .or_insert_with(|| source.clone());
                Ok::<_, ServiceError>((source, HeldLiveStream::of(Arc::new(this), live_id)))
            };
            let (answer, opened) = tokio::sync::oneshot::channel();
            tokio::spawn(tracing::Instrument::in_current_span(async move {
                if let Err(Err(error)) = answer.send(opening.await) {
                    // Nobody waits for it any more, so nobody else logs it.
                    tracing::warn!(item_id = %channel_id, %error, "a live stream its viewer left did not open");
                }
            }));
            let (mut source, held) = opened
                .await
                .map_err(|_| ServiceError::backend("opening the live stream was stopped"))??;
            // Validate that this is actually possible.
            if source.supports_direct_stream {
                source.supports_direct_stream =
                    supports_direct_stream(source.path.as_deref(), source.protocol);
            }
            // Either the tuner already knows its streams (or forbids probing),
            // or the probe fills them in — never both, and a failed probe falls
            // back to the tuner's own info (C# `OpenLiveStreamInternal`).
            // C# `OpenLiveStreamInternal`: `string cacheKey = request.OpenToken`
            // — the token the caller redeemed, not the `OpenToken` on the
            // opened source, which no longer carries one.
            let probe_worth_trying =
                source.supports_probing && source.media_streams.iter().all(|s| s.index == -1);
            let probed = probe_worth_trying
                && self
                    .add_media_info_with_probe(&mut source, Some(token), true)
                    .await;
            if !probed {
                // The tuner already knew its streams, forbade probing, or the
                // probe failed — all three land on the tuner's own info (C#
                // `OpenLiveStreamInternal`, whose catch does the same).
                add_media_info(&mut source);
            }
            self.open_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(stream_key(held.id()), source.clone());
            held.keep();
            return Ok(source);
        }

        // Only a Live TV channel token opens anything: upstream's `GetProvider`
        // throws on a missing token, and no provider opens any other one.
        // There is no fallback that probes the item instead.
        Err(ServiceError::invalid_input(
            "the open token is missing or is not a Live TV channel token",
        ))
    }

    async fn get_live_stream(&self, id: &str) -> Result<MediaSourceInfo, ServiceError> {
        self.open_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&stream_key(id))
            .cloned()
            .ok_or_else(|| ServiceError::not_found(format!("live stream {id}")))
    }

    async fn input_container(
        &self,
        source: &MediaSourceInfo,
    ) -> Result<Option<String>, ServiceError> {
        // A static source's id is its item's; an open live stream keeps the
        // container it was opened with.
        let item_id = source
            .id
            .as_deref()
            .filter(|_| source.live_stream_id.is_none())
            .and_then(|id| Uuid::parse_str(id).ok());
        let probed = match item_id {
            Some(id) => self
                .items
                .retrieve_item(id)
                .await?
                .and_then(|item| crate::item_data::stored_container(item.data.as_deref())),
            None => None,
        };
        Ok(probed.or_else(|| source.container.clone()))
    }

    async fn close_live_stream(&self, id: &str) -> Result<(), ServiceError> {
        // Port of `MediaSourceManager.CloseLiveStream`: the consumer count
        // lives with the tuner-side stream, so the Live TV manager decides
        // whether this was the last reader, and only then is the source
        // forgotten here — another viewer may still be watching it.
        //
        // Upstream holds the `ILiveStream` object itself and decrements on that;
        // here the tuner-side map is keyed by string, so the id the CALLER used
        // (which may differ in case) is first resolved back to the one the
        // stream was opened under. Closing under the caller's spelling would
        // miss the tuner entry and leak the handle while still forgetting the
        // source. An id with no open stream closes nothing.
        let key = stream_key(id);
        let canonical = {
            let open = self
                .open_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            open.get(&key)
                .and_then(|source| source.live_stream_id.clone())
        };
        let Some(canonical) = canonical else {
            return Ok(());
        };
        let gone = match self.live_tv.as_ref() {
            // The Live TV manager keys its streams by the id IT minted, before
            // `SetKeyProperties` prefixed it with the provider key.
            Some(live_tv) => {
                live_tv
                    .close_channel_stream(strip_provider_key(&canonical))
                    .await?
            }
            None => true,
        };
        if gone {
            self.open_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_repository::FerrofinItemRepository;
    use crate::item_type_lookup::ItemTypeLookup;
    use crate::media_attachment_repository::FerrofinMediaAttachmentRepository;
    use crate::media_stream_repository::FerrofinMediaStreamRepository;
    use crate::test_support::{seed_item, test_db};
    use ferrofin_db::Database;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::{IsoType, Video3DFormat, VideoType};
    use ferrofin_traits::media_encoding::{MediaEncoder, MediaInfoRequest};

    #[test]
    fn stream_text_fields_round_trip_through_entity() {
        // `stream_to_dto` moves ~16 owned text fields out of the row rather than
        // cloning them (it is the per-stream hot path for every list page that
        // asks for MediaStreams/MediaSources). Nothing else asserts those fields
        // survive the entity hop, so dropping one — codec, language, the
        // subtitle title a client shows in its track picker — would otherwise be
        // silent.
        let dto = MediaStream {
            index: 2,
            stream_type: ferrofin_model::entities::MediaStreamType::Subtitle,
            codec: Some("subrip".to_owned()),
            codec_tag: Some("srt ".to_owned()),
            language: Some("eng".to_owned()),
            title: Some("English (SDH)".to_owned()),
            comment: Some("forced narrative".to_owned()),
            time_base: Some("1/1000".to_owned()),
            codec_time_base: Some("1/48000".to_owned()),
            nal_length_size: Some("4".to_owned()),
            profile: Some("High".to_owned()),
            aspect_ratio: Some("16:9".to_owned()),
            path: Some("/media/movie.en.srt".to_owned()),
            channel_layout: Some("5.1".to_owned()),
            pixel_format: Some("yuv420p".to_owned()),
            // Distinct values on purpose: the three colour fields are adjacent
            // and same-shaped, so a shared sentinel would let a cross-wired
            // pair (the likeliest regex slip) round-trip undetected.
            color_space: Some("bt2020nc".to_owned()),
            color_transfer: Some("smpte2084".to_owned()),
            color_primaries: Some("bt2020".to_owned()),
            ..MediaStream::default()
        };

        let back = stream_to_dto(stream_dto_to_entity("item-1", &dto));

        assert_eq!(back.codec.as_deref(), Some("subrip"));
        assert_eq!(back.codec_tag.as_deref(), Some("srt "));
        assert_eq!(back.language.as_deref(), Some("eng"));
        assert_eq!(back.title.as_deref(), Some("English (SDH)"));
        assert_eq!(back.comment.as_deref(), Some("forced narrative"));
        assert_eq!(back.time_base.as_deref(), Some("1/1000"));
        assert_eq!(back.codec_time_base.as_deref(), Some("1/48000"));
        assert_eq!(back.nal_length_size.as_deref(), Some("4"));
        assert_eq!(back.profile.as_deref(), Some("High"));
        assert_eq!(back.aspect_ratio.as_deref(), Some("16:9"));
        assert_eq!(back.path.as_deref(), Some("/media/movie.en.srt"));
        assert_eq!(back.channel_layout.as_deref(), Some("5.1"));
        assert_eq!(back.pixel_format.as_deref(), Some("yuv420p"));
        assert_eq!(back.color_space.as_deref(), Some("bt2020nc"));
        assert_eq!(back.color_transfer.as_deref(), Some("smpte2084"));
        assert_eq!(back.color_primaries.as_deref(), Some("bt2020"));
    }

    /// The rotation a phone video's display matrix records survives the
    /// database, as `MediaStreamRepository.Map` copies it both ways: the
    /// transcode scales and burns subtitles into the rotated frame.
    #[test]
    fn rotation_round_trips_through_entity() {
        let dto = MediaStream {
            stream_type: ferrofin_model::entities::MediaStreamType::Video,
            codec: Some("h264".to_owned()),
            rotation: Some(-90),
            ..MediaStream::default()
        };
        let entity = stream_dto_to_entity("item-1", &dto);
        assert_eq!(entity.rotation, Some(-90));
        assert_eq!(stream_to_dto(entity).rotation, Some(-90));
    }

    #[test]
    fn dv_metadata_round_trips_through_entity() {
        use ferrofin_model::data::VideoRangeType;
        // A Dolby Vision Profile 8.1 (HDR10-compatible) video stream, as ffprobe
        // reports it: present flags as 0/1 ints, HDR10 base transfer.
        let dto = MediaStream {
            index: 0,
            stream_type: ferrofin_model::entities::MediaStreamType::Video,
            codec: Some("av1".to_owned()),
            color_space: Some("bt2020nc".to_owned()),
            color_transfer: Some("smpte2084".to_owned()),
            color_primaries: Some("bt2020".to_owned()),
            dv_profile: Some(8),
            dv_level: Some(10),
            dv_version_major: Some(1),
            dv_bl_signal_compatibility_id: Some(1),
            rpu_present_flag: Some(1),
            bl_present_flag: Some(1),
            el_present_flag: Some(0),
            ..MediaStream::default()
        };
        let entity = stream_dto_to_entity("item-1", &dto);
        assert_eq!(entity.dv_profile, Some(8));
        assert_eq!(entity.dv_bl_signal_compatibility_id, Some(1));
        assert_eq!(entity.rpu_present_flag, Some(true));
        assert_eq!(entity.bl_present_flag, Some(true));
        assert_eq!(entity.el_present_flag, Some(false));

        let back = stream_to_dto(entity);
        assert_eq!(back.dv_profile, Some(8));
        assert_eq!(back.dv_bl_signal_compatibility_id, Some(1));
        assert_eq!(back.rpu_present_flag, Some(1));
        assert_eq!(back.bl_present_flag, Some(1));
        assert_eq!(back.el_present_flag, Some(0));
        // The point of persisting DV: the derived range is DOVI, not plain HDR10.
        assert_eq!(back.video_range_type(), VideoRangeType::DoviWithHdr10);
        // ...and the wire DTO carries the getter Jellyfin serializes.
        assert_eq!(
            back.video_dovi_title.as_deref(),
            Some("Dolby Vision Profile 8.1 (HDR10)")
        );
    }

    /// `MediaStreamRepository.Map` re-stamps the `Localized*` labels on every
    /// read (they are not persisted) for audio/subtitle streams only, and the
    /// display title picks them up.
    #[test]
    fn read_back_stamps_localized_labels_for_audio_and_subtitles() {
        let de = crate::localization_manager::LocalizationManager::default().with_ui_culture("de");
        let mut subtitle = MediaStream {
            stream_type: MediaStreamType::Subtitle,
            codec: Some("subrip".to_owned()),
            language: Some("eng".to_owned()),
            is_forced: true,
            is_default: true,
            ..Default::default()
        };
        localize_stream(&mut subtitle, &de);
        assert_eq!(subtitle.localized_default.as_deref(), Some("Standard"));
        assert_eq!(subtitle.localized_forced.as_deref(), Some("Erzwungen"));
        assert_eq!(subtitle.localized_undefined.as_deref(), Some("Undefiniert"));
        assert_eq!(
            subtitle.localized_hearing_impaired.as_deref(),
            Some("Hörgeschädigt")
        );
        assert_eq!(subtitle.localized_external.as_deref(), Some("Extern"));
        assert_eq!(subtitle.localized_language.as_deref(), Some("English"));
        let title = subtitle.display_title.clone().unwrap_or_default();
        assert!(
            title.contains("Standard") && title.contains("Erzwungen"),
            "{title}"
        );

        let mut audio = MediaStream {
            stream_type: MediaStreamType::Audio,
            language: Some("fra".to_owned()),
            ..Default::default()
        };
        localize_stream(&mut audio, &de);
        assert_eq!(audio.localized_default.as_deref(), Some("Standard"));
        assert_eq!(audio.localized_external.as_deref(), Some("Extern"));
        assert!(audio.localized_forced.is_none() && audio.localized_undefined.is_none());
        assert_eq!(audio.localized_language.as_deref(), Some("French"));

        let mut video = MediaStream {
            stream_type: MediaStreamType::Video,
            ..Default::default()
        };
        localize_stream(&mut video, &de);
        assert!(video.localized_default.is_none());
    }

    /// `MediaStreamRepository.cs:178-181` stamps `LocalizedOriginal` on every
    /// audio stream (flagged `IsOriginal` or not) and on nothing else; the
    /// audio display title then carries it after `External` (`MediaStream.cs:310-313`).
    #[test]
    fn read_back_stamps_localized_original_on_every_audio_stream() {
        let en = crate::localization_manager::LocalizationManager::default();
        let cs = crate::localization_manager::LocalizationManager::default().with_ui_culture("cs");
        let original = |is_original| MediaStream {
            stream_type: MediaStreamType::Audio,
            codec: Some("aac".to_owned()),
            language: Some("eng".to_owned()),
            is_original,
            ..Default::default()
        };

        let mut flagged = original(true);
        localize_stream(&mut flagged, &en);
        assert_eq!(flagged.localized_original.as_deref(), Some("Original"));
        assert_eq!(
            flagged.display_title.as_deref(),
            Some("English - AAC - Original")
        );

        let mut flagged_cs = original(true);
        localize_stream(&mut flagged_cs, &cs);
        assert_eq!(flagged_cs.localized_original.as_deref(), Some("Originál"));
        assert!(
            flagged_cs
                .display_title
                .as_deref()
                .is_some_and(|t| t.ends_with(" - Originál")),
            "{:?}",
            flagged_cs.display_title
        );

        let mut unflagged = original(false);
        localize_stream(&mut unflagged, &en);
        assert_eq!(unflagged.localized_original.as_deref(), Some("Original"));
        assert_eq!(unflagged.display_title.as_deref(), Some("English - AAC"));

        for stream_type in [MediaStreamType::Subtitle, MediaStreamType::Video] {
            let mut other = MediaStream {
                stream_type,
                is_original: true,
                ..Default::default()
            };
            localize_stream(&mut other, &en);
            assert_eq!(other.localized_original, None, "{stream_type:?}");
        }
    }

    /// `MediaStreamRepository.cs:115-124` rewrites a stored ISO 639-2/B code
    /// to its /T form on read, for every stream type, before the display name
    /// is looked up.
    #[test]
    fn read_back_rewrites_iso6392_b_languages_to_t() {
        let en = crate::localization_manager::LocalizationManager::default();
        let mut audio = MediaStream {
            stream_type: MediaStreamType::Audio,
            language: Some("ger".to_owned()),
            ..Default::default()
        };
        localize_stream(&mut audio, &en);
        assert_eq!(audio.language.as_deref(), Some("deu"));
        assert_eq!(audio.localized_language.as_deref(), Some("German"));

        let mut video = MediaStream {
            stream_type: MediaStreamType::Video,
            language: Some("fre".to_owned()),
            ..Default::default()
        };
        localize_stream(&mut video, &en);
        assert_eq!(video.language.as_deref(), Some("fra"));
        assert_eq!(video.localized_language, None);

        let mut english = MediaStream {
            stream_type: MediaStreamType::Subtitle,
            language: Some("eng".to_owned()),
            ..Default::default()
        };
        localize_stream(&mut english, &en);
        assert_eq!(english.language.as_deref(), Some("eng"));
    }

    /// Probe output never passes through `stream_to_dto`, yet C# computes
    /// `DisplayTitle` in a getter at serialization (`MediaStream.cs:265-331`).
    /// On the cache-keyed (reduced) path `MediaSourceManager.cs:863-867` has
    /// cleared `Language` by then, so an original audio track's title ends in
    /// " - Original" with no language part, while its probe-stamped
    /// `LocalizedLanguage` stays. Without a reduce the language is kept.
    #[rstest::rstest]
    #[case::reduced(true, "AAC - Stereo - Original", None)]
    #[case::unreduced(false, "English - AAC - Stereo - Original", Some("eng"))]
    fn probed_streams_carry_display_title_from_their_final_state(
        #[case] reduce_streams: bool,
        #[case] expected_title: &str,
        #[case] expected_language: Option<&str>,
    ) {
        let probed = MediaSourceInfo {
            media_streams: vec![
                MediaStream {
                    index: 0,
                    stream_type: MediaStreamType::Video,
                    codec: Some("h264".to_owned()),
                    width: Some(1920),
                    height: Some(1080),
                    ..Default::default()
                },
                MediaStream {
                    index: 1,
                    stream_type: MediaStreamType::Audio,
                    codec: Some("aac".to_owned()),
                    channel_layout: Some("stereo".to_owned()),
                    language: Some("eng".to_owned()),
                    localized_language: Some("English".to_owned()),
                    localized_original: Some("Original".to_owned()),
                    is_original: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut source = MediaSourceInfo::default();
        apply_probed_media_info(&mut source, &probed, reduce_streams);

        let audio = source
            .media_streams
            .iter()
            .find(|s| s.stream_type == MediaStreamType::Audio)
            .unwrap();
        assert_eq!(audio.language.as_deref(), expected_language);
        assert_eq!(audio.localized_language.as_deref(), Some("English"));
        assert_eq!(audio.display_title.as_deref(), Some(expected_title));
        assert!(audio.audio_spatial_format.is_some());

        let video = source
            .media_streams
            .iter()
            .find(|s| s.stream_type == MediaStreamType::Video)
            .unwrap();
        assert!(video.display_title.is_some());
        assert!(video.video_range.is_some() && video.video_range_type.is_some());
    }

    /// The tuner-info fallback (`add_media_info`) serves streams that were
    /// never probed or persisted; their getter members are derived too.
    #[test]
    fn tuner_info_streams_carry_display_title() {
        let mut source = MediaSourceInfo {
            media_streams: vec![MediaStream {
                index: -1,
                stream_type: MediaStreamType::Audio,
                codec: Some("ac3".to_owned()),
                channels: Some(6),
                ..Default::default()
            }],
            ..Default::default()
        };
        add_media_info(&mut source);
        assert_eq!(
            source.media_streams[0].display_title.as_deref(),
            Some("Dolby Digital - 6 ch")
        );
        assert!(source.media_streams[0].audio_spatial_format.is_some());
    }

    /// Dashboard UICulture updates must affect an already-constructed service,
    /// including its derived display titles, on the next media-stream read.
    #[tokio::test]
    async fn saved_ui_culture_updates_stream_labels_without_reconstructing_services() {
        use ferrofin_traits::configuration::ServerConfigurationManager as _;
        let root = tempfile::tempdir().unwrap();
        let configuration = Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(root.path()),
            )
            .await
            .unwrap(),
        );
        let source = Arc::clone(&configuration);
        let localization = crate::localization_manager::LocalizationManager::default()
            .with_ui_culture_source(move || source.snapshot_shared().ui_culture.clone());
        for (culture, expected) in [
            ("de", "Standard"),
            ("fr", "Par défaut"),
            ("xx-YY", "Default"),
            ("", "Default"),
        ] {
            let mut settings = configuration.snapshot();
            settings.ui_culture = culture.into();
            configuration.update_configuration(&settings).await.unwrap();
            let mut audio = MediaStream {
                stream_type: MediaStreamType::Audio,
                codec: Some("aac".into()),
                is_default: true,
                ..Default::default()
            };
            localize_stream(&mut audio, &localization);
            assert_eq!(audio.localized_default.as_deref(), Some(expected));
            assert!(audio.display_title.as_ref().unwrap().contains(expected));
            assert_eq!(
                localization.get_localized_string_for("Default", "de"),
                "Standard"
            );
        }
    }

    /// A source path the stub encoder fails to probe, as ffprobe does an
    /// input it cannot read.
    const UNREADABLE: &str = "http://tuner.example/gone.ts";

    /// A source path the stub encoder finds a container and no stream in.
    const NO_PROGRAMME: &str = "http://tuner.example/idle.ts";

    /// A stub encoder whose probe returns a fixed source (no ffmpeg needed),
    /// without its streams for [`NO_PROGRAMME`], or fails for [`UNREADABLE`].
    pub(super) struct StubEncoder;

    #[async_trait]
    impl MediaEncoder for StubEncoder {
        fn encoder_path(&self) -> String {
            "ffmpeg".to_owned()
        }
        fn probe_path(&self) -> String {
            "ffprobe".to_owned()
        }
        async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn get_media_info(
            &self,
            request: &MediaInfoRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            if request.media_source.path.as_deref() == Some(UNREADABLE) {
                return Err(ServiceError::backend(
                    "ffprobe failed - streams and format are both null",
                ));
            }
            Ok(MediaSourceInfo {
                id: request.media_source.id.clone(),
                path: request.media_source.path.clone(),
                container: Some("mkv".to_owned()),
                media_streams: if request.media_source.path.as_deref() == Some(NO_PROGRAMME) {
                    Vec::new()
                } else {
                    probed_streams()
                },
                ..Default::default()
            })
        }
        async fn extract_audio_image(
            &self,
            _path: &str,
            _image_stream_index: Option<i32>,
        ) -> Result<String, ServiceError> {
            unreachable!("not used in these tests")
        }
        async fn extract_video_image(
            &self,
            _input_file: &str,
            _container: &str,
            _media_source: &MediaSourceInfo,
            _video_stream: &MediaStream,
            _threed_format: Option<ferrofin_model::entities::Video3DFormat>,
            _offset_ticks: Option<i64>,
        ) -> Result<String, ServiceError> {
            unreachable!("not used in these tests")
        }
        fn get_input_argument(&self, input_file: &str, _media_source: &MediaSourceInfo) -> String {
            input_file.to_owned()
        }
        fn get_time_parameter(&self, _ticks: i64) -> String {
            String::new()
        }
        async fn convert_image(
            &self,
            _input_path: &str,
            _output_path: &str,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A config manager whose configuration is the factory default — the
    /// user-data manager needs one, and nothing on the playback-permission path
    /// reads it.
    struct FixedConfig;

    #[async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for FixedConfig {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not used in these tests")
        }
        async fn configuration(
            &self,
        ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
            Ok(Arc::new(
                crate::configuration_manager::default_server_configuration(),
            ))
        }
        async fn update_configuration(
            &self,
            _configuration: &ferrofin_model::configuration::ServerConfiguration,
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

    /// The real user-data manager over the test db — the source of the
    /// `Permissions` rows the playback overwrite reads.
    pub(super) fn user_data_manager(
        db: &Database,
    ) -> Arc<dyn ferrofin_traits::library::UserDataManager> {
        Arc::new(crate::user_data_manager::FerrofinUserDataManager::new(
            db.clone(),
            Arc::new(FixedConfig),
        ))
    }

    pub(super) fn manager(db: &Database) -> FerrofinMediaSourceManager {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinMediaSourceManager::new(
            Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
            Arc::new(FerrofinMediaStreamRepository::new(db.clone())),
            Arc::new(FerrofinMediaAttachmentRepository::new(db.clone())),
            Arc::new(StubEncoder),
        )
    }

    /// Seeds a movie row at `path` carrying `data` (its serialized `Data`).
    async fn seed_strm(db: &Database, id: Uuid, path: &str, data: &str) {
        seed_item(db, id, BaseItemKind::Movie).await;
        let mut entity = crate::test_support::fetch_item(db, id).await;
        entity.path = Some(path.to_owned());
        entity.data = Some(data.to_owned());
        entity.media_type = Some("Video".to_owned());
        crate::test_support::save_item(db, &entity).await;
    }

    /// `BaseItem.GetVersionInfo` copies `Video.Timestamp`, the value the probe
    /// (`ExtractTimestamp`) stored in `Data`, onto every source (gl-2037). For a
    /// row holding no `Timestamp` key, PlaybackInfo reads it from a local TS/M2TS video's
    /// file, before path substitution rewrites the path, judging the container
    /// by the probed one when the item has it; a remote source
    /// (jellyfin/jellyfin#16290), a missing file and the static sources are
    /// never given one that way.
    #[tokio::test]
    async fn playback_reports_a_local_m2ts_sources_transport_stream_timestamp() {
        use ferrofin_model::media_info::TransportStreamTimestamp;
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let mut m2ts = vec![0u8; 197];
        m2ts[..4].copy_from_slice(&[0, 0, 1, 2]);
        m2ts[4] = 0x47;
        m2ts[196] = 0x47;
        let dir = tmp.path().to_string_lossy().into_owned();
        for name in ["clip.m2ts", "clip.mkv", "camera.mts"] {
            std::fs::write(tmp.path().join(name), &m2ts).expect("write clip");
        }
        let mgr = manager(&db).with_configuration(
            crate::test_support::configuration_with_path_substitution(
                tmp.path(),
                &dir,
                "//nas/lib",
            )
            .await,
        );
        let ids: Vec<Uuid> = (0x311..0x318).map(Uuid::from_u128).collect();
        seed_strm(&db, ids[0], &format!("{dir}/clip.m2ts"), "{}").await;
        seed_strm(&db, ids[1], &format!("{dir}/clip.mkv"), "{}").await;
        // AVCHD: the extension is `mts`, the probed container `ts`.
        seed_strm(
            &db,
            ids[2],
            &format!("{dir}/camera.mts"),
            r#"{"Container":"ts"}"#,
        )
        .await;
        seed_strm(&db, ids[3], &format!("{dir}/gone.m2ts"), "{}").await;
        seed_strm(
            &db,
            ids[4],
            &format!("{dir}/remote.strm"),
            r#"{"IsShortcut":true,"ShortcutPath":"https://origin/a.m2ts","Container":"m2ts"}"#,
        )
        .await;
        let user = Uuid::from_u128(0x3FF);
        let played = |id| {
            let mgr = &mgr;
            async move {
                mgr.get_playback_media_sources(id, user, false, true)
                    .await
                    .expect("sources")
                    .remove(0)
            }
        };

        let m2ts = played(ids[0]).await;
        assert_eq!(m2ts.path.as_deref(), Some("//nas/lib/clip.m2ts"));
        assert_eq!(m2ts.timestamp, Some(TransportStreamTimestamp::Valid));
        assert_eq!(
            played(ids[2]).await.timestamp,
            Some(TransportStreamTimestamp::Valid)
        );
        for id in [ids[1], ids[3], ids[4]] {
            assert_eq!(played(id).await.timestamp, None, "{id}");
        }
        let stored = mgr
            .get_static_media_sources(ids[0], false, None)
            .await
            .expect("sources");
        assert_eq!(stored[0].timestamp, None);

        // A probed row's stored value wins over the file's header, everywhere.
        seed_strm(
            &db,
            ids[5],
            &format!("{dir}/clip.m2ts"),
            r#"{"Container":"m2ts","Timestamp":"Zero"}"#,
        )
        .await;
        assert_eq!(
            played(ids[5]).await.timestamp,
            Some(TransportStreamTimestamp::Zero)
        );
        let stored = mgr
            .get_static_media_sources(ids[5], false, None)
            .await
            .expect("sources");
        assert_eq!(stored[0].timestamp, Some(TransportStreamTimestamp::Zero));

        // The null a probe leaves for a header it could not read is its answer:
        // the file, readable now, is not read per request (gl-2040).
        seed_strm(
            &db,
            ids[6],
            &format!("{dir}/clip.m2ts"),
            r#"{"Container":"m2ts","Timestamp":null}"#,
        )
        .await;
        assert_eq!(played(ids[6]).await.timestamp, None);
    }

    /// `GetVersionInfo`'s `Path = enablePathSubstitution ? GetMappedPath(...)`
    /// (`BaseItem.cs:1211`, `:2736`): with substitution asked for, a file
    /// source's path goes through `PathSubstitutions`; a remote source and a
    /// request without substitution keep the stored path.
    #[tokio::test]
    async fn path_substitution_maps_file_sources_only_when_asked() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let mgr = manager(&db).with_configuration(
            crate::test_support::configuration_with_path_substitution(
                tmp.path(),
                "/lib",
                "//nas/lib",
            )
            .await,
        );
        let file = Uuid::from_u128(0x301);
        let remote = Uuid::from_u128(0x302);
        seed_strm(&db, file, "/lib/d.mkv", "{}").await;
        seed_strm(
            &db,
            remote,
            "/lib/a.strm",
            r#"{"IsShortcut":true,"ShortcutPath":"https://origin/a.mp4"}"#,
        )
        .await;
        let path = |id, substitute| {
            let mgr = &mgr;
            async move {
                mgr.get_static_media_sources(id, substitute, None)
                    .await
                    .expect("sources")
                    .remove(0)
                    .path
            }
        };

        assert_eq!(path(file, true).await.as_deref(), Some("//nas/lib/d.mkv"));
        assert_eq!(path(file, false).await.as_deref(), Some("/lib/d.mkv"));
        assert_eq!(
            path(remote, true).await.as_deref(),
            Some("https://origin/a.mp4")
        );
    }

    /// `AttachMediaSourceInfo`'s `InputContainer = mediaSource.Container`,
    /// which `BaseItem.GetVersionInfo` fills with the probed container and
    /// falls back to the extension: a transcode names the probed demuxer for
    /// an `.ogv` holding Ogg and an `.mp4` holding Matroska, the extension for
    /// a file never probed, and a source with no item id or an open live
    /// stream keeps its own container.
    #[tokio::test]
    async fn a_stream_is_read_as_its_probed_container() {
        let db = test_db().await;
        let mgr = manager(&db);
        let ogv = Uuid::from_u128(0x321);
        let mislabelled = Uuid::from_u128(0x322);
        let unprobed = Uuid::from_u128(0x323);
        seed_strm(&db, ogv, "/lib/clip.ogv", r#"{"Container":"ogg"}"#).await;
        seed_strm(&db, mislabelled, "/lib/clip.mp4", r#"{"Container":"mkv"}"#).await;
        seed_strm(&db, unprobed, "/lib/clip.m2t", "{}").await;
        let input = |id| {
            let mgr = &mgr;
            async move {
                let source = mgr
                    .get_stream_media_source(id, None, None, None)
                    .await
                    .expect("source");
                mgr.input_container(&source).await.expect("container")
            }
        };

        assert_eq!(input(ogv).await.as_deref(), Some("ogg"));
        assert_eq!(input(mislabelled).await.as_deref(), Some("mkv"));
        // Upstream's fallback too: an unprobed `.m2t` still names no demuxer.
        assert_eq!(input(unprobed).await.as_deref(), Some("m2t"));
        let not_a_guid = MediaSourceInfo {
            id: Some("tuner-1".to_owned()),
            container: Some("ts".to_owned()),
            ..MediaSourceInfo::default()
        };
        assert_eq!(
            mgr.input_container(&not_a_guid)
                .await
                .expect("channel")
                .as_deref(),
            Some("ts")
        );
        let live = MediaSourceInfo {
            id: Some(ogv.simple().to_string()),
            live_stream_id: Some("live".to_owned()),
            container: Some("ts".to_owned()),
            ..MediaSourceInfo::default()
        };
        assert_eq!(
            mgr.input_container(&live).await.expect("live").as_deref(),
            Some("ts")
        );
    }

    /// `BaseItem.GetVersionInfo`'s shortcut arm: a `.strm` whose `ShortcutPath`
    /// is remote is served from that URL — remote, over its protocol, direct
    /// streamable unless it is a playlist — while a target on the local file
    /// protocol is never followed, and an item that is not a shortcut ignores a
    /// stray `ShortcutPath`.
    #[tokio::test]
    async fn a_remote_shortcut_target_is_the_source_and_a_local_one_never_is() {
        let db = test_db().await;
        let mgr = manager(&db);
        let remote = Uuid::from_u128(0x201);
        let playlist = Uuid::from_u128(0x202);
        let local = Uuid::from_u128(0x203);
        let plain = Uuid::from_u128(0x204);
        seed_strm(
            &db,
            remote,
            "/lib/a.strm",
            r#"{"IsShortcut":true,"ShortcutPath":"https://origin/a.mp4","Container":"mp4"}"#,
        )
        .await;
        seed_strm(
            &db,
            playlist,
            "/lib/b.strm",
            r#"{"IsShortcut":true,"ShortcutPath":"http://origin/b.m3u8"}"#,
        )
        .await;
        seed_strm(
            &db,
            local,
            "/lib/c.strm",
            r#"{"IsShortcut":true,"ShortcutPath":"/etc/passwd"}"#,
        )
        .await;
        seed_strm(
            &db,
            plain,
            "/lib/d.mkv",
            r#"{"ShortcutPath":"http://origin/d.mp4"}"#,
        )
        .await;
        let source = |id| {
            let mgr = &mgr;
            async move {
                mgr.get_static_media_sources(id, false, None)
                    .await
                    .expect("sources")
                    .remove(0)
            }
        };

        let remote = source(remote).await;
        assert_eq!(remote.path.as_deref(), Some("https://origin/a.mp4"));
        assert_eq!(remote.protocol, MediaProtocol::Http);
        assert!(remote.is_remote && remote.supports_direct_stream);
        assert_eq!(remote.container.as_deref(), Some("mp4"));

        let playlist = source(playlist).await;
        assert_eq!(playlist.protocol, MediaProtocol::Http);
        assert!(playlist.is_remote);
        assert!(
            !playlist.supports_direct_stream,
            "an `.m3u8` is not streamed raw"
        );

        for kept in [source(local).await, source(plain).await] {
            assert_eq!(kept.protocol, MediaProtocol::File);
            assert!(!kept.is_remote);
            assert!(kept.path.as_deref().is_some_and(|p| p.starts_with("/lib/")));
        }
    }

    /// `LiveTvMediaSourceProvider`: a library video whose file a capture is
    /// writing plays the growing file through the capture's stream, in place
    /// of its own source, and is not refreshed for its missing streams (its
    /// own sources are `Placeholder` upstream). Once the capture ends it plays
    /// as any video.
    #[tokio::test]
    async fn a_video_being_recorded_plays_the_capture() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x213);
        seed_strm(&db, id, "/rec/News.ts", "{}").await;
        let probed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let probe: RemoteProbe = {
            let probed = Arc::clone(&probed);
            Arc::new(move |path: String| {
                probed.lock().unwrap().push(path);
                Box::pin(async { Ok(()) })
            })
        };
        let user = Uuid::from_u128(0x2FF);
        let recording = manager(&db)
            .with_remote_probe(Arc::clone(&probe))
            .with_live_tv(Arc::new(FakeLiveTv {
                recording: Some("/rec/News.ts".to_owned()),
                ..FakeLiveTv::default()
            }));
        let sources = recording
            .get_playback_media_sources(id, user, true, false)
            .await
            .unwrap();
        assert_eq!(sources.len(), 1, "{sources:?}");
        assert_eq!(sources[0].id.as_deref(), Some("timer-1"));
        assert!(sources[0].encoder_path.is_some() && sources[0].is_infinite_stream);
        assert!(
            probed.lock().unwrap().is_empty(),
            "a growing file is not probed"
        );
        // `GetStreamingState` streams it from the same nil-user playback sources.
        let streamed = recording
            .get_stream_media_source(id, None, None, None)
            .await
            .unwrap();
        assert_eq!(streamed.id.as_deref(), Some("timer-1"));

        let finished = manager(&db)
            .with_remote_probe(probe)
            .with_live_tv(Arc::new(FakeLiveTv::default()));
        let sources = finished
            .get_playback_media_sources(id, user, true, false)
            .await
            .unwrap();
        assert_eq!(sources[0].path.as_deref(), Some("/rec/News.ts"));
        assert!(sources[0].encoder_path.is_none());
        assert_eq!(probed.lock().unwrap().as_slice(), ["/rec/News.ts"]);
        let streamed = finished
            .get_stream_media_source(id, None, None, None)
            .await
            .unwrap();
        assert_eq!(streamed.path.as_deref(), Some("/rec/News.ts"));
        assert!(streamed.encoder_path.is_none());
    }

    /// `GetPlaybackMediaSources`: with a probe allowed, a `.strm` — and a video
    /// with no video stream — is refreshed with the remote probe first and its
    /// sources are read again; with no probe allowed, or a source that already
    /// has its stream, nothing is refreshed.
    #[tokio::test]
    async fn playback_refreshes_a_shortcut_or_a_streamless_item_before_reading_its_sources() {
        let db = test_db().await;
        let strm = Uuid::from_u128(0x211);
        let probed = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let probe: RemoteProbe = {
            let db = db.clone();
            let probed = Arc::clone(&probed);
            Arc::new(move |path: String| {
                let db = db.clone();
                let probed = Arc::clone(&probed);
                Box::pin(async move {
                    probed.lock().unwrap().push(path.clone());
                    // The refresh stores the remote target it read.
                    let mut entity = crate::test_support::fetch_item(&db, strm).await;
                    entity.data = Some(
                        r#"{"IsShortcut":true,"ShortcutPath":"http://origin/a.mp4"}"#.to_owned(),
                    );
                    crate::test_support::save_item(&db, &entity).await;
                    let _ = path;
                    Ok(())
                })
            })
        };
        let mgr = manager(&db).with_remote_probe(probe);
        let streamless = Uuid::from_u128(0x212);
        seed_strm(&db, strm, "/lib/a.strm", r#"{"IsShortcut":true}"#).await;
        seed_strm(&db, streamless, "/lib/b.mkv", "{}").await;
        let user = Uuid::from_u128(0x2FF);

        // No probe allowed: the shortcut is served as it stands.
        let sources = mgr
            .get_playback_media_sources(strm, user, false, false)
            .await
            .unwrap();
        assert_eq!(sources[0].path.as_deref(), Some("/lib/a.strm"));
        assert!(probed.lock().unwrap().is_empty());

        // Allowed: refreshed, then re-read as the remote target.
        let sources = mgr
            .get_playback_media_sources(strm, user, true, false)
            .await
            .unwrap();
        assert_eq!(probed.lock().unwrap().as_slice(), ["/lib/a.strm"]);
        assert_eq!(sources[0].path.as_deref(), Some("http://origin/a.mp4"));
        assert!(sources[0].is_remote);

        // From the caller's row (PlaybackInfo's entry point): the probe still
        // fires, and the sources come from the refreshed row, not the held one.
        let mut held = crate::test_support::fetch_item(&db, strm).await;
        held.data = Some(r#"{"IsShortcut":true}"#.to_owned());
        crate::test_support::save_item(&db, &held).await;
        let sources = mgr
            .get_playback_media_sources_for(&held, None, user, true, false)
            .await
            .unwrap();
        assert_eq!(probed.lock().unwrap().len(), 2);
        assert_eq!(sources[0].path.as_deref(), Some("http://origin/a.mp4"));

        // A video with no video stream is refreshed too; one with a stream is not.
        mgr.get_playback_media_sources(streamless, user, true, false)
            .await
            .unwrap();
        assert_eq!(probed.lock().unwrap().len(), 3);
        FerrofinMediaStreamRepository::new(db.clone())
            .save_media_streams(
                streamless,
                &[ferrofin_db::entities::base_items::MediaStreamInfoEntity {
                    stream_type: 1,
                    codec: Some("h264".to_owned()),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        mgr.get_playback_media_sources(streamless, user, true, false)
            .await
            .unwrap();
        assert_eq!(probed.lock().unwrap().len(), 3, "its stream is present");
    }

    /// `ResolveSymlinkPaths`: playback sources read without path substitution
    /// follow a file link to its final target; with substitution, a link to a
    /// directory, a dangling link or a loop, the path stays as stored.
    #[cfg(unix)]
    #[tokio::test]
    async fn playback_without_path_substitution_reads_a_linked_file_from_its_target() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let real = tmp.path().join("real.mkv");
        std::fs::write(&real, b"x").unwrap();
        let linked = |name: &str, target: &std::path::Path| {
            let link = tmp.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            link.to_str().unwrap().to_owned()
        };
        let hop = linked("hop.mkv", &real);
        let chain = linked("chain.mkv", std::path::Path::new(&hop));
        let folder = linked("folder.mkv", tmp.path());
        let dangling = linked("dangling.mkv", &tmp.path().join("gone.mkv"));
        let looped = linked("loop-a.mkv", &tmp.path().join("loop-b.mkv"));
        linked("loop-b.mkv", std::path::Path::new(&looped));
        let target = std::fs::canonicalize(&real).unwrap();
        let mgr = manager(&db);
        let user = Uuid::from_u128(0x2FF);
        for (n, path, resolved) in [
            (0x221, &chain, target.to_str().unwrap()),
            (0x222, &folder, folder.as_str()),
            (0x223, &dangling, dangling.as_str()),
            (0x224, &looped, looped.as_str()),
        ] {
            let id = Uuid::from_u128(n);
            seed_strm(&db, id, path, "{}").await;
            let sources = |substitute| mgr.get_playback_media_sources(id, user, false, substitute);
            assert_eq!(
                sources(false).await.unwrap()[0].path.as_deref(),
                Some(resolved)
            );
            assert_eq!(
                sources(true).await.unwrap()[0].path.as_deref(),
                Some(path.as_str())
            );
        }
    }

    /// The tuner URL every fake channel plays.
    const FAKE_TUNER_URL: &str = "http://tuner/live.ts";

    /// A Live TV manager that resolves any channel id to a fixed tuner URL, and
    /// records the live-stream ids it was asked to close — as the *tuner side*
    /// sees them, which is the seam the prefix bug hid in.
    #[derive(Default)]
    struct FakeLiveTv {
        closed: std::sync::Mutex<Vec<String>>,
        /// How many consumers to report still watching after each close, in
        /// order (a `false` means "not the last one").
        remaining_consumers: std::sync::Mutex<Vec<bool>>,
        /// Sources every channel offers after its `source-1`, as a tuner
        /// appends its profiles.
        more_sources: Vec<MediaSourceInfo>,
        /// The file a capture is writing, if any.
        recording: Option<String>,
        /// How long the tuner takes to answer an open.
        connect: std::time::Duration,
        /// Whether an opened stream is worth probing, which waits first.
        probes: bool,
    }

    #[async_trait]
    impl ferrofin_traits::stubs::LiveTvManager for FakeLiveTv {
        async fn get_guide_info(&self) -> Result<ferrofin_model::live_tv::GuideInfo, ServiceError> {
            unimplemented!("this fake is never asked for the guide window")
        }
        async fn get_recommended_programs(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
            _options: &ferrofin_traits::options::DtoOptions,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_model::dto::BaseItemDto>,
            ServiceError,
        > {
            unimplemented!("this fake is never asked for recommended programs")
        }
        async fn get_schedules_direct_countries(&self) -> Result<Vec<u8>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_live_tv_info(
            &self,
        ) -> Result<ferrofin_model::live_tv::LiveTvInfo, ServiceError> {
            Ok(ferrofin_model::live_tv::LiveTvInfo::default())
        }
        async fn get_tuner_hosts(
            &self,
        ) -> Result<Vec<ferrofin_model::live_tv::TunerHostInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn save_tuner_host(
            &self,
            info: ferrofin_model::live_tv::TunerHostInfo,
        ) -> Result<ferrofin_model::live_tv::TunerHostInfo, ServiceError> {
            Ok(info)
        }
        fn tuner_host_types(&self) -> Vec<ferrofin_model::dto::NameIdPair> {
            Vec::new()
        }
        async fn discover_tuners(
            &self,
            _discovery_duration_ms: u64,
            _new_devices_only: bool,
        ) -> Result<Vec<ferrofin_model::live_tv::TunerHostInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn delete_tuner_host(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_listing_providers(
            &self,
        ) -> Result<Vec<ferrofin_model::live_tv::ListingsProviderInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn save_listing_provider(
            &self,
            info: ferrofin_model::live_tv::ListingsProviderInfo,
            _validate_login: bool,
            _validate_listings: bool,
        ) -> Result<ferrofin_model::live_tv::ListingsProviderInfo, ServiceError> {
            Ok(info)
        }
        async fn get_lineups(
            &self,
            _provider_id: Option<&str>,
            _provider_type: Option<&str>,
            _country: Option<&str>,
            _location: Option<&str>,
        ) -> Result<Vec<ferrofin_model::dto::NameIdPair>, ServiceError> {
            unimplemented!()
        }
        async fn get_channel_mapping_options(
            &self,
            _provider_id: &str,
        ) -> Result<ferrofin_model::live_tv::ChannelMappingOptionsDto, ServiceError> {
            unimplemented!()
        }
        async fn set_channel_mapping(
            &self,
            _provider_id: &str,
            _tuner_channel_id: &str,
            _provider_channel_id: &str,
        ) -> Result<Option<ferrofin_model::live_tv::TunerChannelMapping>, ServiceError> {
            unimplemented!()
        }
        async fn delete_listing_provider(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_channels(
            &self,
            _query: &ferrofin_traits::stubs::LiveTvChannelQuery,
            _options: &ferrofin_traits::options::DtoOptions,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_model::dto::BaseItemDto>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_channel(
            &self,
            _id: Uuid,
            _user: Option<&ferrofin_db::entities::users::UserEntity>,
            _options: &ferrofin_traits::options::DtoOptions,
        ) -> Result<Option<ferrofin_model::dto::BaseItemDto>, ServiceError> {
            Ok(None)
        }
        async fn get_programs(
            &self,
            _query: &ferrofin_traits::options::InternalItemsQuery,
            _options: &ferrofin_traits::options::DtoOptions,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_model::dto::BaseItemDto>,
            ServiceError,
        > {
            Ok(ferrofin_model::querying::QueryResult::default())
        }
        async fn get_program(
            &self,
            _id: Uuid,
            _user: Option<&ferrofin_db::entities::users::UserEntity>,
            _options: &ferrofin_traits::options::DtoOptions,
        ) -> Result<Option<ferrofin_model::dto::BaseItemDto>, ServiceError> {
            Ok(None)
        }
        async fn reset_tuner(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn refresh_guide(&self) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn live_tv_media_type(&self, _id: Uuid) -> Result<Option<String>, ServiceError> {
            // `LiveTvChannel.MediaType` for a television channel.
            Ok(Some("Video".to_owned()))
        }
        async fn active_recording_paths(&self) -> Result<Vec<String>, ServiceError> {
            Ok(self.recording.iter().cloned().collect())
        }
        async fn get_recording_media_sources(
            &self,
            path: &str,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            Ok(if self.recording.as_deref() == Some(path) {
                vec![MediaSourceInfo {
                    id: Some("timer-1".to_owned()),
                    path: Some(path.to_owned()),
                    encoder_path: Some(
                        "http://127.0.0.1:8096/LiveTv/LiveRecordings/timer-1/stream".to_owned(),
                    ),
                    protocol: MediaProtocol::File,
                    supports_direct_stream: true,
                    supports_transcoding: true,
                    is_infinite_stream: true,
                    ..MediaSourceInfo::default()
                }]
            } else {
                Vec::new()
            })
        }
        async fn get_channel_media_sources(
            &self,
            id: Uuid,
        ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
            let mut sources = vec![MediaSourceInfo {
                id: Some("source-1".to_owned()),
                path: Some(FAKE_TUNER_URL.to_owned()),
                protocol: MediaProtocol::Http,
                requires_opening: true,
                requires_closing: true,
                is_infinite_stream: true,
                open_token: Some(format!("LiveTvChannel_{}_source-1", id.simple())),
                buffer_ms: Some(1500),
                media_streams: vec![
                    ferrofin_model::entities_media::MediaStream {
                        stream_type: MediaStreamType::Video,
                        index: -1,
                        width: Some(1920),
                        ..Default::default()
                    },
                    ferrofin_model::entities_media::MediaStream {
                        stream_type: MediaStreamType::Audio,
                        index: -1,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }];
            sources.extend(self.more_sources.iter().cloned());
            Ok(sources)
        }
        async fn open_channel_stream(
            &self,
            channel_id: Uuid,
            media_source_id: Option<&str>,
        ) -> Result<MediaSourceInfo, ServiceError> {
            tokio::time::sleep(self.connect).await;
            let mut source = self.get_channel_media_sources(channel_id).await?.remove(0);
            source.open_token = None;
            source.path =
                Some("http://server:8096/LiveTv/LiveStreamFiles/uid-1/stream.ts".to_owned());
            source.container = Some("ts".to_owned());
            source.live_stream_id = Some(format!(
                "servicekey_{}",
                media_source_id.unwrap_or("source-1")
            ));
            source.supports_probing = self.probes;
            Ok(source)
        }
        async fn close_channel_stream(&self, live_stream_id: &str) -> Result<bool, ServiceError> {
            self.closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(live_stream_id.to_owned());
            let mut remaining = self
                .remaining_consumers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if remaining.is_empty() {
                Ok(true)
            } else {
                Ok(remaining.remove(0))
            }
        }
        async fn get_timers(
            &self,
        ) -> Result<Vec<ferrofin_model::live_tv::TimerInfoDto>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_timer(
            &self,
            _id: &str,
        ) -> Result<Option<ferrofin_model::live_tv::TimerInfoDto>, ServiceError> {
            Ok(None)
        }
        async fn create_timer(
            &self,
            _timer: ferrofin_model::live_tv::TimerInfoDto,
        ) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        async fn update_timer(
            &self,
            _id: &str,
            _timer: ferrofin_model::live_tv::TimerInfoDto,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn cancel_timer(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_series_timers(
            &self,
            _query: &ferrofin_model::live_tv::SeriesTimerQuery,
        ) -> Result<Vec<ferrofin_model::live_tv::SeriesTimerInfoDto>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_series_timer(
            &self,
            _id: &str,
        ) -> Result<Option<ferrofin_model::live_tv::SeriesTimerInfoDto>, ServiceError> {
            Ok(None)
        }
        async fn create_series_timer(
            &self,
            _timer: ferrofin_model::live_tv::SeriesTimerInfoDto,
        ) -> Result<String, ServiceError> {
            Ok(String::new())
        }
        async fn update_series_timer(
            &self,
            _id: &str,
            _timer: ferrofin_model::live_tv::SeriesTimerInfoDto,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn cancel_series_timer(&self, _id: &str) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// `SortMediaSources` (v10.11.8 MediaSourceManager.cs:479-497), the last
    /// thing `GetPlaybackMediaSources` does. Measured on the parity pair: an
    /// HDHomeRun EXTEND offers seven profiles, and without this Ferrofin
    /// answered them in append order where Jellyfin answers them widest-first,
    /// so `MediaSources[0]` named a different stream on each server.
    #[test]
    fn playback_sources_are_ordered_widest_first_and_lose_placeholders() {
        use ferrofin_model::entities::{MediaStreamType, Video3DFormat, VideoType};
        let src = |name: &str, width: Option<i32>| MediaSourceInfo {
            id: Some(name.to_owned()),
            media_streams: width.map_or_default(|w| {
                vec![ferrofin_model::entities_media::MediaStream {
                    stream_type: MediaStreamType::Video,
                    width: Some(w),
                    ..Default::default()
                }]
            }),
            ..MediaSourceInfo::default()
        };
        // The real HDHomeRun append order, and the widths GetMediaSource gives
        // each profile.
        let mut sources = vec![
            src("heavy", Some(1920)),
            src("internet540", Some(960)),
            src("internet480", Some(848)),
            src("internet360", Some(640)),
            src("internet240", Some(432)),
            src("mobile", Some(1280)),
            src("native", Some(1920)),
            MediaSourceInfo {
                id: Some("placeholder".to_owned()),
                type_: MediaSourceType::Placeholder,
                ..MediaSourceInfo::default()
            },
        ];
        sort_media_sources(&mut sources, Uuid::nil());
        assert_eq!(
            sources
                .iter()
                .map(|s| s.id.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            // Jellyfin's exact answer, measured on the pair. `heavy` before
            // `native` is the STABLE tie-break at 1920, not an accident.
            [
                "heavy",
                "native",
                "mobile",
                "internet540",
                "internet480",
                "internet360",
                "internet240"
            ],
        );

        // The two earlier keys: a `VideoFile` source outranks everything, and a
        // 3D one sinks below a flat one of the same rank — both regardless of
        // width, because they sort BEFORE it.
        let mut ranked = vec![
            src("wide-3d", Some(4096)),
            src("wide-flat", Some(3840)),
            MediaSourceInfo {
                video_type: Some(VideoType::VideoFile),
                ..src("narrow-file", Some(320))
            },
        ];
        ranked[0].video3d_format = Some(Video3DFormat::HalfSideBySide);
        sort_media_sources(&mut ranked, Uuid::nil());
        assert_eq!(
            ranked
                .iter()
                .map(|s| s.id.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            ["narrow-file", "wide-flat", "wide-3d"],
        );
    }

    /// `SortMediaSources(list, preferredId)` (`MediaSourceManager.cs:
    /// 617-642`): the queried version's own source leads, ahead of a wider
    /// one — resuming a 1080p alternate must not hand the client the 4K
    /// primary (upstream `BaseItemTests.
    /// GetMediaSources_DefaultsToTheQueriedVersionsOwnSource`, playback leg).
    #[test]
    fn playback_sources_put_the_queried_version_first() {
        use ferrofin_model::entities::{MediaStreamType, VideoType};
        let alternate = Uuid::from_u128(2);
        let src = |id: Uuid, width: i32| MediaSourceInfo {
            id: Some(id.simple().to_string()),
            video_type: Some(VideoType::VideoFile),
            media_streams: vec![ferrofin_model::entities_media::MediaStream {
                stream_type: MediaStreamType::Video,
                width: Some(width),
                ..Default::default()
            }],
            ..MediaSourceInfo::default()
        };
        let mut sources = vec![
            src(Uuid::from_u128(1), 3840),
            src(alternate, 1920),
            src(Uuid::from_u128(3), 1920),
        ];
        sort_media_sources(&mut sources, alternate);
        assert_eq!(
            sources[0].id.as_deref(),
            Some(alternate.simple().to_string().as_str())
        );
        assert_eq!(
            sources[1].id.as_deref(),
            Some(Uuid::from_u128(1).simple().to_string().as_str()),
            "the rest stay widest first"
        );
    }

    /// `GetPlaybackMediaSources` re-sets `SupportsDirectStream` /
    /// `SupportsTranscoding` on a DYNAMIC source from the requesting user's
    /// policy, AFTER the `SupportsDirectStream(Path, Protocol)` validation
    /// (v10.11.8 Emby.Server.Implementations/Library/MediaSourceManager.cs:204-217).
    ///
    /// This is the arm an HDHomeRun channel lands on: its protocol is `Udp`, so
    /// the validation says false, and Jellyfin still reports it
    /// direct-streamable because `EnablePlaybackRemuxing` is on. Ferrofin never
    /// applied the overwrite at all, which was invisible while every channel
    /// was an HTTP M3U one.
    #[tokio::test]
    async fn a_dynamic_source_takes_its_direct_stream_flag_from_the_user_policy() {
        use ferrofin_db::enums::PermissionKind;
        use ferrofin_traits::library::UserManager as _;

        let db = test_db().await;
        let users = crate::user_manager::FerrofinUserManager::new(db.clone());
        let user = users.create_user("erin").await.expect("create user");
        let user_id = Uuid::parse_str(&user.id).expect("uuid");
        let mgr = manager(&db)
            .with_live_tv(Arc::new(FakeLiveTv::default()))
            .with_user_data(user_data_manager(&db));
        let channel = Uuid::from_u128(0x777);

        // With no user the source stays exactly as the tuner built it — the
        // anonymous path (`GET /Videos/{id}/stream`) reaches this too, and
        // upstream's `if (user is not null)` skips the whole block there.
        let unowned = mgr
            .get_static_media_sources(channel, false, None)
            .await
            .expect("no user");
        assert!(unowned[0].supports_direct_stream && unowned[0].supports_transcoding);

        // A default policy grants both, so both come back true.
        let granted = mgr
            .get_playback_media_sources(channel, user_id, false, false)
            .await
            .expect("granted");
        assert!(granted[0].supports_direct_stream, "EnablePlaybackRemuxing");
        assert!(
            granted[0].supports_transcoding,
            "EnableVideoPlaybackTranscoding"
        );

        // Revoke them and the same source reports false — the overwrite is the
        // policy, not a constant.
        for kind in [
            PermissionKind::EnablePlaybackRemuxing,
            PermissionKind::EnableVideoPlaybackTranscoding,
        ] {
            crate::user_entity_ext::set_permission(&db, &user.id, kind, false)
                .await
                .expect("revoke");
        }
        let revoked = mgr
            .get_playback_media_sources(channel, user_id, false, false)
            .await
            .expect("revoked");
        assert!(!revoked[0].supports_direct_stream);
        assert!(!revoked[0].supports_transcoding);
    }

    /// The same overwrite on a STATIC source — `GetStaticMediaSources`' own
    /// `if (user is not null)` tail (MediaSourceManager.cs:355-372).
    #[tokio::test]
    async fn a_static_video_source_takes_its_flags_from_the_user_policy() {
        use ferrofin_db::enums::PermissionKind;
        use ferrofin_traits::library::UserManager as _;

        let db = test_db().await;
        let users = crate::user_manager::FerrofinUserManager::new(db.clone());
        let user = users.create_user("erin").await.expect("create user");
        let user_id = Uuid::parse_str(&user.id).expect("uuid");
        let id = Uuid::from_u128(0x202);
        // `MediaType` is the only field this arm branches on.
        crate::test_support::seed_video_item(&db, id, BaseItemKind::Movie).await;
        let mgr = manager(&db).with_user_data(user_data_manager(&db));

        let granted = mgr
            .get_playback_media_sources(id, user_id, false, false)
            .await
            .expect("granted");
        assert!(granted[0].supports_direct_stream);
        assert!(granted[0].supports_transcoding);

        crate::user_entity_ext::set_permission(
            &db,
            &user.id,
            PermissionKind::EnablePlaybackRemuxing,
            false,
        )
        .await
        .expect("revoke");
        let revoked = mgr
            .get_playback_media_sources(id, user_id, false, false)
            .await
            .expect("revoked");
        assert!(
            !revoked[0].supports_direct_stream,
            "remuxing revoked must reach a library item too"
        );
        assert!(
            revoked[0].supports_transcoding,
            "video transcoding is a separate permission"
        );
    }

    /// `StreamingHelpers.GetStreamingState` with no `LiveStreamId`: the running
    /// job's source wins, whatever `mediaSourceId` names; without one the
    /// stream reads `GetPlaybackMediaSources(item, null, false, false)`, so a
    /// channel's tuner profiles come widest first (`SortMediaSources`), not in
    /// the order the tuner appended them.
    #[tokio::test]
    async fn a_stream_reads_the_running_jobs_source_else_the_widest_tuner_profile() {
        let db = test_db().await;
        let wide = MediaSourceInfo {
            id: Some("source-uhd".to_owned()),
            path: Some(FAKE_TUNER_URL.to_owned()),
            protocol: MediaProtocol::Http,
            media_streams: vec![ferrofin_model::entities_media::MediaStream {
                stream_type: MediaStreamType::Video,
                width: Some(3840),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mgr = manager(&db).with_live_tv(Arc::new(FakeLiveTv {
            more_sources: vec![wide],
            ..FakeLiveTv::default()
        }));
        let channel = Uuid::from_u128(0x778);
        let streamed = |media_source_id, job: Option<MediaSourceInfo>| {
            let mgr = &mgr;
            async move {
                mgr.get_stream_media_source(channel, media_source_id, None, job.as_ref())
                    .await
                    .expect("source")
                    .id
            }
        };

        assert_eq!(streamed(None, None).await.as_deref(), Some("source-uhd"));
        assert_eq!(
            streamed(Some("source-1"), None).await.as_deref(),
            Some("source-1")
        );
        let running = MediaSourceInfo {
            id: Some("the-jobs".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            streamed(Some("source-1"), Some(running)).await.as_deref(),
            Some("the-jobs")
        );
    }

    /// A nil user is upstream's `null` `User`: `GetStaticMediaSources`'
    /// per-user tail does not run, so an audio item keeps its default-flagged
    /// stream instead of `SetDefaultAudioAndSubtitleStreamIndices`' first one.
    #[tokio::test]
    async fn playback_sources_for_the_nil_user_apply_nothing_per_user() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x779);
        seed_item(&db, id, BaseItemKind::Audio).await;
        let mut row = crate::test_support::fetch_item(&db, id).await;
        row.media_type = Some("Audio".to_owned());
        crate::test_support::save_item(&db, &row).await;
        let audio =
            |stream_index, is_default| ferrofin_db::entities::base_items::MediaStreamInfoEntity {
                stream_index,
                stream_type: 0,
                codec: Some("flac".to_owned()),
                is_default,
                ..Default::default()
            };
        FerrofinMediaStreamRepository::new(db.clone())
            .save_media_streams(id, &[audio(0, false), audio(1, true)])
            .await
            .unwrap();

        let sources = manager(&db)
            .get_playback_media_sources(id, Uuid::nil(), false, false)
            .await
            .unwrap();
        assert_eq!(sources[0].default_audio_stream_index, Some(1));
    }

    #[tokio::test]
    async fn channel_id_resolves_to_an_unopened_tuner_source_with_a_prefixed_open_token() {
        let db = test_db().await;
        let mgr = manager(&db).with_live_tv(Arc::new(FakeLiveTv::default()));
        let channel = Uuid::from_u128(0x777);
        // An id absent from BaseItems falls through to the Live TV channel path.
        let sources = mgr
            .get_static_media_sources(channel, false, None)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1);
        let s = &sources[0];
        assert_eq!(s.path.as_deref(), Some(FAKE_TUNER_URL));
        assert!(s.is_infinite_stream);
        assert!(s.requires_opening, "a tuner source must be opened first");
        // `SetKeyProperties` routes the token back to the Live TV provider.
        let token = s.open_token.as_deref().expect("open token");
        assert_eq!(
            token,
            format!(
                "{}_LiveTvChannel_{}_source-1",
                live_tv_provider_key(),
                channel.simple()
            )
        );
        assert_eq!(
            parse_live_tv_open_token(token),
            Some((channel, Some("source-1".to_owned())))
        );
    }

    #[tokio::test]
    async fn opening_a_live_tv_token_registers_the_stream_and_closing_releases_the_tuner() {
        let db = test_db().await;
        let live_tv = Arc::new(FakeLiveTv::default());
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        let channel = Uuid::from_u128(0x778);
        let token = format!(
            "{}_LiveTvChannel_{}_source-1",
            live_tv_provider_key(),
            channel.simple()
        );

        let opened = mgr
            .open_live_stream(&LiveStreamRequest {
                open_token: Some(token),
                item_id: channel,
                ..Default::default()
            })
            .await
            .expect("open");

        // The live-stream id is prefixed with the provider key, so `Close` and
        // the HLS planner can route it back here.
        let live_id = opened.live_stream_id.clone().expect("live stream id");
        assert_eq!(
            live_id,
            format!("{}_servicekey_source-1", live_tv_provider_key())
        );
        assert!(
            opened
                .path
                .as_deref()
                .expect("path")
                .contains("/LiveTv/LiveStreamFiles/"),
            "the opened source must play from the buffered copy, not the tuner"
        );
        // `AddMediaInfo`: infinite ⇒ no runtime, unknown index ⇒ no default
        // audio stream, and the 1920-wide video gets the 20 Mbit estimate.
        assert_eq!(opened.run_time_ticks, None);
        assert_eq!(opened.default_audio_stream_index, None);
        assert_eq!(opened.default_subtitle_stream_index, None);
        assert_eq!(
            opened.video_stream().and_then(|v| v.bit_rate),
            Some(20_000_000)
        );

        // It is retrievable by its live-stream id until it is closed.
        let fetched = mgr.get_live_stream(&live_id).await.expect("get");
        assert_eq!(fetched.path, opened.path);

        mgr.close_live_stream(&live_id).await.expect("close");
        assert!(mgr.get_live_stream(&live_id).await.is_err());
        // The tuner side keys its streams by the id IT minted — the provider
        // prefix `SetKeyProperties` added here must come back off, or the
        // consumer count never drops and the tuner leaks.
        assert_eq!(
            live_tv
                .closed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_slice(),
            ["servicekey_source-1"],
            "closing must release the tuner-side stream under ITS key"
        );
    }

    #[tokio::test]
    async fn closing_one_of_two_viewers_leaves_the_stream_open() {
        let db = test_db().await;
        let live_tv = Arc::new(FakeLiveTv {
            // The first close is not the last consumer; the second is.
            remaining_consumers: std::sync::Mutex::new(vec![false, true]),
            ..FakeLiveTv::default()
        });
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        let channel = Uuid::from_u128(0x779);
        let opened = mgr
            .open_live_stream(&LiveStreamRequest {
                open_token: Some(format!(
                    "{}_LiveTvChannel_{}_source-1",
                    live_tv_provider_key(),
                    channel.simple()
                )),
                item_id: channel,
                ..Default::default()
            })
            .await
            .expect("open");
        let live_id = opened.live_stream_id.clone().expect("live stream id");

        mgr.close_live_stream(&live_id).await.expect("close");
        assert!(
            mgr.get_live_stream(&live_id).await.is_ok(),
            "the source must survive while another viewer still holds it"
        );
        mgr.close_live_stream(&live_id).await.expect("close");
        assert!(mgr.get_live_stream(&live_id).await.is_err());
    }

    /// A viewer who leaves during the connect, or during the wait before the
    /// probe, never learns the stream's id, so no close is coming from them.
    #[rstest::rstest]
    #[case::connecting(FakeLiveTv { connect: std::time::Duration::from_millis(50), ..Default::default() })]
    #[case::waiting_to_probe(FakeLiveTv { probes: true, ..Default::default() })]
    #[tokio::test]
    async fn an_open_its_viewer_leaves_releases_the_tuner(#[case] live_tv: FakeLiveTv) {
        let db = test_db().await;
        let live_tv = Arc::new(live_tv);
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        leave_while_opening(&mgr, &live_tv).await;
        assert!(mgr.open_streams.lock().expect("lock").is_empty());
    }

    /// One who leaves a channel another viewer watches takes only their own
    /// place on it.
    #[tokio::test]
    async fn an_open_its_viewer_leaves_keeps_the_other_viewers_stream() {
        let db = test_db().await;
        let live_tv = Arc::new(FakeLiveTv {
            connect: std::time::Duration::from_millis(50),
            remaining_consumers: std::sync::Mutex::new(vec![false]),
            ..Default::default()
        });
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        let watched = mgr
            .open_live_stream(&channel_request())
            .await
            .expect("open");
        leave_while_opening(&mgr, &live_tv).await;
        let live_id = watched.live_stream_id.as_deref().expect("live stream id");
        assert_eq!(mgr.get_live_stream(live_id).await.expect("open"), watched);
    }

    fn channel_request() -> LiveStreamRequest {
        LiveStreamRequest {
            open_token: Some(format!(
                "{}_LiveTvChannel_{}_source-1",
                live_tv_provider_key(),
                Uuid::from_u128(0x77A).simple()
            )),
            ..Default::default()
        }
    }

    /// Starts an open, drops it 10 ms later and waits for the tuner's close.
    async fn leave_while_opening(mgr: &FerrofinMediaSourceManager, live_tv: &FakeLiveTv) {
        let request = channel_request();
        let hung_up = tokio::time::timeout(
            std::time::Duration::from_millis(10),
            mgr.open_live_stream(&request),
        );
        assert!(hung_up.await.is_err(), "the open must still be running");

        let closed = || live_tv.closed.lock().expect("lock").clone();
        for _ in 0..1000 {
            if !closed().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(closed(), ["servicekey_source-1"], "the tuner was left open");
    }

    #[tokio::test]
    async fn a_close_under_another_casing_still_reaches_the_tuner() {
        // A client echoes the id back however it likes. Upstream's `_openStreams`
        // holds the stream OBJECT and decrements on it; here the tuner map is
        // keyed by string, so the close has to resolve the caller's spelling
        // back to the id the stream was opened under. Forgetting the source
        // while leaving the tuner handle open is the leak this guards.
        let db = test_db().await;
        let live_tv = Arc::new(FakeLiveTv::default());
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        let channel = Uuid::from_u128(0x77A);
        let opened = mgr
            .open_live_stream(&LiveStreamRequest {
                open_token: Some(format!(
                    "{}_LiveTvChannel_{}_source-1",
                    live_tv_provider_key(),
                    channel.simple()
                )),
                item_id: channel,
                ..Default::default()
            })
            .await
            .expect("open");
        let live_id = opened.live_stream_id.clone().expect("live stream id");

        mgr.close_live_stream(&live_id.to_uppercase())
            .await
            .expect("close");
        // The tuner side saw the id it minted, not the shouted one…
        assert_eq!(
            *live_tv.closed.lock().expect("closed"),
            vec![strip_provider_key(&live_id).to_owned()]
        );
        // …and the source is forgotten either way.
        assert!(mgr.get_live_stream(&live_id).await.is_err());
    }

    /// Upstream's `CloseLiveStream` finds the stream in `_openStreams` or does
    /// nothing. The id the tuner side minted, without the provider key, is not
    /// one of those: a close under it must not take a consumer from a viewer.
    #[tokio::test]
    async fn a_close_naming_no_open_stream_reaches_no_tuner() {
        let db = test_db().await;
        let live_tv = Arc::new(FakeLiveTv::default());
        let mgr = manager(&db).with_live_tv(Arc::clone(&live_tv) as Arc<_>);
        let channel = Uuid::from_u128(0x77B);
        let opened = mgr
            .open_live_stream(&LiveStreamRequest {
                open_token: Some(format!(
                    "{}_LiveTvChannel_{}_source-1",
                    live_tv_provider_key(),
                    channel.simple()
                )),
                item_id: channel,
                ..Default::default()
            })
            .await
            .expect("open");
        let live_id = opened.live_stream_id.clone().expect("live stream id");

        for id in [strip_provider_key(&live_id), "made-up"] {
            mgr.close_live_stream(id).await.expect("close");
        }
        assert_eq!(
            *live_tv.closed.lock().expect("closed"),
            Vec::<String>::new()
        );
        assert!(mgr.get_live_stream(&live_id).await.is_ok());
    }

    #[test]
    fn the_provider_prefix_comes_back_off_a_live_stream_id() {
        let prefixed = format!("{}_servicekey_source-1", live_tv_provider_key());
        assert_eq!(strip_provider_key(&prefixed), "servicekey_source-1");
        // Not ours: left exactly as it came.
        assert_eq!(strip_provider_key("other_thing"), "other_thing");
        assert_eq!(strip_provider_key("plain"), "plain");
    }

    #[test]
    fn a_foreign_open_token_is_not_a_live_tv_one() {
        assert_eq!(parse_live_tv_open_token("nonsense"), None);
        assert_eq!(
            parse_live_tv_open_token(&format!("{}_Movie_abc_def", live_tv_provider_key())),
            None
        );
        assert_eq!(
            parse_live_tv_open_token("deadbeef_LiveTvChannel_abc_def"),
            None
        );
    }

    #[test]
    fn direct_stream_support_follows_the_protocol_and_path() {
        assert!(supports_direct_stream(
            Some("/media/x.mkv"),
            MediaProtocol::File
        ));
        assert!(supports_direct_stream(
            Some("http://tuner/live.ts"),
            MediaProtocol::Http
        ));
        // A playlist is an indirection, not a stream.
        assert!(!supports_direct_stream(
            Some("http://tuner/list.m3u8"),
            MediaProtocol::Http
        ));
        assert!(!supports_direct_stream(None, MediaProtocol::Http));
        assert!(!supports_direct_stream(
            Some("rtsp://tuner/live"),
            MediaProtocol::Rtsp
        ));
    }

    #[test]
    fn the_live_video_bitrate_bands_are_upstreams() {
        assert_eq!(estimated_video_bitrate(3840), Some(30_000_000));
        assert_eq!(estimated_video_bitrate(1920), Some(20_000_000));
        assert_eq!(estimated_video_bitrate(1280), Some(8_000_000));
        assert_eq!(estimated_video_bitrate(720), Some(2_000_000));
        assert_eq!(estimated_video_bitrate(320), None);
    }

    /// A report's media source is resolved from the row the caller read
    /// (upstream's `GetMediaSource(BaseItem item, …)`), not from a second
    /// read of it: the source follows the row it is given (gl-1242).
    #[tokio::test]
    async fn a_reported_media_source_is_found_on_the_row_given() {
        let db = test_db().await;
        let id = Uuid::from_u128(0x103);
        seed_item(&db, id, BaseItemKind::Movie).await;
        let mut row = crate::test_support::fetch_item(&db, id).await;
        row.path = Some("/media/as-read.mkv".to_owned());
        let mgr = manager(&db);
        let own = id.simple().to_string();

        let found = mgr
            .get_media_source(&row, &own, None, false)
            .await
            .expect("lookup")
            .expect("the item's own source");
        assert_eq!(found.id.as_deref(), Some(own.as_str()));
        assert_eq!(found.path.as_deref(), Some("/media/as-read.mkv"));
        assert!(
            mgr.get_media_source(
                &row,
                &Uuid::from_u128(0x104).simple().to_string(),
                None,
                false
            )
            .await
            .expect("lookup")
            .is_none(),
            "an id naming no source is no source"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn static_source_carries_path_and_streams() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let db = test_db().await;
        // Avoid id 1 — it collides with the query translator's placeholder row.
        let id = Uuid::from_u128(0x101);
        seed_item(&db, id, BaseItemKind::Movie).await;
        sqlx::query(
            r#"UPDATE "BaseItems" SET "Path" = '/media/m.mkv', "RunTimeTicks" = 100 WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .execute(db.writer())
        .await
        .expect("set path");
        let mgr = manager(&db);

        let sources = mgr
            .get_static_media_sources(id, false, None)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1);
        // The wire id is the dashless `ToString("N")` form (the row stores it
        // uppercase-hyphenated) — the key clients use for `Trickplay`.
        assert_eq!(
            sources[0].id.as_deref(),
            Some(id.simple().to_string().as_str())
        );
        assert_eq!(sources[0].path.as_deref(), Some("/media/m.mkv"));
        assert_eq!(sources[0].container.as_deref(), Some("mkv"));
        assert_eq!(sources[0].run_time_ticks, Some(100));

        // Link a merged alternate version through the repository: the batch
        // alternates lookup groups it under this primary.
        let alt = BaseItemEntity {
            id: guid_to_db(Uuid::from_u128(0x102)),
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            name: Some("Alt".to_owned()),
            path: Some("/media/alt.mkv".to_owned()),
            media_type: Some("Video".to_owned()),
            primary_version_id: Some(guid_to_db(id)),
            date_modified: Some(chrono::Utc::now()),
            ..Default::default()
        };
        crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone())
            .save_items(std::slice::from_ref(&alt))
            .await
            .expect("save alternate");
        let batch = mgr
            .get_alternate_versions_batch(&[id])
            .await
            .expect("alternates");
        assert_eq!(batch[&id].len(), 1);
        assert_eq!(batch[&id][0].path.as_deref(), Some("/media/alt.mkv"));

        // `Video.GetMediaSources`: either version lists both, its own first,
        // the merged one a `Grouping` source — and playing the alternate by
        // its own id defaults to the alternate's file.
        let alt_id = Uuid::from_u128(0x102);
        let listed = |sources: &[MediaSourceInfo]| -> Vec<(String, MediaSourceType)> {
            sources
                .iter()
                .map(|s| (s.id.clone().unwrap(), s.type_))
                .collect()
        };
        let (p, a) = (id.simple().to_string(), alt_id.simple().to_string());
        assert_eq!(
            listed(&mgr.get_static_media_sources(id, false, None).await.unwrap()),
            [
                (p.clone(), MediaSourceType::Default),
                (a.clone(), MediaSourceType::Grouping)
            ]
        );
        assert_eq!(
            listed(
                &mgr.get_static_media_sources(alt_id, false, None)
                    .await
                    .unwrap()
            ),
            [
                (a.clone(), MediaSourceType::Default),
                (p, MediaSourceType::Grouping)
            ]
        );
        let playback = mgr
            .get_playback_media_sources(alt_id, Uuid::new_v4(), false, false)
            .await
            .unwrap();
        assert_eq!(playback[0].id.as_deref(), Some(a.as_str()));

        // `SetAlternateVersionResumeStates`: for a user part-way through the
        // alternate, the PRIMARY's sources lead with the alternate; asked
        // for the alternate itself, its own source stays first either way.
        let user = Uuid::from_u128(0x103);
        let user_row = crate::test_support::seed_user(&db, user).await;
        let user_data = user_data_manager(&db);
        user_data
            .save_user_data(
                user,
                alt_id,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    playback_position_ticks: Some(50),
                    last_played_date: Some(chrono::Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let mgr = manager(&db).with_user_data(user_data);
        let first = |sources: Vec<MediaSourceInfo>| sources[0].id.clone().unwrap();
        assert_eq!(
            first(
                mgr.get_static_media_sources(id, false, Some(user))
                    .await
                    .unwrap()
            ),
            a
        );
        assert_eq!(
            first(
                mgr.get_playback_media_sources(id, user, false, false)
                    .await
                    .unwrap()
            ),
            a,
            "and it is the default the client plays"
        );
        // The PlaybackInfo handler's form, over the rows it has already read: the same sources.
        let item_row = crate::test_support::fetch_item(&db, id).await;
        assert_eq!(
            mgr.get_playback_media_sources_for(&item_row, Some(&user_row), user, false, false)
                .await
                .unwrap(),
            mgr.get_playback_media_sources(id, user, false, false)
                .await
                .unwrap()
        );
        assert_eq!(
            first(mgr.get_static_media_sources(id, false, None).await.unwrap()),
            id.simple().to_string(),
            "no user, no reordering"
        );
    }

    /// `GetVersionInfo` reports the video's own `VideoType`, `IsoType` and
    /// `Video3DFormat` (`BaseItem.cs:1231-1237`), and names the source after
    /// them (`/DVD`, `/Bluray`, `/3D`).
    #[rstest::rstest]
    #[case::dvd(r#"{"VideoType":"Dvd"}"#, VideoType::Dvd, None, None, "Rip/DVD")]
    #[case::iso(
        r#"{"VideoType":"Iso","IsoType":"BluRay"}"#,
        VideoType::Iso,
        Some(IsoType::BluRay),
        None,
        "Rip/Bluray"
    )]
    #[case::three_d(
        r#"{"VideoType":"VideoFile","Video3DFormat":"HalfSideBySide"}"#,
        VideoType::VideoFile,
        None,
        Some(Video3DFormat::HalfSideBySide),
        "Rip/3D"
    )]
    #[case::none(r"{}", VideoType::VideoFile, None, None, "Rip")]
    fn static_source_reports_the_videos_format(
        #[case] data: &str,
        #[case] video_type: VideoType,
        #[case] iso_type: Option<IsoType>,
        #[case] video3d_format: Option<Video3DFormat>,
        #[case] name: &str,
    ) {
        let item = BaseItemEntity {
            id: "item-1".to_owned(),
            path: Some("/media/Rip".to_owned()),
            media_type: Some("Video".to_owned()),
            data: Some(data.to_owned()),
            ..Default::default()
        };
        let source = FerrofinMediaSourceManager::static_source(&item, Vec::new(), Vec::new());
        assert_eq!(source.video_type, Some(video_type));
        assert_eq!(source.iso_type, iso_type);
        assert_eq!(source.video3d_format, video3d_format);
        assert_eq!(source.name.as_deref(), Some(name));
    }

    #[test]
    fn static_source_fills_video_source_fields() {
        let item = BaseItemEntity {
            id: "item-1".to_owned(),
            name: Some("Movie".to_owned()),
            path: Some("/media/m.mkv".to_owned()),
            media_type: Some("Video".to_owned()),
            run_time_ticks: Some(100),
            date_modified: Some(chrono::Utc::now()),
            ..Default::default()
        };
        // Stream 1 is the default audio track (index 0 is video).
        let streams = vec![
            MediaStream {
                index: 0,
                stream_type: MediaStreamType::Video,
                bit_rate: Some(4_000_000),
                ..MediaStream::default()
            },
            MediaStream {
                index: 1,
                stream_type: MediaStreamType::Audio,
                is_default: true,
                bit_rate: Some(128_000),
                ..MediaStream::default()
            },
        ];

        let source = FerrofinMediaSourceManager::static_source(&item, streams, Vec::new());
        assert_eq!(source.video_type, Some(VideoType::VideoFile));
        assert_eq!(source.default_audio_stream_index, Some(1));
        // Total bitrate = sum of the internal streams.
        assert_eq!(source.bitrate, Some(4_128_000));
        // ETag is a 32-char dashless MD5 hex, stable for the same DateModified.
        let etag = source.e_tag.expect("etag");
        assert_eq!(etag.len(), 32);
        assert!(etag.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(source_etag(&item), etag);
    }

    /// `BaseItem.GetVersionInfo` (v12.2 `BaseItem.cs:1226-1229`): a file source's
    /// `ETag` is `DateModified.Ticks.ToString().GetMD5().ToString("N")`. The first
    /// case is a stream fixture's `DateModified`: Jellyfin 12.2 served a tag starting
    /// `39ef891c` for it, and the full value is that formula computed
    /// independently. An unset `DateModified` is `DateTime.MinValue`, 0 ticks.
    #[rstest::rstest]
    #[case::jellyfin_known_answer(
        chrono::DateTime::from_timestamp(1_788_386_986, 261_738_800),
        "39ef891cc16ec4f86777a8768b4aba77"
    )]
    #[case::unset_is_zero_ticks(None, "543b6ca4c9f21c87d81daf7a932499c0")]
    fn static_source_etag_is_md5_of_date_modified_ticks(
        #[case] date_modified: Option<chrono::DateTime<chrono::Utc>>,
        #[case] expected: &str,
    ) {
        let item = BaseItemEntity {
            id: "a54e1a6d-3bd5-4c6d-9c1b-5b0f4f7f8e21".to_owned(),
            path: Some("/media/stream.mkv".to_owned()),
            media_type: Some("Video".to_owned()),
            date_modified,
            ..Default::default()
        };
        let source = FerrofinMediaSourceManager::static_source(&item, Vec::new(), Vec::new());
        assert_eq!(source.e_tag.as_deref(), Some(expected));
    }

    #[test]
    fn static_source_first_audio_when_none_default() {
        let item = BaseItemEntity {
            id: "item-2".to_owned(),
            media_type: Some("Video".to_owned()),
            ..Default::default()
        };
        let streams = vec![
            MediaStream {
                index: 2,
                stream_type: MediaStreamType::Audio,
                ..MediaStream::default()
            },
            MediaStream {
                index: 3,
                stream_type: MediaStreamType::Audio,
                ..MediaStream::default()
            },
        ];
        let source = FerrofinMediaSourceManager::static_source(&item, streams, Vec::new());
        assert_eq!(source.default_audio_stream_index, Some(2));
    }

    #[test]
    fn static_source_audio_item_has_no_video_type() {
        let item = BaseItemEntity {
            id: "item-3".to_owned(),
            media_type: Some("Audio".to_owned()),
            ..Default::default()
        };
        let source = FerrofinMediaSourceManager::static_source(&item, Vec::new(), Vec::new());
        assert_eq!(source.video_type, None);
    }

    #[tokio::test]
    async fn attachment_batch_maps_rows_to_dtos_per_item() {
        use ferrofin_traits::persistence::MediaAttachmentRepository as _;
        let db = test_db().await;
        let (a, b) = (Uuid::from_u128(0x301), Uuid::from_u128(0x302));
        seed_item(&db, a, BaseItemKind::Movie).await;
        seed_item(&db, b, BaseItemKind::Movie).await;
        FerrofinMediaAttachmentRepository::new(db.clone())
            .save_media_attachments(
                a,
                &[
                    ferrofin_db::entities::base_items::AttachmentStreamInfoEntity {
                        item_id: String::new(),
                        index: 3,
                        codec: Some("ttf".to_owned()),
                        codec_tag: None,
                        comment: None,
                        filename: Some("font.ttf".to_owned()),
                        mime_type: Some("application/x-truetype-font".to_owned()),
                    },
                ],
            )
            .await
            .expect("save");
        let mgr = manager(&db);

        let map = mgr
            .get_media_attachments_batch(&[a, b])
            .await
            .expect("batch");
        assert_eq!(map.len(), 1);
        let dto = &map[&a][0];
        assert_eq!((dto.index, dto.file_name.as_deref()), (3, Some("font.ttf")));
        assert_eq!(
            dto.mime_type.as_deref(),
            Some("application/x-truetype-font")
        );
    }

    #[tokio::test]
    async fn missing_item_yields_no_sources() {
        let db = test_db().await;
        let mgr = manager(&db);
        let sources = mgr
            .get_static_media_sources(Uuid::from_u128(99), false, None)
            .await
            .expect("sources");
        assert!(sources.is_empty(), "{sources:?}");
    }

    /// `GetStaticMediaSources` refuses an item that is not `IHasMediaSources`
    /// with an `ArgumentException`, a 400 (`MediaSourceManager.cs:387-393`),
    /// on every path that reads it: a container, a by-name item, a photo, a
    /// book or a programme gets no source made up from its row. A stock
    /// Jellyfin 12.4 answered 400 for each of the containers and by-name
    /// kinds here, through PlaybackInfo, the static stream and attachments.
    #[tokio::test]
    async fn an_item_that_cannot_have_media_sources_is_refused() {
        let db = test_db().await;
        let mgr = manager(&db);
        let refused = [
            BaseItemKind::Series,
            BaseItemKind::Season,
            BaseItemKind::MusicAlbum,
            BaseItemKind::BoxSet,
            BaseItemKind::CollectionFolder,
            BaseItemKind::Folder,
            BaseItemKind::Genre,
            BaseItemKind::MusicGenre,
            BaseItemKind::MusicArtist,
            BaseItemKind::Person,
            BaseItemKind::Studio,
            BaseItemKind::Year,
            BaseItemKind::Photo,
            BaseItemKind::Book,
            BaseItemKind::LiveTvProgram,
        ];
        let played = [
            BaseItemKind::Movie,
            BaseItemKind::Episode,
            BaseItemKind::Video,
            BaseItemKind::MusicVideo,
            BaseItemKind::Trailer,
            BaseItemKind::Audio,
            BaseItemKind::AudioBook,
        ];
        for (n, kind) in (0x3970_u128..).zip(refused.into_iter().chain(played)) {
            let id = Uuid::from_u128(n);
            seed_item(&db, id, kind).await;
            let answers = [
                mgr.get_static_media_sources(id, false, None).await.err(),
                mgr.get_playback_media_sources(id, Uuid::new_v4(), false, false)
                    .await
                    .err(),
                mgr.get_stream_media_source(id, None, None, None)
                    .await
                    .err(),
            ];
            for answer in answers {
                if refused.contains(&kind) {
                    assert!(
                        matches!(&answer, Some(ServiceError::InvalidInput(m))
                            if m.ends_with(&format!("{id} has no media sources and cannot be played."))),
                        "{kind:?}: {answer:?}"
                    );
                } else {
                    assert!(answer.is_none(), "{kind:?} has a source: {answer:?}");
                }
            }
        }
    }

    /// `OpenLiveStreamInternal` opens only through the provider the token
    /// names (`GetProvider`): a missing or empty token is an
    /// `ArgumentException` upstream, and a whitespace-only token or one naming
    /// no provider opens nothing. No path probes the item instead.
    #[tokio::test]
    async fn an_open_token_naming_no_provider_opens_nothing() {
        let db = test_db().await;
        let mgr = manager(&db).with_live_tv(Arc::new(FakeLiveTv::default()));
        let channel = Uuid::from_u128(7);
        for open_token in [
            None,
            Some(String::new()),
            Some("  ".to_owned()),
            Some(format!("someprovider_LiveTvChannel_{}", channel.simple())),
        ] {
            let request = LiveStreamRequest {
                open_token: open_token.clone(),
                item_id: channel,
                ..Default::default()
            };
            let err = mgr
                .open_live_stream(&request)
                .await
                .expect_err("nothing opens this token");
            assert!(
                matches!(err, ServiceError::InvalidInput(_)),
                "{open_token:?}: {err:?}"
            );
        }
        assert!(
            mgr.open_streams
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "a refused open registers no stream"
        );
    }

    #[tokio::test]
    async fn live_stream_open_get_close_round_trips() {
        let db = test_db().await;
        let mgr = manager(&db).with_live_tv(Arc::new(FakeLiveTv::default()));
        let channel = Uuid::from_u128(7);
        let request = LiveStreamRequest {
            open_token: Some(format!(
                "{}_LiveTvChannel_{}_source-1",
                live_tv_provider_key(),
                channel.simple()
            )),
            item_id: channel,
            ..Default::default()
        };

        let opened = mgr.open_live_stream(&request).await.expect("open");
        let id = opened.live_stream_id.clone().expect("live id");
        assert!(opened.requires_closing);

        let fetched = mgr.get_live_stream(&id).await.expect("get");
        assert_eq!(fetched.live_stream_id, Some(id.clone()));
        // `_openStreams` is an OrdinalIgnoreCase dictionary upstream: a client
        // that echoes the id back upper-cased still finds its stream.
        let shouted = id.to_ascii_uppercase();
        assert_eq!(
            mgr.get_live_stream(&shouted)
                .await
                .expect("get upper-cased")
                .live_stream_id,
            Some(id.clone())
        );

        mgr.close_live_stream(&shouted).await.expect("close");
        assert!(mgr.get_live_stream(&id).await.is_err());
    }

    /// The probe the stub encoder reads off any live stream.
    fn probed_streams() -> Vec<MediaStream> {
        vec![
            MediaStream {
                stream_type: MediaStreamType::Video,
                codec: Some("h264".to_owned()),
                width: Some(1280),
                height: Some(720),
                average_frame_rate: Some(25.0),
                is_avc: Some(false),
                ..Default::default()
            },
            MediaStream {
                stream_type: MediaStreamType::Audio,
                index: 1,
                codec: Some("aac".to_owned()),
                language: Some("eng".to_owned()),
                bit_rate: Some(71_919),
                ..Default::default()
            },
        ]
    }

    /// A server's media-source manager keeping its probes in `dir`.
    fn caching_manager(db: &Database, dir: &std::path::Path) -> FerrofinMediaSourceManager {
        manager(db).with_probe_cache_dir(dir.to_path_buf().into())
    }

    /// The files of a probe cache directory.
    fn probe_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir).map_or_default(|entries| {
            entries
                .map(|entry| entry.expect("entry").path())
                .collect::<Vec<_>>()
        })
    }

    /// Probes the live stream `path` under the cache key `key`: whether it was
    /// answered, and the source after it. [`UNREADABLE`] can only be answered
    /// by a kept probe.
    async fn probe_live(
        mgr: &FerrofinMediaSourceManager,
        path: &str,
        key: &str,
    ) -> (bool, MediaSourceInfo) {
        let mut source = MediaSourceInfo {
            path: Some(path.to_owned()),
            ..Default::default()
        };
        let probed = mgr
            .add_media_info_with_probe(&mut source, Some(key), false)
            .await;
        (probed, source)
    }

    /// `LiveStreamHelper` keeps a probe in a file, so it outlives the server
    /// that made it. "Clean Cache Directory" deletes the file once it is more
    /// than `CACHE_FILE_MAX_AGE` old, and one past that age is not read either.
    #[tokio::test]
    async fn a_live_stream_probe_outlives_a_restart_until_it_ages_out() {
        let db = test_db().await;
        let cache = tempfile::tempdir().expect("dir");
        let dir = cache.path().join("mediainfo");
        let (probed, first) = probe_live(&caching_manager(&db, &dir), "http://t/1.ts", "tok").await;
        assert!(probed);
        assert_eq!(first.container.as_deref(), Some("mkv"));

        let restarted = caching_manager(&db, &dir);
        let (kept, mut again) = probe_live(&restarted, UNREADABLE, "tok").await;
        assert!(kept, "the first server's probe is read, not made again");
        again.path.clone_from(&first.path);
        assert_eq!(again, first, "a kept probe tells what a fresh one does");
        assert!(
            !probe_live(&restarted, UNREADABLE, "other token").await.0,
            "another source is another probe"
        );

        let files = probe_files(&dir);
        assert_eq!(files.len(), 1, "{files:?}");
        let age_to = |age: std::time::Duration| {
            std::fs::File::options()
                .write(true)
                .open(&files[0])
                .and_then(|file| file.set_modified(std::time::SystemTime::now() - age))
                .expect("set mtime");
        };
        let minute = std::time::Duration::from_mins(1);
        age_to(CACHE_FILE_MAX_AGE.saturating_sub(minute));
        assert!(probe_live(&restarted, UNREADABLE, "tok").await.0);
        age_to(CACHE_FILE_MAX_AGE + minute);
        assert!(!probe_live(&restarted, UNREADABLE, "tok").await.0);
        assert!(probe_live(&restarted, "http://t/1.ts", "tok").await.0);
        assert!(
            probe_live(&restarted, UNREADABLE, "tok").await.0,
            "the new probe took the aged-out one's place"
        );
    }

    /// The tuner's URL often carries the provider's credentials. Upstream
    /// writes it to the file with the rest of the probe; nothing reads it back.
    #[tokio::test]
    async fn a_kept_probe_holds_no_tuner_url_and_never_brings_one_back() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("dir");
        let mgr = caching_manager(&db, dir.path());
        assert!(
            probe_live(&mgr, "http://t/live/USER/SECRET/1.ts", "tok")
                .await
                .0
        );
        let files = probe_files(dir.path());
        assert_eq!(files.len(), 1, "{files:?}");
        let kept = std::fs::read_to_string(&files[0]).expect("read");
        assert!(!kept.contains("SECRET"), "{kept}");
        let (_, now) = probe_live(&mgr, "http://t/live/USER/NEW/1.ts", "tok").await;
        assert_eq!(now.path.as_deref(), Some("http://t/live/USER/NEW/1.ts"));
    }

    /// A file cut short, or one with nothing to play in it, is no probe: the
    /// stream is probed and the file written anew.
    #[rstest::rstest]
    #[case::cut_short(r#"{"Container":"ts","MediaStr"#)]
    #[case::empty("")]
    #[case::not_a_probe("{}")]
    #[case::no_streams(r#"{"Container":"ts","MediaStreams":[]}"#)]
    #[tokio::test]
    async fn a_probe_file_that_does_not_read_is_probed_again(#[case] contents: &str) {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("dir");
        let mgr = caching_manager(&db, dir.path());
        assert!(probe_live(&mgr, "http://t/1.ts", "tok").await.0);
        for file in probe_files(dir.path()) {
            std::fs::write(file, contents).expect("spoil");
        }
        assert!(!probe_live(&mgr, UNREADABLE, "tok").await.0);
        assert!(probe_live(&mgr, "http://t/1.ts", "tok").await.0);
        assert!(probe_live(&mgr, UNREADABLE, "tok").await.0);
    }

    /// A probe that found nothing to play is not kept, and neither is one the
    /// cache directory does not take; the open has what was found all the same.
    #[tokio::test]
    async fn a_probe_that_is_not_kept_still_answers_its_open() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("dir");
        let mgr = caching_manager(&db, dir.path());
        let (probed, source) = probe_live(&mgr, NO_PROGRAMME, "tok").await;
        assert!(probed);
        assert_eq!(source.container.as_deref(), Some("mkv"));
        assert_eq!(probe_files(dir.path()), [] as [std::path::PathBuf; 0]);

        let file = dir.path().join("a file, not a directory");
        std::fs::write(&file, "").expect("write");
        let mgr = caching_manager(&db, &file.join("mediainfo"));
        let (probed, source) = probe_live(&mgr, "http://t/1.ts", "tok").await;
        assert!(probed);
        assert_eq!(source.container.as_deref(), Some("mkv"));
        assert_eq!(source.media_streams.len(), 2);
    }

    /// An adopted cache directory: the file Jellyfin 12.4 wrote for a channel
    /// (`testdata/jellyfin_probe.json`, from its container) is found under the
    /// same open token and read.
    #[tokio::test]
    async fn a_probe_file_jellyfin_wrote_is_read() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(
            dir.path().join("ec77895d0bc2f0c6a10b25a3031c13d2.json"),
            include_str!("media_source_manager/testdata/jellyfin_probe.json"),
        )
        .expect("write");
        let (kept, source) = probe_live(
            &caching_manager(&db, dir.path()),
            UNREADABLE,
            "e2329f4997b378e64ccf8fa396deb76e_LiveTvChannel_\
             c2f2b289e7d3810238b6f0e2e3a592d8_7ba654d78865d57a6f9d50a2ca7bcaa4",
        )
        .await;
        assert!(kept);
        assert_eq!(source.path.as_deref(), Some(UNREADABLE));
        assert_eq!(source.container.as_deref(), Some("ts"));
        let streams: Vec<_> = source
            .media_streams
            .iter()
            .map(|s| (s.codec.as_deref(), s.index, s.width, s.bit_rate))
            .collect();
        assert_eq!(
            streams,
            [
                (Some("h264"), -1, Some(1280), Some(8_000_000)),
                (Some("aac"), -1, None, Some(71_919)),
            ]
        );
    }

    /// `OpenLiveStreamInternal` catches a failed probe: the source keeps the
    /// tuner's own info and nothing is cached, so the next open of the token
    /// probes again (gl-1372).
    #[tokio::test]
    async fn a_failed_live_stream_probe_keeps_the_tuners_info_and_caches_nothing() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("dir");
        let mgr = caching_manager(&db, dir.path());
        let tuned = MediaSourceInfo {
            path: Some(UNREADABLE.to_owned()),
            container: Some("ts".to_owned()),
            media_streams: vec![MediaStream {
                stream_type: MediaStreamType::Video,
                index: -1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut source = tuned.clone();
        assert!(
            !mgr.add_media_info_with_probe(&mut source, Some("token"), false)
                .await
        );
        assert_eq!(source.container, tuned.container);
        assert_eq!(source.media_streams, tuned.media_streams);
        assert_eq!(probe_files(dir.path()), [] as [std::path::PathBuf; 0]);
    }
}

/// Transliteration of `MediaSourceManagerTests.SetDefaultAudioStreamIndex_Index_Correct`
/// — the 22 upstream `[InlineData]` cases exercising the `OriginalLanguage` path
/// and regular language-preference fallback in `SetDefaultAudioStreamIndex`.
///
/// The fixture uses the same 6-stream layout as the C# test: one video, five
/// audio tracks (fre/jpn/eng/eng/eng) with varying `is_default`/`is_original`.
#[cfg(test)]
mod audio_stream_index_tests {
    use super::*;
    use ferrofin_model::entities::MediaStreamType;
    use rstest::rstest;

    fn test_user(pref: &str, play_default: bool) -> ferrofin_db::entities::users::UserEntity {
        ferrofin_db::entities::users::UserEntity {
            id: Uuid::new_v4().to_string(),
            audio_language_preference: if pref.is_empty() {
                None
            } else {
                Some(pref.to_owned())
            },
            authentication_provider_id: String::new(),
            cast_receiver_id: None,
            display_collections_view: false,
            display_missing_episodes: false,
            enable_auto_login: false,
            enable_local_password: false,
            enable_next_episode_auto_play: false,
            enable_user_preference_access: true,
            hide_played_in_latest: false,
            internal_id: 0,
            invalid_login_attempt_count: 0,
            last_activity_date: None,
            last_login_date: None,
            login_attempts_before_lockout: None,
            max_active_sessions: 0,
            max_parental_rating_score: None,
            max_parental_rating_sub_score: None,
            must_update_password: false,
            password: None,
            password_reset_provider_id: String::new(),
            play_default_audio_track: play_default,
            remember_audio_selections: true,
            remember_subtitle_selections: true,
            remote_client_bitrate_limit: None,
            row_version: 0,
            subtitle_language_preference: None,
            subtitle_mode: 0,
            sync_play_access: 0,
            username: "test".to_owned(),
            normalized_username: "TEST".to_owned(),
        }
    }

    fn fixture_streams(original_exist: bool) -> Vec<MediaStream> {
        vec![
            MediaStream {
                index: 0,
                stream_type: MediaStreamType::Video,
                is_default: true,
                ..Default::default()
            },
            MediaStream {
                index: 1,
                stream_type: MediaStreamType::Audio,
                language: Some("fre".to_owned()),
                is_default: false,
                is_original: false,
                ..Default::default()
            },
            MediaStream {
                index: 2,
                stream_type: MediaStreamType::Audio,
                language: Some("jpn".to_owned()),
                is_default: true,
                is_original: false,
                ..Default::default()
            },
            MediaStream {
                index: 3,
                stream_type: MediaStreamType::Audio,
                language: Some("eng".to_owned()),
                is_default: false,
                is_original: false,
                ..Default::default()
            },
            MediaStream {
                index: 4,
                stream_type: MediaStreamType::Audio,
                language: Some("eng".to_owned()),
                is_default: false,
                is_original: original_exist,
                ..Default::default()
            },
            MediaStream {
                index: 5,
                stream_type: MediaStreamType::Audio,
                language: Some("eng".to_owned()),
                is_default: true,
                is_original: false,
                ..Default::default()
            },
        ]
    }

    #[rstest]
    #[case(5, "eng", Some("eng"), false, true)]
    #[case(5, "eng", Some("eng"), true, true)]
    #[case(2, "ger", Some("eng"), false, true)]
    #[case(2, "ger", Some("eng"), true, true)]
    #[case(1, "fre", Some("eng"), false, true)]
    #[case(2, "fre", Some("eng"), true, true)]
    #[case(5, "OriginalLanguage", Some("eng"), false, false)]
    #[case(4, "OriginalLanguage", Some("eng"), false, true)]
    #[case(5, "OriginalLanguage", Some("eng"), true, false)]
    #[case(5, "OriginalLanguage", Some("eng"), true, true)]
    #[case(2, "OriginalLanguage", Some("jpn"), true, true)]
    #[case(2, "OriginalLanguage", Some("jpn"), false, true)]
    #[case(2, "OriginalLanguage", Some("jpn,eng"), false, true)]
    #[case(4, "OriginalLanguage", None, false, true)]
    #[case(2, "OriginalLanguage", None, true, true)]
    #[case(4, "OriginalLanguage", Some(""), false, true)]
    #[case(2, "OriginalLanguage", Some(""), false, false)]
    #[case(2, "OriginalLanguage", Some("ger"), false, true)]
    #[case(2, "OriginalLanguage", Some("ger"), false, false)]
    #[case(1, "OriginalLanguage", Some("fre"), false, false)]
    #[case(2, "OriginalLanguage", Some("fre"), true, true)]
    #[case(2, "OriginalLanguage", Some("fre"), true, false)]
    fn audio_index_correct(
        #[case] expected: i32,
        #[case] preferred: &str,
        #[case] original_language: Option<&str>,
        #[case] play_default: bool,
        #[case] original_exist: bool,
    ) {
        let mut source = MediaSourceInfo {
            media_streams: fixture_streams(original_exist),
            ..Default::default()
        };
        let user = test_user(preferred, play_default);

        StreamDefaults::set_default_audio_stream_index(&mut source, None, &user, original_language);

        assert_eq!(
            source.default_audio_stream_index,
            Some(expected),
            "pref={preferred:?}, orig_lang={original_language:?}, play_default={play_default}, orig_exist={original_exist}"
        );
    }

    /// `SetDefaultAudioStreamIndex_VariantPreference_MatchesBaseCodeTrack`
    /// (`MediaSourceManagerTests.cs:154-177` at `060233101d`), then the other
    /// preferences that name a track by another code, a track of each stream
    /// type tagged `track` beside an English default one.
    #[rstest]
    #[case("pt-br", "por")]
    #[case("pob", "por")]
    #[case("frc", "fra")]
    #[case("es-419", "spa")]
    #[case("zh-tw", "chi")]
    #[case("ell", "ell")]
    #[case("gre", "ell")]
    // A sidecar scanned before the parser stored Greek's code.
    #[case("ell", "Greek, Modern (1453-)")]
    fn a_preference_matches_the_tracks_it_means(#[case] preferred: &str, #[case] track: &str) {
        let stream = |index, stream_type, language: &str| MediaStream {
            index,
            stream_type,
            language: Some(language.to_owned()),
            is_default: language == "eng",
            ..Default::default()
        };
        let mut source = MediaSourceInfo {
            media_streams: vec![
                stream(1, MediaStreamType::Audio, "eng"),
                stream(2, MediaStreamType::Audio, track),
                stream(3, MediaStreamType::Subtitle, "eng"),
                stream(4, MediaStreamType::Subtitle, track),
            ],
            ..Default::default()
        };
        let mut user = test_user(preferred, false);
        user.subtitle_language_preference = Some(preferred.to_owned());
        user.subtitle_mode =
            ferrofin_model::configuration::SubtitlePlaybackMode::Always.json_value();
        StreamDefaults::apply(None, &mut source, &user, (None, None), None);
        assert_eq!(source.default_audio_stream_index, Some(2));
        assert_eq!(source.default_subtitle_stream_index, Some(4));
    }
}

/// Transliteration of `MediaSourceManagerTests`'
/// `SetDefaultSubtitleStreamIndex_RememberedSelection_RespectsSubtitleMode`
/// and `SetDefaultSubtitleStreamIndex_OnlyForcedRemembersFullTrackWithNoForcedStream_SelectsNothing`
/// (v12.4, from jellyfin#17998): a remembered subtitle against the user's
/// `SubtitleMode`, read back from the item's saved user data as
/// `SetDefaultAudioAndSubtitleStreamIndices` reads it.
#[cfg(test)]
mod subtitle_stream_index_tests {
    use super::*;
    use crate::test_support::{fetch_item, seed_user, seed_video_item, test_db};
    use ferrofin_model::configuration::SubtitlePlaybackMode;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::library::ReportedStreams;
    use rstest::rstest;

    /// The C# fixture: a video, an English default audio track, an English
    /// default full subtitle (2) and an English forced one (3).
    fn streams() -> Vec<MediaStream> {
        let subtitle = |index, is_default, is_forced| MediaStream {
            index,
            stream_type: MediaStreamType::Subtitle,
            language: Some("eng".to_owned()),
            is_default,
            is_forced,
            ..Default::default()
        };
        vec![
            MediaStream {
                index: 0,
                stream_type: MediaStreamType::Video,
                is_default: true,
                ..Default::default()
            },
            MediaStream {
                index: 1,
                stream_type: MediaStreamType::Audio,
                language: Some("eng".to_owned()),
                is_default: true,
                ..Default::default()
            },
            subtitle(2, true, false),
            subtitle(3, false, true),
        ]
    }

    /// The default subtitle of a movie with `streams` for a user in `mode`
    /// whose playback report remembered subtitle `remembered` on it.
    async fn default_subtitle(
        mode: SubtitlePlaybackMode,
        remembered: i32,
        streams: Vec<MediaStream>,
    ) -> Option<i32> {
        let db = test_db().await;
        let (item_id, user_id) = (Uuid::from_u128(0x0396_0001), Uuid::from_u128(0x0396_0002));
        seed_video_item(&db, item_id, BaseItemKind::Movie).await;
        let mut user = seed_user(&db, user_id).await;
        user.subtitle_mode = mode.json_value();
        user.subtitle_language_preference = Some(String::new());
        user.remember_subtitle_selections = true;
        user.audio_language_preference = Some(String::new());

        let user_data = super::tests::user_data_manager(&db);
        let report = ReportedStreams {
            subtitle_stream_index: Some(remembered),
            remember_audio: true,
            remember_subtitles: true,
            ..Default::default()
        };
        user_data
            .update_play_progress(user_id, item_id, None, report)
            .await
            .unwrap();

        let mgr = super::tests::manager(&db)
            .with_user_data(user_data)
            .with_users(Arc::new(crate::user_manager::FerrofinUserManager::new(
                db.clone(),
            )));
        let mut sources = [MediaSourceInfo {
            media_streams: streams,
            ..Default::default()
        }];
        mgr.set_default_audio_and_subtitle_stream_indices(
            &fetch_item(&db, item_id).await,
            &mut sources,
            user_id,
            Some(&user),
        )
        .await
        .unwrap();
        sources[0].default_subtitle_stream_index
    }

    // A remembered full track must not survive a switch to "only forced" (it
    // falls through to the forced track here); a remembered forced track and
    // "off" still must.
    #[rstest]
    #[case(SubtitlePlaybackMode::OnlyForced, 2, Some(3))]
    #[case(SubtitlePlaybackMode::OnlyForced, 3, Some(3))]
    #[case(SubtitlePlaybackMode::OnlyForced, -1, Some(-1))]
    #[case(SubtitlePlaybackMode::Default, 2, Some(2))]
    #[case(SubtitlePlaybackMode::Always, 2, Some(2))]
    #[case(SubtitlePlaybackMode::Smart, 2, Some(2))]
    #[case(SubtitlePlaybackMode::None, 2, None)]
    #[tokio::test]
    async fn remembered_selection_respects_subtitle_mode(
        #[case] mode: SubtitlePlaybackMode,
        #[case] remembered: i32,
        #[case] expected: Option<i32>,
    ) {
        assert_eq!(
            default_subtitle(mode, remembered, streams()).await,
            expected
        );
    }

    #[tokio::test]
    async fn only_forced_remembering_a_full_track_with_no_forced_stream_selects_nothing() {
        let mut streams = streams();
        // The C# fixture without its forced subtitle (3).
        streams.truncate(3);
        assert_eq!(
            default_subtitle(SubtitlePlaybackMode::OnlyForced, 2, streams).await,
            None
        );
    }
}

/// The version a user is part-way through, through the playback path, and
/// the per-user filter it runs after (`GetStaticMediaSources`,
/// `MediaSourceManager.cs:383-423`, then `GetPlaybackMediaSources`'
/// `preferredId`).
#[cfg(test)]
mod version_resume_tests {
    use super::*;
    use crate::item_repository::FerrofinItemRepository;
    use crate::item_type_lookup::ItemTypeLookup;
    use crate::media_attachment_repository::FerrofinMediaAttachmentRepository;
    use crate::media_stream_repository::FerrofinMediaStreamRepository;
    use crate::test_support::{fetch_item, save_item, seed_item, seed_named_user, test_db};
    use ferrofin_db::Database;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::data::BaseItemKind;

    /// A 4K primary and a 1080p local version, `version` rated
    /// `version_rating` (an official rating, which `IsParentalAllowed`
    /// scores), and `user` part-way through the version.
    async fn group(db: &Database, version_rating: Option<&str>) -> (Uuid, Uuid, Uuid) {
        let (primary, version, user) = (
            Uuid::from_u128(0x7E_0001),
            Uuid::from_u128(0x7E_0002),
            Uuid::from_u128(0x7E_0003),
        );
        for (id, path, width) in [
            (primary, "/m/Heat/Heat.mkv", 3840),
            (version, "/m/Heat/Heat - 1080p.mkv", 1920),
        ] {
            seed_item(db, id, BaseItemKind::Movie).await;
            let mut row = fetch_item(db, id).await;
            row.path = Some(path.to_owned());
            row.media_type = Some("Video".to_owned());
            if id == version {
                row.owner_id = Some(guid_to_db(primary));
                row.primary_version_id = Some(guid_to_db(primary));
                row.official_rating = version_rating.map(str::to_owned);
            } else {
                row.data =
                    Some(r#"{"LocalAlternateVersions":["/m/Heat/Heat - 1080p.mkv"]}"#.to_owned());
            }
            save_item(db, &row).await;
            let stream = ferrofin_model::entities_media::MediaStream {
                stream_type: MediaStreamType::Video,
                width: Some(width),
                ..Default::default()
            };
            FerrofinMediaStreamRepository::new(db.clone())
                .save_media_streams(id, &[stream_dto_to_entity(&guid_to_db(id), &stream)])
                .await
                .unwrap();
        }
        seed_named_user(db, user, "viewer").await;
        restrict_below_r(db, user).await;
        (primary, version, user)
    }

    /// Holds the user below an R rating (score 13).
    async fn restrict_below_r(db: &Database, user: Uuid) {
        use ferrofin_traits::library::UserManager as _;
        let users = crate::user_manager::FerrofinUserManager::new(db.clone());
        let mut row = users.get_user_by_id(user).await.unwrap().unwrap();
        row.max_parental_rating_score = Some(13);
        users.update_user(&row).await.unwrap();
    }

    fn manager(db: &Database) -> FerrofinMediaSourceManager {
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ItemTypeLookup::new());
        FerrofinMediaSourceManager::new(
            Arc::new(FerrofinItemRepository::new(db.clone(), lookup)),
            Arc::new(FerrofinMediaStreamRepository::new(db.clone())),
            Arc::new(FerrofinMediaAttachmentRepository::new(db.clone())),
            Arc::new(super::tests::StubEncoder),
        )
        .with_user_data(super::tests::user_data_manager(db))
        .with_users(Arc::new(crate::user_manager::FerrofinUserManager::new(
            db.clone(),
        )))
        .with_visibility(Arc::new(crate::item_visibility::ItemVisibility::new(
            db.clone(),
            crate::test_support::item_repository_over(db.clone()),
            Arc::new(crate::localization_manager::LocalizationManager::new("US")),
            "/server/data".to_owned(),
        )))
    }

    async fn resume(db: &Database, user: Uuid, item: Uuid) {
        super::tests::user_data_manager(db)
            .save_user_data(
                user,
                item,
                &ferrofin_model::dto::UpdateUserItemDataDto {
                    playback_position_ticks: Some(50),
                    last_played_date: Some(chrono::Utc::now()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    /// Resuming the primary plays the 1080p version the user was part-way
    /// through: it leads the static sources, and so it is the playback
    /// `preferredId`, ahead of the wider primary the width order would put
    /// first.
    #[tokio::test]
    async fn playback_defaults_to_the_version_being_resumed() {
        let db = test_db().await;
        let (primary, version, user) = group(&db, None).await;
        resume(&db, user, version).await;
        let sources = manager(&db)
            .get_playback_media_sources(primary, user, false, false)
            .await
            .unwrap();
        let ids: Vec<String> = sources.iter().map(|s| s.id.clone().unwrap()).collect();
        assert_eq!(
            ids,
            [version.simple().to_string(), primary.simple().to_string()]
        );
    }

    /// A version the user may not see is no source for them, resume point or
    /// not: the primary is the default and the only source.
    #[tokio::test]
    async fn a_hidden_version_is_never_the_default() {
        let db = test_db().await;
        let (primary, version, user) = group(&db, Some("R")).await;
        resume(&db, user, version).await;
        let mgr = manager(&db);
        let sources = mgr
            .get_playback_media_sources(primary, user, false, false)
            .await
            .unwrap();
        let ids: Vec<String> = sources.iter().map(|s| s.id.clone().unwrap()).collect();
        assert_eq!(ids, [primary.simple().to_string()]);
        // Without a user, every version is a source.
        assert_eq!(
            mgr.get_static_media_sources(primary, false, None)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}
