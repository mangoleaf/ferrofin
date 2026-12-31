//! Live TV manager trait.
//!
//! Port of the read/config slice of
//! `MediaBrowser.Controller.LiveTv.ILiveTvManager` plus the tuner-host and
//! listing-provider configuration surface and the DVR timer/series-timer/
//! recording CRUD.
//!
//! Port rules applied: DTO-shaped results reuse `ferrofin-model` DTOs
//! ([`LiveTvInfo`], [`TunerHostInfo`], [`ListingsProviderInfo`],
//! `QueryResult<BaseItemDto>`); identity args are [`uuid::Uuid`]; `Task<T>` →
//! `async fn -> Result<T, ServiceError>`.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::dto::DayOfWeek;
use ferrofin_model::dto::{BaseItemDto, MediaSourceInfo, NameIdPair, SortOrder};
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::live_tv::{
    ChannelMappingOptionsDto, ChannelType, DayPattern, GuideInfo, ItemSortBy, KeepUntil,
    ListingsProviderInfo, LiveTvInfo, RecordingStatus, SeriesTimerInfoDto, TimerInfoDto,
    TimerQuery, TunerChannelMapping, TunerHostInfo,
};
use ferrofin_model::querying::QueryResult;

use crate::error::ServiceError;
use crate::options::{DtoOptions, InternalItemsQuery};
use crate::tasks::TaskProgress;

/// The channel-list query `GET /LiveTv/Channels` binds.
///
/// Port of `MediaBrowser.Model.LiveTv.LiveTvChannelQuery`, with the C# `UserId`
/// resolved to the requesting user's row (the crate-wide `User` → [`UserEntity`]
/// rule) — the user drives the favorite/like filters, favorite-first sorting,
/// the projected `UserData` and the parental restrictions that filter the
/// lineup.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // one field per upstream query property
pub struct LiveTvChannelQuery {
    /// Restrict to one channel type (TV or Radio).
    pub channel_type: Option<ChannelType>,
    /// The requesting user, if any.
    pub user: Option<Arc<UserEntity>>,
    /// The index of the first record to return.
    pub start_index: Option<i32>,
    /// The maximum number of records to return.
    pub limit: Option<i32>,
    /// Restrict to channels the user has (not) favourited.
    pub is_favorite: Option<bool>,
    /// Restrict to channels the user has (not) liked (a rating at or above
    /// upstream's `UserItemData.MinLikeValue` of 6.5).
    pub is_liked: Option<bool>,
    /// Restrict to channels the user has (not) disliked. Accepted but never
    /// applied — upstream's `GetInternalChannels` drops it on the floor too.
    pub is_disliked: Option<bool>,
    /// Whether favourited/liked channels sort first.
    pub enable_favorite_sorting: bool,
    /// Restrict to movie channels.
    pub is_movie: Option<bool>,
    /// Restrict to series channels.
    pub is_series: Option<bool>,
    /// Restrict to news channels.
    pub is_news: Option<bool>,
    /// Restrict to kids' channels.
    pub is_kids: Option<bool>,
    /// Restrict to sports channels.
    pub is_sports: Option<bool>,
    /// The requested sort columns, in order.
    pub sort_by: Vec<ItemSortBy>,
    /// The sort order applied to every [`Self::sort_by`] column.
    pub sort_order: Option<SortOrder>,
    /// Whether each channel DTO carries its currently-airing programme.
    pub add_current_program: bool,
}

/// The buffered file behind an open tuner live stream.
///
/// Port of what `LiveStream.GetStream()` opens: the `{transcode}/{uniqueId}.ts`
/// file the tuner copy task writes, plus the instant the stream was opened.
/// Upstream seeks a reader that arrives more than [`TAIL_SEEK_AFTER_SECONDS`]
/// late to [`TAIL_SEEK_BYTES`] from the end, so it joins the broadcast live
/// instead of replaying the buffer from the start.
#[derive(Debug, Clone)]
pub struct LiveStreamFile {
    /// The temp file the copy task appends tuner bytes to.
    pub path: std::path::PathBuf,
    /// When the stream was opened (C# `ILiveStream.DateOpened`).
    pub opened_at: DateTime<Utc>,
}

/// How stale an open live stream must be before a new reader starts at the tail
/// rather than the head of the buffer (C# `LiveStream.GetStream`'s
/// `(DateTime.UtcNow - DateOpened).TotalSeconds > 10`).
pub const TAIL_SEEK_AFTER_SECONDS: i64 = 10;

/// How far from the end of the buffer such a late reader starts, in bytes (C#
/// `LiveStream.GetStream`'s `TrySeek(stream, -20000)`).
pub const TAIL_SEEK_BYTES: i64 = 20_000;

/// The service name Jellyfin's built-in Live TV service reports.
///
/// Port of `DefaultLiveTvService.ServiceName`; it is what every timer, series
/// timer and channel carries as `ServiceName`.
pub const LIVE_TV_SERVICE_NAME: &str = "Emby";

/// The salt every internal Live TV id derivation appends before hashing.
///
/// Port of `LiveTvDtoService.InternalVersionNumber` (v10.11.8
/// `LiveTvDtoService.cs:28`).
pub const LIVE_TV_INTERNAL_VERSION_NUMBER: &str = "4";

/// The internal id `LiveTvDtoService` derives for a series timer with the given
/// external id.
///
/// Port of `LiveTvDtoService.GetInternalSeriesTimerId` (v10.11.8
/// `LiveTvDtoService.cs:417-421`):
/// `(ServiceName + externalId + InternalVersionNumber).ToLowerInvariant().GetMD5()`.
#[must_use]
pub fn internal_series_timer_id(external_id: &str) -> String {
    ferrofin_common::extensions::get_md5(&ferrofin_util::string_extensions::lower_invariant(
        &format!("{LIVE_TV_SERVICE_NAME}{external_id}{LIVE_TV_INTERNAL_VERSION_NUMBER}"),
    ))
    .simple()
    .to_string()
}

/// The internal id `LiveTvDtoService` derives for a recording timer with the
/// given external id.
///
/// Port of `LiveTvDtoService.GetInternalTimerId` (v10.11.8
/// `LiveTvDtoService.cs:410-415`). It is the same
/// `(ServiceName + externalId + InternalVersionNumber).ToLowerInvariant().GetMD5()`
/// derivation [`internal_series_timer_id`] uses — upstream keeps them as two
/// methods because they are called from two different paths, and so do we.
#[must_use]
pub fn internal_timer_id(external_id: &str) -> String {
    internal_series_timer_id(external_id)
}

/// The defaults a new timer starts from, before any programme is applied.
///
/// Port of `DefaultLiveTvService.GetNewTimerDefaultsAsync` +
/// `LiveTvManager.GetNewTimerDefaultsInternal`: record at any time on this
/// channel only, new episodes only, every day of the week, keep until deleted,
/// and the configured padding (which the caller supplies, since only the real
/// manager can read it).
#[must_use]
pub fn new_timer_defaults(
    pre_padding_seconds: i32,
    post_padding_seconds: i32,
) -> SeriesTimerInfoDto {
    let record_new_only = true;
    SeriesTimerInfoDto {
        base: ferrofin_model::live_tv::BaseTimerInfoDto {
            // `LiveTvManager.GetNewTimerDefaultsInternal` nulls
            // `SeriesTimerInfo.Id`, but `LiveTvDtoService.GetSeriesTimerInfoDto`
            // then derives the DTO id from it unconditionally
            // (`GetInternalSeriesTimerId(info.Id).ToString("N")`), so the empty
            // external id hashes to one fixed value — not null, and not
            // per-instance.
            id: Some(internal_series_timer_id("")),
            type_: Some("SeriesTimer".to_owned()),
            service_name: Some(LIVE_TV_SERVICE_NAME.to_owned()),
            pre_padding_seconds: pre_padding_seconds.max(0),
            post_padding_seconds: post_padding_seconds.max(0),
            keep_until: KeepUntil::UntilDeleted,
            // C# never assigns Start/End on the defaults path, so the CLR
            // `DateTime` default is what serializes — `0001-01-01T00:00:00Z`,
            // NOT the Unix epoch that `chrono`'s `Default` would give.
            start_date: ferrofin_model::json::datetime::dotnet_min(),
            end_date: ferrofin_model::json::datetime::dotnet_min(),
            ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
        },
        record_any_channel: false,
        record_any_time: true,
        record_new_only,
        skip_episodes_in_library: record_new_only,
        days: vec![
            DayOfWeek::Sunday,
            DayOfWeek::Monday,
            DayOfWeek::Tuesday,
            DayOfWeek::Wednesday,
            DayOfWeek::Thursday,
            DayOfWeek::Friday,
            DayOfWeek::Saturday,
        ],
        day_pattern: Some(DayPattern::Daily),
        ..SeriesTimerInfoDto::default()
    }
}

/// Selects the timers a [`TimerQuery`] asks for, in start-date order.
///
/// Port of `LiveTvManager.GetTimersInternal`: the service hands back every
/// timer and the manager filters and orders them in memory, so this is the
/// whole implementation rather than a fallback.
#[must_use]
pub fn filter_timers(timers: Vec<TimerInfoDto>, query: &TimerQuery) -> Vec<TimerInfoDto> {
    use ferrofin_util::guid_extensions::parse_dotnet_guid;
    let matches_opt = |wanted: Option<&str>, actual: Option<&str>| match wanted
        .map(str::trim)
        .filter(|w| !w.is_empty())
    {
        Some(wanted) => actual.is_some_and(|a| a.eq_ignore_ascii_case(wanted)),
        None => true,
    };
    let mut selected: Vec<TimerInfoDto> = timers
        .into_iter()
        .filter(|timer| {
            // `IsActive` is "recording right now"; `IsScheduled` is "not yet
            // started" — upstream compares the status, not the clock.
            query
                .is_active
                .is_none_or(|active| (timer.status == RecordingStatus::InProgress) == active)
                && query
                    .is_scheduled
                    .is_none_or(|scheduled| (timer.status == RecordingStatus::New) == scheduled)
                // Clients echo back whatever spelling they were given, so the
                // comparison is on the parsed guid, not its text.
                && query
                    .channel_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .is_none_or(|wanted| {
                        parse_dotnet_guid(wanted).is_some_and(|wanted| wanted == timer.base.channel_id)
                    })
                // `new Guid(query.SeriesTimerId)`, against the timer's.
                && query
                    .series_timer_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none_or(|wanted| {
                        parse_dotnet_guid(wanted).is_some_and(|wanted| {
                            timer.series_timer_id.as_deref().and_then(parse_dotnet_guid)
                                == Some(wanted)
                        })
                    })
                && matches_opt(query.id.as_deref(), timer.base.id.as_deref())
        })
        .collect();
    selected.sort_by_key(|timer| timer.base.start_date);
    selected
}

/// The Live TV manager.
///
/// Port of `ILiveTvManager` (read + configuration slice).
#[async_trait]
pub trait LiveTvManager: Send + Sync {
    /// Gets top-level Live TV service/status information.
    async fn get_live_tv_info(&self) -> Result<LiveTvInfo, ServiceError>;

    /// Lists the configured M3U tuner hosts.
    async fn get_tuner_hosts(&self) -> Result<Vec<TunerHostInfo>, ServiceError>;

    /// Saves (adds or updates) a tuner host, returning the stored value with its
    /// assigned id.
    ///
    /// Fails with [`ServiceError::NotFound`] when no registered tuner backend
    /// claims `info.Type` — `TunerHostManager.SaveTunerHost` (v10.11.8
    /// TunerHostManager.cs:60-69) throws `ResourceNotFoundException` there.
    async fn save_tuner_host(&self, info: TunerHostInfo) -> Result<TunerHostInfo, ServiceError>;

    /// The tuner-host kinds this server supports, ordered by display name.
    ///
    /// Port of `ITunerHostManager.GetTunerHostTypes` (v10.11.8
    /// TunerHostManager.cs:52-58) — the projection of every registered,
    /// supported `ITunerHost`. Synchronous because it reads a fixed collection,
    /// not configuration.
    fn tuner_host_types(&self) -> Vec<NameIdPair>;

    /// Scans the network for tuner devices, giving each backend
    /// `discovery_duration_ms` to answer.
    ///
    /// Port of `ITunerHostManager.DiscoverTuners(newDevicesOnly)` (v10.11.8
    /// TunerHostManager.cs:102-121). An empty list is a legitimate answer — it
    /// is what a network with no tuner on it looks like.
    ///
    /// `new_devices_only` is the controller's `?newDevicesOnly=` flag: when
    /// set, a discovered device whose `DeviceId` is already on a configured
    /// tuner host is dropped, so the dashboard's "Detect my devices" offers
    /// only tuners that are not already added.
    async fn discover_tuners(
        &self,
        discovery_duration_ms: u64,
        new_devices_only: bool,
    ) -> Result<Vec<TunerHostInfo>, ServiceError>;

    /// Deletes the tuner host with the given id (and its cached channels).
    async fn delete_tuner_host(&self, id: &str) -> Result<(), ServiceError>;

    /// Lists the configured listing providers (XMLTV and Schedules Direct).
    async fn get_listing_providers(&self) -> Result<Vec<ListingsProviderInfo>, ServiceError>;

    /// Saves (adds or updates) a listing provider, returning the stored value
    /// with its assigned id.
    ///
    /// Port of `ListingsManager.SaveListingProvider(info, validateLogin,
    /// validateListings)`: the backend registered for `info.Type` validates the
    /// info first. XMLTV checks that a local path names a file; Schedules Direct
    /// resets its error state, then logs in (`validate_login`) and adds the
    /// chosen lineup to the account (`validate_listings`).
    ///
    /// # Errors
    ///
    /// An unknown or missing `Type` and a missing XMLTV file are
    /// [`ServiceError::NotFound`]; a missing required field is
    /// [`ServiceError::InvalidInput`]; a Schedules Direct login that fails is
    /// [`ServiceError::Unauthorized`].
    async fn save_listing_provider(
        &self,
        info: ListingsProviderInfo,
        validate_login: bool,
        validate_listings: bool,
    ) -> Result<ListingsProviderInfo, ServiceError>;

    /// Deletes the listing provider with the given id.
    async fn delete_listing_provider(&self, id: &str) -> Result<(), ServiceError>;

    /// The lineups a listings provider offers.
    ///
    /// Port of `ListingsManager.GetLineups`. `provider_id` names a configured
    /// provider; when it is absent or names none, the C# `GetProvider` /
    /// `FirstOrDefault(...) ?? throw` pair raises `ResourceNotFoundException`,
    /// so the answer here is [`ServiceError::NotFound`] (HTTP `404`).
    async fn get_lineups(
        &self,
        provider_id: Option<&str>,
        provider_type: Option<&str>,
        country: Option<&str>,
        location: Option<&str>,
    ) -> Result<Vec<NameIdPair>, ServiceError>;

    /// The tuner-channel ↔ provider-channel matching state for one listings
    /// provider — what the dashboard's channel-mapping dialog renders.
    ///
    /// Port of `ListingsManager.GetChannelMappingOptions`. An unresolvable
    /// `provider_id` is [`ServiceError::NotFound`]; upstream's unguarded
    /// `.First(...)` throws `InvalidOperationException` (HTTP `500`) there,
    /// which is a bug, not a contract.
    async fn get_channel_mapping_options(
        &self,
        provider_id: &str,
    ) -> Result<ChannelMappingOptionsDto, ServiceError>;

    /// Maps one tuner channel onto one provider channel, returning that
    /// channel's recomputed mapping row.
    ///
    /// Port of `ListingsManager.SetChannelMapping`: a pair whose two ids are
    /// equal is the "unmap" gesture (the existing pair is removed and no new
    /// one stored). The mapping only MOVES listings once the guide has been
    /// rebuilt through it, and — as upstream — that rebuild is the queued
    /// refresh task's work, not this call's: the caller queues it
    /// (`CancelIfRunningAndQueue<RefreshGuideScheduledTask>()`), and the row
    /// returned here is computed from the saved configuration either way.
    ///
    /// `Ok(None)` is a pair stored for a tuner channel id no lineup channel
    /// has. Upstream queues the refresh there too (the pair can still move a
    /// channel matched by its number or tuner channel id) and only then
    /// throws from `.First(...)`; an `Err` comes before the refresh is due.
    async fn set_channel_mapping(
        &self,
        provider_id: &str,
        tuner_channel_id: &str,
        provider_channel_id: &str,
    ) -> Result<Option<TunerChannelMapping>, ServiceError>;

    /// Queries Live TV channels as `BaseItemDto`s (`Type = "TvChannel"`).
    ///
    /// Port of `GetInternalChannels` + the controller's projection: the query's
    /// filters/sort/paging apply, the DTOs project through the DTO service with
    /// the list-path `RemoveFields` strip, and each carries its channel info
    /// (and current programme when `query.add_current_program`).
    async fn get_channels(
        &self,
        query: &LiveTvChannelQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError>;

    /// Gets a single channel by id, or `None` when it is unknown.
    ///
    /// Port of `LiveTvController.GetChannel`'s projection: all requested fields
    /// survive (no list-path strip), with `user` driving `UserData`.
    async fn get_channel(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
        options: &DtoOptions,
    ) -> Result<Option<BaseItemDto>, ServiceError>;

    /// Queries Live TV programs (EPG entries) as `BaseItemDto`s
    /// (`Type = "LiveTvProgram"`).
    async fn get_programs(
        &self,
        query: &InternalItemsQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError>;

    /// Queries the "recommended"/"On Now" program list.
    ///
    /// Port of `LiveTvManager.GetRecommendedProgramsAsync`. The contract:
    /// implementations delegate to [`Self::get_programs`] unless
    /// `is_airing == Some(true)`, and otherwise force a StartDate-ascending
    /// fetch of `max(limit * 4, 200)` rows, rank each start-date's airings by
    /// the recommendation score (live, non-repeat series, and the caller's
    /// channel likes/favourite/play count), take `limit`, and report the
    /// fetched pool size as the total.
    async fn get_recommended_programs(
        &self,
        query: &InternalItemsQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError>;

    /// Gets a single program by id, or `None` when it is unknown.
    ///
    /// Port of `LiveTvManager.GetProgram(id, ct, user)`. The contract:
    /// implementations project the full requested field set and apply the
    /// programme/recording post-passes, with `user` driving `UserData`.
    async fn get_program(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
        options: &DtoOptions,
    ) -> Result<Option<BaseItemDto>, ServiceError>;

    /// Resets the tuner backing the given channel/recording id.
    async fn reset_tuner(&self, id: &str) -> Result<(), ServiceError>;

    /// Whether any tuner host is configured — the synchronous fact the
    /// "Refresh Guide" task's hidden rule reads (C# `IsHidden =>
    /// Services.Count == 1 && TunerHosts.Length == 0`, and a stock server has
    /// exactly one service). Defaults to `false`; the real manager maintains
    /// a flag on tuner-host save/delete and seeds it on the first read.
    fn has_tuner_hosts(&self) -> bool {
        false
    }

    /// Refreshes the channel lineup and guide by fetching every configured
    /// tuner host (M3U) and listing provider (XMLTV) and rewriting the cache.
    ///
    /// Port of `GuideManager.RefreshGuide`, i.e. the body of upstream's
    /// `RefreshGuideScheduledTask`. It is the TASK's work: a configuration write
    /// queues the task and returns (`handlers::live_tv::queue_guide_refresh`)
    /// rather than awaiting it, because the fetches are third-party network I/O
    /// and an admin request must not hang on them. The task itself calls
    /// [`refresh_guide_until`](Self::refresh_guide_until).
    async fn refresh_guide(&self) -> Result<(), ServiceError>;

    /// [`refresh_guide`](Self::refresh_guide) for the "Refresh Guide" task,
    /// which shows its progress and can be stopped:
    /// `GuideManager.RefreshGuide(progress, cancellationToken)`. `run` carries
    /// both. The refresh reports through it where upstream's
    /// `RefreshChannelsInternal` does (10, 15 once the channel items are
    /// stored, a share of the remaining 85 after each channel's programmes,
    /// then 100). Its token is checked where upstream checks its own (before
    /// each service, each channel item and each channel's programmes), and
    /// ends the tuner and listings fetches upstream hands its token to.
    ///
    /// Returns whether the refresh ran to its end: `false` when the token
    /// ended it, upstream's `OperationCanceledException`. What it wrote before
    /// the stop stays, and the next refresh writes the rest.
    ///
    /// The default runs the whole refresh, for an implementation with nothing
    /// to report or stop inside; the real manager overrides it.
    async fn refresh_guide_until(&self, run: &TaskProgress) -> Result<bool, ServiceError> {
        let _ = run;
        self.refresh_guide().await.map(|()| true)
    }

    /// The guide's advertised date range.
    ///
    /// Port of `IGuideManager.GetGuideInfo`: `now .. now + GuideDays`, where
    /// `GuideDays` is the dashboard's Live TV setting clamped to `1..=14`. It
    /// lives on the manager rather than in the handler because it must be the
    /// same day count the guide *ingest* window uses — advertising a range the
    /// stored guide does not cover is how a client ends up scrolling into an
    /// empty week.
    async fn get_guide_info(&self) -> Result<GuideInfo, ServiceError>;

    /// Stamps the Live-TV-only fields onto already-projected channel DTOs,
    /// matching each by its own `Id`.
    ///
    /// Port of `ILiveTvManager.AddChannelInfo` (v10.11.8
    /// src/Jellyfin.LiveTv/LiveTvManager.cs:954-1010): `Number`,
    /// `ChannelNumber`, `ChannelType`, the `ExternalServiceId` provider id and
    /// — when `options.add_current_program` — the airing `CurrentProgram`.
    /// Upstream calls it from **`DtoService` itself** (Emby.Server.Implementations/
    /// Dto/DtoService.cs:192 and :203, dispatching on `item is LiveTvChannel`),
    /// which is why an ordinary `GET /Items/{id}` of a channel comes back with
    /// its channel number: the post-pass is part of projecting a channel, not
    /// part of the Live TV routes.
    ///
    /// Ids that are not channels are left untouched, so a mixed page is safe to
    /// hand over whole.
    ///
    /// The default does nothing — the "no Live TV configured" state.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn add_channel_info(
        &self,
        dtos: &mut [BaseItemDto],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<(), ServiceError> {
        let _ = (dtos, options, user);
        Ok(())
    }

    /// Stamps the Live-TV-only fields onto already-projected guide programme
    /// DTOs, matching each by its own `Id`.
    ///
    /// Port of `ILiveTvManager.AddInfoToProgramDto` (v10.11.8
    /// src/Jellyfin.LiveTv/LiveTvManager.cs:535-576): `StartDate`,
    /// `EpisodeTitle` and the true-only airing flags always, the owning
    /// channel's `ChannelName`/`MediaType`/`ChannelNumber` only when
    /// `ItemFields.ChannelInfo` or `ItemFields.ChannelImage` was asked for, and
    /// then the `AddRecordingInfo` pass that links an airing to the timer
    /// recording it.
    ///
    /// The sibling of [`Self::add_channel_info`], and called from the same
    /// place: `DtoService` buckets `item is LiveTvProgram` while projecting a
    /// page and hands the bucket over (Emby.Server.Implementations/Dto/
    /// DtoService.cs:168-192 and :201-207). That is why an ordinary
    /// `GET /Items/{id}` of an airing comes back with its start date and
    /// channel name — the post-pass belongs to projecting a programme, not to
    /// the `/LiveTv/*` routes.
    ///
    /// Ids that are not programmes are left untouched, so a mixed page is safe
    /// to hand over whole.
    ///
    /// The default does nothing — the "no Live TV configured" state.
    ///
    /// # Errors
    ///
    /// [`ServiceError::Backend`] on a storage failure.
    async fn add_info_to_program_dto(
        &self,
        dtos: &mut [BaseItemDto],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<(), ServiceError> {
        let _ = (dtos, options, user);
        Ok(())
    }

    // ---- live streams ----------------------------------------------------

    /// The playable media sources for a Live TV channel, or empty when the id
    /// is not a known channel.
    ///
    /// Port of `LiveTvMediaSourceProvider.GetChannelMediaSources` →
    /// `M3UTunerHost.CreateMediaSourceInfo` + `Normalize`: an unopened tuner
    /// source (`RequiresOpening`/`RequiresClosing`, placeholder `Index = -1`
    /// streams, the tuner's `RequiredHttpHeaders`), which the media-source
    /// manager then stamps with the provider-prefixed `OpenToken`. A channel
    /// no tuner offers a source for (its tuner was deleted) gets the item's
    /// own placeholder source instead, still to be opened
    /// (`GetMediaSourcesInternal`'s fallback), and the open is what fails.
    ///
    /// The default reports no sources — the "no tuner configured" state.
    async fn get_channel_media_sources(
        &self,
        id: Uuid,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let _ = id;
        Ok(Vec::new())
    }

    /// Opens (or joins) the tuner stream for a channel, returning the opened
    /// media source: its `Path` is the
    /// `/LiveTv/LiveStreamFiles/{uniqueId}/stream.ts` URL the buffered copy is
    /// served from, and its `LiveStreamId` is the handle
    /// [`close_channel_stream`](Self::close_channel_stream) takes.
    ///
    /// Port of `DefaultLiveTvService.GetChannelStreamWithDirectStreamProvider`
    /// (join an open stream with the same `OriginalStreamId`, else open a new
    /// one) + `M3UTunerHost.GetChannelStream` + `SharedHttpStream.Open`.
    ///
    /// The default reports the channel as unknown.
    async fn open_channel_stream(
        &self,
        channel_id: Uuid,
        media_source_id: Option<&str>,
    ) -> Result<MediaSourceInfo, ServiceError> {
        let _ = (channel_id, media_source_id);
        Err(ServiceError::not_found("live tv channel stream"))
    }

    /// The buffered file behind the open live stream with this unique id, or
    /// `None` when no such stream is open.
    ///
    /// Port of `MediaSourceManager.GetLiveStreamInfoByUniqueId(...)` +
    /// `ILiveStream.GetStream()` — what
    /// `GET /LiveTv/LiveStreamFiles/{streamId}/stream.{container}` serves.
    ///
    /// The default reports nothing open.
    async fn get_live_stream_file(
        &self,
        unique_id: &str,
    ) -> Result<Option<LiveStreamFile>, ServiceError> {
        let _ = unique_id;
        Ok(None)
    }

    /// Releases one consumer of an open live stream, closing the tuner
    /// connection and deleting its buffer once the last one goes. Reports
    /// whether that was the last consumer — i.e. whether the stream is now
    /// really gone, or still serving somebody else.
    ///
    /// Port of the tuner half of `MediaSourceManager.CloseLiveStream`
    /// (`ConsumerCount--`, then `liveStream.Close()` at zero).
    ///
    /// The default reports "gone" — there was nothing open to close.
    async fn close_channel_stream(&self, live_stream_id: &str) -> Result<bool, ServiceError> {
        let _ = live_stream_id;
        Ok(true)
    }

    // ---- DVR: recording timers -------------------------------------------
    //
    // The implementation raises the timer events itself (`TimerCreated`,
    // `TimerCancelled` and their series-timer siblings), for a caller of any
    // method here: a caller pushes none of its own.

    /// Lists the scheduled recording timers.
    async fn get_timers(&self) -> Result<Vec<TimerInfoDto>, ServiceError>;

    /// Gets a single timer by id, or `None` when unknown.
    async fn get_timer(&self, id: &str) -> Result<Option<TimerInfoDto>, ServiceError>;

    /// Creates (or replaces) a recording timer, returning its id.
    async fn create_timer(&self, timer: TimerInfoDto) -> Result<String, ServiceError>;

    /// Updates the timer with the given id.
    async fn update_timer(&self, id: &str, timer: TimerInfoDto) -> Result<(), ServiceError>;

    /// Cancels (deletes) the timer with the given id.
    async fn cancel_timer(&self, id: &str) -> Result<(), ServiceError>;

    // ---- DVR: series timers ----------------------------------------------

    /// Lists the recurring (series) recording timers, in the query's order.
    ///
    /// Port of `LiveTvManager.GetSeriesTimers` (v10.11.8 LiveTvManager.cs:904-930):
    /// `SortBy == "Priority"` orders by priority then name, anything else orders
    /// by name alone. The Live TV manager builds each series timer as it reads
    /// it, as `LiveTvDtoService.GetSeriesTimerInfoDto` does: the channel's
    /// current name and the library series' artwork.
    async fn get_series_timers(
        &self,
        query: &ferrofin_model::live_tv::SeriesTimerQuery,
    ) -> Result<Vec<SeriesTimerInfoDto>, ServiceError>;

    /// Gets a single series timer by id, or `None` when unknown: the stored row
    /// as it is, which the manager's own paths read. `GET` and `DELETE
    /// /LiveTv/SeriesTimers/{timerId}` find it through
    /// [`get_series_timers`](Self::get_series_timers) instead, ignoring the
    /// id's case, as upstream's `GetSeriesTimer` does.
    async fn get_series_timer(&self, id: &str) -> Result<Option<SeriesTimerInfoDto>, ServiceError>;

    /// Creates a series timer, returning the id the server minted for it.
    async fn create_series_timer(&self, timer: SeriesTimerInfoDto) -> Result<String, ServiceError>;

    /// Updates the series timer with the given id, or does nothing when no such
    /// timer exists (C# `UpdateSeriesTimerAsync`'s `if (instance is not null)`).
    async fn update_series_timer(
        &self,
        id: &str,
        timer: SeriesTimerInfoDto,
    ) -> Result<(), ServiceError>;

    /// Cancels (deletes) the series timer and its pending timers. `id` is the
    /// stored one, exactly.
    ///
    /// Returns [`ServiceError::NotFound`] when no such series timer exists
    /// (C# `LiveTvManager.CancelSeriesTimer`).
    async fn cancel_series_timer(&self, id: &str) -> Result<(), ServiceError>;

    /// The defaults a client seeds a new timer form with, for a programme or in
    /// general.
    ///
    /// Port of `LiveTvManager.GetNewTimerDefaults(programId)`: the standing
    /// defaults, then the programme's own name/overview/channel/dates when one
    /// is named.
    ///
    /// The default reports the standing defaults with no padding — the right
    /// answer when nothing is configured.
    async fn get_new_timer_defaults(
        &self,
        program_id: Option<Uuid>,
    ) -> Result<SeriesTimerInfoDto, ServiceError> {
        let _ = program_id;
        Ok(new_timer_defaults(0, 0))
    }

    /// Lists the timers a query selects.
    ///
    /// Port of `LiveTvManager.GetTimers`. The default filters the full list in
    /// memory, which is what upstream does — see [`filter_timers`]. The Live TV
    /// manager then builds each timer as it reads it, as
    /// `LiveTvDtoService.GetTimerInfoDto` does.
    async fn get_timers_matching(
        &self,
        query: &TimerQuery,
    ) -> Result<Vec<TimerInfoDto>, ServiceError> {
        Ok(filter_timers(self.get_timers().await?, query))
    }

    // ---- DVR: recordings -------------------------------------------------
    //
    // A recording is the library item of its file, as upstream's is: `GET
    // /LiveTv/Recordings` queries the library under the recording folders
    // (`LiveTvManager.GetEmbyRecordingsAsync`), and a capture in progress is
    // that item while `Video.IsActiveRecording` holds.

    /// The file a capture is writing right now, keyed by the FIRING TIMER's id
    /// — which is what `GET /LiveTv/LiveRecordings/{recordingId}/stream` takes
    /// (upstream's `ActiveRecordingInfo.Id` is `timer.Id`, not the recording's).
    ///
    /// Port of `RecordingsManager.GetActiveRecordingPath`. The default reports
    /// nothing recording.
    async fn get_active_recording_path(
        &self,
        timer_id: &str,
    ) -> Result<Option<String>, ServiceError> {
        let _ = timer_id;
        Ok(None)
    }

    /// The files live captures are writing right now, whatever timer fired
    /// them.
    ///
    /// Backs `Video.IsActiveRecording` (`RecordingsManager.
    /// GetActiveRecordingInfo(Path) is not null`), which makes
    /// `Video.CanDelete()` false while a recording is still being written to
    /// the item's file. Like upstream, a capture that has been told to stop,
    /// or whose timer is no longer `InProgress`, is left out. The default
    /// reports nothing recording.
    async fn active_recording_paths(&self) -> Result<Vec<String>, ServiceError> {
        Ok(Vec::new())
    }

    /// `Video.IsActiveRecording`: whether a live capture is writing `path`
    /// right now (`RecordingsManager.GetActiveRecordingInfo(Path) is not
    /// null`), by an exact match against
    /// [`active_recording_paths`](Self::active_recording_paths). A blank path
    /// is never one, and is not looked up, as upstream returns `null` for it.
    /// A lookup error is the caller's to handle: each caller keeps its own
    /// policy.
    async fn is_active_recording(&self, path: &str) -> Result<bool, ServiceError> {
        if path.trim().is_empty() {
            return Ok(false);
        }
        Ok(self
            .active_recording_paths()
            .await?
            .iter()
            .any(|recording| recording == path))
    }

    /// `BaseItem.MediaType` of a Live TV channel — `"Video"`, `"Audio"`, or
    /// `None` when `id` is none.
    ///
    /// The media-source manager needs it for the per-user
    /// `SupportsTranscoding`/`SupportsDirectStream` overwrite
    /// (`MediaSourceManager.GetPlaybackMediaSources`, v12.4
    /// Emby.Server.Implementations/Library/MediaSourceManager.cs:409-417),
    /// which branches on `item.MediaType`. Upstream reads it off the
    /// `LiveTvChannel` it already has in hand; a channel the guide has not
    /// mirrored as a `BaseItems` row has none here, so the Live TV manager
    /// answers for it. `LiveTvChannel.MediaType` is
    /// `ChannelType == Radio ? Audio : Video`. A recording is a library item
    /// and carries its own.
    ///
    /// The default reports `None`, which leaves the source exactly as the
    /// tuner built it — upstream's `user is null` behaviour.
    async fn live_tv_media_type(&self, id: Uuid) -> Result<Option<String>, ServiceError> {
        let _ = id;
        Ok(None)
    }

    /// The media source of the capture writing `path`: the growing file plus
    /// the `EncoderPath` a transcode reads it through. None when nothing is
    /// recording it ([`is_active_recording`](Self::is_active_recording)).
    ///
    /// Port of `MediaSourceManager.GetRecordingStreamMediaSources`, which
    /// `LiveTvMediaSourceProvider.GetMediaSources` reaches for an item whose
    /// `GetActiveRecordingInfo(item.Path)` answers. The default reports none.
    async fn get_recording_media_sources(
        &self,
        path: &str,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let _ = path;
        Ok(Vec::new())
    }

    /// The capture's half of a recording's DTO, for an item whose file a live
    /// capture is writing ([`is_active_recording`](Self::is_active_recording)):
    /// the timer and series-timer links, the programme's window, status and
    /// flags, how far through it is, and the channel's name and logo tag.
    /// Leaves `dto` as it is when nothing is recording `path`.
    ///
    /// Port of `LiveTvManager.AddInfoToRecordingDto`, which `DtoService`
    /// calls after its own rewrite (`Type: Recording`, no download, no run
    /// time). The default has no capture.
    async fn add_info_to_recording_dto(
        &self,
        path: &str,
        dto: &mut BaseItemDto,
    ) -> Result<(), ServiceError> {
        let _ = (path, dto);
        Ok(())
    }

    /// Arms every persisted timer, so a server restart does not lose the
    /// recordings it had scheduled.
    ///
    /// Port of `TimerManager.RestartTimers`, which upstream runs when the Live
    /// TV service starts. The default has no timers to arm.
    async fn start_dvr(&self) -> Result<(), ServiceError> {
        Ok(())
    }

    /// Stops the DVR and closes the open live streams as the host tears down
    /// (gl-141): disarms every pending timer, stops every capture in flight,
    /// and returns once those captures have settled, before the database they
    /// write to closes.
    ///
    /// Port of what disposing upstream's host does to Live TV:
    /// `RecordingsManager.Dispose` cancels each active recording, which then
    /// settles as `Completed`, and `MediaSourceManager.Dispose` closes the
    /// open live streams. Two steps go beyond it:
    /// - the pending timers are stopped (`TimerManager.StopTimers`), since
    ///   upstream does not dispose its `TimerManager`;
    /// - the call waits for the cancelled captures to settle, since their writes
    ///   go to a database the host closes next.
    ///
    /// A capture stuck on its tuner holds the wait, so the caller bounds it.
    /// The default has no timer, capture or stream to stop.
    async fn shutdown(&self) {}

    /// The folders recordings are written to, each as the library it should
    /// be: "Recordings", "Recorded Movies" and "Recorded Shows", as far as
    /// they are configured and their directories exist.
    ///
    /// Port of `IRecordingsManager.GetRecordingFolders`. The default has none.
    async fn get_recording_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
        Ok(Vec::new())
    }

    /// Makes each recording folder a library, unless a library already holds
    /// its location, and removes the locations it made that are no longer
    /// recording folders.
    ///
    /// Port of `IRecordingsManager.CreateRecordingFolders`, which catches and
    /// logs everything, so it has no error to answer with. The default does
    /// nothing.
    async fn create_recording_folders(&self) {}

    /// The files being written right now, read from memory so a library scan
    /// can ask for each window of items it plans. Unlike
    /// [`active_recording_paths`](Self::active_recording_paths) this keeps a
    /// capture that was told to stop until its file is closed. The default has
    /// none.
    fn paths_being_recorded(&self) -> Vec<String> {
        Vec::new()
    }

    /// Drops the timers' records of their finished files at or under `path`,
    /// whose library item was deleted, so nothing goes on naming a file that
    /// is gone. The default has none.
    async fn forget_recordings(&self, path: &str) -> Result<(), ServiceError> {
        let _ = path;
        Ok(())
    }

    /// Deletes the file of a recording whose library item is being deleted,
    /// stopping the capture writing it, if one is, first. `path` is a
    /// recording when a capture is writing it or it lies under a recording
    /// folder ([`get_recording_folders`](Self::get_recording_folders)); any
    /// other file is left. A file already gone is no error. The default
    /// deletes nothing.
    async fn delete_recording_file(&self, path: &str) -> Result<(), ServiceError> {
        let _ = path;
        Ok(())
    }

    // ---- Schedules Direct ------------------------------------------------

    /// The Schedules Direct "available countries" document, as the raw JSON
    /// bytes SD served (the client parses them; the server never does).
    ///
    /// Port of `ISchedulesDirectService.GetAvailableCountries`
    /// (`Jellyfin.LiveTv/Listings/SchedulesDirect.cs`): served from a
    /// process-memory copy, else from the on-disk cache file while it is within
    /// its TTL, else fetched from SD (no account needed) and cached both ways.
    /// An upstream transport/status failure is a backend error (HTTP `500`),
    /// as `EnsureSuccessStatusCode` throwing is upstream.
    async fn get_schedules_direct_countries(&self) -> Result<Vec<u8>, ServiceError>;
}

fn _assert_object_safe_live_tv_manager(_: &dyn LiveTvManager) {}

/// The cross-pod ownership of a DVR capture: which pod records a showing, and
/// which tuner it holds while it does (HA-07).
///
/// Implemented by the claim worker over the `FerrofinRecordingOwners` and
/// `FerrofinTunerLeases` tables on PostgreSQL; absent on SQLite, where the one
/// process already owns every capture. A claim is fenced: a heartbeat or
/// release with a stale token is refused, and an expired owner's claim is
/// taken over with a higher fence.
#[async_trait]
pub trait RecordingOwnership: Send + Sync {
    /// Claims `recording_id` for this pod, returning its fence, or `None`
    /// while a live owner holds it (an expired owner is taken over).
    async fn claim_recording(
        &self,
        recording_id: &str,
        channel_id: Option<&str>,
        ttl_ms: i64,
    ) -> Result<Option<i64>, ServiceError>;

    /// Pushes the recording claim's expiry out; `false` means it was lost.
    async fn heartbeat_recording(
        &self,
        recording_id: &str,
        token: i64,
        state: &str,
        ttl_ms: i64,
    ) -> Result<bool, ServiceError>;

    /// Releases the recording claim if `token` still holds it.
    async fn release_recording(&self, recording_id: &str, token: i64)
    -> Result<bool, ServiceError>;

    /// Claims `tuner_key` for `recording_id`, returning its fence, or `None`
    /// while a live lease holds it.
    async fn claim_tuner(
        &self,
        tuner_key: &str,
        recording_id: &str,
        ttl_ms: i64,
    ) -> Result<Option<i64>, ServiceError>;

    /// Pushes the tuner lease's expiry out; `false` means it was lost.
    async fn heartbeat_tuner(
        &self,
        tuner_key: &str,
        recording_id: &str,
        token: i64,
        ttl_ms: i64,
    ) -> Result<bool, ServiceError>;

    /// Releases the tuner lease if `token` still holds it.
    async fn release_tuner(&self, tuner_key: &str, token: i64) -> Result<bool, ServiceError>;

    /// Locks and checks that `token` still owns `recording_id` inside the
    /// caller's transaction, before settling its shared timer/recording rows
    /// (the fence write, I3).
    async fn lock_recording(
        &self,
        conn: &mut ferrofin_db::sql::Conn<'_>,
        recording_id: &str,
        token: i64,
    ) -> Result<bool, ServiceError>;
}

fn _assert_object_safe_recording_ownership(_: &dyn RecordingOwnership) {}

/// What a caller does with an image after a failed download: upstream's
/// `MediaBrowser.Controller.LiveTv.ImageDownloadFailureAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageDownloadFailureAction {
    /// Keep the image: a later attempt may succeed.
    None,
    /// Drop the image: asking for its URL again is what gets an account
    /// blocked.
    RemoveImage,
}

/// The image half of `MediaBrowser.Controller.LiveTv.ISchedulesDirectService`,
/// as jellyfin/jellyfin#18048 (merged after v12.4) made it.
///
/// Schedules Direct counts every image request, and locks an account that goes
/// on asking past the daily limit or for images it said do not exist. Whatever
/// downloads one asks [`can_download_image`](Self::can_download_image) first
/// and reports what came of it. A URL that is not Schedules Direct's
/// ([`is_schedules_direct_url`]) is always allowed and never recorded.
pub trait SchedulesDirectImages: Send + Sync {
    /// `CanDownloadImage`: `false` for a Schedules Direct URL while the daily
    /// image limit holds, or once Schedules Direct said the image does not
    /// exist.
    fn can_download_image(&self, image_url: &str) -> bool;

    /// `ReportImageDownloadSuccess`: ends a streak of unexplained failures.
    fn report_image_download_success(&self, image_url: &str);

    /// `ReportImageDownloadFailure`: the code in `body` (the start of the
    /// refused response, empty when there was none) decides whether image
    /// downloads stop, whatever the `status`: Schedules Direct sends an
    /// exhausted quota as a `200`.
    fn report_image_download_failure(
        &self,
        image_url: &str,
        status: Option<u16>,
        body: &[u8],
    ) -> ImageDownloadFailureAction;
}

fn _assert_object_safe_schedules_direct_images(_: &dyn SchedulesDirectImages) {}

/// `SchedulesDirect.IsSchedulesDirectUrl`: whether `url` names Schedules
/// Direct anywhere, ignoring case. That takes in the bucket its station logos
/// are served from.
#[must_use]
pub fn is_schedules_direct_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("schedulesdirect")
}

#[cfg(test)]
mod new_timer_defaults_tests {
    use super::{internal_series_timer_id, new_timer_defaults};

    /// `GET /LiveTv/Timers/Defaults` serializes the C# defaults verbatim. The
    /// two values that used to diverge are asserted on the WIRE, because both
    /// are serialization artifacts: `Start/EndDate` come from an unassigned
    /// .NET `DateTime` (`0001-01-01`, not the Unix epoch), and `Id` is derived
    /// by `LiveTvDtoService` from the nulled external id rather than left null.
    #[test]
    fn serializes_the_dotnet_defaults() {
        let v = serde_json::to_value(new_timer_defaults(0, 0)).expect("serializes");
        assert_eq!(v["StartDate"], "0001-01-01T00:00:00.0000000Z");
        assert_eq!(v["EndDate"], "0001-01-01T00:00:00.0000000Z");
        assert_eq!(v["Id"], "eb075d6a62e2edc6b764a304633d33c0");
        assert_eq!(v["Type"], "SeriesTimer");
        assert_eq!(v["ServiceName"], "Emby");
        assert_eq!(v["DayPattern"], "Daily");
        assert_eq!(v["Days"].as_array().expect("Days is an array").len(), 7);
        assert_eq!(v["KeepUntil"], "UntilDeleted");
    }

    /// `MD5("emby4")` over UTF-16LE, read as a .NET `Guid` — the value the live
    /// Jellyfin 10.11.8 server returns for this endpoint.
    #[test]
    fn internal_series_timer_id_matches_the_csharp_derivation() {
        assert_eq!(
            internal_series_timer_id(""),
            "eb075d6a62e2edc6b764a304633d33c0"
        );
    }

    /// `ToLowerInvariant` is .NET's one-to-one fold, not `str::to_lowercase`:
    /// `İ` (U+0130) stays `İ` and a final `Σ` is `σ`. The ids are the same MD5
    /// calculation with the .NET 10 casing table in `ferrofin-util`'s
    /// `tests/data/dotnet-invariant-casing.tsv`.
    #[test]
    fn internal_series_timer_id_folds_as_to_lower_invariant() {
        assert_eq!(
            internal_series_timer_id("\u{0130}"),
            "afc668e05cee3c87d6ea936527b4189a"
        );
        assert_eq!(
            internal_series_timer_id("\u{039F}\u{0394}\u{039F}\u{03A3}"),
            "86b8edb1227ed65da8ea4c1a5736e649"
        );
    }
}

#[cfg(test)]
mod filter_timers_tests {
    use super::{TimerInfoDto, TimerQuery, filter_timers};

    /// `LiveTvManager.GetTimers` reads `seriesTimerId` with `new Guid`, so each
    /// spelling .NET reads (N, D, B, P) selects the series timer's timers, and
    /// text it does not read selects none. A blank one is null to the binder.
    #[test]
    fn series_timer_id_matches_as_a_guid() {
        let series = "0123456789abcdef0123456789abcdef";
        let timers = vec![
            TimerInfoDto {
                series_timer_id: Some(series.to_owned()),
                ..TimerInfoDto::default()
            },
            TimerInfoDto::default(),
        ];
        let matching = |wanted: &str| {
            filter_timers(
                timers.clone(),
                &TimerQuery {
                    series_timer_id: Some(wanted.to_owned()),
                    ..TimerQuery::default()
                },
            )
            .len()
        };
        assert_eq!(matching(series), 1);
        assert_eq!(matching("01234567-89AB-CDEF-0123-456789ABCDEF"), 1);
        assert_eq!(matching(" {01234567-89ab-cdef-0123-456789abcdef} "), 1);
        assert_eq!(matching("(01234567-89ab-cdef-0123-456789abcdef)"), 1);
        assert_eq!(matching("urn:uuid:01234567-89ab-cdef-0123-456789abcdef"), 0);
        assert_eq!(matching("fedcba9876543210fedcba9876543210"), 0);
        assert_eq!(matching("s"), 0);
        assert_eq!(matching("  "), 2, "a blank one filters nothing");
    }
}
