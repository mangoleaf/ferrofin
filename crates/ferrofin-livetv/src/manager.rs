//! The real [`LiveTvManager`] over the SQLite channel/guide cache.
//!
//! Configuration (tuner hosts, listing providers) is stored verbatim as JSON so
//! reads round-trip the DTO. `refresh_guide` fetches each tuner host (M3U) and
//! listing provider (XMLTV), rewrites `FerrofinLiveTvChannels`/`FerrofinLiveTvPrograms`, and
//! binds programmes to channels by the tuner `tvg-id` / XMLTV `channel id`.
//! Channels and programmes are surfaced to clients as `BaseItemDto`s.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ferrofin_db::sql::{self, QueryBuilder};
use ferrofin_db::store::{datetime_to_db, guid_to_db, opt_datetime_to_db};
use ferrofin_db::{Database, live_tv_clean};
use ferrofin_util::numeric_collation::invariant_numeric_cmp;
use ferrofin_util::string_extensions::lower_invariant;
use uuid::Uuid;

use ferrofin_db::entities::base_items::{BaseItemEntity, item_values_of};
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::PermissionKind;
use ferrofin_model::data::{BaseItemKind, MediaType};
use ferrofin_model::dto::{
    BaseItemDto, DayOfWeek, MediaSourceInfo, MediaSourceType, NameIdPair, NameValuePair, SortOrder,
};
use ferrofin_model::entities::ImageType;
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::live_tv::LiveTvOptions;
use ferrofin_model::live_tv::{
    ChannelMappingOptionsDto, ChannelType, GuideInfo, ItemSortBy, ListingsProviderInfo, LiveTvInfo,
    LiveTvServiceInfo, LiveTvServiceStatus, RecordingStatus, SeriesTimerInfoDto, TimerInfoDto,
    TunerChannelMapping, TunerHostInfo,
};
use ferrofin_model::media_info::MediaProtocol;
use ferrofin_model::querying::{ItemFields, QueryResult};
use ferrofin_model::session::SessionMessageType;
use ferrofin_traits::drawing::ImageProcessor;
use ferrofin_traits::dto::DtoService;
use ferrofin_traits::error::{ServiceError, db_err};
use ferrofin_traits::library::{RecordingLibrary, SelfWrite, SelfWriteGuard, UserViewManager};
use ferrofin_traits::media_encoding::MediaEncoder;
use ferrofin_traits::options::{DtoOptions, InternalItemsQuery, ItemImageInfo};
use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository, ParentalRestrictions};
use ferrofin_traits::providers::{ItemUpdateType, ParentalRatingScorer, ProviderManager};
use ferrofin_traits::session::SessionManager;
use ferrofin_traits::stubs::{
    LiveStreamFile, LiveTvChannelQuery, LiveTvManager, RecordingOwnership, SchedulesDirectImages,
};
use ferrofin_traits::system::LocalApiAccess;
use ferrofin_traits::tasks::{ScanCancel, TaskProgress};
use serde::de::DeserializeOwned;
use tokio::sync::mpsc::UnboundedSender;

use crate::dvr::{ActiveRecording, RecorderKind, RecordingInput, TimerRecordingInfo};
use crate::error::LiveTvError;
use crate::fetch::SourceFetcher;
use crate::guide_repository::{PROGRAM_SELECT, UserRestrictions};
use crate::mapping::{
    EpgChannel, EpgChannelData, TunerChannel, epg_channel_for_tuner_channel,
    eq_ordinal_ignore_case, is_listing_provider_enabled_for_tuner, ordinal_ignore_case_key,
    tuner_channel_mapping,
};
use crate::ownership::{CAPTURE_CLAIM_TTL_MS, ClaimOutcome, HeldCapture};
use crate::projection::{
    ChannelAggregate, ChannelRow, ProgramImages, ProgramRow as GuideProgramRow, carries_tags,
    channel_aggregate_update, channel_entity, channel_images_update, channel_item_update,
    is_artwork_url, program_entity, program_images_update, program_item_update, remove_fields,
};
use crate::schedules_direct::{SchedulesDirect, SdChannel, SdProgram};
use crate::stream::{LiveStreamHandle, LiveStreamKind, TunerStreamSource};
use crate::xmltv::{Xmltv, XmltvChannel, XmltvProgramme, read_xmltv_each};
use crate::xmltv_cache::XmlTvDocument;

mod jellyfin_timers;
pub use jellyfin_timers::{ImportedTimers, import_jellyfin_timers};

/// How many programme item rows one `save_items`/`delete_items`/
/// `save_item_values_for_items` call carries.
///
/// The guide mirror is O(channels x guide-hours): a few hundred rows on a test
/// fixture, tens of thousands on a real seven-day lineup. The first two calls
/// are multi-row statements, so the chunk exists to bound the statement size
/// and the peak memory of one write, not to bound the number of writes. The
/// genre write is one transaction per call, so there it also bounds how long
/// one write holds the single writer.
const PROGRAM_ITEM_WRITE_CHUNK: usize = 500;

/// `GuideManager.MaxCacheDays`: a refresh pre-caches the images of the
/// programmes it wrote that end within this many days. Upstream's hardcoded
/// value; a candidate setting awaiting the owner's decision (gl-367).
const PRE_CACHE_DAYS: i64 = 2;

/// The cap on concurrent pre-cache downloads, below the core count:
/// upstream's `Math.Min(Environment.ProcessorCount, 10)`. A candidate setting
/// awaiting the owner's decision (gl-367).
const PRE_CACHE_PARALLELISM: usize = 10;

/// The C# type name whose MD5 prefixes every Live TV `LiveStreamId`.
///
/// Port of `LiveTvMediaSourceProvider.GetChannelStream`'s
/// `service.GetType().FullName.GetMD5().ToString("N") + "_"` — the built-in
/// service is `DefaultLiveTvService` (the one named "Emby").
const LIVE_TV_SERVICE_TYPE_NAME: &str = "Jellyfin.LiveTv.DefaultLiveTvService";

/// The first key of a channel's `OpenToken`: C# `item.GetType().Name`.
const OPEN_TOKEN_ITEM_TYPE: &str = "LiveTvChannel";

/// The separator between an open token's / live-stream id's keys.
///
/// Port of `LiveTvMediaSourceProvider.StreamIdDelimiter` — deliberately not a
/// pipe, because Roku clients fail on one without an error message.
const STREAM_ID_DELIMITER: char = '_';

/// The buffer a Live TV media source declares when the tuner set none.
///
/// Port of `LiveTvMediaSourceProvider.GetMediaSourcesInternal`'s
/// `source.BufferMs ??= 1500`.
const DEFAULT_LIVE_STREAM_BUFFER_MS: i32 = 1500;

/// The container a shared live stream's buffer is written in — it is literally
/// the `{uniqueId}.ts` MPEG-TS file the copy task appends to. A probe of the
/// opened source refines the rest of the media info; this is what the recorder's
/// direct-vs-encoded choice reads when no probe is possible.
const LIVE_STREAM_BUFFER_CONTAINER: &str = "ts";

/// Days of guide data ingested and advertised when `LiveTvOptions.GuideDays`
/// is unset.
///
/// Port of the `: 7` fallback in `GuideManager.GetGuideDays` (v10.11.8
/// GuideManager.cs:161-168).
const DEFAULT_GUIDE_DAYS: i64 = 7;

/// The ceiling `LiveTvOptions.GuideDays` is clamped to.
///
/// Port of `GuideManager.MaxGuideDays` (v10.11.8 GuideManager.cs:26).
const MAX_GUIDE_DAYS: i64 = 14;

/// How far before "now" the guide window opens, so an airing already in
/// progress when the refresh runs is still ingested.
///
/// Port of `GuideManager.RefreshChannelsInternal`'s
/// `DateTime.UtcNow.AddHours(-1)` (v10.11.8 GuideManager.cs:226).
const GUIDE_WINDOW_LEAD_IN_HOURS: i64 = 1;

/// One airing's recommendation score.
///
/// Port of `LiveTvManager.GetRecommendationScore(program, user, factorChannelWatchCount: true)`
/// (v10.11.8 LiveTvManager.cs:333-372). `channel` is the caller's user-data for
/// the owning channel as `(Likes, IsFavorite, PlayCount)`; upstream returns the
/// programme-only score when the channel item cannot be resolved, which is what
/// `None` stands for here.
fn recommendation_score(
    program: &GuideProgramRow,
    channel: Option<&(Option<bool>, bool, i32)>,
) -> i32 {
    let mut score = 0;
    if program.is_live {
        score += 1;
    }
    if program.is_series && !program.is_repeat {
        score += 1;
    }
    let Some((likes, is_favorite, play_count)) = channel else {
        return score;
    };
    if let Some(likes) = likes {
        score += if *likes { 2 } else { -2 };
    }
    if *is_favorite {
        score += 3;
    }
    score + play_count
}

/// The calendar date part of a stored start instant, for
/// `OrderBy(i => i.StartDate.Date)`.
///
/// The column holds .NET's `yyyy-MM-ddTHH:mm:ss.fffffffZ`, so the date is the
/// leading `yyyy-MM-dd`. Comparing the prefix as text is the same ordering as
/// comparing the dates, and costs no parse.
fn start_day(start_date: &str) -> &str {
    start_date.get(..10).unwrap_or(start_date)
}

/// The `ILiveTvService` name every internal Live TV id is salted with.
///
/// Port of `LiveTvDtoService.ServiceName` (v10.11.8 LiveTvDtoService.cs:30).
const LIVE_TV_SERVICE_NAME: &str = "Emby";

/// The provider key a channel item names its service under
/// (`GuideManager.ExternalServiceTag`).
const EXTERNAL_SERVICE_TAG: &str = "ExternalServiceId";

/// The id-scheme version `LiveTvDtoService` appends before hashing.
///
/// Port of `LiveTvDtoService.InternalVersionNumber` (v10.11.8
/// LiveTvDtoService.cs:28). Upstream bumps it to invalidate every derived Live
/// TV id at once; it is part of the hash input, so it must match byte for byte.
const LIVE_TV_INTERNAL_VERSION: &str = "4";

/// A fresh lock key for one HDHomeRun control session.
///
/// `HdHomerunManager.StartStreaming`'s `_lockkey = (uint)Random.Shared.Next()`
/// (v10.11.8 HdHomerunManager.cs:84). It is a mutual-exclusion token between
/// viewers of the same device, not a secret, so any value the next session is
/// unlikely to repeat will do — `Uuid::new_v4`'s first four bytes come from the
/// same OS entropy `Random.Shared` seeds from, without adding a dependency for
/// one `u32`.
fn rand_lockkey() -> u32 {
    let bytes = Uuid::new_v4().into_bytes();
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// `LibraryManager.GetNewItemId(key, type)` for a key that is already relative
/// to the program-data path.
///
/// Port of `LibraryManager.GetNewItemIdInternal` (v10.11.8 LibraryManager.cs:636-658):
/// the program-data prefix strip does not apply to these synthetic keys, the
/// case fold has already been applied by the caller (upstream applies it *before*
/// prepending `type.FullName`, so the type name keeps its original casing), and
/// the hash is `BaseExtensions.GetMD5` — MD5 over UTF-16LE in .NET `Guid` byte
/// order, which [`ferrofin_common::extensions::get_md5`] implements.
fn new_item_id(type_full_name: &str, lowercased_key: &str) -> Uuid {
    ferrofin_common::extensions::get_md5(&format!("{type_full_name}{lowercased_key}"))
}

/// The internal item GUID of a Live TV channel, from its tuner-facing external id.
///
/// Port of `LiveTvDtoService.GetInternalChannelId` (v10.11.8 LiveTvDtoService.cs:403-408).
/// Its `ToLowerInvariant` is [`lower_invariant`], the simple per-character fold
/// that keeps `İ` (U+0130) and maps a final `Σ` to `σ`, never [`str::to_lowercase`].
fn internal_channel_id(external_id: &str) -> Uuid {
    new_item_id(
        crate::projection::CHANNEL_TYPE_NAME,
        &lower_invariant(&format!(
            "{LIVE_TV_SERVICE_NAME}{external_id}{LIVE_TV_INTERNAL_VERSION}"
        )),
    )
}

/// The internal item GUID of a Live TV programme, from its listings-facing
/// external id.
///
/// Port of `LiveTvDtoService.GetInternalProgramId` (v10.11.8 LiveTvDtoService.cs:424-429),
/// folded as [`internal_channel_id`] is.
fn internal_program_id(external_id: &str) -> Uuid {
    new_item_id(
        crate::projection::PROGRAM_TYPE_NAME,
        &lower_invariant(&format!(
            "{LIVE_TV_SERVICE_NAME}{external_id}{LIVE_TV_INTERNAL_VERSION}"
        )),
    )
}

/// A guide document's `<channel>` as the matcher sees it
/// (`XmlTvListingsProvider.GetChannels`).
fn epg_channel(c: &XmltvChannel) -> EpgChannel {
    EpgChannel {
        number: c.listings_number().to_owned(),
        id: c.id.clone(),
        name: c.display_name.clone(),
        image_url: c.icon.clone(),
    }
}

/// Port of `ListingsManager.AddProviderMetadata`/`AddMetadata`: a tuner
/// channel matched to a channel of a listings provider enabled for its tuner
/// takes that guide channel's logo, when the guide has one. Providers are
/// applied in order, so a later one's logo wins. `guides` holds only the
/// providers whose guide was read, as upstream skips one whose
/// `GetEpgChannels` throws: while a guide cannot be read, its channels carry
/// the playlist's logo again, and the guide's returns with it, as upstream.
/// A guide logo that is not a URL never replaces a playlist's that is one.
fn add_provider_metadata(
    lineups: &mut [(String, Vec<crate::tuner_host::TunerChannel>)],
    guides: &[(ListingsProviderInfo, GuideSource)],
) {
    for (provider, source) in guides {
        let epg = source.epg();
        for (host_id, lineup) in lineups.iter_mut() {
            if !is_listing_provider_enabled_for_tuner(provider, host_id) {
                continue;
            }
            for channel in lineup.iter_mut() {
                let tuner = TunerChannel {
                    id: channel.external_id.clone(),
                    tuner_channel_id: channel.guide_key.clone(),
                    number: channel.number.clone().unwrap_or_default(),
                    name: channel.name.clone(),
                    tuner_host_id: host_id.clone(),
                };
                if let Some(url) =
                    epg_channel_for_tuner_channel(&provider.channel_mappings, &tuner, &epg)
                        .and_then(|matched| matched.image_url.as_deref())
                        .filter(|url| !url.trim().is_empty())
                        .filter(|url| {
                            is_artwork_url(url)
                                || !channel.image_url.as_deref().is_some_and(is_artwork_url)
                        })
                {
                    channel.image_url = Some(url.to_owned());
                }
            }
        }
    }
}

/// `BaseTunerHost.GetChannels`' `newChannels`: the channels of `lineup` whose
/// id no earlier tuner of the same type listed, with `listed` holding the ids
/// those tuners listed and taking these. So a channel two tuners list is the
/// first tuner's, and one playlist's own repeats stay.
fn new_channels(
    listed: &mut HashSet<String>,
    lineup: Vec<crate::tuner_host::TunerChannel>,
) -> Vec<crate::tuner_host::TunerChannel> {
    let new: Vec<_> = lineup
        .into_iter()
        .filter(|ch| !listed.contains(&ordinal_ignore_case_key(&ch.external_id)))
        .collect();
    listed.extend(
        new.iter()
            .map(|ch| ordinal_ignore_case_key(&ch.external_id)),
    );
    new
}

/// The guide channel each tuner channel of `lineups` takes its listings from,
/// keyed by the id the tuner channel is stored under: what
/// [`FerrofinLiveTvManager::bind_guide_channels`] will answer for these channels
/// once they are stored. A channel a playlist lists twice is therefore bound as
/// its last entry, the one the store keeps.
fn bind_lineups(
    provider: &ListingsProviderInfo,
    lineups: &[(String, Vec<crate::tuner_host::TunerChannel>)],
    epg: &EpgChannelData,
) -> HashMap<Uuid, String> {
    let mut bound = HashMap::new();
    for (host_id, lineup) in lineups {
        if !is_listing_provider_enabled_for_tuner(provider, host_id) {
            continue;
        }
        for channel in lineup {
            let stored_id = internal_channel_id(&channel.external_id);
            let tuner_channel = matcher_channel(
                channel.external_id.clone(),
                host_id,
                channel.guide_key.clone(),
                channel.number.clone().unwrap_or_default(),
                channel.name.clone(),
            );
            match epg_channel_for_tuner_channel(&provider.channel_mappings, &tuner_channel, epg) {
                Some(matched) => bound.insert(stored_id, matched.id.clone()),
                None => bound.remove(&stored_id),
            };
        }
    }
    bound
}

/// Says once per guide refresh how many of a playlist's or guide's artwork
/// values were left out for not being URLs, so a source whose logos stop
/// showing leaves a trace. The count, not the values: it stays one line
/// however long the lineup is.
fn warn_refused_artwork(count: usize, artwork: &'static str) {
    if count > 0 {
        tracing::warn!(
            count,
            artwork,
            "live tv: ignored artwork that is not an http or https URL"
        );
    }
}

/// [`PROGRAM_SELECT`]'s `FROM`/`JOIN` counting instead of selecting, so the
/// total-record count runs the identical filter set.
const PROGRAM_COUNT: &str = r#"SELECT COUNT(*)
               FROM "FerrofinLiveTvPrograms" p
               JOIN "FerrofinLiveTvChannels" c ON c."Id" = p."ChannelId""#;

/// The rows one upsert statement writes: each of `ids` once, with the index of
/// its last occurrence, in the order the ids are first seen. SQLite would write a
/// repeated row again, so that the last one stays; PostgreSQL refuses the
/// statement.
///
/// That stores the same while the `ON CONFLICT` takes every column from the row
/// but `DateCreated`, of which a statement binds one value.
fn last_of_each(ids: impl Iterator<Item = Uuid>) -> Vec<(usize, Uuid)> {
    let mut rows = Vec::new();
    let mut places = HashMap::new();
    for (at, id) in ids.enumerate() {
        let place = *places.entry(id).or_insert(rows.len());
        if place == rows.len() {
            rows.push((at, id));
        } else {
            rows[place].0 = at;
        }
    }
    rows
}

/// The `ON CONFLICT` tail of the channel upsert: a channel already in the
/// lineup keeps its first-seen `DateCreated` (upstream stamps it only on a NEW
/// `LiveTvChannel`; a pre-migration NULL heals to the refresh instant via the
/// COALESCE) and takes the playlist's current word for everything else.
const CHANNEL_UPSERT_CONFLICT: &str = r#" ON CONFLICT("Id") DO UPDATE SET
                    "DateCreated"=COALESCE("FerrofinLiveTvChannels"."DateCreated", excluded."DateCreated"),
                    "TunerHostId"=excluded."TunerHostId","TvgId"=excluded."TvgId",
                    "Name"=excluded."Name","Number"=excluded."Number",
                    "ImageUrl"=excluded."ImageUrl","ChannelType"=excluded."ChannelType",
                    "StreamUrl"=excluded."StreamUrl","SortIndex"=excluded."SortIndex",
                    "ExternalId"=excluded."ExternalId","IsHd"=excluded."IsHd",
                    "VideoCodec"=excluded."VideoCodec","AudioCodec"=excluded."AudioCodec""#;

/// The `ON CONFLICT` tail of the programme upsert, up to its
/// [`PROGRAM_UPSERT_GUARD`]: a refreshed airing keeps its first-seen
/// `DateCreated` (upstream stamps it only on a NEW `LiveTvProgram`; a
/// pre-migration NULL heals to the refresh instant via the COALESCE), while
/// everything else is the listing's current word.
const PROGRAM_UPSERT_SET: &str = r#" ON CONFLICT("Id") DO UPDATE SET
                    "DateCreated"=COALESCE("FerrofinLiveTvPrograms"."DateCreated", excluded."DateCreated"),
                    "ChannelId"=excluded."ChannelId","StartDate"=excluded."StartDate",
                    "EndDate"=excluded."EndDate","Title"=excluded."Title",
                    "EpisodeTitle"=excluded."EpisodeTitle","Overview"=excluded."Overview",
                    "Genres"=excluded."Genres","ImageUrl"=excluded."ImageUrl",
                    "ProductionYear"=excluded."ProductionYear","EpisodeNum"=excluded."EpisodeNum",
                    "IsNew"=excluded."IsNew","IsPremiere"=excluded."IsPremiere",
                    "IsRepeat"=excluded."IsRepeat","OfficialRating"=excluded."OfficialRating",
                    "IsMovie"=excluded."IsMovie","IsSeries"=excluded."IsSeries",
                    "IsNews"=excluded."IsNews","IsKids"=excluded."IsKids",
                    "IsSports"=excluded."IsSports","ExternalId"=excluded."ExternalId",
                    "IsLive"=excluded."IsLive","ExternalSeriesId"=excluded."ExternalSeriesId",
                    "SeasonNumber"=excluded."SeasonNumber","EpisodeNumber"=excluded."EpisodeNumber",
                    "ShowId"=excluded."ShowId","Etag"=excluded."Etag",
                    "Audio"=excluded."Audio","IsHD"=excluded."IsHD",
                    "OriginalAirDate"=excluded."OriginalAirDate",
                    "SeriesZap2It"=excluded."SeriesZap2It""#;

/// An airing listed again unchanged is left as it is. `GuideManager.GetProgram`
/// saves an existing programme only when its listing moved (v12.4
/// GuideManager.cs:490-675). Without the guard, a refresh would rewrite every
/// row of a guide that barely changed, index entries included, inside the
/// write that holds the database's one writer. The guard compares every
/// column the `SET` takes from the listing (unqualified names are the stored
/// row), and a NULL `DateCreated` still heals.
const PROGRAM_UPSERT_GUARD: &str = r#"
                WHERE "DateCreated" IS NULL
                   OR ("ChannelId","StartDate","EndDate","Title","EpisodeTitle","Overview",
                       "Genres","ImageUrl","ProductionYear","EpisodeNum","IsNew","IsPremiere",
                       "IsRepeat","OfficialRating","IsMovie","IsSeries","IsNews","IsKids",
                       "IsSports","ExternalId","IsLive","ExternalSeriesId","SeasonNumber",
                       "EpisodeNumber","ShowId","Etag","Audio","IsHD","OriginalAirDate",
                       "SeriesZap2It")
               IS NOT (excluded."ChannelId",excluded."StartDate",excluded."EndDate",
                       excluded."Title",excluded."EpisodeTitle",excluded."Overview",
                       excluded."Genres",excluded."ImageUrl",excluded."ProductionYear",
                       excluded."EpisodeNum",excluded."IsNew",excluded."IsPremiere",
                       excluded."IsRepeat",excluded."OfficialRating",excluded."IsMovie",
                       excluded."IsSeries",excluded."IsNews",excluded."IsKids",
                       excluded."IsSports",excluded."ExternalId",excluded."IsLive",
                       excluded."ExternalSeriesId",excluded."SeasonNumber",
                       excluded."EpisodeNumber",excluded."ShowId",excluded."Etag",
                       excluded."Audio",excluded."IsHD",excluded."OriginalAirDate",
                       excluded."SeriesZap2It")"#;

/// How long a pod whose capture claim was refused waits before trying again:
/// a surviving pod takes over after the owner's lease expires, or retries a
/// tuner that another capture holds.
const CAPTURE_CONFLICT_RETRY: std::time::Duration = std::time::Duration::from_secs(1);

/// Ceiling for the exponential retry delay of a refused cluster claim.
const CAPTURE_CONFLICT_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(15);

/// The on-disk locations the Live TV engine reads and writes.
///
/// Ports the three application paths the C# Live TV code reaches for:
/// `IConfigurationManager.GetTranscodePath()` (the live-stream buffer),
/// `CommonApplicationPaths.DataPath` (`livetv/recordings`), and the
/// `livetv` named-configuration file that holds `LiveTvOptions`; and the
/// internal metadata directory, which only Ferrofin's own rule reads.
#[derive(Debug, Clone, Default)]
pub struct LiveTvPaths {
    /// Where a shared live stream's `{uniqueId}.ts` buffer is written
    /// (C# `GetTranscodePath()`).
    pub transcode_dir: ferrofin_util::directory_path::DirectoryPath,
    /// The server data directory, under which `livetv/recordings` is the
    /// default DVR target (C# `CommonApplicationPaths.DataPath`).
    pub data_dir: PathBuf,
    /// The `livetv.json` file holding the dashboard's `LiveTvOptions`.
    pub options_file: PathBuf,
    /// The internal metadata directory, the only place a Live TV image row's
    /// local file is read from
    /// ([`live_tv_image_is_internal`](ferrofin_traits::options::live_tv_image_is_internal)).
    pub metadata_dir: ferrofin_util::directory_path::DirectoryPath,
}

/// Concrete Live TV manager backed by [`Database`] and a [`SourceFetcher`].
#[derive(Clone)]
pub struct FerrofinLiveTvManager {
    db: Database,
    server_id: String,
    /// The user manager, for `LiveTvInfo.EnabledUsers` (C# `IUserManager.Users`
    /// filtered by the `EnableLiveTvAccess` permission). Absent in unit tests
    /// that never ask for it.
    users: Option<Arc<dyn ferrofin_traits::library::UserManager>>,
    /// Whether any tuner host is configured, kept current by
    /// [`LiveTvManager::save_tuner_host`]/[`LiveTvManager::delete_tuner_host`]
    /// and every [`LiveTvManager::get_tuner_hosts`] read. Backs the
    /// synchronous [`LiveTvManager::has_tuner_hosts`] the "Refresh Guide"
    /// task's hidden rule polls.
    tuner_flag: Arc<AtomicBool>,
    /// The DTO service the channel/programme projections run through — the C#
    /// `LiveTvManager` holds `IDtoService` the same way. A `OnceLock` because
    /// the composition root has a cycle to break (`DtoService` needs the
    /// media-source manager, which needs this manager): it is set via
    /// [`FerrofinLiveTvManager::set_dto`] once the DTO service exists, the way
    /// C# breaks the same cycle with `Lazy<ILiveTvManager>`.
    dto: OnceLock<Arc<dyn DtoService>>,
    /// Where the live-stream buffer and DVR recordings live.
    paths: LiveTvPaths,
    /// The tuner HTTP seam the live-stream engine opens channels through.
    tuner_source: Arc<dyn TunerStreamSource>,
    /// Where a live stream's buffered file and an in-progress recording are
    /// served from — C# `IServerApplicationHost.GetApiUrlForLocalAccess()`,
    /// asked per stream as upstream does, so it follows the bound listener and
    /// the live network settings. An `Arc<OnceLock<_>>` because the composition
    /// root builds the application host *after* this manager, and every clone
    /// must see it once it lands.
    local_api: Arc<OnceLock<Arc<dyn LocalApiAccess>>>,
    /// The server's local-network check, shared with the M3U tuner host.
    local_network: Arc<OnceLock<crate::stream::LocalNetworkCheck>>,
    /// The open live streams, keyed by `LiveStreamId` (C#
    /// `MediaSourceManager._openStreams`, whose values are the tuner-side
    /// `ILiveStream`s). Guarded by a `std::sync::Mutex`: the guard is always
    /// dropped before an `.await`.
    live_streams: Arc<Mutex<HashMap<String, LiveStreamHandle>>>,
    /// The recordings being captured right now, keyed by the FIRING TIMER's id
    /// (C# `RecordingsManager._activeRecordings`, whose key is `timer.Id`).
    active_recordings: Arc<Mutex<HashMap<String, ActiveRecording>>>,
    /// The timers armed to fire, keyed by timer id (C# `TimerManager._timers`,
    /// a `System.Threading.Timer` each). The value is the flag that cancels a
    /// *pending* fire — see [`FerrofinLiveTvManager::arm_timer`] for why the
    /// task is never aborted.
    armed_timers: Arc<Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>>,
    /// How many times each timer has been retried after a failed capture (C#
    /// `TimerInfo.RetryCount`, which upstream persists; a restart re-arms the
    /// timer anyway, so in memory is enough).
    retry_counts: Arc<Mutex<HashMap<String, u32>>>,
    /// How many times in a row each fired timer's row could not be read, kept
    /// apart from the capture retries in `retry_counts` — see
    /// [`FerrofinLiveTvManager::retry_unread_timer`].
    read_retry_counts: Arc<Mutex<HashMap<String, u32>>>,
    /// The timers whose fire is checking for, or starting, their capture —
    /// see [`FiringClaim`].
    firing: Arc<Mutex<HashSet<String>>>,
    /// Set once the host has torn the DVR down: a pending fire wakes and ends,
    /// and a timer that fires afterwards starts no capture — see
    /// [`LiveTvManager::shutdown`].
    stopped: Arc<tokio::sync::watch::Sender<bool>>,
    /// The stored rows already reported as unparseable, by table — see
    /// [`FerrofinLiveTvManager::parse_stored_row`].
    unparseable_rows: Arc<Mutex<HashMap<&'static str, HashSet<String>>>>,
    /// The Live TV options file last reported as unusable, by path and
    /// modification time — see [`FerrofinLiveTvManager::live_tv_options`].
    options_warned: Arc<Mutex<Option<WarnedFile>>>,
    /// The media encoder, for the encoded recorder's ffmpeg. Absent in tests
    /// and on a server with no ffmpeg, where only the direct recorder runs.
    encoder: Option<Arc<dyn MediaEncoder>>,
    /// The library side of the recording folders
    /// ([`set_recording_library`](Self::set_recording_library)), in an
    /// `Arc<OnceLock<_>>` so every clone sees it once the composition root has
    /// built the library layer. Unset, a recording is never a library item.
    recording_library: Arc<OnceLock<Arc<dyn RecordingLibrary>>>,
    /// One `CreateRecordingFolders` pass at a time. Upstream's triggers can
    /// overlap, and two passes would each add a "Recordings" library.
    recording_folders_lock: Arc<tokio::sync::Mutex<()>>,
    /// One `EnforceKeepUpTo` pass at a time (`_recordingDeleteSemaphore`).
    keep_up_to_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes writing `livetv.json` with a save over the API, which
    /// holds the same lock
    /// ([`set_recording_library`](Self::set_recording_library)).
    options_write_lock: Arc<OnceLock<Arc<tokio::sync::Mutex<()>>>>,
    /// Brackets each recording as it is written, so a recording inside a
    /// watched library is not rescanned mid-write (`RecordingsManager`'s
    /// `ReportFileSystemChangeBeginning`/`Complete`). `None` in unit tests.
    self_writes: Option<Arc<dyn SelfWriteGuard>>,
    /// The NFO options' `ReleaseDateFormat`, for a recording's sidecar NFO
    /// ([`with_release_date_format`](Self::with_release_date_format)).
    release_date_format: crate::recording_metadata::ReleaseDateFormat,
    /// The server's `PreferredMetadataLanguage`, read live
    /// ([`with_metadata_language`](Self::with_metadata_language)).
    metadata_language: Option<Arc<dyn Fn() -> String + Send + Sync>>,
    /// Serializes "join or open", so two clients tuning the same channel at
    /// once cannot both miss the join and both dial the tuner.
    ///
    /// Port of `MediaSourceManager._liveStreamLocker` (an
    /// `AsyncNonKeyedLocker(1)` around the whole of `OpenLiveStreamInternal`);
    /// a `tokio::sync::Mutex` because this one *is* held across awaits.
    open_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serializes the WRITE half of a guide refresh, so two passes can never
    /// interleave their inserts and prunes.
    ///
    /// Upstream there is exactly ONE guide-refresh task, and the task registry
    /// runs one of its runs at a time: a Live TV configuration write cancels
    /// the running one and queues the next
    /// (`_taskManager.CancelIfRunningAndQueue<RefreshGuideScheduledTask>()`, as
    /// here). This lock is for a caller of `refresh_guide` outside the task:
    /// without it two passes could overlap and one's `CleanDatabase` prune
    /// would delete the listings the other had just written.
    ///
    /// It is taken AFTER every fetch has returned, never around one: a pass
    /// queues behind the one writing (a pass a newer one supersedes skips its
    /// write, see `refresh_generation`), and queuing behind a lock that is
    /// waiting on a third-party HTTP source is how one wedged tuner URL stalls
    /// the whole subsystem. It does cover each guide document's
    /// second, local read (`insert_programs` keeps only the airings of the
    /// channels the stored lineup binds), which is bounded by the document,
    /// not by a remote source.
    guide_lock: Arc<tokio::sync::Mutex<()>>,
    /// Counts guide refreshes, so a newer one supersedes an older one still
    /// fetching, for passes the task registry does not order (see
    /// `guide_lock`): a run of the task is stopped through its own token
    /// instead.
    ///
    /// Every refresh takes the next generation. A pass that finds a newer
    /// generation stops asking Schedules Direct for more stations and skips its
    /// write half; the newer pass rewrites the guide from the current
    /// configuration.
    refresh_generation: Arc<AtomicU64>,
    /// The Schedules Direct listings provider (and its country list), sharing
    /// the fetcher and caching under the application cache directory.
    schedules_direct: SchedulesDirect,
    /// The XMLTV document cache every guide reader goes through
    /// (`XmlTvListingsProvider.GetXml`).
    xmltv: crate::xmltv_cache::XmlTvCache,
    /// The `BaseItems` seam the guide refresh mirrors the channel lineup
    /// through, and the Live TV `UserView` the rows parent to.
    ///
    /// A `OnceLock` for the same composition-root cycle the `dto` field breaks:
    /// the item store and the user-view manager are both built after this
    /// manager. Absent in unit tests, where the guide refresh simply writes no
    /// item rows — the same state a server has before its first guide refresh.
    item_store: OnceLock<LiveTvItemStore>,
    /// The image services: the remote-image cache a guide refresh warms
    /// (`GuideManager.PreCacheImages`) and the processor that tags a channel's
    /// logo (`ChannelPrimaryImageTag`). A `OnceLock` like `item_store`; absent,
    /// nothing is pre-cached and no programme carries a channel image tag.
    images: OnceLock<LiveTvImages>,
    /// The resolved Live TV `UserView` id, memoized after the first successful
    /// lookup (it is stable for the life of the database).
    live_tv_view: OnceLock<Uuid>,
    /// The timer events raised and not pushed yet, each with its JSON body;
    /// [`relay_timer_events`](Self::relay_timer_events) sends them. Unset (unit
    /// tests), they go nowhere. An `Arc`, so every clone of the manager raises
    /// into the one queue.
    timer_events: Arc<OnceLock<UnboundedSender<(SessionMessageType, String)>>>,
    /// The registered tuner backends, one per tuner *kind*.
    ///
    /// Port of `TunerHostManager._tunerHosts` (v10.11.8 TunerHostManager.cs:44),
    /// which is the DI-registered `IEnumerable<ITunerHost>` filtered to
    /// `IsSupported`. It is the single source for the advertised type list, the
    /// save-time type lookup, the guide refresh's per-tuner dispatch and the
    /// media-source/stream paths — so a tuner kind is added by registering an
    /// implementation, never by adding a `match`.
    hosts: Vec<Arc<dyn crate::tuner_host::TunerHost>>,
    /// The cluster ownership a capture claims before its tuner opens (HA-07).
    /// Absent on SQLite, where the single process owns every capture.
    ownership: Option<Arc<dyn RecordingOwnership>>,
    /// Per-timer attempts of the short retry loop after a refused cluster
    /// claim (another pod's recording, or a busy tuner), for exponential
    /// backoff.
    conflict_retries: Arc<Mutex<HashMap<String, u32>>>,
}

/// The item-layer services the guide refresh needs to keep `BaseItems` in step
/// with the channel lineup.
#[derive(Clone)]
struct LiveTvItemStore {
    /// Writes and deletes the channel item rows.
    persistence: Arc<dyn ItemPersistenceService>,
    /// Reads back the channel rows already stored, for the delete half of
    /// `GuideManager.CleanDatabase`.
    items: Arc<dyn ItemRepository>,
    /// Resolves (and provisions) the Live TV `UserView` the rows parent to.
    views: Arc<dyn UserViewManager>,
    /// Stores each programme's parental score with its rating, as v12.2's
    /// `CreateItems` and `UpdateItemsAsync` do (`OnMetadataChanged`).
    scorer: Arc<dyn ParentalRatingScorer>,
    /// A user's parental restrictions, which the guide reads apply over the
    /// programme items as upstream's `InternalItemsQuery(user)` does.
    restrictions: Arc<dyn ParentalRestrictions>,
}

/// The image services the guide uses; see [`FerrofinLiveTvManager::images`].
#[derive(Clone)]
struct LiveTvImages {
    /// Downloads remote images into the remote-image cache.
    providers: Arc<dyn ProviderManager>,
    /// Computes an image's cache tag.
    processor: Arc<dyn ImageProcessor>,
}

impl std::fmt::Debug for FerrofinLiveTvManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinLiveTvManager")
            .field("server_id", &self.server_id)
            .finish_non_exhaustive()
    }
}

/// A registered listings-provider backend (`IListingsProvider`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListingsBackend {
    /// `XmlTvListingsProvider` (`Type` `xmltv`).
    XmlTv,
    /// `SchedulesDirect` (`Type` `SchedulesDirect`).
    SchedulesDirect,
}

impl ListingsBackend {
    /// Port of `ListingsManager.GetProvider`: the backend registered for a
    /// `Type` (ignoring case), or `ResourceNotFoundException` (`404`) when
    /// there is none, a missing `Type` included.
    fn of(provider_type: Option<&str>) -> Result<Self, ServiceError> {
        match provider_type {
            Some(t) if eq_ordinal_ignore_case(t, "xmltv") => Ok(Self::XmlTv),
            Some(t) if eq_ordinal_ignore_case(t, crate::schedules_direct::PROVIDER_TYPE) => {
                Ok(Self::SchedulesDirect)
            }
            other => Err(ServiceError::not_found(format!(
                "Couldn't find provider of type {}",
                other.unwrap_or_default()
            ))),
        }
    }

    /// The backend's display name (`IListingsProvider.Name`).
    fn name(self) -> &'static str {
        match self {
            Self::XmlTv => "XmlTV",
            Self::SchedulesDirect => crate::schedules_direct::PROVIDER_NAME,
        }
    }
}

/// A tuner channel as the match ladder sees it (`ChannelInfo`'s `Id`,
/// `TunerChannelId`, `Number` and `Name`), from its lineup entry: the external
/// id its host minted (`m3u_…`, `hdhr_{GuideNumber}`), the guide key the tuner
/// stores as `TvgId`, the number and the name.
fn matcher_channel(
    external_id: String,
    tuner_host_id: &str,
    guide_key: String,
    number: String,
    name: String,
) -> TunerChannel {
    TunerChannel {
        id: external_id,
        tuner_channel_id: guide_key,
        number,
        name,
        tuner_host_id: tuner_host_id.to_owned(),
    }
}

/// A Schedules Direct station as the match ladder sees it.
fn sd_epg_channel(channel: SdChannel) -> EpgChannel {
    EpgChannel {
        id: channel.id.unwrap_or_default(),
        name: channel.name,
        number: channel.number,
        image_url: channel.image_url,
    }
}

/// What one listings provider supplied to a guide refresh, fetched before the
/// write lock is taken.
enum GuideSource {
    /// An XMLTV document and its `<channel>` list; the airings are read in the
    /// write half (`insert_programs`).
    XmlTv {
        document: XmlTvDocument,
        channels: Vec<XmltvChannel>,
        /// The guide channels with an airing the write half will keep.
        on_air: HashSet<String>,
    },
    /// Schedules Direct: the lineup's stations and the airings of each station
    /// it was asked for.
    SchedulesDirect {
        channels: Vec<EpgChannel>,
        programs: HashMap<String, Vec<SdProgram>>,
    },
}

impl GuideSource {
    /// The provider's channel list, as the match ladder looks it up.
    fn epg(&self) -> EpgChannelData {
        match self {
            Self::XmlTv { channels, .. } => {
                EpgChannelData::new(&channels.iter().map(epg_channel).collect::<Vec<_>>())
            }
            Self::SchedulesDirect { channels, .. } => EpgChannelData::new(channels),
        }
    }

    /// Whether the write half will put an airing of `guide_channel` on a tuner
    /// channel bound to it (`programs.Count > 0`).
    fn has_airings(&self, guide_channel: &str) -> bool {
        match self {
            Self::XmlTv { on_air, .. } => on_air.contains(guide_channel),
            Self::SchedulesDirect { programs, .. } => programs
                .get(guide_channel)
                .is_some_and(|airings| !airings.is_empty()),
        }
    }
}

/// The programme columns a listings provider supplies as they are, borrowed
/// from its own record (an XMLTV `<programme>` or a Schedules Direct
/// `ProgramInfo`).
struct ProgramFields<'a> {
    title: &'a str,
    overview: Option<&'a str>,
    image_url: Option<&'a str>,
    production_year: Option<i32>,
    episode_num: Option<&'a str>,
    is_new: bool,
    is_premiere: bool,
    official_rating: Option<&'a str>,
    is_live: bool,
}

impl<'a> ProgramFields<'a> {
    fn of_xmltv(prog: &'a XmltvProgramme) -> Self {
        Self {
            title: &prog.title,
            overview: prog.desc.as_deref(),
            image_url: prog.icon.as_deref(),
            production_year: prog.year,
            episode_num: prog.episode_num.as_deref(),
            is_new: prog.is_new,
            is_premiere: prog.is_premiere,
            official_rating: prog.rating.as_deref(),
            is_live: prog.is_live,
        }
    }

    /// The columns `GuideManager.GetProgram` takes from a Schedules Direct
    /// `ProgramInfo`. `IsNew` stays unset: the SD provider never sets it
    /// (the line is commented out upstream).
    fn of_schedules_direct(program: &'a SdProgram) -> Self {
        Self {
            title: &program.name,
            overview: program.overview.as_deref(),
            image_url: program.image_url.as_deref(),
            production_year: program.production_year,
            episode_num: None,
            is_new: false,
            is_premiere: program.is_premiere,
            official_rating: program.official_rating.as_deref(),
            is_live: program.is_live,
        }
    }
}

/// The derived classification of a Schedules Direct airing, as
/// `GuideManager.GetProgram` stores it: `IsSeries` widened by a non-empty
/// episode title, the rest as the provider set it.
fn sd_program_class(program: &SdProgram) -> ProgramClass {
    ProgramClass {
        is_movie: program.is_movie,
        is_series: program.is_series
            || program
                .episode_title
                .as_deref()
                .is_some_and(|title| !title.is_empty()),
        is_news: program.is_news,
        is_kids: program.is_kids,
        is_sports: program.is_sports,
        is_repeat: program.is_repeat,
        episode_title: program.episode_title.clone(),
        season_number: program.season_number,
        episode_number: program.episode_number,
        external_id: Some(program.id.clone()),
        external_series_id: program.series_id.clone().filter(|id| !id.trim().is_empty()),
        show_id: program.show_id.clone(),
    }
}

/// The programmes one channel's turn of the guide mirror created or updated,
/// each with its end, for `PreCacheImages`.
type RefreshedAirings = Vec<(Uuid, Option<DateTime<Utc>>)>;

/// One channel's turn of the guide mirror's writes: the items to save, their
/// values, the listings' images and the external ids.
type ProgramWrites = (
    Vec<BaseItemEntity>,
    Vec<(Uuid, Vec<(i32, String)>)>,
    Vec<(Uuid, ProgramImages)>,
    Vec<(Uuid, Vec<(String, String)>)>,
);

/// What a guide refresh could not store: PostgreSQL has no index entry for a text so
/// long, which only a damaged playlist or guide has. A channel or programme with such a
/// name has no item, or keeps the one stored earlier; the guide still lists it, because
/// its own tables have no index on names. A channel with such a guide id keeps what is
/// stored of it, and a programme with such a genre lacks only its link to that genre.
#[derive(Debug, Default)]
struct LeftOut {
    count: usize,
    /// The name of the first channel or programme, cut short.
    first: String,
    /// The first genre, with its programme's title. Both cut short.
    genre: Option<(String, String)>,
}

/// How many characters of a text of one [`LeftOut`] are logged: enough to find it in
/// the file, and few, because the text may be what is too long.
const LEFT_OUT_TEXT_CHARS: usize = 80;

impl LeftOut {
    fn note(&mut self, name: &str, genre: Option<&str>) {
        let cut = |text: &str| text.chars().take(LEFT_OUT_TEXT_CHARS).collect::<String>();
        let (name, genre) = (cut(name), genre.map(cut));
        tracing::debug!(
            ?name,
            genre,
            "live tv: left out, a text is too long for a PostgreSQL index"
        );
        if self.count == 0 {
            self.first.clone_from(&name);
        }
        self.count += 1;
        if self.genre.is_none() {
            self.genre = genre.map(|genre| (genre, name));
        }
    }

    /// One line for the whole refresh: every refresh reads the same file again. It
    /// names a genre whatever came first: a genre is reported only by the refresh that
    /// stores its programme, because the next one finds the programme unchanged.
    fn warn(&self) {
        if self.count > 0 {
            let (genre, genre_of) = self.genre.as_ref().map(|(a, b)| (&**a, &**b)).unzip();
            tracing::warn!(
                count = self.count,
                first = ?self.first,
                genre,
                genre_of,
                "live tv: left out channels, programmes or genres with a text too long for a PostgreSQL index"
            );
        }
    }
}

/// Saves `rows`, `chunk` at a time, and returns those that are left out ([`LeftOut`]).
///
/// A chunk that is refused is saved again in halves, down to the row it was refused
/// for, so `save` has to take a row that it stored already.
async fn save_in_chunks<'a, T, F>(
    rows: &'a [T],
    chunk: usize,
    save: impl Fn(&'a [T]) -> F,
) -> Result<Vec<&'a T>, ServiceError>
where
    F: Future<Output = Result<(), ServiceError>>,
{
    let mut refused = Vec::new();
    // A caller may pass the length of an empty list, and `chunks(0)` panics.
    let mut unsaved: Vec<&[T]> = rows.chunks(chunk.max(1)).rev().collect();
    while let Some(rows) = unsaved.pop() {
        match (save(rows).await, rows) {
            (Err(ServiceError::Db(err)), [row]) if err.is_too_long_for_an_index() => {
                refused.push(row);
            }
            (Err(ServiceError::Db(err)), _) if err.is_too_long_for_an_index() => {
                let (first, second) = rows.split_at(rows.len() / 2);
                unsaved.extend([second, first]);
            }
            (saved, _) => saved?,
        }
    }
    Ok(refused)
}

/// A guide write's rows, built as the write draws them.
///
/// Boxed so the iterator's closure types never reach the futures holding it
/// across `write_program_rows`' awaits: as plain types they fail rustc's
/// higher-ranked `Send` check on the `async_trait` refresh future ("not
/// general enough"), with or without annotated closure arguments.
type ProgramRows<'a> = Box<dyn Iterator<Item = ProgramRow<'a>> + Send + 'a>;

/// One `(channel, programme)` binding ready to insert.
struct ProgramRow<'a> {
    /// The programme item's id (`LiveTvDtoService.GetInternalProgramId`).
    id: Uuid,
    channel_id: &'a String,
    /// The provider's programme id suffixed with `_{channelExternalId}`
    /// (`ListingsManager.GetProgramsAsync`) — the listings-facing id the item
    /// GUID is derived from.
    external_id: Option<String>,
    start: String,
    end: Option<String>,
    genres: Option<String>,
    class: ProgramClass,
    fields: ProgramFields<'a>,
    /// What the listing sets beyond the airing's own columns.
    listing: ProgramListing,
    /// The listing's artwork, for the item mirror's `UpdateImages`.
    images: ProgramImages,
}

/// The `ProgramInfo` fields `GuideManager.GetProgram` stores that only one of
/// the listings providers fills.
#[derive(Debug, Clone, Default)]
struct ProgramListing {
    /// `Etag`: XMLTV's [`xmltv_etag`], or Schedules Direct's `md5`.
    etag: Option<String>,
    /// `Audio` (Schedules Direct), as its stored `ProgramAudio` number.
    audio: Option<i32>,
    /// `IsHD` (Schedules Direct).
    is_hd: Option<bool>,
    /// `OriginalAirDate` (Schedules Direct), as stored.
    original_air_date: Option<String>,
    /// `SeriesProviderIds["Zap2It"]` (Schedules Direct).
    series_zap2it: Option<String>,
}

/// The rows one XMLTV airing becomes: one for each tuner channel that takes its
/// listings from the airing's guide channel, classified against the listings
/// provider's category lists as `XmlTvListingsProvider.GetProgramInfo` does.
fn xmltv_program_rows<'a>(
    prog: &'a XmltvProgramme,
    by_epg_channel: &'a HashMap<String, Vec<(String, String)>>,
    classes: &CategoryClasses,
) -> impl Iterator<Item = ProgramRow<'a>> + 'a {
    let channels = by_epg_channel
        .get(&prog.channel_id)
        .map_or(&[][..], Vec::as_slice);
    let start = opt_datetime_to_db(prog.start.map(|d| d.with_timezone(&Utc))).unwrap_or_default();
    let end = opt_datetime_to_db(prog.stop.map(|d| d.with_timezone(&Utc)));
    let genres = if prog.categories.is_empty() {
        None
    } else {
        serde_json::to_string(&prog.categories).ok()
    };
    let class = classes.classify(prog);
    // Computed by the provider, before `ListingsManager` suffixes the id.
    let listing = ProgramListing {
        etag: xmltv_etag(prog, &class),
        ..ProgramListing::default()
    };
    channels.iter().map(move |(channel_id, channel_external)| {
        // `ListingsManager.GetProgramsAsync` (v10.11.8
        // ListingsManager.cs:151-155) suffixes the provider's id with
        // `"_" + channel.Id` — the tuner's external channel id — and
        // `LiveTvDtoService.GetInternalProgramId` hashes the result.
        let external_id = class
            .external_id
            .as_ref()
            .map(|base| format!("{base}_{channel_external}"));
        let id = external_id.as_deref().map_or_else(
            // No readable start: upstream builds the id from year 1, the
            // same for every such airing of the channel; this one keys it
            // on the channel and title instead (the parity row's
            // divergence).
            || internal_program_id(&format!("{channel_external}_{}", prog.title)),
            internal_program_id,
        );
        ProgramRow {
            id,
            channel_id,
            external_id,
            start: start.clone(),
            end: end.clone(),
            genres: genres.clone(),
            class: class.clone(),
            fields: ProgramFields::of_xmltv(prog),
            listing: listing.clone(),
            // `XmlTvListingsProvider.GetProgramInfo`'s `ImageUrl`,
            // `ThumbImageUrl` and `BackdropImageUrl`.
            images: ProgramImages {
                primary: prog.icon.clone(),
                thumb: prog.still_image.clone(),
                backdrop: prog.backdrop_image.clone(),
            },
        }
    })
}

/// The airing's `ProgramInfo.Etag`, as `XmlTvListingsProvider.GetProgramInfoWithEtag`
/// computes it over the fields `GetProgramInfo` fills (after its movie reset).
fn xmltv_etag(prog: &XmltvProgramme, class: &ProgramClass) -> Option<String> {
    fn non_empty(s: Option<&str>) -> Option<&str> {
        s.filter(|s| !s.is_empty())
    }
    crate::xmltv_etag::xmltv_program_etag(&crate::xmltv_etag::EtagInput {
        id: class.external_id.as_deref(),
        channel_id: &prog.channel_id,
        // `XmlTvProgram.Title` is null for a programme with no `<title>`.
        name: (!prog.missing_title).then_some(prog.title.as_str()),
        official_rating: non_empty(prog.rating.as_deref()),
        overview: prog.desc.as_deref(),
        start: prog.start.map(|d| d.to_utc()),
        end: prog.stop.map(|d| d.to_utc()),
        genres: prog
            .categories
            .iter()
            .map(String::as_str)
            .filter(|c| !c.trim().is_empty())
            .collect(),
        is_repeat: class.is_repeat,
        episode_title: class.episode_title.as_deref(),
        image_url: non_empty(prog.icon.as_deref()),
        thumb_image_url: non_empty(prog.still_image.as_deref()),
        backdrop_image_url: non_empty(prog.backdrop_image.as_deref()),
        is_movie: class.is_movie,
        is_sports: class.is_sports,
        // The provider's `Episode?.Episode is not null`, which the movie reset
        // clears with the episode number.
        is_series: class.episode_number.is_some(),
        is_live: prog.is_live,
        is_news: class.is_news,
        is_kids: class.is_kids,
        is_premiere: prog.is_premiere,
        production_year: prog.year,
        series_id: class.external_series_id.as_deref(),
        show_id: Some(&class.show_id),
        season_number: class.season_number,
        episode_number: class.episode_number,
    })
}

/// What `XmlTvListingsProvider.GetProgramInfo` derives for one airing beyond
/// the raw XMLTV fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // they are the upstream ProgramInfo flags
struct ProgramClass {
    is_movie: bool,
    is_series: bool,
    is_news: bool,
    is_kids: bool,
    is_sports: bool,
    is_repeat: bool,
    /// `ProgramInfo.EpisodeTitle` — cleared for movies.
    episode_title: Option<String>,
    season_number: Option<i32>,
    /// Cleared for movies.
    episode_number: Option<i32>,
    /// `ProgramInfo.Id`: `{channelId}_{start:O}`.
    external_id: Option<String>,
    /// `ProgramInfo.SeriesId`: the title's MD5 (`N`) when the airing is an episode.
    external_series_id: Option<String>,
    /// `ProgramInfo.ShowId` — the showing-identity key a DVR series rule
    /// matches on, derived from the airing's PRE-movie-reset fields.
    show_id: String,
}

/// The listings provider's category lists (`ListingsProviderInfo`), each
/// falling back to Jellyfin's defaults when the provider carries none, held
/// folded by `ordinal_ignore_case_key` so an airing folds only its own categories.
struct CategoryClasses {
    news: Vec<String>,
    sports: Vec<String>,
    kids: Vec<String>,
    movie: Vec<String>,
}

impl CategoryClasses {
    fn from_provider(provider: &ListingsProviderInfo) -> Self {
        let defaults = ListingsProviderInfo::default();
        // A null entry matches no category: upstream's span `Contains` reads it
        // as empty, and an airing's blank categories are dropped before it.
        let pick = |own: &Option<Vec<Option<String>>>, default: &Option<Vec<Option<String>>>| {
            own.as_ref().or(default.as_ref()).map_or_default(|list| {
                list.iter()
                    .flatten()
                    .map(|entry| ordinal_ignore_case_key(entry))
                    .collect()
            })
        };
        Self {
            news: pick(&provider.news_categories, &defaults.news_categories),
            sports: pick(&provider.sports_categories, &defaults.sports_categories),
            kids: pick(&provider.kids_categories, &defaults.kids_categories),
            movie: pick(&provider.movie_categories, &defaults.movie_categories),
        }
    }

    /// `programCategories.Any(c => list.Contains(c, OrdinalIgnoreCase))`, over
    /// a list and categories both already folded by `ordinal_ignore_case_key`
    /// (not `upper_invariant`: `OrdinalIgnoreCase` keeps the long `ſ`, which
    /// `ToUpperInvariant` maps to `S`).
    fn any_in(list: &[String], categories: &[String]) -> bool {
        categories.iter().any(|c| list.contains(c))
    }

    /// `ProgramInfo.ShowId` for one airing, as
    /// `XmlTvListingsProvider.GetProgramInfo` computes it (v10.11.8
    /// XmlTvListingsProvider.cs:185-212).
    ///
    /// The block runs BEFORE the `IsMovie` reset four lines below it, so the
    /// inputs are the RAW `<sub-title>`/episode number even for a movie, and
    /// `IsSeries` is still the provider's own `Episode.Episode is not null`
    /// rather than the widened value `GuideManager.GetProgram` later stores.
    /// That is why the value is computed here, at ingest, and persisted: the
    /// stored row has already had a movie's episode fields cleared and can no
    /// longer reproduce it.
    fn show_id(
        prog: &crate::xmltv::XmltvProgramme,
        season_number: Option<i32>,
        episode_number: Option<i32>,
    ) -> String {
        derive_show_id(
            &prog.title,
            prog.sub_title.as_deref(),
            season_number,
            episode_number,
            // `programInfo.IsSeries` at this point in the C# is the provider's
            // `program.Episode.Episode is not null`.
            episode_number.is_some(),
            prog.is_previously_shown && !prog.is_new,
            prog.start.map(|start| start.with_timezone(&Utc)),
        )
    }

    /// Port of the derived part of `XmlTvListingsProvider.GetProgramInfo`.
    fn classify(&self, prog: &crate::xmltv::XmltvProgramme) -> ProgramClass {
        let categories: Vec<String> = prog
            .categories
            .iter()
            .filter(|c| !c.trim().is_empty())
            .map(|c| ordinal_ignore_case_key(c))
            .collect();
        let (season_number, episode_number) = (prog.season_number, prog.episode_number);
        let is_movie = Self::any_in(&self.movie, &categories);
        // The provider's `IsSeries = Episode is not null` is widened by
        // `GuideManager.GetProgram` to `|| !IsNullOrEmpty(EpisodeTitle)`; a movie
        // clears the episode number and title first, so it stays false.
        let episode_title = if is_movie {
            None
        } else {
            prog.sub_title.clone()
        };
        // `!string.IsNullOrEmpty(info.EpisodeTitle)`: an empty `<sub-title/>`
        // is no episode title.
        let is_series = !is_movie
            && (episode_number.is_some()
                || episode_title.as_deref().is_some_and(|t| !t.is_empty()));
        // `program.Title?.GetMD5()`: an empty title still hashes; none does not.
        let external_series_id = episode_number.filter(|_| !prog.missing_title).map(|_| {
            ferrofin_common::extensions::get_md5(&prog.title)
                .simple()
                .to_string()
        });
        ProgramClass {
            // `if (string.IsNullOrWhiteSpace(program.ProgramId)) { … md5 … } else
            // { programInfo.ShowId = program.ProgramId; }`.
            show_id: prog
                .program_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| Self::show_id(prog, season_number, episode_number)),
            is_movie,
            is_series,
            is_news: Self::any_in(&self.news, &categories),
            is_kids: Self::any_in(&self.kids, &categories),
            is_sports: Self::any_in(&self.sports, &categories),
            is_repeat: prog.is_previously_shown && !prog.is_new,
            episode_title,
            season_number,
            episode_number: if is_movie { None } else { episode_number },
            // `XmlTvListingsProvider.GetProgramInfo`: `$"{channelId}_{start:O}"`
            // (v10.11.8 XmlTvListingsProvider.cs:216). `{0:O}` on a
            // `DateTimeOffset` is `yyyy-MM-ddTHH:mm:ss.fffffff` plus the source
            // offset as `+HH:mm` — never `Z`, and never normalised to UTC, so a
            // `+0100` guide really does render `+01:00`. `ListingsManager`
            // appends `"_" + channel.Id` afterwards (ListingsManager.cs:151-155);
            // that half needs the owning channel, so it is added at the
            // insert site.
            external_id: prog.start.map(|start| {
                format!(
                    "{}_{}.{:07}{}",
                    prog.channel_id,
                    start.format("%Y-%m-%dT%H:%M:%S"),
                    start.timestamp_subsec_nanos() / 100,
                    start.offset()
                )
            }),
            external_series_id,
        }
    }
}

/// A fired timer's claim on its capture, held from the in-progress check
/// until `record_stream` returns, which is after the whole capture (hours,
/// for a long showing) or its failure. A second fire of the same timer
/// meanwhile finds the claim taken and stands down. Dropping the claim, a
/// panic's unwind included, releases the timer.
struct FiringClaim {
    firing: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl FiringClaim {
    /// Claims timer `id`, unless a fire of it already holds the claim.
    fn take(firing: &Arc<Mutex<HashSet<String>>>, id: &str) -> Option<Self> {
        firing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned())
            .then(|| Self {
                firing: Arc::clone(firing),
                id: id.to_owned(),
            })
    }
}

impl Drop for FiringClaim {
    fn drop(&mut self) {
        self.firing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Reads an XMLTV document's channels, and whether it is readable, from its
/// file on the blocking pool, and hands the document back with the result.
/// Every programme's children are read past, unbuilt; of the airings only the
/// guide channels with one that `airs` accepts are kept.
///
/// A large IPTV guide is hundreds of megabytes and takes seconds to parse, and
/// a guide refresh reads each document twice (channels here, then the bound
/// channels' airings in [`spool_guide`]), so neither read runs on a runtime
/// worker. The file is read as a stream, as `XmlTvReader` reads it
/// (Jellyfin.XmlTv `XmlTvReader.GetChannels`/`GetProgrammes`), so neither read
/// holds it whole.
async fn parse_guide(
    document: XmlTvDocument,
    language: Option<String>,
    airs: impl Fn(&XmltvProgramme) -> bool + Send + 'static,
) -> Result<(XmlTvDocument, Xmltv, HashSet<String>), ServiceError> {
    tokio::task::spawn_blocking(move || {
        let mut on_air = HashSet::new();
        let note = |prog: &XmltvProgramme| {
            if !on_air.contains(&prog.channel_id) && airs(prog) {
                on_air.insert(prog.channel_id.clone());
            }
            false
        };
        let guide = read_document(&document, language.as_deref(), note, |_| {});
        (document, guide, on_air)
    })
    .await
    .map_err(|e| ServiceError::Backend(format!("XMLTV parse task failed: {e}")))
}

/// Reads `document` from its start, handing each programme `keep` accepts on
/// its start tag to `each` ([`read_xmltv_each`]).
fn read_document(
    document: &XmlTvDocument,
    language: Option<&str>,
    keep: impl FnMut(&XmltvProgramme) -> bool,
    each: impl FnMut(XmltvProgramme),
) -> Xmltv {
    match document.reader() {
        Ok(reader) => read_xmltv_each(reader, language, keep, each),
        Err(e) => Xmltv {
            error: Some(format!("the XMLTV document could not be read: {e}")),
            ..Xmltv::default()
        },
    }
}

/// Reads an XMLTV document on the blocking pool, as [`parse_guide`] does, but
/// sets each programme `keep` accepts aside in an anonymous file in `dir`, one
/// JSON object a line, instead of keeping it. Answers the file, rewound, with
/// the read's [`Xmltv::error`]; the document is dropped once it is read.
///
/// This is the guide write's read of a provider's airings. Upstream holds one
/// channel's airings at a time (`GuideManager.RefreshChannelsInternal` asks
/// `XmlTvListingsProvider.GetProgramsAsync` for each channel in turn, v12.4
/// GuideManager.cs:232-339); this read holds one airing at a time. Writing
/// the airings as they are read instead would hold the database's one writer
/// connection for the rest of the document's read, which for a large guide is
/// seconds of every other write waiting; from the file, the write takes them
/// back as fast as it stores them.
///
/// The file costs about the kept airings' size in the cache directory until
/// the write ends. When it cannot be written (a full disk), the refresh stops
/// before it writes anything, as it does when the second read fails; the rest
/// of the document is still read, since the reader cannot stop part-way.
async fn spool_guide(
    document: XmlTvDocument,
    dir: PathBuf,
    language: Option<String>,
    keep: impl FnMut(&XmltvProgramme) -> bool + Send + 'static,
) -> Result<(std::fs::File, Option<String>), ServiceError> {
    use std::io::{Seek as _, Write as _};
    let spool_error = |e| ServiceError::from(LiveTvError::io("set the guide's airings aside", e));
    tokio::task::spawn_blocking(move || {
        let spool = std::fs::create_dir_all(&dir)
            .and_then(|()| tempfile::tempfile_in(&dir))
            .map_err(spool_error)?;
        let mut out = std::io::BufWriter::new(spool);
        let mut failed = None;
        let guide = read_document(&document, language.as_deref(), keep, |prog| {
            if failed.is_none() {
                failed = serde_json::to_writer(&mut out, &prog)
                    .map_err(std::io::Error::from)
                    .and_then(|()| out.write_all(b"\n"))
                    .err();
            }
        });
        drop(document);
        if let Some(e) = failed {
            return Err(spool_error(e));
        }
        let mut spool = out.into_inner().map_err(|e| spool_error(e.into_error()))?;
        spool.rewind().map_err(spool_error)?;
        Ok((spool, guide.error))
    })
    .await
    .map_err(|e| ServiceError::Backend(format!("XMLTV parse task failed: {e}")))?
}

/// Reads up to `count` airings back from a file [`spool_guide`] wrote, on the
/// blocking pool, and hands the file back, positioned after them. Fewer than
/// `count` means the file has ended.
async fn read_spooled(
    mut spool: std::io::BufReader<std::fs::File>,
    count: usize,
) -> Result<(std::io::BufReader<std::fs::File>, Vec<XmltvProgramme>), ServiceError> {
    use std::io::BufRead as _;
    tokio::task::spawn_blocking(move || {
        let mut batch = Vec::with_capacity(count);
        let mut line = String::new();
        while batch.len() < count {
            line.clear();
            let read = spool
                .read_line(&mut line)
                .and_then(|read| {
                    if read == 0 {
                        return Ok(None);
                    }
                    serde_json::from_str(&line)
                        .map(Some)
                        .map_err(std::io::Error::from)
                })
                .map_err(|e| {
                    ServiceError::from(LiveTvError::io("read the guide's airings back", e))
                })?;
            match read {
                Some(airing) => batch.push(airing),
                None => break,
            }
        }
        Ok((spool, batch))
    })
    .await
    .map_err(|e| ServiceError::Backend(format!("guide spool read task failed: {e}")))?
}

impl FerrofinLiveTvManager {
    /// Replaces the registered tuner hosts.
    ///
    /// Test-only seam. The real set is upstream's fixed DI registration
    /// (`LiveTvServiceCollectionExtensions.AddLiveTvServices`), so there is no
    /// production reason to swap it; a test needs one to drive
    /// `discover_tuners` without broadcasting on the host's network.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_tuner_hosts(
        mut self,
        hosts: Vec<Arc<dyn crate::tuner_host::TunerHost>>,
    ) -> Self {
        self.hosts = hosts;
        self
    }

    /// Creates the manager over the given database and source fetcher, caching
    /// Schedules Direct documents under `cache_dir` (the application cache
    /// path — `IApplicationPaths.CachePath` upstream).
    #[must_use]
    pub fn new(
        db: Database,
        fetcher: Arc<dyn SourceFetcher>,
        server_id: String,
        cache_dir: impl Into<ferrofin_util::directory_path::DirectoryPath>,
    ) -> Self {
        let cache_dir: ferrofin_util::directory_path::DirectoryPath = cache_dir.into();
        let xmltv = crate::xmltv_cache::XmlTvCache::new(Arc::clone(&fetcher), cache_dir.clone());
        // The same two hosts, in the same order, that
        // `LiveTvServiceCollectionExtensions.AddLiveTvServices` registers
        // (v10.11.8 LiveTvServiceCollectionExtensions.cs:41-42): HDHomeRun
        // then M3U. The ORDER of registration is not the advertised order —
        // `GetTunerHostTypes` sorts by name — but keeping it identical means a
        // future first-match rule cannot silently diverge.
        let local_network = Arc::new(OnceLock::new());
        let hosts: Vec<Arc<dyn crate::tuner_host::TunerHost>> = vec![
            Arc::new(crate::hdhomerun::HdHomerunHost::new(Arc::clone(&fetcher))),
            Arc::new(
                crate::tuner_host::M3uTunerHost::new(Arc::clone(&fetcher))
                    .sharing_local_network(Arc::clone(&local_network)),
            ),
        ];
        let schedules_direct = SchedulesDirect::new(fetcher, cache_dir);
        Self {
            db,
            hosts,
            users: None,
            server_id,
            item_store: OnceLock::new(),
            images: OnceLock::new(),
            live_tv_view: OnceLock::new(),
            timer_events: Arc::new(OnceLock::new()),
            tuner_flag: Arc::new(AtomicBool::new(false)),
            dto: OnceLock::new(),
            paths: LiveTvPaths::default(),
            tuner_source: Arc::new(crate::stream::ReqwestTunerSource::new()),
            local_api: Arc::new(OnceLock::new()),
            local_network,
            live_streams: Arc::new(Mutex::new(HashMap::new())),
            active_recordings: Arc::new(Mutex::new(HashMap::new())),
            armed_timers: Arc::new(Mutex::new(HashMap::new())),
            retry_counts: Arc::new(Mutex::new(HashMap::new())),
            read_retry_counts: Arc::new(Mutex::new(HashMap::new())),
            firing: Arc::new(Mutex::new(HashSet::new())),
            stopped: Arc::new(tokio::sync::watch::Sender::new(false)),
            unparseable_rows: Arc::new(Mutex::new(HashMap::new())),
            options_warned: Arc::new(Mutex::new(None)),
            encoder: None,
            recording_library: Arc::new(OnceLock::new()),
            recording_folders_lock: Arc::new(tokio::sync::Mutex::new(())),
            keep_up_to_lock: Arc::new(tokio::sync::Mutex::new(())),
            options_write_lock: Arc::new(OnceLock::new()),
            self_writes: None,
            release_date_format: crate::recording_metadata::default_release_date_format(),
            metadata_language: None,
            open_lock: Arc::new(tokio::sync::Mutex::new(())),
            guide_lock: Arc::new(tokio::sync::Mutex::new(())),
            refresh_generation: Arc::new(AtomicU64::new(0)),
            schedules_direct,
            xmltv,
            ownership: None,
            conflict_retries: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Attaches the cluster ownership a capture claims before its tuner
    /// opens (PostgreSQL, HA-07). Without one (SQLite) the single process
    /// owns every capture.
    #[must_use]
    pub fn with_recording_ownership(mut self, ownership: Arc<dyn RecordingOwnership>) -> Self {
        self.ownership = Some(ownership);
        self
    }

    /// Brackets each recording on `guard` from the moment its file is chosen
    /// until it is settled, as `RecordingsManager.RecordStream` does. Called
    /// once by the composition root.
    #[must_use]
    pub fn with_self_writes(mut self, guard: Arc<dyn SelfWriteGuard>) -> Self {
        self.self_writes = Some(guard);
        self
    }

    /// Which Schedules Direct images may be asked for, for whatever downloads
    /// them.
    #[must_use]
    pub fn schedules_direct_images(&self) -> Arc<dyn SchedulesDirectImages> {
        Arc::new(self.schedules_direct.clone())
    }

    /// Gives the M3U tuner host the server's local-network check
    /// (`NetworkManager.IsInLocalNetwork(string)`), which decides whether a
    /// channel's source is remote. Without it, only private IP literals count
    /// as local.
    #[must_use]
    pub fn with_local_network(self, check: crate::stream::LocalNetworkCheck) -> Self {
        // Set once, before the manager is shared; a second call keeps the first.
        let _ = self.local_network.set(check);
        self
    }

    /// Attaches the media encoder the encoded recorder runs ffmpeg through.
    ///
    /// Without one, a source that needs remuxing cannot be recorded at all —
    /// which is also true of upstream on a server with no ffmpeg.
    #[must_use]
    pub fn with_encoder(mut self, encoder: Arc<dyn MediaEncoder>) -> Self {
        self.encoder = Some(encoder);
        self
    }

    /// Writes a recording NFO's dates in the NFO options' `ReleaseDateFormat`
    /// (the `xbmcmetadata` named configuration). Without one they are written
    /// `yyyy-MM-dd`, that option's default.
    #[must_use]
    pub fn with_release_date_format(
        mut self,
        format: crate::recording_metadata::ReleaseDateFormat,
    ) -> Self {
        self.release_date_format = format;
        self
    }

    /// Reads the server's `PreferredMetadataLanguage` through `language`, each
    /// time a guide is read, so a changed setting applies to the next read.
    /// It is the language an XMLTV guide is read in when its provider names
    /// none (`guide_language`). Without one (tests) a
    /// guide is read with no language.
    #[must_use]
    pub fn with_metadata_language(
        mut self,
        language: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        self.metadata_language = Some(language);
        self
    }

    /// The language an XMLTV guide is read in: `XmlTvListingsProvider.GetLanguage`
    /// (v12.2 :53-60), the provider's `PreferredLanguage` unless it is blank,
    /// else the server's `PreferredMetadataLanguage`.
    fn guide_language(&self, provider: &ListingsProviderInfo) -> Option<String> {
        provider
            .preferred_language
            .clone()
            .filter(|language| !language.trim().is_empty())
            .or_else(|| self.metadata_language.as_ref().map(|language| language()))
    }

    /// Sets the on-disk locations the live-stream buffer and DVR recordings use.
    #[must_use]
    pub fn with_paths(mut self, paths: LiveTvPaths) -> Self {
        self.paths = paths;
        self
    }

    /// Replaces the tuner HTTP seam (tests serve an in-memory broadcast).
    #[cfg(test)]
    #[must_use]
    pub fn with_tuner_source(mut self, source: Arc<dyn TunerStreamSource>) -> Self {
        self.tuner_source = source;
        self
    }

    /// Attaches the library side of the recording folders, which is what makes
    /// a recording a library item, and the lock a save of the `livetv` named
    /// configuration holds, which keeps `MediaLocationsCreated` from racing one.
    ///
    /// The composition root calls this once the library layer exists; a second
    /// call is ignored.
    pub fn set_recording_library(
        &self,
        library: Arc<dyn RecordingLibrary>,
        options_write_lock: Arc<tokio::sync::Mutex<()>>,
    ) {
        let _ = self.recording_library.set(library);
        let _ = self.options_write_lock.set(options_write_lock);
    }

    /// Attaches the host that answers where this server's API is reached
    /// locally (C# `GetApiUrlForLocalAccess()`), which the live stream buffer
    /// and in-progress recordings are served from.
    ///
    /// The composition root calls this once the application host exists; a
    /// second call is ignored.
    pub fn set_local_api_access(&self, access: Arc<dyn LocalApiAccess>) {
        let _ = self.local_api.set(access);
    }

    /// Attaches the user manager so `GET /LiveTv/Info` can list the users who may
    /// use Live TV (the composition root wires it; tests may leave it off).
    #[must_use]
    pub fn with_users(mut self, users: Arc<dyn ferrofin_traits::library::UserManager>) -> Self {
        self.users = Some(users);
        self
    }

    /// Attaches the DTO service the channel/programme projections run through
    /// (builder form, for tests; the composition root uses `set_dto`).
    #[cfg(test)]
    #[must_use]
    pub fn with_dto(self, dto: Arc<dyn DtoService>) -> Self {
        let _ = self.dto.set(dto);
        self
    }

    /// Attaches the DTO service after construction — the composition root's
    /// form, because the DTO service is built later than this manager (see the
    /// field doc). A second call is ignored.
    pub fn set_dto(&self, dto: Arc<dyn DtoService>) {
        let _ = self.dto.set(dto);
    }

    /// Attaches the item layer the guide refresh mirrors channels into: the
    /// persistence service that writes the rows, the repository that reads back
    /// the ones already stored, the user-view manager that resolves the
    /// Live TV `UserView` they parent to, the scorer that stores a programme's
    /// parental score, and the parental restrictions the guide reads apply.
    ///
    /// The composition-root form (a second call is ignored), for the same
    /// reason [`set_dto`](Self::set_dto) exists: all of them are constructed
    /// after this manager.
    pub fn set_item_store(
        &self,
        persistence: Arc<dyn ItemPersistenceService>,
        items: Arc<dyn ItemRepository>,
        views: Arc<dyn UserViewManager>,
        scorer: Arc<dyn ParentalRatingScorer>,
        restrictions: Arc<dyn ParentalRestrictions>,
    ) {
        let _ = self.item_store.set(LiveTvItemStore {
            persistence,
            items,
            views,
            scorer,
            restrictions,
        });
    }

    /// Attaches the image services (see the `images` field). The
    /// composition-root form; a second call is ignored.
    pub fn set_images(
        &self,
        providers: Arc<dyn ProviderManager>,
        processor: Arc<dyn ImageProcessor>,
    ) {
        let _ = self.images.set(LiveTvImages {
            providers,
            processor,
        });
    }

    /// Pushes the timer events this manager raises, in the order it raised
    /// them, to the sessions of the users holding `EnableLiveTvAccess`
    /// (`RecordingNotifier.SendMessage`). The composition root runs the
    /// returned task for the host's lifetime; a second call relays nothing.
    ///
    /// The events are queued, so a push never waits under a lock its timer
    /// change holds (a guide refresh's `guide_lock`) and a failed one does not
    /// fail the change.
    pub fn relay_timer_events(
        &self,
        sessions: Arc<dyn SessionManager>,
    ) -> impl Future<Output = ()> + Send + use<> {
        let (events, mut raised) = tokio::sync::mpsc::unbounded_channel();
        let _ = self.timer_events.set(events);
        async move {
            while let Some((message_type, data)) = raised.recv().await {
                if let Err(error) = sessions
                    .send_message_to_sessions_with_permission(
                        PermissionKind::EnableLiveTvAccess,
                        message_type,
                        &data,
                    )
                    .await
                {
                    tracing::debug!(%error, ?message_type, "live tv: could not push a timer event");
                }
            }
        }
    }

    /// Raises one of the four timer events, its body C#'s `TimerEventInfo`:
    /// the timer's `Id` and, for a created one, its `ProgramId`.
    fn raise_timer_event(
        &self,
        message_type: SessionMessageType,
        timer_id: &str,
        program_id: Option<&str>,
    ) {
        let Some(events) = self.timer_events.get() else {
            return;
        };
        let mut data = serde_json::json!({ "Id": timer_id });
        if let Some(program_id) = program_id {
            data["ProgramId"] = program_id.into();
        }
        // Refused only once the relay has stopped with its host.
        let _ = events.send((message_type, data.to_string()));
    }

    /// Port of `GuideManager.PreCacheImages`: the remote images of the
    /// programmes this refresh created or updated and that end within
    /// [`PRE_CACHE_DAYS`] are downloaded ahead of the first request, at most
    /// [`PRE_CACHE_PARALLELISM`] (or the core count, when lower) at a time. A
    /// failed download only means the image is fetched on its first request
    /// instead.
    ///
    /// An image Schedules Direct must not be asked for again is taken off its
    /// programmes instead ([`Self::drop_images`]), as jellyfin/jellyfin#18048
    /// (merged after v12.4) does, so that no client is offered it.
    ///
    /// `programs` come one group per channel, and each group's images are
    /// read when its turn comes, as upstream pre-caches each channel's
    /// programmes once it has stored them.
    ///
    /// A `stop` ends it before the next channel's images, as upstream's
    /// refresh throws before its next channel; returns whether every
    /// channel had its turn.
    async fn pre_cache_images(&self, programs: &[RefreshedAirings], stop: &ScanCancel) -> bool {
        let (Some(store), Some(images)) = (self.item_store.get(), self.images.get()) else {
            return true;
        };
        let max_cache_date = Utc::now() + chrono::Duration::days(PRE_CACHE_DAYS);
        let parallelism = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .min(PRE_CACHE_PARALLELISM);
        // Once per URL: many airings share a series' poster, and two downloads
        // of one URL would race. Each with the images that show it.
        let mut shown: HashMap<String, Vec<(Uuid, ImageType)>> = HashMap::new();
        let mut withdrawn: Vec<String> = Vec::new();
        let mut failed = 0_usize;
        let settle = |done, withdrawn: &mut Vec<String>, failed: &mut usize| match done {
            Ok((path, Err(ServiceError::NotFound(_)))) => withdrawn.push(path),
            Ok((_, Err(_))) => *failed += 1,
            Ok((_, Ok(_))) | Err(_) => {}
        };
        let mut downloads = tokio::task::JoinSet::new();
        let mut finished = true;
        for group in programs {
            if stop.is_cancelled() {
                finished = false;
                break;
            }
            let ids: Vec<Uuid> = group
                .iter()
                .filter(|(_, end)| end.is_some_and(|end| end < max_cache_date))
                .map(|(id, _)| *id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            let rows = match store.items.get_image_infos_batch(&ids).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(%error, "live tv: could not read the programme images to pre-cache");
                    break;
                }
            };
            let remote = rows
                .into_iter()
                .flat_map(|(id, images)| images.into_iter().map(move |image| (id, image)))
                .filter(|(_, image)| !image.is_local_file());
            for (id, image) in remote {
                let path = image.path;
                if let Some(known) = shown.get_mut(&path) {
                    known.push((id, image.image_type));
                    continue;
                }
                shown.insert(path.clone(), vec![(id, image.image_type)]);
                if downloads.len() >= parallelism
                    && let Some(done) = downloads.join_next().await
                {
                    settle(done, &mut withdrawn, &mut failed);
                }
                let providers = Arc::clone(&images.providers);
                downloads.spawn(tracing::Instrument::in_current_span(async move {
                    let cached = providers.cached_remote_image(&path).await;
                    if let Err(error) = &cached {
                        tracing::debug!(%error, "live tv: could not pre-cache a programme image");
                    }
                    (path, cached)
                }));
            }
        }
        while let Some(done) = downloads.join_next().await {
            settle(done, &mut withdrawn, &mut failed);
        }
        let withdrawn = withdrawn
            .into_iter()
            .flat_map(|path| {
                let images = shown.remove(&path).unwrap_or_default();
                images
                    .into_iter()
                    .map(move |(id, image_type)| (id, image_type, path.clone()))
            })
            .collect();
        if let Err(error) = Self::drop_images(store, images, withdrawn).await {
            tracing::warn!(%error, "live tv: could not drop the programme images Schedules Direct withdrew");
        }
        if failed > 0 {
            tracing::warn!(
                failed,
                "live tv: some programme images could not be pre-cached"
            );
        }
        finished
    }

    /// Takes `withdrawn` (programme, image type, path) off their programmes:
    /// the `RemoveImages` and `UpdateToRepositoryAsync(ImageUpdate)` of
    /// `GuideManager.PreCacheImages`, one save per programme.
    async fn drop_images(
        store: &LiveTvItemStore,
        images: &LiveTvImages,
        withdrawn: Vec<(Uuid, ImageType, String)>,
    ) -> Result<(), ServiceError> {
        if withdrawn.is_empty() {
            return Ok(());
        }
        tracing::info!(
            images = withdrawn.len(),
            "live tv: dropping programme images Schedules Direct must not be asked for again"
        );
        let mut programs = HashSet::new();
        for (id, image_type, path) in withdrawn {
            store
                .persistence
                .delete_item_image(id, image_type, &path)
                .await?;
            programs.insert(id);
        }
        for id in programs {
            images
                .providers
                .update_to_repository(id, ItemUpdateType::ImageUpdate)
                .await?;
        }
        Ok(())
    }

    /// The `ChannelPrimaryImageTag` of each of the channels `ids` that has a
    /// Primary image (`LiveTvDtoService.GetImageTag`), by channel id.
    async fn channel_image_tags(&self, ids: &[Uuid]) -> HashMap<Uuid, String> {
        let mut tags = HashMap::new();
        let (Some(store), Some(images)) = (self.item_store.get(), self.images.get()) else {
            return tags;
        };
        let ids: Vec<Uuid> = ids
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let stored = match store.items.get_image_infos_batch(&ids).await {
            Ok(stored) => stored,
            Err(error) => {
                tracing::debug!(%error, "live tv: could not read the channel images to tag");
                return tags;
            }
        };
        for (id, channel_images) in stored {
            let Some(primary) = channel_images
                .iter()
                .find(|image| image.image_type == ImageType::Primary)
            else {
                continue;
            };
            // `GetImageTag` logs and answers null on a failure. Debug, not
            // upstream's error: it would repeat on every guide page. The tag
            // hashes the channel item's path, and a channel item has none
            // (`GuideManager.GetChannel` sets no `Path`; nor does
            // `projection::channel_entity`), so its row is not read for it.
            match images.processor.get_image_cache_tag(None, primary).await {
                Ok(Some(tag)) => {
                    tags.insert(id, tag);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, item_id = %id, "live tv: could not tag a channel image");
                }
            }
        }
        tags
    }

    /// The Live TV `UserView` every channel item parents to (C#
    /// `GetInternalLiveTvFolder()`), memoized after the first resolution.
    ///
    /// `None` means the item layer is not wired or the view could not be
    /// provisioned; a channel then simply carries no `ParentId`, which is what
    /// it carried before this path existed.
    async fn live_tv_view_id(&self) -> Option<Uuid> {
        if let Some(id) = self.live_tv_view.get() {
            return Some(*id);
        }
        let store = self.item_store.get()?;
        let id = store
            .views
            .get_internal_live_tv_folder_id()
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "live tv: could not resolve the Live TV view folder");
            })
            .ok()
            .flatten()?;
        let _ = self.live_tv_view.set(id);
        Some(id)
    }

    /// Mirrors the current channel lineup into `BaseItems`.
    ///
    /// Port of `GuideManager.GetChannel`'s `CreateItem`/`UpdateItemAsync`
    /// (v10.11.8 src/Jellyfin.LiveTv/Guide/GuideManager.cs:375-468) and the
    /// `CleanDatabase(newChannelIdList, [BaseItemKind.LiveTvChannel], …)` that
    /// follows the refresh (:147): every channel in the lineup is a real item
    /// row parented to the Live TV view, and a row whose channel has left every
    /// tuner's lineup is deleted.
    ///
    /// This is what makes a channel reachable through the ordinary item
    /// universe. Without it a channel lives only in `FerrofinLiveTvChannels`,
    /// and every route that resolves an item through `BaseItems` — starting
    /// with `GET /Items/{itemId}` — answers 404 for an id
    /// `GET /LiveTv/Channels` has just handed the client.
    ///
    /// The two tables are written from THIS one path, so they cannot drift
    /// apart: `FerrofinLiveTvChannels` stays the tuner-facing record (stream
    /// URL, tuner host, codecs) and `BaseItems` its item-universe mirror.
    ///
    /// Returned are the channels of the lineup that have no item, because it was left
    /// out ([`LeftOut`]).
    async fn sync_channel_items(
        &self,
        left_out: &mut LeftOut,
    ) -> Result<HashSet<String>, ServiceError> {
        let Some(store) = self.item_store.get() else {
            return Ok(HashSet::new());
        };
        let view_id = self.live_tv_view_id().await;
        let mut rows = crate::guide_repository::channel_rows(
            &self.db,
            &LiveTvChannelQuery::default(),
            None,
            false,
        )
        .await?;
        // The channel items already stored, read ONCE: the merge below needs
        // them (the C# loads each item before assigning to it) and so does
        // `CleanDatabase`.
        let stored = store
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::LiveTvChannel],
                ..InternalItemsQuery::default()
            })
            .await?;
        let by_id: std::collections::HashMap<String, &BaseItemEntity> = stored
            .iter()
            .map(|row| (row.id.to_uppercase(), row))
            .collect();
        let mut created: Vec<BaseItemEntity> = Vec::new();
        let mut updated: Vec<BaseItemEntity> = Vec::new();
        for row in &rows {
            let fresh = channel_entity(row, parse_dt, view_id);
            match by_id.get(&fresh.id.to_uppercase()) {
                // `isNew` — the item did not exist, so `CreateItem` stores it
                // whole.
                None => created.push(fresh),
                // `forceUpdate` — the item exists, so only the fields the
                // refresh owns are assigned onto the STORED row, and it is
                // written back only if one of them actually changed. Writing
                // `fresh` here instead would be a full-column upsert that
                // reverts everything the metadata editor put on a channel.
                Some(prev) => updated.extend(channel_item_update(prev, &fresh)),
            }
        }
        let mut without_item = HashSet::new();
        for batch in [&created, &updated] {
            let save = |rows| store.persistence.save_items(rows);
            for item in save_in_chunks(batch, batch.len(), save).await? {
                left_out.note(item.name.as_deref().unwrap_or_default(), None);
                // One stored earlier stays as it was.
                if !by_id.contains_key(&item.id.to_uppercase()) {
                    without_item.insert(item.id.clone());
                }
            }
        }
        // The parent ids, images and user data written below need the item to exist.
        created.retain(|item| !without_item.contains(&item.id));
        rows.retain(|row| !without_item.contains(&row.id));
        let channels: Vec<(Uuid, &ChannelRow)> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok().map(|id| (id, row)))
            .collect();
        let ids: Vec<Uuid> = channels.iter().map(|(id, _)| *id).collect();
        // Each channel's ancestor, the Live TV view: upstream's save writes
        // `GetAncestorIds()` (`ItemPersistenceService.cs:321-322, 424-477`).
        // Every channel on every refresh, not only the rows saved, so one an
        // earlier build stored without it gets it (gl-1638).
        store.persistence.set_parent_ancestors(&ids).await?;
        Self::save_channel_service_ids(store, &rows).await?;
        Self::reattach_channel_user_data(store, &created).await;
        // The channel's Primary image (`GetChannel`), once its item exists.
        let refused = rows
            .iter()
            .filter_map(|row| row.image_url.as_deref())
            .filter(|url| !url.trim().is_empty() && !is_artwork_url(url))
            .count();
        warn_refused_artwork(refused, "channel logo");
        let images = store.items.get_image_infos_batch(&ids).await?;
        let changed: Vec<(Uuid, Vec<ItemImageInfo>)> = channels
            .into_iter()
            .filter_map(|(id, row)| {
                let current = images.get(&id).map_or(&[][..], Vec::as_slice);
                channel_images_update(current, row.image_url.as_deref()).map(|list| (id, list))
            })
            .collect();
        store.persistence.save_items_images(&changed).await?;
        // `CleanDatabase(newChannelIdList, [BaseItemKind.LiveTvChannel], …)`
        // (:145-148). The upstream guard is the `cleanDatabase` flag, which
        // ONLY a thrown `RefreshChannelsInternal` clears (:130-134) — an
        // empty-but-successful lineup still cleans, and takes every channel
        // item with it. That is deliberate: it is how the last tuner's removal
        // stops its channels haunting `GET /Items/{id}` and every recursive
        // query for ever.
        //
        // Ferrofin has no empty-because-failed case to protect against.
        // `refresh_guide` never reaches `replace_channels` on a failed lineup
        // fetch, so the cached `FerrofinLiveTvChannels` rows survive and
        // `channel_rows` still returns them — the same cache fallback
        // `BaseTunerHost.GetChannels` performs upstream. An empty `rows` here
        // therefore means the lineup is genuinely empty, which is precisely
        // when the C# deletes.
        let keep: std::collections::HashSet<String> =
            rows.iter().map(|row| row.id.to_uppercase()).collect();
        let stale: Vec<Uuid> = stored
            .iter()
            .filter(|row| !keep.contains(&row.id.to_uppercase()))
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        if !stale.is_empty() {
            tracing::info!(
                count = stale.len(),
                "live tv: removing channel items that left the lineup"
            );
            store.persistence.delete_items(&stale).await?;
        }
        Ok(without_item)
    }

    /// Gives each channel item this guide refresh `created` back the user
    /// data it parked on the deletion placeholder when it left the lineup.
    ///
    /// Upstream refreshes every channel (`GuideManager.cs:317`), and a created
    /// item's first refresh re-attaches (`MetadataService.SaveItemAsync` with
    /// `isFirstRefresh` → `ReattachUserDataAsync`). Ferrofin refreshes no
    /// channel's metadata and never stamps its `DateLastRefreshed`, so the
    /// item's creation stands in for that first refresh. Re-attaching every
    /// unstamped channel would run on every refresh for all of them. A channel
    /// that fails is skipped, as upstream catches each one; the failures are
    /// logged once for the pass.
    async fn reattach_channel_user_data(store: &LiveTvItemStore, created: &[BaseItemEntity]) {
        let mut failed = 0_usize;
        let mut first_error = None;
        for entity in created {
            if let Err(err) = store.persistence.reattach_user_data(entity).await {
                tracing::debug!(item_id = %entity.id, %err, "live tv: could not re-attach a channel's user data");
                failed += 1;
                first_error.get_or_insert(err);
            }
        }
        if let Some(err) = first_error {
            tracing::warn!(
                failed,
                %err,
                "live tv: could not re-attach the user data of some returning channels; the first error"
            );
        }
    }

    /// Mirrors the ingested guide into `BaseItems`.
    ///
    /// The programme half of [`Self::sync_channel_items`], and deliberately the
    /// same mechanism rather than a second one: upstream stores a programme
    /// exactly as it stores a channel — `CreateItems(newPrograms, currentChannel,
    /// …)` / `UpdateItemsAsync(updatedPrograms, …)` (v10.11.8
    /// src/Jellyfin.LiveTv/Guide/GuideManager.cs:277-291) — and prunes it with
    /// the `CleanDatabase(newProgramIdList, [BaseItemKind.LiveTvProgram], …)`
    /// that sits one line below the channel one (:145-148).
    ///
    /// Without it the recursive item universe holds no airing at all:
    /// `GET /Items?recursive=true&includeItemTypes=LiveTvProgram` is empty,
    /// `GET /Items/{programId}` 404s for an id `GET /LiveTv/Programs` just
    /// handed the client, and `GET /Genres` cannot list a genre that only the
    /// guide carries.
    ///
    /// Called once, AFTER the listings-provider loop, not from inside
    /// `insert_programs`: `insert_programs` runs once per provider and prunes
    /// only the channels that provider's document covered, so a per-provider
    /// clean here would delete the other providers' rows. Upstream's programme
    /// `CleanDatabase` is likewise global, taken over every service's
    /// accumulated id list. A provider whose fetch failed never reaches
    /// `insert_programs` at all, so its cached rows are still in the table and
    /// the mirror keeps them — the same "an unreachable source must not wipe the
    /// guide" property the channel half gets from its own cache fallback.
    ///
    /// One channel at a time, as `RefreshChannelsInternal` stores them (v12.4
    /// GuideManager.cs:232-339): a channel's guide rows and the items already
    /// stored for them are read, merged, written and dropped before the next
    /// channel's are read, so the mirror holds one channel's airings, not the
    /// whole guide's. What builds up is per airing and small: the ids of the
    /// airings the guide holds (upstream's `newProgramIdList`), for the
    /// `CleanDatabase` at the end, which reads the stored ids alone
    /// (`GetItemIdsList`, :346), and the id and end of each one written, for
    /// `PreCacheImages`. Each channel's airings are also folded into its
    /// aggregate (`IsMovie`, `IsSeries`, the "Kids" tag), which is stored on
    /// the channel items once every channel is done
    /// ([`Self::save_channel_aggregates`]).
    ///
    /// `listings` are the airings this pass wrote, with their listing's
    /// artwork: `GuideManager.UpdateImages` runs on those, as upstream runs it
    /// on the programmes the listings returned, and each channel takes its own
    /// out of the map. Returned are the programmes created or updated, with
    /// their end, one group per channel, for `PreCacheImages`.
    ///
    /// `None` when `run`'s token ended it before a channel
    /// (`cancellationToken.ThrowIfCancellationRequested()` at the top of
    /// upstream's per-channel loop, :234): the channels before it are
    /// mirrored whole, and nothing is cleaned, which needs every channel's
    /// airings. Each channel done moves `run` on by its share of the 85
    /// points after 15, as that loop's `progress.Report` does (:337).
    ///
    /// The airings of a channel in `without_item` get none either: their items
    /// refer to its.
    async fn sync_program_items(
        &self,
        mut listings: HashMap<Uuid, ProgramImages>,
        without_item: &HashSet<String>,
        left_out: &mut LeftOut,
        run: &TaskProgress,
    ) -> Result<Option<Vec<RefreshedAirings>>, ServiceError> {
        let Some(store) = self.item_store.get() else {
            return Ok(Some(Vec::new()));
        };
        warn_refused_artwork(
            listings.values().map(ProgramImages::refused).sum(),
            "programme image",
        );
        let view_id = self.live_tv_view_id().await;
        // Upstream's `newProgramIdList`: every airing the guide still holds.
        let mut kept: HashSet<Uuid> = HashSet::new();
        let mut refreshed = Vec::new();
        // What each channel's airings add up to (`RefreshChannelsInternal`),
        // a channel with none included; stored once every channel is done.
        let mut aggregates: Vec<(Uuid, ChannelAggregate)> = Vec::new();
        let channel_ids = crate::guide_repository::all_channel_ids(&self.db).await?;
        let channels = channel_ids.len();
        for (done, channel_id) in channel_ids.into_iter().enumerate() {
            if run.cancel_token().is_cancelled() {
                return Ok(None);
            }
            let rows = crate::guide_repository::channel_program_rows(&self.db, &channel_id).await?;
            if let Ok(id) = Uuid::parse_str(&channel_id) {
                aggregates.push((id, ChannelAggregate::of(&rows)));
            }
            kept.extend(rows.iter().filter_map(|row| Uuid::parse_str(&row.id).ok()));
            if !(rows.is_empty() || without_item.contains(&channel_id)) {
                let written = Self::sync_channel_program_items(
                    &self.db,
                    store,
                    &rows,
                    view_id,
                    &mut listings,
                    left_out,
                )
                .await?;
                if !written.is_empty() {
                    refreshed.push(written);
                }
            }
            // `progress.Report((85 * percent) + 15)` after each channel, one
            // with no airing included (:334-337).
            #[allow(clippy::cast_precision_loss)] // a progress ratio
            let percent = (done + 1) as f64 / channels as f64;
            run.report((85.0 * percent) + 15.0);
        }
        Self::save_channel_aggregates(&self.db, store, &aggregates).await?;
        // What is left was written this pass and replaced since (a later
        // provider rewrote its channel's guide): it has no guide row, so its
        // item goes in the clean below.
        drop(listings);
        // `CleanDatabase(newProgramIdList, [BaseItemKind.LiveTvProgram], …)`
        // (:147), guarded upstream only by the `cleanDatabase` flag a THROWN
        // refresh clears — see the channel half for why an empty set here is a
        // genuine empty set and not a swallowed failure.
        let stale: Vec<Uuid> = store
            .items
            .get_item_ids(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::LiveTvProgram],
                ..InternalItemsQuery::default()
            })
            .await?
            .into_iter()
            .filter(|id| !kept.contains(id))
            .collect();
        if !stale.is_empty() {
            tracing::info!(
                count = stale.len(),
                "live tv: removing programme items that left the guide"
            );
            for chunk in stale.chunks(PROGRAM_ITEM_WRITE_CHUNK) {
                store.persistence.delete_items(chunk).await?;
            }
        }
        Ok(Some(refreshed))
    }

    /// `item.SetProviderId(ExternalServiceTag, serviceName)` in `GetChannel`
    /// (`GuideManager.cs:430-437`): every channel item carries the
    /// `ExternalServiceId` provider row naming its service, written only where
    /// it is missing or names another, so an unchanged lineup writes nothing.
    /// The item's other provider ids stay as they are.
    async fn save_channel_service_ids(
        store: &LiveTvItemStore,
        rows: &[ChannelRow],
    ) -> Result<(), ServiceError> {
        let ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let stored = store.persistence.provider_ids_for_items(&ids).await?;
        for id in ids {
            let current = stored.get(&id).and_then(|ids| {
                ids.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(EXTERNAL_SERVICE_TAG))
                    .map(|(_, value)| value.as_str())
            });
            if current.is_none_or(|value| !value.eq_ignore_ascii_case(LIVE_TV_SERVICE_NAME)) {
                store
                    .persistence
                    .save_provider_id(id, EXTERNAL_SERVICE_TAG, LIVE_TV_SERVICE_NAME)
                    .await?;
            }
        }
        Ok(())
    }

    /// Stores each channel's [`ChannelAggregate`] on its item
    /// ([`channel_aggregate_update`]), and the tag values of those whose tags
    /// moved, so the user's blocked and allowed tags and `tags=Kids` see the
    /// "Kids" tag. A channel whose stored tags were never indexed has them
    /// written once, as the programmes' are. An unchanged guide writes nothing.
    ///
    /// The items are read here, after every channel's airings are done, so a
    /// metadata editor's write during the guide refresh is not reverted with a
    /// row read before it.
    async fn save_channel_aggregates(
        db: &Database,
        store: &LiveTvItemStore,
        aggregates: &[(Uuid, ChannelAggregate)],
    ) -> Result<(), ServiceError> {
        let ids: Vec<Uuid> = aggregates.iter().map(|(id, _)| *id).collect();
        let stored: HashMap<Uuid, BaseItemEntity> = store
            .items
            .retrieve_items(&ids)
            .await?
            .into_iter()
            .filter(|row| row.type_ == crate::projection::CHANNEL_TYPE_NAME)
            .filter_map(|row| Uuid::parse_str(&row.id).ok().map(|id| (id, row)))
            .collect();
        let tagged: Vec<Uuid> = stored
            .iter()
            .filter(|(_, row)| carries_tags(row.tags.as_deref()))
            .map(|(id, _)| *id)
            .collect();
        let indexed = crate::guide_repository::programs_with_tag_values(db, &tagged).await?;
        let mut rows: Vec<BaseItemEntity> = Vec::new();
        let mut values: Vec<(Uuid, Vec<(i32, String)>)> = Vec::new();
        for (id, aggregate) in aggregates {
            let Some(current) = stored.get(id) else {
                continue;
            };
            let updated = channel_aggregate_update(current, *aggregate);
            let saved = updated.as_ref().unwrap_or(current);
            let unindexed = carries_tags(saved.tags.as_deref()) && !indexed.contains(id);
            if saved.tags != current.tags || unindexed {
                values.push((*id, item_values_of(saved)));
            }
            rows.extend(updated);
        }
        for chunk in rows.chunks(PROGRAM_ITEM_WRITE_CHUNK) {
            store.persistence.save_items(chunk).await?;
        }
        for chunk in values.chunks(PROGRAM_ITEM_WRITE_CHUNK) {
            store.persistence.save_item_values_for_items(chunk).await?;
        }
        Ok(())
    }

    /// One channel's turn of [`Self::sync_program_items`]: `GetProgram` over
    /// the channel's guide `rows` against the items already stored for them,
    /// then `CreateItems` / `UpdateItemsAsync` and `UpdateImages` for what
    /// changed. Every airing is scored as those calls score it: a stored row
    /// whose score moved is written too, and one whose tags were never
    /// indexed has its values written. Returns the programmes it created or
    /// updated, with their end.
    async fn sync_channel_program_items(
        db: &Database,
        store: &LiveTvItemStore,
        rows: &[GuideProgramRow],
        view_id: Option<Uuid>,
        listings: &mut HashMap<Uuid, ProgramImages>,
        left_out: &mut LeftOut,
    ) -> Result<RefreshedAirings, ServiceError> {
        let ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        // The programme items already stored for these airings: the merge
        // needs them (the C# loads `existingPrograms` before assigning). They
        // are read by id, so an airing finds its item whichever channel the
        // item was stored under.
        let stored = Self::program_items_by_id(store, &ids).await?;
        let tagged: Vec<Uuid> = stored
            .iter()
            .filter(|(_, row)| row.tags.is_some())
            .map(|(id, _)| *id)
            .collect();
        let indexed = crate::guide_repository::programs_with_tag_values(db, &tagged).await?;
        // The programmes' external ids, which `GetProgram` replaces with the
        // listing's when it saves one.
        let stored_ids = store.persistence.provider_ids_for_items(&ids).await?;
        let mut ids_to_write: Vec<(Uuid, Vec<(String, String)>)> = Vec::new();
        // Every airing as `CreateItems`/`UpdateItemsAsync` would save it, with
        // the row stored for it.
        let mut items: Vec<(BaseItemEntity, Option<&BaseItemEntity>)> = Vec::new();
        // The genres and tags to (re)write as `ItemValues`, for the rows whose
        // lists actually moved. A guide's genres are what make `GET /Genres`
        // list a by-name row a library never produced ("News"), its tags what
        // a user's blocked and allowed tags match, and re-writing all of them
        // every refresh would be several statements per airing on a table that
        // is O(channels x guide-hours). An airing stored before its tags were
        // indexed has them written once.
        let mut values_to_write: Vec<(Uuid, Vec<(i32, String)>)> = Vec::new();
        // The programmes `CreateItems`/`UpdateItemsAsync` would write, with
        // their end.
        let mut written: HashSet<Uuid> = HashSet::new();
        let mut ends: HashMap<Uuid, Option<DateTime<Utc>>> = HashMap::new();
        // The airings `GetProgram`'s fast path leaves as they are, images too.
        let mut unchanged_ids: HashSet<Uuid> = HashSet::new();
        for row in rows {
            let fresh = program_entity(row, parse_dt, view_id);
            let id = Uuid::parse_str(&fresh.id).ok();
            let stored_row = id.and_then(|id| stored.get(&id));
            let listed = crate::projection::program_provider_ids(row);
            let current = id
                .and_then(|id| stored_ids.get(&id))
                .map_or(&[][..], Vec::as_slice);
            // `GuideManager.cs:512-518`: an XMLTV airing whose etag equals the
            // stored one returns before any field is assigned, so an editor's
            // change to it stays.
            let unchanged =
                stored_row.is_some() && crate::projection::xmltv_etag_unchanged(current, &listed);
            let unindexed = |prev: &BaseItemEntity| {
                prev.tags.is_some() && id.is_some_and(|id| !indexed.contains(&id))
            };
            // A new airing without genres or tags has no links to replace and
            // none to write.
            let values_changed = stored_row.map_or_else(
                || fresh.genres.is_some() || fresh.tags.is_some(),
                |prev| {
                    unindexed(prev)
                        || (!unchanged && (prev.genres != fresh.genres || prev.tags != fresh.tags))
                },
            );
            if let Some(id) = id {
                ends.insert(id, fresh.end_date);
            }
            let item = match stored_row {
                // `isNew` — `CreateItems` stores the item whole.
                None => Some(fresh),
                Some(_) if unchanged => None,
                // `isUpdated` — only the fields the listing owns are assigned
                // onto the STORED row, and it is written back only when one of
                // them actually changed.
                Some(prev) => program_item_update(prev, &fresh),
            };
            if let Some(id) = id {
                if unchanged {
                    unchanged_ids.insert(id);
                }
                if item.is_some() {
                    written.insert(id);
                }
                if crate::projection::program_provider_ids_replaced(
                    current,
                    &listed,
                    item.is_some(),
                ) {
                    ids_to_write.push((id, listed));
                }
                // The merged row's values: an editor's studios stay linked.
                if values_changed && let Some(saved) = item.as_ref().or(stored_row) {
                    values_to_write.push((id, item_values_of(saved)));
                }
            }
            if let Some(item) = item.or_else(|| stored_row.cloned()) {
                items.push((item, stored_row));
            }
        }
        // `OnMetadataChanged` in `CreateItems`/`UpdateItemsAsync` (v12.2):
        // the parental filters read the stored score, so it follows the
        // rating. Every airing is scored, not only the changed ones, so a row
        // stored before programmes were scored takes its score once.
        let (mut candidates, previous): (Vec<BaseItemEntity>, Vec<_>) = items.into_iter().unzip();
        store.scorer.update_rating_scores(&mut candidates).await?;
        let save: Vec<BaseItemEntity> = candidates
            .into_iter()
            .zip(previous)
            .filter(|(item, prev)| prev.is_none_or(|prev| item != prev))
            .map(|(item, _)| item)
            .collect();
        drop(stored);
        // `UpdateImages`, for the airings the listings returned.
        let listed: Vec<(Uuid, ProgramImages)> = ids
            .iter()
            .filter_map(|id| listings.remove(id).map(|images| (*id, images)))
            .filter(|(id, _)| !unchanged_ids.contains(id))
            .collect();
        let writes = (save, values_to_write, listed, ids_to_write);
        for (id, genre) in Self::write_program_items(store, writes, &mut written).await? {
            let title = rows
                .iter()
                .find(|row| Uuid::parse_str(&row.id).is_ok_and(|row| row == id))
                .map_or("", |row| row.title.as_str());
            left_out.note(title, genre.as_deref());
        }
        Ok(written
            .into_iter()
            .map(|id| (id, ends.get(&id).copied().flatten()))
            .collect())
    }

    /// The programme items stored under `ids`, by id, in one `retrieve_items`
    /// call; an id with no programme item is absent.
    async fn program_items_by_id(
        store: &LiveTvItemStore,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, BaseItemEntity>, ServiceError> {
        Ok(store
            .items
            .retrieve_items(ids)
            .await?
            .into_iter()
            .filter(|row| row.type_ == crate::projection::PROGRAM_TYPE_NAME)
            .filter_map(|row| Uuid::parse_str(&row.id).ok().map(|id| (id, row)))
            .collect())
    }

    /// Writes one channel's turn of the programme mirror, in an order a failure
    /// part-way can recover from: the items, their values, their images
    /// (`UpdateImages`; an image change alone also makes the programme
    /// "updated" upstream, so it joins `written`), and last their external ids.
    /// A stored etag that matches sends the next refresh down `GetProgram`'s
    /// fast path, which skips the images, so it lands after them.
    ///
    /// Returned is what was left out ([`LeftOut`]): a programme's id, with the genre
    /// if it lacks only that. Of a programme whose item is refused nothing more is
    /// written, its etag neither, so the next refresh tries it again.
    async fn write_program_items(
        store: &LiveTvItemStore,
        (save, mut values, mut images, mut ids): ProgramWrites,
        written: &mut HashSet<Uuid>,
    ) -> Result<Vec<(Uuid, Option<String>)>, ServiceError> {
        let persistence = &store.persistence;
        let refused = save_in_chunks(&save, PROGRAM_ITEM_WRITE_CHUNK, |rows| {
            persistence.save_items(rows)
        });
        let refused: HashSet<Uuid> = refused
            .await?
            .into_iter()
            .filter_map(|item| Uuid::parse_str(&item.id).ok())
            .collect();
        drop(save);
        let mut skipped: Vec<_> = refused.iter().map(|id| (*id, None)).collect();
        written.retain(|id| !refused.contains(id));
        values.retain(|(id, _)| !refused.contains(id));
        images.retain(|(id, _)| !refused.contains(id));
        ids.retain(|(id, _)| !refused.contains(id));

        let refused = save_in_chunks(&values, PROGRAM_ITEM_WRITE_CHUNK, |rows| {
            persistence.save_item_values_for_items(rows)
        });
        for (id, links) in refused.await? {
            // Its links are written together, so again without the longest, which is
            // taken to be the one that was refused, until PostgreSQL takes the rest.
            let mut links = links.clone();
            while let Some(at) = (0..links.len()).max_by_key(|&at| links[at].1.len()) {
                skipped.push((*id, Some(links.remove(at).1)));
                let rest = [(*id, links)];
                let refused = save_in_chunks(&rest, 1, |rows| {
                    persistence.save_item_values_for_items(rows)
                });
                if refused.await?.is_empty() {
                    break;
                }
                [(_, links)] = rest;
            }
        }
        Self::sync_program_images(store, &images, written).await?;
        let refused = save_in_chunks(&ids, PROGRAM_ITEM_WRITE_CHUNK, |rows| {
            persistence.replace_provider_ids_for_items(rows)
        });
        skipped.extend(refused.await?.into_iter().map(|(id, _)| (*id, None)));
        Ok(skipped)
    }

    /// `GuideManager.UpdateImages` over the airings in `listed`, writing the
    /// image lists that change and adding their programmes to `written` (the
    /// programmes created or updated this pass, which a removal alone needs
    /// to be written).
    async fn sync_program_images(
        store: &LiveTvItemStore,
        listed: &[(Uuid, ProgramImages)],
        written: &mut HashSet<Uuid>,
    ) -> Result<(), ServiceError> {
        if listed.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = listed.iter().map(|(id, _)| *id).collect();
        let current = store.items.get_image_infos_batch(&ids).await?;
        let mut images_to_write: Vec<(Uuid, Vec<ItemImageInfo>)> = Vec::new();
        for (id, listing) in listed {
            let stored = current.get(id).map_or(&[][..], Vec::as_slice);
            if let Some(images) = program_images_update(stored, listing, written.contains(id)) {
                images_to_write.push((*id, images));
                written.insert(*id);
            }
        }
        store.persistence.save_items_images(&images_to_write).await
    }

    /// Re-expands every series timer over the guide that was just ingested.
    ///
    /// Port of `DefaultLiveTvService.RefreshSeriesTimers` (v10.11.8
    /// src/Jellyfin.LiveTv/DefaultLiveTvService.cs:78-86): every stored series
    /// timer runs through `UpdateTimersForSeriesTimer(timer, false, true)` —
    /// `updateTimerSettings: false`, so a timer a user hand-edited keeps its
    /// padding, and `deleteInvalidTimers: true`, so a pending timer whose airing
    /// has left the guide goes.
    ///
    /// It is called from `RefreshGuide` and nowhere else (GuideManager.cs:150-156),
    /// and that is the whole point: the guide window rolls forward every day, so
    /// a series timer created on Monday only keeps recording Thursday's showings
    /// if something re-expands it against the airings the refresh has just
    /// brought in. Ferrofin ran the fan-out ONLY when a series timer was created
    /// or edited, so a rule went stale the moment the guide moved past the
    /// airings it was created against — measured on the parity pair, whose one
    /// Ferrofin series timer had produced zero timers.
    ///
    /// One series timer's failure does not fail the refresh, mirroring how the
    /// C# guide refresh treats a per-service error: the remaining rules still
    /// get their pass.
    async fn refresh_series_timers(&self) -> Result<(), ServiceError> {
        let timers = self
            .stored_series_timers(&ferrofin_model::live_tv::SeriesTimerQuery::default())
            .await?;
        for timer in timers {
            let Some(id) = timer.base.id.as_deref() else {
                continue;
            };
            let Some(stored) = self.stored_series_timer(id).await? else {
                continue;
            };
            if let Err(e) = self
                .update_timers_for_series_timer(&stored, false, true)
                .await
            {
                tracing::warn!(
                    series_timer = %id,
                    error = %e,
                    "live tv: could not re-expand a series timer over the refreshed guide"
                );
            }
        }
        Ok(())
    }

    /// Port of `DefaultLiveTvService.RefreshTimers` (v12.2
    /// `DefaultLiveTvService.cs:88-117`), run at the end of every guide
    /// refresh, over every timer but the `Completed` ones (`GetTimersAsync`):
    ///
    /// - one that has ended and is not recording is deleted;
    /// - one that names no programme or no channel is left as it is;
    /// - one whose programme has left the guide is deleted, but not while its
    ///   capture starts or runs (upstream deletes it then too);
    /// - the rest take the refreshed programme's facts
    ///   (`CopyProgramInfoToTimerInfo`), are saved and re-armed
    ///   (`TimerManager.Update`).
    async fn refresh_timers(&self) -> Result<(), ServiceError> {
        for timer in self.get_timers().await? {
            let Some(id) = timer.base.id.filter(|id| !id.is_empty()) else {
                continue;
            };
            // One timer's failure does not leave the rest stale, as in
            // `refresh_series_timers`.
            if let Err(e) = self.refresh_timer(&id).await {
                tracing::warn!(
                    timer_id = %id,
                    error = %e,
                    "live tv: could not refresh a recording timer"
                );
            }
        }
        Ok(())
    }

    /// One timer's turn of [`refresh_timers`](Self::refresh_timers), decided
    /// on the row as it is now: the timer may have fired, or its capture
    /// settled, since the list was taken, and a timer that has become
    /// `Completed` is not touched.
    ///
    /// Upstream's service-level `TimerInfo.ProgramId` is the listings
    /// provider's id (`GetProgramInfoFromCache` maps it to the item); the wire
    /// DTO carries it as `external_program_id` beside the item's own
    /// `program_id`, so a timer names no programme only when both are blank.
    async fn refresh_timer(&self, id: &str) -> Result<(), ServiceError> {
        let Some(mut timer) = self.get_timer(id).await? else {
            return Ok(());
        };
        if timer.status == RecordingStatus::Completed {
            return Ok(());
        }
        if Utc::now() > timer.base.end_date && !self.is_capturing(id) {
            tracing::info!(
                timer_id = id,
                reason = "ended",
                "live tv: recording timer removed"
            );
            self.disarm_timer(id);
            return self.delete_by_id(DELETE_TIMER_SQL, id).await;
        }
        let names_program = [&timer.base.program_id, &timer.base.external_program_id]
            .into_iter()
            .any(|program| program.as_deref().is_some_and(|p| !p.trim().is_empty()));
        if !names_program || timer.base.channel_id.is_nil() {
            return Ok(());
        }
        let Some(program) = self.program_row_for_timer(&timer.base).await? else {
            // A capture keeps its timer: with the row gone it would neither
            // start nor retry, as after a cancel. Upstream deletes the row and
            // the capture's next `AddOrUpdate` brings it back.
            if self.is_capturing(id) {
                return Ok(());
            }
            tracing::info!(
                timer_id = id,
                reason = "programme left the guide",
                "live tv: recording timer removed"
            );
            self.disarm_timer(id);
            return self.delete_by_id(DELETE_TIMER_SQL, id).await;
        };
        let before = timer.clone();
        copy_program_into_timer(&program, &mut timer);
        self.save_and_rearm(Some(&before), &timer).await
    }

    /// Saves a timer a guide pass has decided on when it differs from
    /// `stored_row` (`None` for a timer not stored yet, which raises
    /// `TimerCreated`), and arms it again when it changed or has no arm.
    ///
    /// Upstream re-arms every live timer whether or not the guide changed it
    /// (`_timerManager.Update(timer)` → `AddOrUpdateSystemTimer`). Re-arming
    /// is the backstop for an arm that was lost, and a timer whose showing is
    /// under way fires again at once, which `on_timer_fired` turns away when
    /// it is already recording. Here an unchanged timer that still has an arm
    /// keeps it: re-arming would aim at the same moment, and it keeps a read
    /// retry's backoff (`retry_unread_timer`) instead of firing at once.
    async fn save_and_rearm(
        &self,
        stored_row: Option<&TimerInfoDto>,
        timer: &TimerInfoDto,
    ) -> Result<(), ServiceError> {
        let changed = stored_row != Some(timer);
        if changed {
            self.persist_timer(timer).await?;
        }
        let armed = timer
            .base
            .id
            .as_deref()
            .is_some_and(|id| self.armed_timers_lock().contains_key(id));
        if changed || !armed {
            self.arm_timer(timer);
        }
        if stored_row.is_none() {
            self.raise_timer_event(
                SessionMessageType::TimerCreated,
                timer.base.id.as_deref().unwrap_or_default(),
                timer.base.program_id.as_deref(),
            );
        }
        Ok(())
    }

    /// The wired DTO service, or the honest error when the composition root
    /// (or a test) never attached one.
    fn dto_service(&self) -> Result<&Arc<dyn DtoService>, ServiceError> {
        self.dto
            .get()
            .ok_or_else(|| ServiceError::Backend("live tv dto service not wired".to_owned()))
    }

    /// Refreshes the channel lineup for one tuner host from the lineup its
    /// [`TunerHost`](crate::tuner_host::TunerHost) produced, returning the ids
    /// it wrote for the caller's `CleanDatabase` pass.
    ///
    /// The lineup arrives already built, so the identity of a channel is the
    /// HOST's business — `m3u_{md5}{md5}` for a playlist, `hdhr_{GuideNumber}`
    /// for an HDHomeRun — exactly as `ChannelInfo.Id` is upstream.
    ///
    /// An UPSERT, not a delete-and-reinsert: `GuideManager.RefreshChannelsInternal`
    /// saves each channel it found and only removes the ones the pass did not
    /// re-emit, at the very end. Deleting first would cascade every programme of
    /// the tuner away (`FK_LiveTvPrograms_Channels_ChannelId ON DELETE
    /// CASCADE`), so a client reading the guide mid-refresh would see it empty
    /// and briefly wrong.
    ///
    /// A channel that is left out ([`LeftOut`]) is among the ids too: a row stored
    /// for it earlier stays.
    async fn replace_channels(
        &self,
        tuner_id: &str,
        channels: &[crate::tuner_host::TunerChannel],
        left_out: &mut LeftOut,
    ) -> Result<HashSet<String>, ServiceError> {
        let rows: Vec<(usize, &crate::tuner_host::TunerChannel)> =
            channels.iter().enumerate().collect();
        let save = |rows| self.write_channels(tuner_id, rows);
        for (_, channel) in save_in_chunks(&rows, rows.len(), save).await? {
            left_out.note(&channel.name, None);
        }
        let ids = channels
            .iter()
            .map(|ch| internal_channel_id(&ch.external_id));
        Ok(ids.map(guid_to_db).collect())
    }

    /// Upserts `channels`, each with its place in the lineup, in one transaction.
    async fn write_channels(
        &self,
        tuner_id: &str,
        channels: &[(usize, &crate::tuner_host::TunerChannel)],
    ) -> Result<(), ServiceError> {
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;

        // `DateCreated` is bound for every row, but only a NEW channel keeps
        // it: the upsert's COALESCE holds an existing channel's first-seen
        // instant, the way `GuideManager.GetChannel` only stamps
        // `DateCreated = DateTime.UtcNow` on a NEW item.
        let now = datetime_to_db(Utc::now());

        // 14 columns per row; chunked multi-row insert instead of one round-trip
        // per channel.
        let rows_per_statement = ferrofin_db::BATCH_BIND_CHUNK / 14;
        for chunk in channels.chunks(rows_per_statement) {
            let mut qb = QueryBuilder::new(
                r#"INSERT INTO "FerrofinLiveTvChannels"
                   ("Id","TunerHostId","TvgId","Name","Number","ImageUrl","ChannelType","StreamUrl","SortIndex","DateCreated","ExternalId","IsHd","VideoCodec","AudioCodec") "#,
            );
            // `GuideManager.GetChannel` stores the item under
            // `GetInternalChannelId(serviceName, channelInfo.Id)`, where
            // `channelInfo.Id` is the tuner's external id — a pure function
            // of the tuner and this entry. Nothing per-instance goes in, so
            // two servers reading the same lineup agree, and re-adding the
            // same tuner keeps every channel's user data, timers and
            // favourites attached.
            let ids = chunk
                .iter()
                .map(|(_, ch)| internal_channel_id(&ch.external_id));
            qb.push_values(last_of_each(ids), |mut b, (offset, id)| {
                let (place, ch) = chunk[offset];
                let channel_type = if ch.is_radio { "Radio" } else { "Tv" };
                let date_created = now.clone();
                b.push_bind(guid_to_db(id))
                    .push_bind(tuner_id)
                    .push_bind(&ch.guide_key)
                    .push_bind(&ch.name)
                    .push_bind(&ch.number)
                    .push_bind(&ch.image_url)
                    .push_bind(channel_type)
                    .push_bind(&ch.url)
                    .push_bind(i64::try_from(place).unwrap_or(i64::MAX))
                    .push_bind(date_created)
                    .push_bind(&ch.external_id)
                    .push_bind(ch.is_hd.map(i64::from))
                    .push_bind(&ch.video_codec)
                    .push_bind(&ch.audio_codec);
            });
            qb.push(CHANNEL_UPSERT_CONFLICT);
            qb.build().execute(&mut *tx).await.map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)
    }

    /// The configured listings provider with this id.
    ///
    /// Port of the `ListingProviders.FirstOrDefault(... OrdinalIgnoreCase)`
    /// lookup every `ListingsManager` entry point opens with. Upstream spells
    /// two of them `.First(...)`, which throws `InvalidOperationException`
    /// (HTTP `500`) on no match; the honest answer for an unknown id is the
    /// `ResourceNotFoundException` → `404` the third one already gives.
    async fn listing_provider_by_id(&self, id: &str) -> Result<ListingsProviderInfo, ServiceError> {
        self.get_listing_providers()
            .await?
            .into_iter()
            .find(|p| {
                p.id.as_deref()
                    .is_some_and(|pid| eq_ordinal_ignore_case(pid, id))
            })
            .ok_or_else(|| ServiceError::not_found(format!("listings provider {id}")))
    }

    /// A listings provider's own channel list.
    ///
    /// Port of `IListingsProvider.GetChannels` for each backend:
    /// - XMLTV (`XmlTvListingsProvider.GetChannels`): the guide document's
    ///   `<channel>` elements, numbered from their display-names and falling
    ///   back to the id when none is numeric ([`crate::xmltv::XmltvChannel::listings_number`]).
    /// - Schedules Direct: the lineup's stations ([`SchedulesDirect::get_channels`]);
    ///   an SD that must not be asked is an error that says why, as in
    ///   jellyfin/jellyfin#18048 (v12.4 answers `[]`).
    ///
    /// The number feeds the by-number arm of the match ladder.
    async fn provider_channels(
        &self,
        info: &ListingsProviderInfo,
    ) -> Result<Vec<EpgChannel>, ServiceError> {
        if ListingsBackend::of(info.type_.as_deref())? == ListingsBackend::SchedulesDirect {
            return Ok(self
                .schedules_direct
                .get_channels(info)
                .await?
                .ok_or_else(|| self.schedules_direct.no_token_error())?
                .into_iter()
                .map(sd_epg_channel)
                .collect());
        }
        // `GetXml` rethrows what failed when no copy is cached. A file or
        // directory that is not there, the guide or the cache file it writes,
        // is `FileNotFoundException` or `DirectoryNotFoundException`, a 404
        // (`ExceptionMiddleware.GetStatusCode`); an empty path is
        // `ArgumentException`, a 400. A missing `Path` keeps its 500, the
        // `NullReferenceException` upstream throws. `GetXml` logs the failure
        // before it rethrows; the answer leaves the path out, as Lineups is
        // open to users who are not administrators.
        let document = self.xmltv.get_xml(info).await.map_err(|e| {
            let Some(path) = info.path.as_deref() else {
                return e;
            };
            let e = crate::fetch::missing_file_is_not_found(e);
            let ServiceError::NotFound(cause) = &e else {
                return e;
            };
            tracing::warn!(
                listings_provider = info.id.as_deref().unwrap_or_default(),
                path = %crate::fetch::redact_url(path),
                error = %cause,
                "live tv: XMLTV guide read failed"
            );
            if path.is_empty() {
                ServiceError::InvalidInput("listing provider Path is empty".into())
            } else {
                ServiceError::not_found("XMLTV guide")
            }
        })?;
        // The channels only: every airing's children are read past, unbuilt.
        let (_, guide, _) = parse_guide(document, self.guide_language(info), |_| false).await?;
        // Upstream's `GetChannels` throws on a bad document, so the mapping
        // dialog shows an error instead of "no channels".
        if let Some(e) = guide.error {
            let source = crate::fetch::redact_url(info.path.as_deref().unwrap_or_default());
            return Err(ServiceError::Backend(format!("{source}: {e}")));
        }
        Ok(guide
            .channels
            .into_iter()
            .map(|c| epg_channel(&c))
            .collect())
    }

    /// Port of `XmlTvListingsProvider.Validate`: a save is an explicit retry,
    /// so the path's download backoff is dropped; a local path (anything not
    /// starting with `http`) must name an existing file, or the save is
    /// `FileNotFoundException` (`404`). The test reads the raw string, so an
    /// empty or blank `Path` is that `404` too: no file has that name.
    ///
    /// A missing `Path` is a `400` here; upstream dereferences it and answers
    /// a `NullReferenceException` `500`, a Jellyfin bug not ported.
    async fn validate_xmltv(&self, info: &ListingsProviderInfo) -> Result<(), ServiceError> {
        let Some(path) = info.path.as_deref() else {
            return Err(ServiceError::InvalidInput(
                "listing provider Path is required".into(),
            ));
        };
        self.xmltv.forget_failure(path);
        // `File.Exists`: false for a directory, and for anything unreadable.
        if !crate::fetch::is_http(path)
            && !tokio::fs::metadata(path)
                .await
                .is_ok_and(|meta| meta.is_file())
        {
            return Err(ServiceError::not_found(format!(
                "Could not find the XmlTv file specified: {}",
                crate::fetch::redact_url(path)
            )));
        }
        Ok(())
    }

    /// Stores a listings provider, the configuration half of
    /// `ListingsManager.SaveListingProvider` (and of `SetChannelMapping`,
    /// which saves without validating or dropping the cached guide).
    ///
    /// The id rule is upstream's: a posted id that matches a configured
    /// provider ignoring case replaces it, keeping the posted spelling
    /// (`config.ListingProviders[index] = info`); a blank one, or one that
    /// names no provider, is replaced by a fresh `Guid.NewGuid().ToString("N")`
    /// — 32 lowercase hex digits, no dashes, which is the form that goes out on
    /// `GET /System/Configuration/livetv`.
    async fn store_listing_provider(
        &self,
        mut info: ListingsProviderInfo,
    ) -> Result<ListingsProviderInfo, ServiceError> {
        let posted = info.id.clone().filter(|id| !id.trim().is_empty());
        let stored = match posted.as_deref() {
            Some(wanted) => {
                crate::guide_repository::existing_config_id(
                    &self.db,
                    crate::guide_repository::LISTING_PROVIDERS_TABLE,
                    wanted,
                )
                .await?
            }
            None => None,
        };
        let id = match (&posted, &stored) {
            (Some(wanted), Some(_)) => wanted.clone(),
            _ => Uuid::new_v4().simple().to_string(),
        };
        info.id = Some(id.clone());
        let data = serde_json::to_string(&info)
            .map_err(|e| LiveTvError::serialize("serialize listing provider", e))?;

        crate::guide_repository::store_listing_provider(
            &self.db,
            stored.as_deref(),
            &id,
            info.type_.as_deref().unwrap_or("xmltv"),
            // A Schedules Direct provider has no path.
            info.path.as_deref().unwrap_or_default(),
            &data,
        )
        .await?;
        Ok(info)
    }

    /// Every tuner channel this listings provider supplies listings for, each
    /// tuner read now.
    ///
    /// Port of `ListingsManager.GetChannelsForListingsProvider` (v12.4
    /// ListingsManager.cs:483-500): each registered host's
    /// `GetChannels(enableCache: false)`, filtered by
    /// `IsListingProviderEnabledForTuner`. `BaseTunerHost.GetChannels`
    /// (BaseTunerHost.cs:77-135) fetches every configured tuner of the host's
    /// type, leaves out a channel whose `Id` an earlier tuner of that type
    /// listed, and logs and skips a tuner it cannot read.
    async fn channels_for_listings_provider(
        &self,
        info: &ListingsProviderInfo,
    ) -> Result<Vec<TunerChannel>, ServiceError> {
        let tuners = self.get_tuner_hosts().await?;
        let mut out = Vec::new();
        for host in self.hosts.iter().filter(|h| h.is_supported()) {
            let mut listed = HashSet::new();
            let of_host = tuners.iter().filter(|t| {
                t.type_
                    .as_deref()
                    .is_some_and(|ty| ty.eq_ignore_ascii_case(host.type_id()))
            });
            for tuner in of_host {
                // As the refresh: a tuner with no id has no stored channels either.
                let Some(host_id) = tuner.id.as_deref() else {
                    continue;
                };
                // Names the tuner on the host's own logs, as the refresh does.
                let lineup = tracing::Instrument::instrument(
                    host.get_channels(tuner),
                    tracing::info_span!("tuner_lineup", tuner = %host_id),
                );
                let lineup = match lineup.await {
                    Ok(lineup) => lineup,
                    Err(e) => {
                        tracing::warn!(
                            tuner = %host_id,
                            error = %e,
                            "live tv: tuner lineup fetch failed; its channels are left out of the channel mapping"
                        );
                        continue;
                    }
                };
                let new = new_channels(&mut listed, lineup);
                if !is_listing_provider_enabled_for_tuner(info, host_id) {
                    continue;
                }
                out.extend(new.into_iter().map(|ch| {
                    matcher_channel(
                        ch.external_id,
                        host_id,
                        ch.guide_key,
                        ch.number.unwrap_or_default(),
                        ch.name,
                    )
                }));
            }
        }
        Ok(out)
    }

    /// The tuner channels this listings provider supplies listings for, from
    /// the lineup the guide refresh stored, with each channel's stored key
    /// alongside the external `ChannelInfo.Id` clients see.
    ///
    /// [`Self::bind_guide_channels`] reads it right after the refresh's
    /// `replace_channels`, where it equals the lineup just fetched, so the
    /// guide write needs no second fetch of each tuner.
    async fn stored_channels_for_listings_provider(
        &self,
        info: &ListingsProviderInfo,
    ) -> Result<Vec<(String, TunerChannel)>, ServiceError> {
        let mut out = Vec::new();
        for tuner in self.get_tuner_hosts().await? {
            let Some(host_id) = tuner.id.as_deref() else {
                continue;
            };
            if !is_listing_provider_enabled_for_tuner(info, host_id) {
                continue;
            }
            for row in crate::guide_repository::tuner_lineup(&self.db, host_id).await? {
                out.push((
                    row.id,
                    matcher_channel(row.external_id, host_id, row.tvg_id, row.number, row.name),
                ));
            }
        }
        Ok(out)
    }

    /// Whether an airing falls inside the guide window the refresh asked for.
    ///
    /// `XmlTvListingsProvider.GetProgramsAsync` hands the window straight to
    /// `XmlTvReader.GetProgrammes(channelId, start, end)`, which keeps a
    /// programme that *overlaps* it — an airing already in progress when the
    /// refresh runs is part of the guide. `PopulateHeader` makes a missing or
    /// unreadable `start` or `stop` `DateTimeOffset.MinValue`, so an airing
    /// with no stop always ends before the window and is dropped, and one with
    /// no start but a stop inside the window is kept.
    ///
    /// The boundary form (`end >= start`, `start < end`) is the one that
    /// reproduces the oracle: on the lab fixture Jellyfin retains exactly the
    /// airings from the hour containing `now - 1h` through `+7d` inclusive of
    /// the far endpoint (338 rows = 2 channels x 169 hourly airings), which no
    /// start-only or fully-exclusive filter yields.
    fn in_guide_window(
        prog: &crate::xmltv::XmltvProgramme,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> bool {
        let Some(prog_end) = prog.stop.map(|d| d.with_timezone(&Utc)) else {
            return false;
        };
        prog_end >= start && prog.start.is_none_or(|d| d.with_timezone(&Utc) < end)
    }

    /// The number of days of guide data a refresh ingests and
    /// `GET /LiveTv/GuideInfo` advertises.
    ///
    /// Port of `GuideManager.GetGuideDays` (v10.11.8 GuideManager.cs:161-168):
    /// the dashboard's `LiveTvOptions.GuideDays` clamped to
    /// `1..=`[`MAX_GUIDE_DAYS`], or [`DEFAULT_GUIDE_DAYS`] when unset.
    async fn guide_days(&self) -> i64 {
        self.live_tv_options()
            .await
            .guide_days
            .map_or(DEFAULT_GUIDE_DAYS, |d| {
                i64::from(d).clamp(1, MAX_GUIDE_DAYS)
            })
    }

    /// Which stored channel takes its listings from which guide channel, with
    /// the tuner's `ChannelInfo.Id` alongside each stored GUID.
    ///
    /// The match ladder is `ListingsManager.GetEpgChannelFromTunerChannel` —
    /// the same one the channel-mapping dialog renders — so the provider's
    /// manual `ChannelMappings` actually move listings and the binding is NOT
    /// the raw `tvg-id`.
    ///
    /// The external id rides along because upstream builds a programme's id
    /// from the CHANNEL's external id (`ListingsManager.GetProgramsAsync`,
    /// v10.11.8 ListingsManager.cs:151-155), not from its item GUID, and one
    /// guide channel can legitimately feed more than one tuner channel.
    ///
    /// A channel in `filled` is left out: an earlier provider of this refresh
    /// wrote airings on it, and `GetProgramsAsync` returns the first
    /// provider's.
    async fn bind_guide_channels(
        &self,
        epg_channels: &[EpgChannel],
        provider: &ListingsProviderInfo,
        filled: &HashSet<String>,
    ) -> Result<HashMap<String, Vec<(String, String)>>, ServiceError> {
        let epg = EpgChannelData::new(epg_channels);
        let mut by_epg_channel: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for (stored_id, tuner_channel) in
            self.stored_channels_for_listings_provider(provider).await?
        {
            if filled.contains(&stored_id) {
                continue;
            }
            if let Some(matched) =
                epg_channel_for_tuner_channel(&provider.channel_mappings, &tuner_channel, &epg)
            {
                by_epg_channel
                    .entry(matched.id.clone())
                    .or_default()
                    .push((stored_id, tuner_channel.id));
            }
        }
        Ok(by_epg_channel)
    }

    /// Inserts programmes from an XMLTV document, binding each to every channel that
    /// takes its listings from the programme's guide channel, classified against
    /// the listings provider's category lists as
    /// `XmlTvListingsProvider.GetProgramInfo` does. Returns the ids it wrote, for
    /// the caller's `CleanDatabase` pass, with each airing's artwork.
    ///
    /// The tuner-channel → guide-channel binding is
    /// `ListingsManager.GetEpgChannelFromTunerChannel`, so the provider's manual
    /// `ChannelMappings` actually move listings — the join is not the raw
    /// `tvg-id`.
    ///
    /// `channels` are the document's `<channel>` elements, read beforehand:
    /// XMLTV may put them after the programmes, and the binding has to be
    /// known before the programmes are read, so that only the bound channels'
    /// airings inside the window are kept. A large IPTV guide carries
    /// thousands of channels nobody mapped, and parsing them all (upstream
    /// streams its cached file one channel at a time instead) held the whole
    /// guide in memory.
    ///
    /// The kept airings are not held together either: [`spool_guide`] sets
    /// them aside on disk as the document is read, and the write takes them
    /// back one statement's worth at a time. What grows with the guide is only
    /// each written airing's id and artwork, which the refresh's clean-up and
    /// the item mirror need. XMLTV does not group a channel's airings
    /// together, so they are not written a channel at a time as upstream
    /// writes them; the write is one transaction either way.
    ///
    /// A channel in `filled` is not touched, and a channel this write puts an
    /// airing on joins it ([`Self::bind_guide_channels`]).
    async fn insert_programs(
        &self,
        document: XmlTvDocument,
        channels: &[XmltvChannel],
        provider: &ListingsProviderInfo,
        window: (DateTime<Utc>, DateTime<Utc>),
        filled: &mut HashSet<String>,
    ) -> Result<HashMap<Uuid, ProgramImages>, ServiceError> {
        let classes = CategoryClasses::from_provider(provider);
        let (window_start, window_end) = window;

        let epg_channels: Vec<EpgChannel> = channels.iter().map(epg_channel).collect();
        let by_epg_channel = self
            .bind_guide_channels(&epg_channels, provider, filled)
            .await?;
        // The channels this document is authoritative for — the ones the ladder
        // bound and no earlier provider filled, so the write replaces only those
        // and another listings provider's airings survive this pass.
        let touched: Vec<String> = by_epg_channel
            .values()
            .flatten()
            .map(|(stored, _)| stored.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        // Only an airing that can become a row survives the read: one of a
        // bound channel, inside the window. The fetch half already found the
        // document readable; were this read to disagree, writing it would
        // replace the bound channels' airings with a partial set, so the
        // refresh stops before it writes anything instead.
        let bound: HashSet<String> = by_epg_channel.keys().cloned().collect();
        let (spool, error) = spool_guide(
            document,
            self.xmltv.cache_dir(),
            self.guide_language(provider),
            move |prog| {
                bound.contains(&prog.channel_id)
                    && Self::in_guide_window(prog, window_start, window_end)
            },
        )
        .await?;
        if let Some(e) = error {
            return Err(ServiceError::Backend(format!(
                "the guide document became unreadable on its second read: {e}"
            )));
        }

        // The transaction starts once the document is read. One (channel,
        // programme) row per binding, built a statement's worth of airings at
        // a time: `GuideWrite` inserts them in chunked multi-row statements
        // instead of one round-trip per programme.
        let mut spool = std::io::BufReader::new(spool);
        let mut write = GuideWrite::begin(&self.db).await?;
        loop {
            let (rest, batch) = read_spooled(spool, PROGRAM_ROWS_PER_STATEMENT).await?;
            spool = rest;
            if batch.is_empty() {
                break;
            }
            // A short batch is the last: the spool is not read again after
            // its end.
            let last = batch.len() < PROGRAM_ROWS_PER_STATEMENT;
            let mut rows: Vec<ProgramRow<'_>> = batch
                .iter()
                .flat_map(|prog| xmltv_program_rows(prog, &by_epg_channel, &classes))
                .collect();
            write.upsert(&mut rows).await?;
            if last {
                break;
            }
        }
        write.finish(&touched, filled).await
    }

    /// Inserts the Schedules Direct airings fetched for one provider, binding
    /// each station's airings to every channel that takes its listings from
    /// that station (the same ladder as the XMLTV path). Returns the ids it
    /// wrote, for the caller's `CleanDatabase` pass, with each airing's artwork.
    ///
    /// Only the channels bound to a station whose airings were fetched are
    /// replaced: a station the refresh could not read keeps its stored guide.
    /// `filled` as for [`Self::insert_programs`].
    async fn insert_schedules_direct_programs(
        &self,
        channels: &[EpgChannel],
        programs: &HashMap<String, Vec<SdProgram>>,
        provider: &ListingsProviderInfo,
        filled: &mut HashSet<String>,
    ) -> Result<HashMap<Uuid, ProgramImages>, ServiceError> {
        let by_station = self.bind_guide_channels(channels, provider, filled).await?;
        let touched: Vec<String> = by_station
            .iter()
            .filter(|(station, _)| programs.contains_key(*station))
            .flat_map(|(_, bound)| bound.iter().map(|(stored, _)| stored.clone()))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();

        let rows: ProgramRows<'_> = Box::new(programs.iter().flat_map(|(station, airings)| {
            let channels = by_station.get(station).map_or(&[][..], Vec::as_slice);
            airings.iter().flat_map(move |program| {
                let start = datetime_to_db(program.start);
                let end = Some(datetime_to_db(program.end));
                let genres = if program.genres.is_empty() {
                    None
                } else {
                    serde_json::to_string(&program.genres).ok()
                };
                let class = sd_program_class(program);
                let listing = ProgramListing {
                    etag: program.etag.clone(),
                    audio: Some(program.audio.json_value()),
                    is_hd: Some(program.is_hd),
                    original_air_date: program.original_air_date.map(datetime_to_db),
                    series_zap2it: program.series_id.clone().filter(|id| !id.trim().is_empty()),
                };
                channels.iter().map(move |(channel_id, channel_external)| {
                    // `ListingsManager.GetProgramsAsync`: `program.Id += "_" + channel.Id`.
                    let external_id = format!("{}_{channel_external}", program.id);
                    ProgramRow {
                        id: internal_program_id(&external_id),
                        channel_id,
                        external_id: Some(external_id),
                        start: start.clone(),
                        end: end.clone(),
                        genres: genres.clone(),
                        class: class.clone(),
                        fields: ProgramFields::of_schedules_direct(program),
                        listing: listing.clone(),
                        // `SchedulesDirect.GetProgram`'s `ImageUrl` and
                        // `ThumbImageUrl`; it sets no backdrop.
                        images: ProgramImages {
                            primary: program.image_url.clone(),
                            thumb: program.thumb_image_url.clone(),
                            backdrop: None,
                        },
                    }
                })
            })
        }));

        self.write_program_rows(rows, &touched, filled).await
    }

    /// Whether a refresh newer than `generation` has started.
    fn superseded(&self, generation: u64) -> bool {
        self.refresh_generation.load(Ordering::SeqCst) != generation
    }

    /// The fetch half of a guide refresh for one listings provider: what it
    /// supplied, if anything, and whether it was read in full.
    ///
    /// Jellyfin 12.1's `hasErrors` (`cleanDatabase &= !hasErrors`): a provider
    /// that could not be read, in full or in part, keeps the refresh from
    /// dropping the stored guide it did not re-emit.
    ///
    /// `earlier` is what the providers added before this one supplied.
    async fn fetch_guide_source(
        &self,
        provider: &ListingsProviderInfo,
        tuner_lineups: &[(String, Vec<crate::tuner_host::TunerChannel>)],
        window: (DateTime<Utc>, DateTime<Utc>),
        generation: u64,
        earlier: &[(ListingsProviderInfo, GuideSource)],
    ) -> Result<(Option<GuideSource>, bool), ServiceError> {
        // `ListingsManager.GetListingProviders` leaves out a provider whose type
        // has no registered backend: it supplies nothing and is no error.
        let Ok(backend) = ListingsBackend::of(provider.type_.as_deref()) else {
            return Ok((None, true));
        };
        if backend == ListingsBackend::SchedulesDirect {
            return Ok(
                match self
                    .fetch_schedules_direct_guide(
                        provider,
                        tuner_lineups,
                        window,
                        generation,
                        earlier,
                    )
                    .await
                {
                    Ok(Some((source, complete))) => (Some(source), complete),
                    Ok(None) => {
                        tracing::warn!(
                            reason = self.schedules_direct.unavailable_reason(),
                            "live tv: Schedules Direct is unavailable; keeping the stored guide"
                        );
                        (None, false)
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "live tv: Schedules Direct guide fetch failed");
                        (None, false)
                    }
                },
            );
        }
        let Some(path) = provider.path.as_deref() else {
            return Ok((None, false));
        };
        match self.xmltv.get_xml(provider).await {
            // An unreadable document is a listings error like a failed fetch.
            // The provider writes nothing, so its guide write cannot replace its
            // channels' airings with a partial read either. For a saved provider
            // an empty download never gets here: `get_xml` treats it as a failed
            // download and answers with the cached copy, if there is one, or the
            // `Err` below.
            Ok(document) => {
                // The channels, whether the document is readable, and which
                // channels have an airing, by the write half's own test.
                let (document, probe, on_air) =
                    parse_guide(document, self.guide_language(provider), move |prog| {
                        Self::in_guide_window(prog, window.0, window.1)
                    })
                    .await?;
                if let Some(e) = &probe.error {
                    tracing::warn!(
                        listings_provider = provider.id.as_deref().unwrap_or_default(),
                        path = %crate::fetch::redact_url(path),
                        error = %e,
                        "live tv: guide document unreadable; keeping the stored guide"
                    );
                    Ok((None, false))
                } else {
                    Ok((
                        Some(GuideSource::XmlTv {
                            document,
                            channels: probe.channels,
                            on_air,
                        }),
                        true,
                    ))
                }
            }
            Err(e) => {
                tracing::warn!(
                    listings_provider = provider.id.as_deref().unwrap_or_default(),
                    path = %crate::fetch::redact_url(path),
                    error = %e,
                    "live tv: guide fetch failed"
                );
                Ok((None, false))
            }
        }
    }

    /// The Schedules Direct half of a guide refresh's fetch: the lineup's
    /// stations, then the airings of each station a tuner channel binds to.
    ///
    /// The binding is computed here from the tuner lineups this refresh just
    /// read, by the same ladder the write half applies to the stored lineup,
    /// so SD is asked only for the stations the guide will show (upstream
    /// asks per tuner channel). A station whose every channel an `earlier`
    /// provider fills is not one: `ListingsManager.GetProgramsAsync` returns
    /// the first provider's airings and asks no other. This only saves the
    /// requests. Which provider fills a channel is the write half's to say, from
    /// the same documents, window, mappings and lineups.
    ///
    /// `Ok(None)` is "SD is unavailable" (an account error, a back-off, the
    /// metadata daily limit): the caller keeps the stored guide.
    /// v12.4 reads that as stations without airings and drains them, a
    /// Jellyfin bug not ported. The `bool` is whether every station asked for
    /// was read. When none was, a lineup with a channel already filled is still
    /// answered, for its logos.
    async fn fetch_schedules_direct_guide(
        &self,
        provider: &ListingsProviderInfo,
        tuner_lineups: &[(String, Vec<crate::tuner_host::TunerChannel>)],
        window: (DateTime<Utc>, DateTime<Utc>),
        generation: u64,
        earlier: &[(ListingsProviderInfo, GuideSource)],
    ) -> Result<Option<(GuideSource, bool)>, ServiceError> {
        // `get_programs` would refuse every station: a restart on such a day
        // must not cost a login.
        if self.schedules_direct.is_metadata_limit_active() {
            return Ok(None);
        }
        let Some(stations) = self.schedules_direct.get_channels(provider).await? else {
            return Ok(None);
        };
        let channels: Vec<EpgChannel> = stations.into_iter().map(sd_epg_channel).collect();
        let epg = EpgChannelData::new(&channels);

        let mut filled = HashSet::new();
        for (other, source) in earlier {
            let bound = bind_lineups(other, tuner_lineups, &source.epg());
            let with_airings = bound.into_iter().filter(|(_, id)| source.has_airings(id));
            filled.extend(with_airings.map(|(channel, _)| channel));
        }
        let mut bound = bind_lineups(provider, tuner_lineups, &epg);
        let channels_bound = bound.len();
        bound.retain(|channel, _| !filled.contains(channel));
        let some_filled = bound.len() < channels_bound;
        // A station without an id has no schedule to ask for (upstream's
        // lookup throws on its null key).
        let stations: std::collections::BTreeSet<String> = bound
            .into_values()
            .filter(|station| !station.is_empty())
            .collect();

        let mut programs = HashMap::new();
        let mut complete = true;
        let mut failed = 0_usize;
        let mut first_error = None;
        for station in stations {
            if self.superseded(generation) {
                complete = false;
                break;
            }
            match self
                .schedules_direct
                .get_programs(provider, &station, window.0, window.1)
                .await
            {
                Ok(Some(airings)) => {
                    programs.insert(station, airings);
                }
                Ok(None) => {
                    // SD became unavailable part-way: the stations read so far
                    // are written, the rest keep their stored guide.
                    complete = false;
                    break;
                }
                Err(error) => {
                    // `RefreshChannelsInternal` catches per channel and goes on.
                    complete = false;
                    failed += 1;
                    tracing::debug!(%station, %error, "live tv: Schedules Direct airings fetch failed");
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            tracing::warn!(
                failed,
                read = programs.len(),
                %error,
                "live tv: some Schedules Direct stations could not be read; they keep their stored guide"
            );
        }
        // With a filled channel this is not all SD had to give: the lineup still
        // lends that channel its logo (`add_provider_metadata`).
        if programs.is_empty() && !complete && !some_filled {
            return Ok(None);
        }
        Ok(Some((
            GuideSource::SchedulesDirect { channels, programs },
            complete,
        )))
    }

    /// Replaces the airings on `touched` with `rows`, in one [`GuideWrite`],
    /// adds the channels it wrote an airing on to `filled`, and returns each
    /// written airing's id with its listing's artwork.
    ///
    /// `rows` is drawn one statement's worth at a time, so the whole guide's
    /// rows never exist at once; only the id and artwork of each are kept, for
    /// the refresh's `CleanDatabase` and the item mirror's `UpdateImages`.
    async fn write_program_rows(
        &self,
        mut rows: ProgramRows<'_>,
        touched: &[String],
        filled: &mut HashSet<String>,
    ) -> Result<HashMap<Uuid, ProgramImages>, ServiceError> {
        let mut write = GuideWrite::begin(&self.db).await?;
        let mut chunk: Vec<ProgramRow<'_>> = Vec::with_capacity(PROGRAM_ROWS_PER_STATEMENT);
        loop {
            chunk.extend(rows.by_ref().take(PROGRAM_ROWS_PER_STATEMENT));
            if chunk.is_empty() {
                break;
            }
            // A short chunk is the last: the iterator is not asked again
            // after it has ended.
            let last = chunk.len() < PROGRAM_ROWS_PER_STATEMENT;
            write.upsert(&mut chunk).await?;
            if last {
                break;
            }
        }
        write.finish(touched, filled).await
    }
}

/// The columns of one programme row in [`GuideWrite::upsert`]'s insert on SQLite.
const PROGRAM_COLUMNS: usize = 32;

/// The programme rows one insert statement carries: as many as fit in
/// [`ferrofin_db::BATCH_BIND_CHUNK`] binds on SQLite.
const PROGRAM_ROWS_PER_STATEMENT: usize = ferrofin_db::BATCH_BIND_CHUNK / PROGRAM_COLUMNS;

/// One listings provider's write of its airings, in one transaction: an
/// upsert of every airing it emits for the channels it binds, then the removal
/// of the airings stored on those channels that it did not emit.
///
/// This is `GuideManager.CleanDatabase` (v10.11.8 GuideManager.cs:147-148)
/// scoped to the provider: a refresh is authoritative for the channels it
/// covers, so anything it does not re-emit must go. Upserting first lets
/// [`PROGRAM_UPSERT_SET`] keep a surviving airing's first-seen
/// `DateCreated`, the way upstream *updates* a programme item rather than
/// recreating it, without reading every old instant beforehand. No foreign key
/// refers to `FerrofinLiveTvPrograms`, so removing the leftovers afterwards
/// ends in the same rows as removing the channels' airings first did.
///
/// Dropped without [`GuideWrite::finish`], the transaction rolls back: a
/// provider whose airings could not all be read writes nothing.
struct GuideWrite {
    tx: sql::Tx<'static>,
    /// Whether the table has the clean columns ([`live_tv_clean`]): only
    /// PostgreSQL's does.
    stores_clean: bool,
    /// The instant a NEW airing is stamped with.
    now: String,
    /// Every airing written so far, with its listing's artwork. An id written
    /// twice keeps the later artwork, as its row keeps the later listing.
    written: HashMap<Uuid, ProgramImages>,
}

impl GuideWrite {
    /// Starts the write's transaction on the database's writer.
    async fn begin(db: &Database) -> Result<Self, ServiceError> {
        Ok(Self {
            // Reads before it writes: lock first (see `Database::writer`).
            tx: db.writer().begin_write().await.map_err(db_err)?,
            stores_clean: db.backend() == sql::Backend::Postgres,
            now: datetime_to_db(Utc::now()),
            written: HashMap::new(),
        })
    }

    /// Upserts `rows`, draining it, in multi-row statements of at most
    /// [`PROGRAM_ROWS_PER_STATEMENT`] rows.
    ///
    /// On PostgreSQL a row also has its title and genres clean
    /// ([`live_tv_clean`]). There is room for the two binds more: PostgreSQL
    /// takes 65,535.
    async fn upsert(&mut self, rows: &mut Vec<ProgramRow<'_>>) -> Result<(), ServiceError> {
        while !rows.is_empty() {
            let take = rows.len().min(PROGRAM_ROWS_PER_STATEMENT);
            let mut qb = QueryBuilder::new(
                r#"INSERT INTO "FerrofinLiveTvPrograms"
                   ("Id","ChannelId","StartDate","EndDate","Title","EpisodeTitle","Overview",
                    "Genres","ImageUrl","ProductionYear","EpisodeNum","IsNew","IsPremiere",
                    "IsRepeat","OfficialRating","IsMovie","IsSeries","IsNews","IsKids",
                    "IsSports","IsLive","ExternalId","ExternalSeriesId","SeasonNumber",
                    "EpisodeNumber","DateCreated","ShowId","Etag","Audio","IsHD",
                    "OriginalAirDate","SeriesZap2It""#,
            );
            if self.stores_clean {
                qb.push(r#","CleanTitle","CleanGenres""#);
            }
            qb.push(") ");
            // Every row is stamped now; on a conflict the stored instant wins.
            let now = &self.now;
            let listed = last_of_each(rows[..take].iter().map(|row| row.id));
            qb.push_values(listed, |mut b, (at, id)| {
                let row = &rows[at];
                let prog = &row.fields;
                let class = &row.class;
                b.push_bind(guid_to_db(id))
                    .push_bind(row.channel_id)
                    .push_bind(&row.start)
                    .push_bind(&row.end)
                    .push_bind(prog.title)
                    .push_bind(class.episode_title.as_deref())
                    .push_bind(prog.overview)
                    .push_bind(&row.genres)
                    .push_bind(prog.image_url)
                    .push_bind(prog.production_year)
                    .push_bind(prog.episode_num)
                    .push_bind(prog.is_new)
                    .push_bind(prog.is_premiere)
                    .push_bind(class.is_repeat)
                    .push_bind(prog.official_rating)
                    .push_bind(class.is_movie)
                    .push_bind(class.is_series)
                    .push_bind(class.is_news)
                    .push_bind(class.is_kids)
                    .push_bind(class.is_sports)
                    .push_bind(prog.is_live)
                    .push_bind(&row.external_id)
                    .push_bind(&class.external_series_id)
                    .push_bind(class.season_number)
                    .push_bind(class.episode_number)
                    .push_bind(now)
                    .push_bind(&class.show_id)
                    .push_bind(&row.listing.etag)
                    .push_bind(row.listing.audio)
                    .push_bind(row.listing.is_hd)
                    .push_bind(&row.listing.original_air_date)
                    .push_bind(&row.listing.series_zap2it);
                if self.stores_clean {
                    let (title, genres) =
                        live_tv_clean::clean_program(prog.title, row.genres.as_deref());
                    b.push_bind(title).push_bind(genres);
                }
            });
            qb.push(PROGRAM_UPSERT_SET);
            if self.stores_clean {
                qb.push(
                    r#","CleanTitle"=excluded."CleanTitle","CleanGenres"=excluded."CleanGenres""#,
                );
            }
            qb.push(PROGRAM_UPSERT_GUARD);
            if self.stores_clean {
                // Also a row whose listing is unchanged, when the build that
                // stored it cleaned a text in another way.
                qb.push(
                    r#" OR ("CleanTitle","CleanGenres")
                        IS NOT (excluded."CleanTitle",excluded."CleanGenres")"#,
                );
            }
            qb.build().execute(&mut *self.tx).await.map_err(db_err)?;
            self.written
                .extend(rows.drain(..take).map(|row| (row.id, row.images)));
        }
        Ok(())
    }

    /// Removes the airings stored on `touched` that this write did not emit,
    /// one channel's at a time, adds each channel it emitted an airing on to
    /// `filled`, commits, and returns what it wrote.
    async fn finish(
        mut self,
        touched: &[String],
        filled: &mut HashSet<String>,
    ) -> Result<HashMap<Uuid, ProgramImages>, ServiceError> {
        for channel_id in touched {
            let (kept, left): (Vec<String>, Vec<String>) =
                crate::guide_repository::channel_program_ids(&mut self.tx, channel_id)
                    .await?
                    .into_iter()
                    .partition(|id| {
                        Uuid::parse_str(id).is_ok_and(|id| self.written.contains_key(&id))
                    });
            if !kept.is_empty() {
                filled.insert(channel_id.clone());
            }
            crate::guide_repository::delete_programs_in(&mut self.tx, &left).await?;
        }
        self.tx.commit().await.map_err(db_err)?;
        Ok(self.written)
    }
}

#[async_trait]
impl LiveTvManager for FerrofinLiveTvManager {
    async fn get_live_tv_info(&self) -> Result<LiveTvInfo, ServiceError> {
        // Port of `LiveTvManager.GetLiveTvInfo`. `Services` is the list of
        // `ILiveTvService`s, which on a stock server is exactly one —
        // `DefaultLiveTvService`, named "Emby" — and `GetServiceInfo` sets only
        // its name (so Status=Ok, IsVisible=false, Tuners=[] are the defaults).
        // Tuner hosts are NOT services; they never add an entry.
        let services = vec![LiveTvServiceInfo {
            name: Some("Emby".to_owned()),
            status: LiveTvServiceStatus::Ok,
            is_visible: false,
            tuners: Some(Vec::new()),
            ..LiveTvServiceInfo::default()
        }];
        // `IsLiveTvEnabled(user)`: the EnableLiveTvAccess permission AND
        // (Services.Count > 1 || TunerHosts.Length > 0) — with one service, a
        // tuner host must exist. Ids are `ToString("N")`.
        let has_tuners = !self.get_tuner_hosts().await?.is_empty();
        let mut enabled_users = Vec::new();
        if has_tuners && let Some(users) = &self.users {
            for user in users.get_users().await? {
                let dto = users.get_user_dto(&user, None).await?;
                if dto.policy.is_some_and(|p| p.enable_live_tv_access)
                    && let Ok(id) = Uuid::parse_str(&user.id)
                {
                    enabled_users.push(id.simple().to_string());
                }
            }
        }
        Ok(LiveTvInfo {
            is_enabled: !services.is_empty(),
            services,
            enabled_users,
        })
    }

    async fn get_tuner_hosts(&self) -> Result<Vec<TunerHostInfo>, ServiceError> {
        // In the order the tuners were added, as upstream's `TunerHosts` array
        // keeps them (`SaveTunerHost` appends or replaces in place): a row's
        // rowid survives the save's upsert and an id rename.
        let rows =
            sql::query(r#"SELECT "Id", "Data" FROM "FerrofinLiveTvTunerHosts" ORDER BY rowid"#)
                .fetch_all(self.db.pool())
                .await
                .map_err(db_err)?;
        // Every read refreshes the synchronous flag the "Refresh Guide" task's
        // hidden rule polls (the composition root does one read at boot to seed
        // it). It counts ROWS, not parsed DTOs: one undeserializable `Data`
        // blob must not make a configured tuner vanish from the rule.
        self.tuner_flag.store(!rows.is_empty(), Ordering::Relaxed);
        Ok(rows
            .iter()
            .filter_map(|r| {
                self.parse_stored_row(
                    crate::guide_repository::TUNER_HOSTS_TABLE,
                    r.get::<String, _>("Id").as_str(),
                    r.get::<String, _>("Data").as_str(),
                )
            })
            .collect())
    }

    async fn save_tuner_host(
        &self,
        mut info: TunerHostInfo,
    ) -> Result<TunerHostInfo, ServiceError> {
        // `TunerHostManager.SaveTunerHost` (v10.11.8 TunerHostManager.cs:60-69)
        // resolves the provider FIRST and throws `ResourceNotFoundException`
        // when nothing matches `info.Type` — a 404. Defaulting an unknown type
        // to "m3u" instead stored a row no host would ever read, so a typo in a
        // client's Type silently produced a tuner that fetched nothing.
        //
        // An ABSENT or EMPTY type is exactly that case, not an M3U shorthand:
        // upstream's lookup is `string.Equals(info.Type, i.Type,
        // OrdinalIgnoreCase)` over hosts whose `Type` is "hdhomerun"/"m3u", so
        // null and "" match nothing and 404 too. An earlier draft carved them
        // out to "m3u" — measured on the parity pair, that carve-out was the
        // one arm still answering 200 (and storing a row) where Jellyfin
        // answered 404.
        let type_id = info.type_.clone().unwrap_or_default();
        let Some(host) = crate::tuner_host::find_host(&self.hosts, &type_id) else {
            return Err(ServiceError::not_found(format!(
                "tuner host type {type_id}"
            )));
        };

        // Then the id: honoured only when it names a host that already exists
        // (`Array.FindIndex(..., OrdinalIgnoreCase)`, on the id as posted);
        // `index == -1 || IsNullOrWhiteSpace(info.Id)` mints a fresh
        // `Guid.NewGuid().ToString("N")` — 32 lowercase hex, no dashes.
        // `guid_to_db`'s uppercase-dashed DB form is a storage detail; these ids
        // go out over the wire on `GET /System/Configuration/livetv`. A match
        // keeps the posted spelling (`config.TunerHosts[index] = info`): the
        // stored row and its channels are renamed to it as the host is written.
        let posted = info.id.clone().filter(|id| !id.trim().is_empty());
        let stored = match posted.as_deref() {
            Some(wanted) => {
                crate::guide_repository::existing_config_id(
                    &self.db,
                    crate::guide_repository::TUNER_HOSTS_TABLE,
                    wanted,
                )
                .await?
            }
            None => None,
        };
        let id = match (posted, &stored) {
            (Some(wanted), Some(_)) => wanted,
            _ => Uuid::new_v4().simple().to_string(),
        };
        info.id = Some(id.clone());
        let url = info.url.clone().unwrap_or_default();
        if url.is_empty() {
            return Err(ServiceError::InvalidInput(
                "tuner host Url is required".into(),
            ));
        }

        // `if (provider is IConfigurableTunerHost configurable) await
        // configurable.Validate(info)` — before the row is written, so a device
        // that does not answer is not saved, and one that does contributes its
        // `DeviceId`.
        host.validate(&mut info).await?;

        let data = serde_json::to_string(&info)
            .map_err(|e| LiveTvError::serialize("serialize tuner host", e))?;
        crate::guide_repository::store_tuner_host(
            &self.db,
            stored.as_deref(),
            &id,
            &url,
            &type_id,
            &data,
        )
        .await?;
        self.tuner_flag.store(true, Ordering::Relaxed);
        self.spawn_recording_folders();
        Ok(info)
    }

    fn tuner_host_types(&self) -> Vec<ferrofin_model::dto::NameIdPair> {
        crate::tuner_host::tuner_host_types(&self.hosts)
    }

    async fn discover_tuners(
        &self,
        discovery_duration_ms: u64,
        new_devices_only: bool,
    ) -> Result<Vec<TunerHostInfo>, ServiceError> {
        // `TunerHostManager.DiscoverTuners(newDevicesOnly)` (v10.11.8
        // TunerHostManager.cs:102-121): every registered host is asked, and
        // `DiscoverDevices`' own `catch` turns a host that blew up into an
        // empty list rather than failing the request.
        //
        // `newDevicesOnly` filters the answer against the DEVICE IDS already in
        // the Live TV configuration — `config.TunerHosts.Where(i =>
        // !string.IsNullOrWhiteSpace(i.DeviceId)).Select(i => i.DeviceId)`, then
        // `!configuredDeviceIds.Contains(tuner.DeviceId, OrdinalIgnoreCase)`.
        // A configured row with no DeviceId contributes nothing to the filter,
        // and a discovered device with no DeviceId matches nothing, so both are
        // reported — that is upstream's `Contains` semantics, not a shortcut.
        let configured: Vec<String> = if new_devices_only {
            self.get_tuner_hosts()
                .await?
                .into_iter()
                .filter_map(|h| h.device_id)
                .filter(|d| !d.trim().is_empty())
                .collect()
        } else {
            Vec::new()
        };
        let mut found = Vec::new();
        for host in &self.hosts {
            match host.discover_devices(discovery_duration_ms).await {
                Ok(devices) => {
                    for device in devices {
                        if new_devices_only
                            && device.device_id.as_deref().is_some_and(|id| {
                                configured.iter().any(|c| c.eq_ignore_ascii_case(id))
                            })
                        {
                            continue;
                        }
                        tracing::info!(
                            host = host.name(),
                            url = %crate::fetch::redact_url(device.url.as_deref().unwrap_or_default()),
                            "live tv: discovered a tuner device"
                        );
                        found.push(device);
                    }
                }
                Err(error) => {
                    tracing::error!(host = host.name(), %error, "live tv: tuner discovery failed");
                }
            }
        }
        Ok(found)
    }

    async fn delete_tuner_host(&self, id: &str) -> Result<(), ServiceError> {
        // `LiveTvController.DeleteTunerHost` filters with
        // `StringComparison.OrdinalIgnoreCase`; the stored key is a
        // BINARY-collated TEXT primary key, so the match must say NOCASE or a
        // case-differing id silently deletes nothing. SQLite's NOCASE folds
        // ASCII only, which is exact here: both servers mint this id as
        // `Guid.NewGuid().ToString("N")`, so the key space is 32 hex digits.
        sql::query(r#"DELETE FROM "FerrofinLiveTvTunerHosts" WHERE "Id" = ?1 COLLATE NOCASE"#)
            .bind(id)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        // Only the configuration row goes, as upstream edits only the
        // configuration: the host's channels and airings stay listed until the
        // guide refresh the handler queues prunes them (migration 0046 dropped
        // the cascade). The Live TV gate's cached answer
        // (`Database::live_tv_tuner_hosts_exist`) follows on the next request.
        self.db.invalidate_live_tv_tuner_hosts();
        // Recount so deleting the last host hides the guide-refresh task. This
        // is bookkeeping, not part of the delete's contract: a failed recount
        // must not turn a committed delete into a client-visible error.
        match crate::guide_repository::tuner_hosts_exist(&self.db).await {
            Ok(any) => self.tuner_flag.store(any, Ordering::Relaxed),
            Err(e) => tracing::warn!(error = %e, "live tv: tuner-host recount failed"),
        }
        self.spawn_recording_folders();
        Ok(())
    }

    fn has_tuner_hosts(&self) -> bool {
        self.tuner_flag.load(Ordering::Relaxed)
    }

    async fn get_listing_providers(&self) -> Result<Vec<ListingsProviderInfo>, ServiceError> {
        // In the order they were added, as `get_tuner_hosts`: the order the
        // guide refresh asks them in.
        let rows = sql::query(
            r#"SELECT "Id", "Data" FROM "FerrofinLiveTvListingProviders" ORDER BY rowid"#,
        )
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                self.parse_stored_row(
                    crate::guide_repository::LISTING_PROVIDERS_TABLE,
                    r.get::<String, _>("Id").as_str(),
                    r.get::<String, _>("Data").as_str(),
                )
            })
            .collect())
    }

    async fn save_listing_provider(
        &self,
        info: ListingsProviderInfo,
        validate_login: bool,
        validate_listings: bool,
    ) -> Result<ListingsProviderInfo, ServiceError> {
        // `ListingsManager.SaveListingProvider`: the provider registered for
        // the type (a missing or unknown type is 404) validates the info before
        // anything is stored.
        match ListingsBackend::of(info.type_.as_deref())? {
            ListingsBackend::XmlTv => self.validate_xmltv(&info).await?,
            ListingsBackend::SchedulesDirect => {
                self.schedules_direct
                    .validate(&info, validate_login, validate_listings)
                    .await?;
            }
        }
        let saved = self.store_listing_provider(info).await?;
        // `InvalidateListingsProviderCache(info.Id)`: a changed Path must not
        // keep serving the old document. The cache file is named by the parsed
        // GUID, so this also drops one cached under another casing of the id.
        if let Some(id) = saved.id.as_deref() {
            self.xmltv.invalidate(id).await;
        }
        self.spawn_recording_folders();
        Ok(saved)
    }

    async fn delete_listing_provider(&self, id: &str) -> Result<(), ServiceError> {
        // `ListingsManager.DeleteListingsProvider` filters OrdinalIgnoreCase.
        sql::query(
            r#"DELETE FROM "FerrofinLiveTvListingProviders" WHERE "Id" = ?1 COLLATE NOCASE"#,
        )
        .bind(id)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        self.xmltv.invalidate(id).await;
        self.spawn_recording_folders();
        Ok(())
    }

    async fn get_lineups(
        &self,
        provider_id: Option<&str>,
        provider_type: Option<&str>,
        country: Option<&str>,
        location: Option<&str>,
    ) -> Result<Vec<NameIdPair>, ServiceError> {
        // Port of `ListingsManager.GetLineups`. With a blank id the C# calls
        // `GetProvider(providerType).GetLineups(null, …)`: an unregistered type
        // is `ResourceNotFoundException` (404), and the xmltv backend
        // dereferences the null `info` inside `GetXml` and 500s. Ferrofin
        // answers 404 to both — there is no provider to read a document from,
        // and a NullReferenceException is not a contract.
        // `IsNullOrWhiteSpace(providerId)` decides "no provider"; the lookup
        // itself compares the id as given.
        let Some(id) = provider_id.filter(|s| !s.trim().is_empty()) else {
            return Err(ServiceError::not_found(format!(
                "Couldn't find provider of type {}",
                provider_type.unwrap_or_default()
            )));
        };
        let info = self.listing_provider_by_id(id).await?;
        // `GetProvider(info.Type).GetLineups(info, country, location)`.
        if ListingsBackend::of(info.type_.as_deref())? == ListingsBackend::SchedulesDirect {
            return self
                .schedules_direct
                .get_lineups(&info, country, location)
                .await;
        }
        // XMLTV has one lineup, the document's channels.
        Ok(self
            .provider_channels(&info)
            .await?
            .into_iter()
            .map(|c| NameIdPair {
                name: Some(c.name),
                id: Some(c.id),
            })
            .collect())
    }

    async fn get_channel_mapping_options(
        &self,
        provider_id: &str,
    ) -> Result<ChannelMappingOptionsDto, ServiceError> {
        // Port of `ListingsManager.GetChannelMappingOptions`.
        let info = self.listing_provider_by_id(provider_id).await?;
        let provider_name = ListingsBackend::of(info.type_.as_deref())?.name();
        let tuner_channels = self.channels_for_listings_provider(&info).await?;
        let provider_channels = self.provider_channels(&info).await?;
        let epg = EpgChannelData::new(&provider_channels);
        Ok(ChannelMappingOptionsDto {
            tuner_channels: tuner_channels
                .iter()
                .map(|c| tuner_channel_mapping(c, &info.channel_mappings, &epg))
                .collect(),
            provider_channels: provider_channels
                .into_iter()
                .map(|c| NameIdPair {
                    name: Some(c.name),
                    id: Some(c.id),
                })
                .collect(),
            // A null mapping is always left out. Upstream lists it (`[null]`)
            // only when no listed tuner channel's lookup reaches it; one that
            // does dereferences it and throws (a Jellyfin bug not ported).
            mappings: info.channel_mappings.into_iter().flatten().collect(),
            provider_name: Some(provider_name.to_owned()),
        })
    }

    async fn set_channel_mapping(
        &self,
        provider_id: &str,
        tuner_channel_id: &str,
        provider_channel_id: &str,
    ) -> Result<Option<TunerChannelMapping>, ServiceError> {
        // Port of `ListingsManager.SetChannelMapping`. The pair list is
        // rebuilt, not upserted: every pair keyed on this tuner channel is
        // removed first, and a replacement is stored only when the two ids
        // differ and the pair is new — so re-posting a channel onto itself is
        // the documented "unmap" gesture.
        // A null mapping matches neither test and is kept as stored; upstream's
        // `.Any(...)`, or its `.Where(...)` when `.Any` stops at an earlier
        // match, dereferences it and fails the save, a Jellyfin bug not ported.
        let info = self.listing_provider_by_id(provider_id).await?;
        // Read before the pair is stored: upstream stores it first, so when the
        // guide cannot be read the save fails with the pair kept, and trying
        // again removes it (a Jellyfin bug not ported).
        let provider_channels = self.provider_channels(&info).await?;
        // That read can take a while: a pair saved meanwhile must stay.
        let mut info = self.listing_provider_by_id(provider_id).await?;
        let already = info.channel_mappings.iter().flatten().any(|pair| {
            pair.name
                .as_deref()
                .is_some_and(|n| eq_ordinal_ignore_case(n, tuner_channel_id))
                && pair
                    .value
                    .as_deref()
                    .is_some_and(|v| eq_ordinal_ignore_case(v, provider_channel_id))
        });
        info.channel_mappings.retain(|pair| {
            !pair.as_ref().is_some_and(|pair| {
                pair.name
                    .as_deref()
                    .is_some_and(|n| eq_ordinal_ignore_case(n, tuner_channel_id))
            })
        });
        if !eq_ordinal_ignore_case(tuner_channel_id, provider_channel_id) && !already {
            info.channel_mappings.push(Some(NameValuePair {
                name: Some(tuner_channel_id.to_owned()),
                value: Some(provider_channel_id.to_owned()),
            }));
        }
        // Stored as it is: `SetChannelMapping` saves the configuration
        // without running the provider's `Validate`.
        let info = self.store_listing_provider(info).await?;
        self.spawn_recording_folders();

        let tuner_channels = self.channels_for_listings_provider(&info).await?;
        let epg = EpgChannelData::new(&provider_channels);

        // Upstream ends here with `CancelIfRunningAndQueue<RefreshGuideScheduledTask>()`
        // and returns: the mapping moves listings only once the guide has been
        // rebuilt through it, but that rebuild is the TASK's work, not the
        // request's. Ferrofin queues it the same way, one layer out
        // (`handlers::live_tv::queue_guide_refresh`), so a POST does not block on
        // an M3U/XMLTV fetch. The response below is computed from the saved
        // configuration and the tuner lineup, exactly as the C# computes it —
        // it never depended on the refresh having finished.

        // `None` where C#'s `.First(...)` throws `InvalidOperationException`
        // (500) for a tuner channel not in the lineup, after the refresh is
        // queued: the caller queues it too, then answers 404.
        Ok(tuner_channels
            .iter()
            .map(|c| tuner_channel_mapping(c, &info.channel_mappings, &epg))
            .find(|row| {
                row.id
                    .as_deref()
                    .is_some_and(|id| eq_ordinal_ignore_case(id, tuner_channel_id))
            }))
    }

    async fn get_channels(
        &self,
        query: &LiveTvChannelQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        // Port of `LiveTvManager.GetInternalChannels` + the controller's
        // projection. The generic item repository upstream runs this over SQL.
        // Here the read lists only the channels whose item is stored, as
        // upstream lists the items, applies the user's parental restrictions
        // (as `new InternalItemsQuery(user)` does) and the kind filters over
        // them, and orders them over those items as `ApplyOrder` does; the
        // type, favourite and like filters run over the loaded lineup, which
        // keeps that order, all before the page is cut.
        let restrictions = self
            .user_restrictions(&InternalItemsQuery {
                user: query.user.clone(),
                ..InternalItemsQuery::default()
            })
            .await?;
        let user_id = query
            .user
            .as_ref()
            .and_then(|u| Uuid::parse_str(&u.id).ok());
        let stored_user = user_id.map(guid_to_db);
        let mut rows: Vec<ChannelRow> = crate::guide_repository::listed_channel_rows(
            &self.db,
            query,
            restrictions.as_ref(),
            self.item_store.get().is_some(),
            stored_user.as_deref(),
        )
        .await?;

        // The favourite and like filters read the user's channel user data
        // (C# pushes the same predicates into SQL).
        let user_data = match user_id {
            Some(uid) if query.is_favorite.is_some() || query.is_liked.is_some() => {
                crate::guide_repository::channel_user_data(&self.db, uid).await?
            }
            _ => HashMap::new(),
        };
        crate::projection::filter_channel_rows(&mut rows, query, &user_data);

        let total = i32::try_from(rows.len()).unwrap_or(i32::MAX);
        let start_index = query.start_index.unwrap_or(0);
        let skip = usize::try_from(start_index).unwrap_or(0);
        let take = query
            .limit
            .and_then(|l| usize::try_from(l).ok())
            .unwrap_or(usize::MAX);
        let page: Vec<ChannelRow> = rows.into_iter().skip(skip).take(take).collect();

        // The controller strips the four list fields BEFORE projecting the
        // page (`RemoveFields(dtoOptions)`), so the channel DTOs themselves
        // lack CanDelete/CanDownload/DisplayPreferencesId/Etag on the list.
        let mut list_options = options.clone();
        crate::projection::remove_fields(&mut list_options);
        let view_id = self.live_tv_view_id().await;
        let entities: Vec<_> = page
            .iter()
            .map(|r| channel_entity(r, parse_dt, view_id))
            .collect();
        // `AddChannelInfo` is NOT applied here: upstream runs it from inside
        // `DtoService.GetBaseItemDtos` (v10.11.8 DtoService.cs:168-192, which
        // buckets `item is LiveTvChannel` and calls
        // `LivetvManager.AddChannelInfo` at the end), so the projection below
        // already carries `Number`/`ChannelNumber`/`ChannelType` and the
        // current programme — and so does an ordinary `GET /Items/{id}` of the
        // same channel, which is the whole point of putting it there.
        let dtos = self
            .dto_service()?
            .get_base_item_dtos(&entities, &list_options, query.user.as_deref(), None, true)
            .await?;
        Ok(QueryResult::new(Some(start_index), Some(total), dtos))
    }

    async fn get_channel(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
        options: &DtoOptions,
    ) -> Result<Option<BaseItemDto>, ServiceError> {
        let row: Option<ChannelRow> = crate::guide_repository::channel_row(&self.db, id).await?;
        let Some(row) = row else { return Ok(None) };
        // The single-channel path keeps every requested field (upstream's
        // `GetChannel` never calls `RemoveFields`); only the CurrentProgram
        // projection inside `add_channel_info` strips them. `AddChannelInfo`
        // itself runs inside the DTO service (DtoService.cs:201-204).
        let entity = channel_entity(&row, parse_dt, self.live_tv_view_id().await);
        Ok(Some(
            self.dto_service()?
                .get_base_item_dto(&entity, options, user, None)
                .await?,
        ))
    }

    async fn get_programs(
        &self,
        query: &InternalItemsQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        // Every filter is pushed into SQL (a guide week is tens of megabytes;
        // `Limit` must reach the query). The rows then project through the DTO
        // service exactly like `LiveTvManager.GetPrograms`: `RemoveFields` on
        // the list path, then the programme/recording post-passes.
        //
        // `SeriesTimerId` scopes the guide to one series timer's airings: the
        // timer whose internal id matches, ignoring case (stored ids are the
        // lower-case `N` form), sets `ExternalSeriesId` to its `SeriesId`. An
        // unknown timer, or one with no series id, answers nothing: "Better to
        // return nothing than every program in the database".
        let scoped;
        let query = match query
            .series_timer_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            Some(id) => {
                let series_id = self
                    .stored_series_timer(&id.to_ascii_lowercase())
                    .await?
                    .and_then(|timer| timer.series_id)
                    .filter(|series_id| !series_id.trim().is_empty());
                let Some(series_id) = series_id else {
                    return Ok(QueryResult::default());
                };
                scoped = InternalItemsQuery {
                    external_series_id: Some(series_id),
                    ..query.clone()
                };
                &scoped
            }
            None => query,
        };

        // One clock for both the row query and the count query: an
        // `isAiring`/`hasAired` request must not see a programme flip state
        // between them and report a total the page cannot contain.
        let now = Utc::now();
        let start_index = query.start_index.unwrap_or(0);
        let restrictions = self.user_restrictions(query).await?;
        let restrictions = restrictions.as_ref();
        let rows: Vec<GuideProgramRow> = program_rows_query(query, now, restrictions)
            .build_query_as()
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        let mut list_options = options.clone();
        remove_fields(&mut list_options);
        let items = self
            .program_dtos(&rows, &list_options, query.user.as_deref())
            .await?;

        // `BaseItemRepository.GetItems`' rule: the count is only bought when
        // paging may have truncated the result. Otherwise the total is the
        // page's length, also with the count off (`QueryItems` reads
        // `GetItemList`, and `QueryResult` totals its items).
        let total = if query.enable_total_record_count && (query.limit.is_some() || start_index > 0)
        {
            let mut cb = QueryBuilder::new(PROGRAM_COUNT);
            push_program_filters(&mut cb, query, now, restrictions);
            let count: i64 = cb
                .build_query_scalar()
                .fetch_one(self.db.pool())
                .await
                .map_err(db_err)?;
            i32::try_from(count).unwrap_or(i32::MAX)
        } else {
            i32::try_from(items.len()).unwrap_or(i32::MAX)
        };
        Ok(QueryResult::new(Some(start_index), Some(total), items))
    }

    async fn get_recommended_programs(
        &self,
        query: &InternalItemsQuery,
        options: &DtoOptions,
    ) -> Result<QueryResult<BaseItemDto>, ServiceError> {
        // Port of `LiveTvManager.GetRecommendedProgramsAsync` +
        // `GetRecommendedProgramsInternal` (v10.11.8 LiveTvManager.cs:266-334).
        //
        // When `isAiring` is anything but `true` this endpoint *is*
        // `GetPrograms` — same query, same paging.
        if query.is_airing != Some(true) {
            return self.get_programs(query, options).await;
        }

        // The airing branch is a different query, not a filtered one:
        //  - the sort is forced to StartDate ascending — the caller's `orderBy`
        //    is discarded, because the score is applied on top of it;
        //  - `StartIndex` is dropped (upstream builds `internalQuery` without
        //    it), so this endpoint does not page;
        //  - the limit is over-fetched to `max(limit * 4, 200)` so the ranking
        //    has a pool to rank *within*, and the caller's limit is applied
        //    after scoring;
        //  - `TotalRecordCount` is the size of that fetched pool, not the true
        //    guide total. That reads like a bug and is not one: it is what the
        //    "On Now" row is built against, and reporting the real total would
        //    make a client page into rows this endpoint never ranks.
        let mut internal = query.clone();
        internal.order_by = vec![(ItemSortBy::StartDate, SortOrder::Ascending)];
        internal.start_index = None;
        internal.limit = query.limit.map(|l| l.saturating_mul(4).max(200));

        let now = Utc::now();
        let rows = self.query_program_rows(&internal, now).await?;
        let total = i32::try_from(rows.len()).unwrap_or(i32::MAX);

        let scores = match query
            .user
            .as_ref()
            .and_then(|u| Uuid::parse_str(&u.id).ok())
        {
            Some(uid) => {
                crate::guide_repository::channel_recommendation_data(&self.db, uid).await?
            }
            None => HashMap::new(),
        };

        // `OrderBy(i => i.StartDate.Date).ThenByDescending(score)`: the primary
        // key is the start *date*, not the instant, so everything airing on the
        // same day competes on score. LINQ's OrderBy is stable, so airings that
        // tie on both keep the StartDate order the query returned them in.
        let mut ranked: Vec<_> = rows
            .into_iter()
            .map(|row| {
                let score = recommendation_score(&row, scores.get(&row.channel_id));
                (row, score)
            })
            .collect();
        ranked.sort_by(|(a, sa), (b, sb)| {
            start_day(&a.start_date)
                .cmp(start_day(&b.start_date))
                .then(sb.cmp(sa))
        });
        if let Some(limit) = query.limit {
            ranked.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        let rows: Vec<_> = ranked.into_iter().map(|(row, _)| row).collect();

        let mut list_options = options.clone();
        remove_fields(&mut list_options);
        let items = self
            .program_dtos(&rows, &list_options, query.user.as_deref())
            .await?;
        Ok(QueryResult::new(query.start_index, Some(total), items))
    }

    async fn get_program(
        &self,
        id: Uuid,
        user: Option<&UserEntity>,
        options: &DtoOptions,
    ) -> Result<Option<BaseItemDto>, ServiceError> {
        // Port of `LiveTvManager.GetProgram(id, ct, user)`: the single
        // programme keeps every requested field (no `RemoveFields` anywhere on
        // this path) and still gets the programme/recording post-passes.
        let rows = self
            .query_program_rows(
                &InternalItemsQuery {
                    item_ids: vec![id],
                    ..InternalItemsQuery::default()
                },
                Utc::now(),
            )
            .await?;
        Ok(self.program_dtos(&rows, options, user).await?.pop())
    }

    async fn reset_tuner(&self, id: &str) -> Result<(), ServiceError> {
        // Port of `LiveTvManager.ResetTuner`: the id is `{service key}_{tuner
        // id}`, and a first segment naming no registered `ILiveTvService` is
        // `ArgumentException("Service not found.")` — HTTP 400.
        let service = id.split_once(STREAM_ID_DELIMITER).map_or(id, |(s, _)| s);
        if !eq_ordinal_ignore_case(service, live_tv_service_key()) {
            return Err(ServiceError::invalid_input("Service not found."));
        }
        // The prefix names the one built-in service, whose
        // `DefaultLiveTvService.ResetTuner` is `Task.CompletedTask` — M3U
        // tuners are stateless HTTP streams, so there is nothing to reset.
        //
        // Deliberate divergence: with a matching prefix and no `_`, the C#
        // indexes `parts[1]` of a one-element split and throws
        // `IndexOutOfRangeException` (HTTP 500). Ferrofin no-ops; an unhandled
        // crash is not a contract.
        Ok(())
    }

    async fn refresh_guide(&self) -> Result<(), ServiceError> {
        // Nobody watches or stops this one: a caller outside the task's run.
        self.refresh_guide_until(&TaskProgress::default())
            .await
            .map(|_| ())
    }

    #[allow(clippy::too_many_lines)] // one pass: the fetches, then the writes under the guide lock
    async fn refresh_guide_until(&self, run: &TaskProgress) -> Result<bool, ServiceError> {
        let stop = run.cancel_token();
        // `GuideManager.RefreshGuide` starts here.
        self.create_recording_folders().await;
        // `cancellationToken.ThrowIfCancellationRequested()` before each
        // service (:120), of which a stock server has one. `Ok(false)` is that
        // throw, here and at every check below.
        if stop.is_cancelled() {
            return Ok(false);
        }
        // `RefreshChannelsInternal` opens with `progress.Report(10)` (:181),
        // before it reads the service's channels. With one service,
        // `RefreshGuide` passes its reports on unscaled (:109-126).
        run.report(10.0);
        let generation = self.refresh_generation.fetch_add(1, Ordering::SeqCst) + 1;
        // FETCH FIRST, OUTSIDE THE LOCK. `guide_lock` exists to keep two passes
        // from interleaving their WRITES (see the field doc); holding it across
        // the tuner/guide fetches would put unbounded third-party network I/O
        // inside it, so one wedged M3U source would stall every later refresh.
        // The one read inside it is local: each fetched document's airings,
        // which bind to the channels the write half stores.
        //
        // `GuideManager.RefreshChannels` collects the ids this pass (re)wrote
        // and then drops everything else through `CleanDatabase` — but only
        // when nothing threw: its catch sets `cleanDatabase = false`, so a
        // tuner or guide that could not be read never empties the cache.
        let mut clean_database = true;
        let mut tuner_lineups: Vec<(String, Vec<crate::tuner_host::TunerChannel>)> = Vec::new();
        // The channel ids the tuners read so far listed, per host type.
        let mut listed: HashMap<&str, HashSet<String>> = HashMap::new();
        for tuner in self.get_tuner_hosts().await? {
            let Some(id) = tuner.id.clone() else {
                clean_database = false;
                continue;
            };
            // `GuideManager.RefreshChannelsInternal` asks the tuner-host
            // manager for the channels, which fans out over the registered
            // hosts (`TunerHostManager`/`BaseTunerHost.GetChannels`). Dispatch
            // on the row's own `Type`: feeding an HDHomeRun's URL to the M3U
            // parser produced an empty lineup and no error at all.
            let type_id = tuner.type_.as_deref().unwrap_or_default();
            let Some(host) = crate::tuner_host::find_host(&self.hosts, type_id) else {
                clean_database = false;
                tracing::warn!(
                    tuner = %id,
                    type_id,
                    "live tv: no tuner host is registered for this type; its channels are skipped"
                );
                continue;
            };
            // Names the tuner on the host's own logs (an M3U playlist's
            // skipped entries).
            let lineup = tracing::Instrument::instrument(
                host.get_channels(&tuner),
                tracing::info_span!("tuner_lineup", tuner = %id),
            );
            // The fetch takes the token upstream (`GetChannels(enableCache,
            // cancellationToken)`): a stop ends the one in flight, and a
            // stopped refresh starts none.
            let Some(lineup) = stop.unless_cancelled(lineup).await else {
                return Ok(false);
            };
            match lineup {
                Ok(channels) => {
                    let listed = listed.entry(host.type_id()).or_default();
                    tuner_lineups.push((id, new_channels(listed, channels)));
                }
                Err(e) => {
                    // `BaseTunerHost.GetChannels` logs and falls back to its
                    // channel cache rather than failing the whole refresh, so
                    // one unreachable tuner must not lose the others' guide.
                    clean_database = false;
                    // No URL field: the error names the host it asked, and
                    // an HDHomeRun `Url` with no scheme reads as a path here.
                    tracing::warn!(
                        tuner = %id,
                        error = %e,
                        "live tv: tuner lineup fetch failed"
                    );
                }
            }
        }
        // `GuideManager.RefreshChannelsInternal` asks each listings provider for
        // exactly `[now - 1h, now - 1h + GuideDays)` and keeps nothing else
        // (v10.11.8 GuideManager.cs:215-231). Ingesting the whole document
        // instead is not a harmless superset: it inflates every guide query's
        // `TotalRecordCount`, and it hands clients airings from months the
        // guide window never claimed to cover.
        let days = self.guide_days().await;
        let start = Utc::now() - chrono::Duration::hours(GUIDE_WINDOW_LEAD_IN_HOURS);
        let window = (start, start + chrono::Duration::days(days));
        tracing::info!(days, "live tv: refreshing guide");
        // Each readable provider's document and its channel list. The airings
        // are read in the write half, once the lineup they bind to is stored
        // (`insert_programs`).
        let mut guides: Vec<(ListingsProviderInfo, GuideSource)> = Vec::new();
        // The channels of a tuner that could not be read stay stored but are
        // not in `tuner_lineups`, and one of them may share a station whose
        // other channels are filled. So while one is missing, Schedules Direct
        // is asked for every station it binds.
        let every_tuner_read = clean_database;
        for provider in self.get_listing_providers().await? {
            let earlier = if every_tuner_read { &guides[..] } else { &[] };
            // As for a tuner: the listings fetches take the token upstream
            // (`AddProviderMetadata`, `GetProgramsAsync`).
            let fetch =
                self.fetch_guide_source(&provider, &tuner_lineups, window, generation, earlier);
            let Some(fetched) = stop.unless_cancelled(fetch).await else {
                return Ok(false);
            };
            let (source, complete) = fetched?;
            clean_database &= complete;
            if let Some(source) = source {
                guides.push((provider, source));
            }
        }

        // `DefaultLiveTvService.GetChannelsAsync` hands the lineup to
        // `AddProviderMetadata` before `GuideManager` stores it, so the stored
        // `ImageUrl` is the guide's logo for a matched channel.
        add_provider_metadata(&mut tuner_lineups, &guides);

        // Now the write half, one pass at a time. Channels go in before
        // programmes because `insert_programs` joins against the stored lineup.
        if self.superseded(generation) {
            // A newer refresh started while this one fetched; it writes the
            // guide from the configuration as it is now. (Should that pass
            // fail or be stopped before its write, the guide waits for the
            // next refresh, as a cancelled task upstream leaves it.)
            tracing::debug!("live tv: guide refresh superseded by a newer one; not writing");
            return Ok(true);
        }
        let guard = self.guide_lock.lock().await;
        let mut left_out = LeftOut::default();
        let mut kept_channels: HashSet<String> = HashSet::new();
        for (id, channels) in &tuner_lineups {
            // Before each channel item upstream (:196); a tuner's channels
            // are one write here.
            if stop.is_cancelled() {
                return Ok(false);
            }
            kept_channels.extend(self.replace_channels(id, channels, &mut left_out).await?);
        }
        // The airings this pass wrote, with the artwork their listing gave
        // them: upstream's `newProgramIdList`, plus what `UpdateImages` needs.
        // A provider that could not be read writes none, so its cached
        // airings keep the images they have.
        let mut kept_programs: HashMap<Uuid, ProgramImages> = HashMap::new();
        // `ListingsManager.GetProgramsAsync` takes a channel's airings from the
        // first provider, in the order they were added, with any for it: a
        // channel an earlier provider filled is neither written nor cleaned by
        // a later one.
        let mut filled: HashSet<String> = HashSet::new();
        // By value: each document goes as soon as its airings are written,
        // rather than living through the item mirror below.
        for (provider, source) in guides {
            // Before each channel's programmes upstream (:234); a provider's
            // airings are one write here.
            if stop.is_cancelled() {
                return Ok(false);
            }
            let written = match source {
                GuideSource::XmlTv {
                    document, channels, ..
                } => {
                    self.insert_programs(document, &channels, &provider, window, &mut filled)
                        .await?
                }
                GuideSource::SchedulesDirect { channels, programs } => {
                    self.insert_schedules_direct_programs(
                        &channels,
                        &programs,
                        &provider,
                        &mut filled,
                    )
                    .await?
                }
            };
            // Extending an empty map reserves a second table the size of
            // `written` while `written` still holds the first.
            if kept_programs.is_empty() {
                kept_programs = written;
            } else {
                kept_programs.extend(written);
            }
        }
        // `CleanDatabase` checks before each stored item (:356). It also
        // reports after each one (:384), on the task's own progress; the
        // clean-ups here and in the two item mirrors below delete as sets and
        // report nothing (gl-2027).
        if stop.is_cancelled() {
            return Ok(false);
        }
        if clean_database {
            self.clean_guide(&kept_channels, &kept_programs).await?;
        }
        // The lineup is settled; mirror it into `BaseItems` before the
        // programmes, exactly as `RefreshChannelsInternal` stores each channel
        // item (and cleans the departed ones) before it fetches programmes —
        // a programme item is parented to its channel's item.
        let without_item = self.sync_channel_items(&mut left_out).await?;
        // `progress.Report(15)` (:221): every channel item is stored. They
        // are one write here, so none of upstream's values between 10 and 15,
        // one after each channel item (:218), is reported (gl-2027).
        run.report(15.0);
        // Every provider has spoken, so the programme table now holds exactly
        // upstream's `newProgramIdList` across all services — the set its
        // `CleanDatabase(newProgramIdList, [LiveTvProgram])` is taken over.
        let refreshed = self
            .sync_program_items(kept_programs, &without_item, &mut left_out, run)
            .await?;
        left_out.warn();
        let Some(refreshed) = refreshed else {
            return Ok(false);
        };
        // `RefreshChannelsInternal` ends on `progress.Report(100)` (:340) and
        // `RefreshGuide` reports its one service done (:151), a lineup with no
        // channel included.
        run.report(100.0);
        // `RefreshGuide`'s tail: `RefreshSeriesTimers` then `RefreshTimers`
        // (v12.2 src/Jellyfin.LiveTv/Guide/GuideManager.cs:163-164).
        self.refresh_series_timers().await?;
        self.refresh_timers().await?;
        // Downloads, so outside the write lock: upstream pre-caches each
        // channel's programmes as it stores them; here they all go once the
        // guide is written.
        drop(guard);
        Ok(self.pre_cache_images(&refreshed, stop).await)
    }

    async fn get_guide_info(&self) -> Result<GuideInfo, ServiceError> {
        // Port of `GuideManager.GetGuideInfo` (v10.11.8 GuideManager.cs:82-92):
        // `now .. now + GetGuideDays()`, the same day count the ingest window
        // above uses, so the advertised window and the data behind it cannot
        // drift apart.
        let start = Utc::now();
        Ok(GuideInfo {
            start_date: start,
            end_date: start + chrono::Duration::days(self.guide_days().await),
        })
    }

    async fn add_info_to_program_dto(
        &self,
        dtos: &mut [BaseItemDto],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<(), ServiceError> {
        // `user` is upstream's unused trailing parameter — `AddInfoToProgramDto`
        // threads it no further than its own signature.
        let _ = user;
        // Port of `LiveTvManager.AddInfoToProgramDto` (v10.11.8
        // LiveTvManager.cs:535-576). The C# receives typed `LiveTvProgram`s
        // because `DtoService` already holds them; here the guide rows are
        // looked up by the DTOs' own ids, in ONE query for the page — an id that
        // is not a programme has no row and its DTO is left untouched.
        let ids: Vec<Uuid> = dtos.iter().map(|dto| dto.id).collect();
        let rows = crate::guide_repository::program_rows_by_ids(&self.db, &ids).await?;
        if rows.is_empty() {
            return Ok(());
        }
        let has_channel_info = options.fields.contains(&ItemFields::ChannelInfo);
        let has_channel_image = options.fields.contains(&ItemFields::ChannelImage);
        let tags = if has_channel_image {
            self.channel_image_tags(&program_channel_ids(rows.values()))
                .await
        } else {
            HashMap::new()
        };
        for dto in dtos.iter_mut() {
            let Some(row) = rows.get(&dto.id) else {
                continue;
            };
            let tag = Uuid::parse_str(&row.channel_id)
                .ok()
                .and_then(|id| tags.get(&id));
            Self::apply_program_info(dto, row, has_channel_info, has_channel_image, tag);
        }
        // `AddInfoToProgramDto` tail-calls `AddRecordingInfo` over the same
        // page, so a programme reached through `/Items` carries its
        // `TimerId`/`SeriesTimerId` exactly as one reached through
        // `/LiveTv/Programs` does.
        let mut programs: Vec<_> = dtos
            .iter_mut()
            .filter_map(|dto| {
                let row = rows.get(&dto.id)?;
                Some((dto, row))
            })
            .collect();
        self.add_recording_info(&mut programs).await
    }

    async fn add_channel_info(
        &self,
        dtos: &mut [BaseItemDto],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<(), ServiceError> {
        // Port of `LiveTvManager.AddChannelInfo` (v10.11.8 LiveTvManager.cs:954-1010).
        // The C# receives `(dto, LiveTvChannel)` pairs because `DtoService`
        // already has the typed items in hand; here the rows are looked up by
        // the DTOs' own ids, in ONE query for the page — an id that is not a
        // channel simply has no row and its DTO is left untouched, so a mixed
        // `/Items` page costs one query and changes nothing.
        let ids: Vec<Uuid> = dtos.iter().map(|dto| dto.id).collect();
        let rows = crate::guide_repository::channel_rows_by_ids(&self.db, &ids).await?;
        if rows.is_empty() {
            return Ok(());
        }
        for dto in dtos.iter_mut() {
            let Some(row) = rows.get(&dto.id) else {
                continue;
            };
            dto.number.clone_from(&row.number);
            dto.channel_number.clone_from(&row.number);
            dto.channel_type = Some(if row.channel_type == "Radio" {
                ChannelType::Radio
            } else {
                ChannelType::Tv
            });
            // `GuideManager.GetChannel` stores `ProviderIds[ExternalServiceId]
            // = "Emby"`, as the guide refresh now does too; a channel the
            // refresh has not reached yet has no row, so fill it here when the
            // field was requested.
            if let Some(provider_ids) = dto.provider_ids.as_mut() {
                provider_ids.insert(
                    EXTERNAL_SERVICE_TAG.to_owned(),
                    LIVE_TV_SERVICE_NAME.to_owned(),
                );
            }
        }
        if !options.add_current_program {
            return Ok(());
        }

        // One airing query for the page: `MaxStartDate = MinEndDate = now`,
        // `Limit = channel count`, start-date ascending.
        let now = Utc::now();
        let channel_ids: Vec<Uuid> = rows.keys().copied().collect();
        let query = InternalItemsQuery {
            channel_ids: channel_ids.clone(),
            max_start_date: Some(now),
            min_end_date: Some(now),
            limit: i32::try_from(channel_ids.len()).ok(),
            order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
            user: user.cloned().map(Arc::new),
            ..InternalItemsQuery::default()
        };
        let program_rows = self.query_program_rows(&query, now).await?;
        // Both list and single paths strip the four fields for the programme
        // DTOs (`AddChannelInfo` calls `RemoveFields` before projecting them).
        let mut program_options = options.clone();
        remove_fields(&mut program_options);
        let program_dtos = self
            .program_dtos(&program_rows, &program_options, user)
            .await?;
        let mut by_channel: HashMap<Uuid, BaseItemDto> = HashMap::new();
        for program in program_dtos {
            if let Some(channel_id) = program.channel_id {
                // First per channel wins (rows are start-date ascending, and
                // C# takes `FirstOrDefault`).
                by_channel.entry(channel_id).or_insert(program);
            }
        }
        for dto in dtos.iter_mut() {
            if let Some(program) = by_channel.remove(&dto.id) {
                dto.current_program = Some(Box::new(program));
            }
        }
        Ok(())
    }

    async fn get_channel_media_sources(
        &self,
        id: Uuid,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let Some((channel, tuner_host_id)) =
            crate::guide_repository::channel_stream_source(&self.db, id).await?
        else {
            return Ok(Vec::new());
        };
        // Each host builds its own sources: the M3U host has exactly one, and
        // an HDHomeRun offers a source per transcode profile the device
        // supports (`BaseTunerHost.GetChannelStreamMediaSources`).
        let mut sources = match self.tuner_host(&tuner_host_id).await {
            Ok(tuner) => {
                let mut sources = self
                    .host_for(&tuner)?
                    .channel_media_sources(&tuner, &channel)
                    .await?;
                sources.iter_mut().for_each(crate::stream::normalize);
                sources
            }
            // The tuner was deleted, and its channels stay listed until the
            // guide refresh prunes them (migration 0046).
            Err(ServiceError::NotFound(_)) => Vec::new(),
            Err(err) => return Err(err),
        };
        if sources.is_empty() {
            // `DefaultLiveTvService.GetChannelStreamMediaSources` throws
            // `NotImplementedException` when no tuner offers a source, and
            // `GetMediaSourcesInternal` answers the item's own placeholder
            // (`LiveTvChannel.GetMediaSources`, not normalized) forced to
            // `RequiresOpening`, so the open is what fails: "Tuner not found.".
            sources.push(MediaSourceInfo {
                id: Some(id.simple().to_string()),
                name: crate::guide_repository::channel_row(&self.db, id)
                    .await?
                    .map(|row| row.name),
                // `RunTimeTicks is null`: a channel item has none.
                is_infinite_stream: true,
                requires_opening: true,
                ..MediaSourceInfo::default()
            });
        }
        for source in &mut sources {
            Self::stamp_source(source);
            // `LiveTvMediaSourceProvider.GetMediaSourcesInternal`: the open
            // token is `{item type}_{item id "N"}_{source id}`. The
            // media-source manager prefixes the provider key before it reaches
            // a client.
            source.open_token = Some(format!(
                "{OPEN_TOKEN_ITEM_TYPE}{STREAM_ID_DELIMITER}{}{STREAM_ID_DELIMITER}{}",
                id.simple(),
                source.id.clone().unwrap_or_default()
            ));
        }
        Ok(sources)
    }

    async fn open_channel_stream(
        &self,
        channel_id: Uuid,
        media_source_id: Option<&str>,
    ) -> Result<MediaSourceInfo, ServiceError> {
        // C# `GetChannelStream`: a media-source id equal to the channel id is
        // no id at all.
        let channel_key = channel_id.simple().to_string();
        let stream_id: Option<String> = media_source_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&channel_key))
            .map(ToOwned::to_owned);

        // The whole join-or-open runs under one lock: two viewers tuning the
        // same channel at once must share one tuner connection, not race past
        // the join and open two. The lock is held across the DB reads, the
        // share probe and the tuner open — upstream serializes the identical
        // span (`MediaSourceManager._liveStreamLocker` wraps all of
        // `OpenLiveStreamInternal`), so a slow tuner delays other opens.
        let _open_guard = self.open_lock.lock().await;

        // Forget streams whose tuner hung up: their buffer is gone and nobody
        // can join them, so keeping them only grows the map.
        self.live_streams_lock()
            .retain(|_, entry| entry.is_sharing());

        // Upstream resolves the channel item before anything else
        // (`LiveTvMediaSourceProvider.GetChannelStream`), so an unknown id is a
        // 404 whether or not some other stream happens to be open.
        let Some((channel, tuner_host_id)) =
            crate::guide_repository::channel_stream_source(&self.db, channel_id).await?
        else {
            return Err(ServiceError::not_found(format!(
                "live tv channel {channel_id}"
            )));
        };

        // Join a stream already open on the same source (C#
        // `GetChannelStreamWithDirectStreamProvider`'s `ConsumerCount++`).
        if let Some(stream_id) = stream_id.as_deref()
            && let Some(shared) = self.join_open_stream(stream_id)
        {
            return Ok(shared);
        }

        let tuner = self.tuner_host(&tuner_host_id).await?;
        self.enforce_tuner_count(&tuner_host_id, tuner.tuner_count)?;

        // The host decides both the source and HOW it is opened: a plain HTTP
        // tuner URL, or — on a legacy HDHomeRun — the device's UDP control
        // protocol (`BaseTunerHost.GetChannelStream`).
        let host = self.host_for(&tuner)?;
        let chosen = host
            .channel_stream(&tuner, &channel, stream_id.as_deref())
            .await?;
        let mut source = chosen.source;
        let path = source.path.clone().unwrap_or_default();
        crate::stream::normalize(&mut source);

        let (unique_id, opened_at, alive, kind) = self
            .start_live_stream(&chosen.kind, &tuner, &path, &mut source)
            .await?;

        source.requires_closing = true;
        let live_stream_id = format!(
            "{}{STREAM_ID_DELIMITER}{}",
            live_tv_service_key(),
            source.id.clone().unwrap_or_default()
        );
        source.live_stream_id = Some(live_stream_id.clone());

        let handle = LiveStreamHandle {
            unique_id,
            original_stream_id: stream_id,
            tuner_host_id: Some(tuner_host_id),
            opened_at,
            consumer_count: 1,
            enable_stream_sharing: alive,
            media_source: source.clone(),
            kind,
        };
        // Two channels can share a stream URL, and a token without a
        // media-source id cannot join — either way the key may already be
        // taken. Dropping the old handle would DETACH its copy task (a
        // dropped `JoinHandle` does not abort), leaving a tuner connection
        // and a growing buffer that nothing can ever stop.
        let displaced = self.live_streams_lock().insert(live_stream_id, handle);
        if let Some(old) = displaced {
            tracing::warn!(
                unique_id = old.unique_id,
                "live tv: a new open displaced an existing live stream; closing the old one"
            );
            old.close().await;
        }
        Ok(source)
    }

    async fn get_live_stream_file(
        &self,
        unique_id: &str,
    ) -> Result<Option<LiveStreamFile>, ServiceError> {
        let open = self.live_streams_lock();
        Ok(open
            .values()
            .find(|entry| entry.unique_id.eq_ignore_ascii_case(unique_id) && entry.is_sharing())
            .and_then(|entry| {
                entry.temp_path().map(|path| LiveStreamFile {
                    path: path.to_path_buf(),
                    opened_at: entry.opened_at,
                })
            }))
    }

    async fn close_channel_stream(&self, live_stream_id: &str) -> Result<bool, ServiceError> {
        // C# `MediaSourceManager.CloseLiveStream`: one consumer leaves, and the
        // tuner connection only drops when the last one has.
        let closing = {
            let mut open = self.live_streams_lock();
            match open.get_mut(live_stream_id) {
                Some(entry) => {
                    entry.consumer_count -= 1;
                    tracing::info!(
                        live_stream_id,
                        consumers = entry.consumer_count,
                        "live tv: released a live stream consumer"
                    );
                    if entry.consumer_count <= 0 {
                        open.remove(live_stream_id)
                    } else {
                        None
                    }
                }
                // Nothing open under that id: as far as the caller is
                // concerned it is closed.
                None => return Ok(true),
            }
        };
        match closing {
            Some(handle) => {
                handle.close().await;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn get_timers(&self) -> Result<Vec<TimerInfoDto>, ServiceError> {
        // Port of `DefaultLiveTvService.GetTimersAsync` (v12.4
        // DefaultLiveTvService.cs:392-403): a COMPLETED timer is not a scheduled
        // recording any more and is excluded from every list read. The row stays
        // (the recording it made points at it, and upstream's timers.json keeps
        // it too); only this view drops it, in the query, so completed rows are
        // never parsed.
        self.json_list(
            "FerrofinLiveTvTimers",
            r#"SELECT "Id", "Data" FROM "FerrofinLiveTvTimers"
               WHERE "Status" <> 'Completed' ORDER BY "StartDate", rowid"#,
        )
        .await
    }

    async fn get_timer(&self, id: &str) -> Result<Option<TimerInfoDto>, ServiceError> {
        self.json_get("FerrofinLiveTvTimers", SELECT_TIMER_SQL, id)
            .await
    }

    async fn get_timers_matching(
        &self,
        query: &ferrofin_model::live_tv::TimerQuery,
    ) -> Result<Vec<TimerInfoDto>, ServiceError> {
        // `LiveTvManager.GetTimers`: the service's timers, filtered, each built
        // by `GetTimerInfoDto` as it is read.
        let mut timers = ferrofin_traits::stubs::filter_timers(self.get_timers().await?, query);
        for timer in &mut timers {
            self.build_timer_dto(timer).await?;
        }
        Ok(timers)
    }

    async fn create_timer(&self, mut timer: TimerInfoDto) -> Result<String, ServiceError> {
        // `LiveTvDtoService.GetTimerInfo` turns the posted ids into the
        // programme's listing id before `CreateTimer` looks for its timer. Here
        // the posted ids find the guide row, and the timer takes its ids from
        // it: `ProgramId` in the `N` spelling the guide links by
        // (`timer_program_ids`) and the row's listing id, so the check below
        // finds a timer stored under either.
        let program = self.program_row_for_timer(&timer.base).await?;
        if let Some(program) = &program {
            // `CopyProgramInfoToTimerInfo`: the guide is the authority on what
            // this timer is actually recording.
            copy_program_into_timer(program, &mut timer);
        }
        // Port of `DefaultLiveTvService.CreateTimer`: one timer per programme —
        // a cancelled or completed one is revived, a live one is a conflict.
        if let Some(existing) = self.timer_for_program(&timer).await? {
            let existing_id = existing.base.id.clone().unwrap_or_default();
            if matches!(
                existing.status,
                RecordingStatus::Cancelled | RecordingStatus::Completed
            ) {
                let mut revived = existing;
                revived.status = RecordingStatus::New;
                // `existingTimer.IsManual = true` (DefaultLiveTvService.cs:226).
                self.persist_manual_timer(&revived).await?;
                self.arm_timer(&revived);
                // No `TimerCreated`: upstream raises it for a new timer only.
                return Ok(existing_id);
            }
            return Err(ServiceError::InvalidInput(
                "A scheduled recording already exists for this program.".to_owned(),
            ));
        }

        // The id is always the server's to mint: C# overwrites whatever the
        // client posted with a fresh GUID (`info.Id = Guid.NewGuid().ToString("N")`,
        // DefaultLiveTvService.cs:235) and publishes its MD5 as the DTO id
        // (`Id = GetInternalTimerId(info.Id)`, LiveTvDtoService.cs:56), keeping
        // the GUID itself on the wire as `ExternalId` (:62).
        let external_id = Uuid::new_v4().simple().to_string();
        timer.base.id = Some(ferrofin_traits::stubs::internal_timer_id(&external_id));
        timer.base.external_id = Some(external_id);
        timer.base.type_ = Some("Timer".to_owned());
        timer.base.service_name = Some(ferrofin_traits::stubs::LIVE_TV_SERVICE_NAME.to_owned());
        timer.base.server_id = Some(self.server_id.clone());
        // `ExternalChannelId = info.ChannelId` (LiveTvDtoService.cs:69).
        timer.base.external_channel_id = self.channel_external_id(timer.base.channel_id).await?;
        // "Set priority from default values" (`LiveTvManager.CreateTimer`): the
        // posted one is dropped, as in `create_series_timer`.
        timer.base.priority = self.get_new_timer_defaults(None).await?.base.priority;
        // `info.IsManual = true` (DefaultLiveTvService.cs:255).
        let id = self.persist_manual_timer(&timer).await?;
        self.arm_timer(&timer);
        self.raise_timer_event(
            SessionMessageType::TimerCreated,
            &id,
            timer.base.program_id.as_deref(),
        );
        Ok(id)
    }

    async fn update_timer(&self, id: &str, timer: TimerInfoDto) -> Result<(), ServiceError> {
        // Port of `DefaultLiveTvService.UpdateTimerAsync` (v10.11.8
        // DefaultLiveTvService.cs:342-363): an unknown id is a
        // `ResourceNotFoundException`, a timer whose capture is already running
        // is left alone, and the ONLY fields a client may change are the four
        // padding ones. Everything else on the posted DTO — Name, Priority,
        // Status, the dates, the channel — is discarded, because the guide and
        // the server own those.
        let Some(mut existing) = self.get_timer(id).await? else {
            return Err(ServiceError::NotFound(format!(
                "Timer with Id {id} not found"
            )));
        };
        if self.active_recordings_lock().contains_key(id) {
            return Ok(());
        }
        existing.base.pre_padding_seconds = timer.base.pre_padding_seconds;
        existing.base.post_padding_seconds = timer.base.post_padding_seconds;
        existing.base.is_post_padding_required = timer.base.is_post_padding_required;
        existing.base.is_pre_padding_required = timer.base.is_pre_padding_required;
        self.persist_timer(&existing).await?;
        // C# `TimerManager.Update` re-arms the system timer behind it.
        self.arm_timer(&existing);
        Ok(())
    }

    async fn cancel_timer(&self, id: &str) -> Result<(), ServiceError> {
        // `CancelTimerAsync` -> `CancelTimerInternal(timerId, false, true)`
        // (v10.11.8 DefaultLiveTvService.cs:199-203): a hand cancel is manual.
        self.cancel_timer_internal(id, false, true).await
    }

    async fn get_new_timer_defaults(
        &self,
        program_id: Option<Uuid>,
    ) -> Result<SeriesTimerInfoDto, ServiceError> {
        let options = self.live_tv_options().await;
        let mut defaults = ferrofin_traits::stubs::new_timer_defaults(
            options.pre_padding_seconds,
            options.post_padding_seconds,
        );
        // `LiveTvDtoService.GetSeriesTimerInfoDto` sets `ServerId =
        // _appHost.SystemId` on every timer DTO it builds; a strict client that
        // expects a non-null there crashes without it.
        defaults.base.server_id = Some(self.server_id.clone());
        let Some(program_id) = program_id else {
            return Ok(defaults);
        };
        let Some(program) = self.program_row(program_id).await? else {
            return Ok(defaults);
        };
        // `GetNewTimerDefaults(programId)` takes `Name`, `Overview` and
        // `EndDate` from the stored programme item (`GetItemById`), a metadata
        // editor's change included; an airing with no stored item keeps its
        // guide row's.
        let stored = match self.item_store.get() {
            Some(store) => Self::program_items_by_id(store, &[program_id])
                .await?
                .remove(&program_id),
            None => None,
        };
        let (name, overview, end) = match stored {
            Some(item) => (item.name, item.overview, item.end_date),
            None => (
                Some(program.title.clone()),
                program.overview.clone(),
                program.end_date.as_deref().and_then(parse_dt),
            ),
        };

        // `LiveTvManager.GetNewTimerDefaults(programId)`: the programme's own
        // identity replaces the standing defaults.
        defaults.record_new_only = !program.is_repeat;
        defaults.skip_episodes_in_library = defaults.record_new_only;
        defaults.base.name.clone_from(&name);
        defaults.base.overview = overview;
        defaults.base.channel_id = Uuid::parse_str(&program.channel_id).unwrap_or_default();
        defaults.base.channel_name = Some(program.channel_name.clone());
        if let Some(start) = parse_dt(&program.start_date) {
            defaults.base.start_date = start;
        }
        // `if (program.EndDate.HasValue) info.EndDate = program.EndDate.Value`.
        if let Some(end) = end {
            defaults.base.end_date = end;
        }
        // The client posts these straight back as the new timer, so the
        // programme is named the way a DTO names it (`programDto.Id`), with the
        // listing provider's own id alongside.
        defaults.base.program_id = Some(program_id.simple().to_string());
        defaults
            .base
            .external_program_id
            .clone_from(&program.external_id);
        // `GetSeriesTimerInfoDto`'s `FillImages(dto, info.Name, info.SeriesId)`.
        // The defaults take the programme's name, but no series id:
        // `GetNewTimerDefaultsInternal` builds its `ProgramInfo` without one.
        self.fill_images(name.as_deref(), None, true, false)
            .await?
            .onto_series_timer(&mut defaults);
        Ok(defaults)
    }

    async fn get_series_timers(
        &self,
        query: &ferrofin_model::live_tv::SeriesTimerQuery,
    ) -> Result<Vec<SeriesTimerInfoDto>, ServiceError> {
        let mut timers = Vec::new();
        for (id, data, series_id) in crate::dvr_repository::series_timer_rows(&self.db).await? {
            if let Some(mut timer) = self.parse_stored_row("FerrofinLiveTvSeriesTimers", &id, &data)
            {
                self.build_series_timer_dto(&mut timer, series_id.as_deref())
                    .await?;
                timers.push(timer);
            }
        }
        sort_series_timers(&mut timers, query);
        Ok(timers)
    }

    async fn get_series_timer(&self, id: &str) -> Result<Option<SeriesTimerInfoDto>, ServiceError> {
        self.json_get(
            "FerrofinLiveTvSeriesTimers",
            r#"SELECT "Data" FROM "FerrofinLiveTvSeriesTimers" WHERE "Id" = ?1"#,
            id,
        )
        .await
    }

    async fn create_series_timer(
        &self,
        mut timer: SeriesTimerInfoDto,
    ) -> Result<String, ServiceError> {
        // Port of `DefaultLiveTvService.CreateSeriesTimer` (v10.11.8
        // DefaultLiveTvService.cs:263-309) + the DTO projection
        // `LiveTvDtoService.GetSeriesTimerInfoDto` (LiveTvDtoService.cs:115-158).
        //
        // The id is NEVER the client's: upstream overwrites whatever was posted
        // with a fresh GUID and publishes its MD5. That matters far more here
        // than on the single-timer path, because the body a client posts is the
        // one `GET /LiveTv/Timers/Defaults` handed it, whose `Id` is the
        // constant `internal_series_timer_id("")` for every programme — honour
        // it and every "record series" overwrites the last one.
        let external_id = Uuid::new_v4().simple().to_string();
        let id = ferrofin_traits::stubs::internal_series_timer_id(&external_id);

        // `var program = GetProgramInfoFromCache(info.ProgramId); … else throw
        // new InvalidOperationException("SeriesId for program not found")`
        // (DefaultLiveTvService.cs:267-275). Upstream's throw surfaces as a
        // `500`; a body naming a programme the guide does not have is a bad
        // request, so Ferrofin answers `400` and stores nothing — the divergence
        // is the status code, not the rejection.
        let Some(program) = self.program_row_for_timer(&timer.base).await? else {
            return Err(ServiceError::InvalidInput(
                "SeriesId for program not found".to_owned(),
            ));
        };

        timer.base.id = Some(id.clone());
        timer.base.external_id = Some(external_id.clone());
        timer.base.type_ = Some("SeriesTimer".to_owned());
        timer.base.service_name = Some(ferrofin_traits::stubs::LIVE_TV_SERVICE_NAME.to_owned());
        timer.base.server_id = Some(self.server_id.clone());
        // Name/Overview are the CLIENT's and are never recomputed from the
        // programme: `LiveTvDtoService.GetSeriesTimerInfo` binds `Name =
        // dto.Name` / `Overview = dto.Overview` (v10.11.8
        // LiveTvDtoService.cs:497-499), `DefaultLiveTvService.CreateSeriesTimer`
        // (:263-309) never touches either, and the read projection
        // `GetSeriesTimerInfoDto` (:121) emits `Name = info.Name`. Overwriting
        // them here made a client-chosen series name impossible to store at
        // all, because `UpdateSeriesTimerAsync`'s whitelist (:314-334) has no
        // Name either — and it was pure divergence, since
        // `get_new_timer_defaults` already seeds both from the programme, which
        // is the body the client posts back.
        if let Ok(channel_id) = Uuid::parse_str(&program.channel_id) {
            timer.base.channel_id = channel_id;
        }
        timer.base.channel_name = Some(program.channel_name.clone());
        if let Ok(program_id) = Uuid::parse_str(&program.id) {
            timer.base.program_id = Some(program_id.simple().to_string());
        }
        timer
            .base
            .external_program_id
            .clone_from(&program.external_id);
        // `ExternalChannelId = info.ChannelId` — the tuner-facing id the internal
        // channel GUID was derived from (LiveTvDtoService.cs:137).
        timer.base.external_channel_id = self.channel_external_id(timer.base.channel_id).await?;
        // `dto.DayPattern = GetDayPattern(info.Days)` — recomputed on every read,
        // never the client's (LiveTvDtoService.cs:152).
        timer.day_pattern = day_pattern(&timer.days);
        // "// Set priority from default values" — `LiveTvManager.CreateSeriesTimer`
        // (v10.11.8 LiveTvManager.cs:1145-1147) throws away whatever Priority the
        // client posted and takes the standing defaults' instead. Priority is
        // only settable through `UpdateSeriesTimerAsync`, whose whitelist has it.
        timer.base.priority = self.get_new_timer_defaults(None).await?.base.priority;

        let stored = StoredSeriesTimer {
            external_id,
            series_id: program.external_series_id.clone(),
            dto: timer,
        };
        self.persist_series_timer(&stored).await?;
        // "If any timers have already been manually created, make sure they
        // don't get cancelled" (DefaultLiveTvService.cs:279-303).
        self.adopt_existing_timers(&stored).await?;
        self.update_timers_for_series_timer(&stored, true, false)
            .await?;
        self.raise_timer_event(
            SessionMessageType::SeriesTimerCreated,
            &id,
            stored.dto.base.program_id.as_deref(),
        );
        Ok(id)
    }

    async fn update_series_timer(
        &self,
        id: &str,
        timer: SeriesTimerInfoDto,
    ) -> Result<(), ServiceError> {
        // Port of `DefaultLiveTvService.UpdateSeriesTimerAsync` (v10.11.8
        // DefaultLiveTvService.cs:312-340). The row is keyed on the BODY's id
        // and ONLY on it: `LiveTvController.UpdateSeriesTimer` (:933-937) hands
        // `LiveTvManager.UpdateSeriesTimer` the body alone and never looks at
        // the route's `timerId`, and `UpdateSeriesTimerAsync` matches on
        // `info.Id` (:314). Keying on the route as a fallback was tried here and
        // reverted: it is strictly more lenient than upstream, so a client
        // posting a stale or foreign body id to a valid route would update on
        // Ferrofin and no-op on Jellyfin — a silent divergence on a write path.
        // An id that matches no row writes NOTHING; it must not mint a ghost.
        let body_id = timer
            .base
            .id
            .as_deref()
            .map(str::trim)
            .filter(|body_id| !body_id.is_empty());
        if body_id.is_some_and(|body_id| !body_id.eq_ignore_ascii_case(id)) {
            tracing::debug!(
                route_id = %id,
                "live tv: series-timer update body names a different id than the route; \
                 upstream keys on the body, so the body wins"
            );
        }
        let stored = match body_id {
            Some(body_id) => self.stored_series_timer(body_id).await?,
            None => None,
        };
        let Some(mut stored) = stored else {
            return Ok(());
        };

        // The whitelist, verbatim (DefaultLiveTvService.cs:318-332). Name,
        // Overview, ProgramId and SeriesId are deliberately NOT in it: the
        // programme owns them.
        stored.dto.base.channel_id = timer.base.channel_id;
        stored.dto.days = timer.days;
        stored.dto.base.end_date = timer.base.end_date;
        stored.dto.base.is_post_padding_required = timer.base.is_post_padding_required;
        stored.dto.base.is_pre_padding_required = timer.base.is_pre_padding_required;
        stored.dto.base.post_padding_seconds = timer.base.post_padding_seconds;
        stored.dto.base.pre_padding_seconds = timer.base.pre_padding_seconds;
        stored.dto.base.priority = timer.base.priority;
        stored.dto.record_any_channel = timer.record_any_channel;
        stored.dto.record_any_time = timer.record_any_time;
        stored.dto.record_new_only = timer.record_new_only;
        stored.dto.skip_episodes_in_library = timer.skip_episodes_in_library;
        stored.dto.keep_up_to = timer.keep_up_to;
        stored.dto.base.keep_until = timer.base.keep_until;
        stored.dto.base.start_date = timer.base.start_date;

        // `ExternalChannelId`, `ChannelName` and `DayPattern` are all re-derived
        // on every read upstream (`GetSeriesTimerInfoDto` +
        // `LiveTvManager.GetSeriesTimers`' channel lookup), so a changed
        // ChannelId or day list has to carry them with it here.
        stored.dto.base.external_channel_id =
            self.channel_external_id(stored.dto.base.channel_id).await?;
        if let Some(channel) =
            crate::guide_repository::channel_row(&self.db, stored.dto.base.channel_id).await?
        {
            stored.dto.base.channel_name = Some(channel.name);
        }
        stored.dto.day_pattern = day_pattern(&stored.dto.days);

        self.persist_series_timer(&stored).await?;
        self.update_timers_for_series_timer(&stored, true, true)
            .await
    }

    async fn cancel_series_timer(&self, id: &str) -> Result<(), ServiceError> {
        // Port of `LiveTvManager.CancelSeriesTimer` (v10.11.8 LiveTvManager.cs:827-841)
        // + `DefaultLiveTvService.CancelSeriesTimerAsync` (:147-166): an unknown
        // id is a `ResourceNotFoundException`, and every timer the series timer
        // scheduled goes through the real per-timer cancel — which disarms it
        // and stops any capture it had already started — not a bare `DELETE`.
        if self.get_series_timer(id).await?.is_none() {
            return Err(ServiceError::NotFound(format!(
                "SeriesTimer with Id {id} not found"
            )));
        }
        // `CancelSeriesTimerAsync` walks `_timerManager.GetAll()` (:149-152),
        // NOT the `Completed`-excluding `GetTimersAsync` — so a child that has
        // already recorded goes too, and the series timer leaves no orphan row
        // behind pointing at an id nothing answers. `timer_ids_for_series` is
        // the `GetAll()` shape on purpose: it reads the table, not the filtered
        // view `get_timers` publishes.
        for child in self.timer_ids_for_series(id).await? {
            self.cancel_timer_internal(&child, true, true).await?;
        }
        self.delete_by_id(
            r#"DELETE FROM "FerrofinLiveTvSeriesTimers" WHERE "Id" = ?1"#,
            id,
        )
        .await?;
        self.raise_timer_event(SessionMessageType::SeriesTimerCancelled, id, None);
        Ok(())
    }

    async fn get_active_recording_path(
        &self,
        timer_id: &str,
    ) -> Result<Option<String>, ServiceError> {
        Ok(self
            .active_recordings_lock()
            .get(timer_id)
            .map(|recording| recording.path.display().to_string()))
    }

    async fn active_recording_paths(&self) -> Result<Vec<String>, ServiceError> {
        // `RecordingsManager.GetActiveRecordingInfo`: a capture told to stop,
        // or whose timer is no longer `InProgress`, is not an active recording.
        let live: Vec<(String, String)> = self
            .active_recordings_lock()
            .values()
            .filter(|recording| !recording.is_cancelled())
            .map(|recording| {
                (
                    recording.timer_id.clone(),
                    recording.path.display().to_string(),
                )
            })
            .collect();
        let mut paths = Vec::with_capacity(live.len());
        for (timer_id, path) in live {
            let timer = self.get_timer(&timer_id).await?;
            if timer.is_some_and(|timer| timer.status == RecordingStatus::InProgress) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    async fn live_tv_media_type(&self, id: Uuid) -> Result<Option<String>, ServiceError> {
        // `LiveTvChannel.MediaType => ChannelType == ChannelType.Radio ?
        // MediaType.Audio : MediaType.Video` — the same mapping
        // `projection::channel_media_type` stores and `apply_program_info`
        // gives a programme.
        Ok(crate::guide_repository::channel_row(&self.db, id)
            .await?
            .map(|row| radio_or_tv_media_type(&row.channel_type).to_owned()))
    }

    async fn get_recording_media_sources(
        &self,
        path: &str,
    ) -> Result<Vec<MediaSourceInfo>, ServiceError> {
        let Some(active) = self.active_recording_at(path).await? else {
            return Ok(Vec::new());
        };
        // Port of `MediaSourceManager.GetRecordingStreamMediaSources`: the
        // growing file is the path, and `EncoderPath` is how a transcode reads
        // it — progressively, back through this server.
        let base_url = self.local_api_url().await?;
        Ok(vec![MediaSourceInfo {
            id: Some(active.timer_id.clone()),
            encoder_path: Some(format!(
                "{base_url}/LiveTv/LiveRecordings/{}/stream",
                active.timer_id
            )),
            encoder_protocol: Some(MediaProtocol::Http),
            path: Some(active.path.display().to_string()),
            protocol: MediaProtocol::File,
            supports_direct_play: false,
            supports_direct_stream: true,
            supports_transcoding: true,
            is_infinite_stream: true,
            requires_opening: false,
            requires_closing: false,
            buffer_ms: Some(0),
            ignore_dts: true,
            ignore_index: true,
            ..MediaSourceInfo::default()
        }])
    }

    async fn add_info_to_recording_dto(
        &self,
        path: &str,
        dto: &mut BaseItemDto,
    ) -> Result<(), ServiceError> {
        let Some(active) = self.active_recording_at(path).await? else {
            return Ok(());
        };
        let info = &active.info;
        dto.series_timer_id = info.series_timer_id.clone().filter(|id| !id.is_empty());
        dto.timer_id = Some(info.id.clone()).filter(|id| !id.is_empty());
        dto.start_date = Some(info.start_date);
        dto.end_date = Some(info.end_date);
        // `info.Status`: `GetActiveRecordingInfo` answers only while the
        // timer is `InProgress`.
        dto.status = Some(crate::dvr_repository::status_name(
            RecordingStatus::InProgress,
        ));
        dto.is_repeat = Some(info.is_repeat);
        dto.episode_title.clone_from(&info.episode_title);
        dto.is_movie = Some(info.is_movie);
        dto.is_series = Some(info.is_program_series);
        dto.is_sports = Some(info.is_sports);
        dto.is_live = Some(info.is_live);
        dto.is_news = Some(info.is_news);
        dto.is_kids = Some(info.is_kids);
        dto.is_premiere = Some(info.is_premiere);
        dto.completion_percentage = completion_percentage(info);
        if !info.channel_id.is_nil()
            && let Some(channel) =
                crate::guide_repository::channel_row(&self.db, info.channel_id).await?
        {
            dto.channel_name = Some(channel.name);
            dto.channel_primary_image_tag = self
                .channel_image_tags(&[info.channel_id])
                .await
                .remove(&info.channel_id);
        }
        Ok(())
    }

    async fn delete_recording_file(&self, path: &str) -> Result<(), ServiceError> {
        let timer = self
            .active_recordings_lock()
            .values()
            .find(|recording| recording.path.to_string_lossy() == path)
            .map(|recording| recording.timer_id.clone());
        let in_a_folder = self
            .get_recording_folders()
            .await?
            .iter()
            .flat_map(|folder| &folder.locations)
            .any(|location| std::path::Path::new(path).starts_with(location));
        if let Some(timer) = &timer {
            self.cancel_recording(timer);
        } else if !in_a_folder {
            // Not a recording: the route deletes its item only, as upstream.
            return Ok(());
        }
        match tokio::fs::remove_file(path).await {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(crate::error::LiveTvError::io(format!("delete {path}"), error).into())
            }
            _ => Ok(()),
        }
    }

    async fn forget_recordings(&self, path: &str) -> Result<(), ServiceError> {
        crate::dvr_repository::delete_recordings_at(&self.db, path).await
    }

    async fn get_recording_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
        let options = self.live_tv_options().await;
        Ok(crate::recording_folders::recording_folders(&options, &self.paths.data_dir).await)
    }

    async fn create_recording_folders(&self) {
        let Some(library) = self.recording_library.get().cloned() else {
            return;
        };
        // On a task of its own: upstream's belongs to no request, and a client
        // that hangs up must not stop a pass between adding a library and
        // saving that it did, which would leave the library unrecorded.
        let manager = self.clone();
        // The caller's own span, or a root of its own for a caller that has
        // none, such as a save's worker.
        let span = match tracing::Span::current() {
            current if current.is_none() => {
                tracing::info_span!(parent: None, "recording_folders", trigger = "api")
            }
            current => current,
        };
        let sync = async move {
            let _one_pass = manager.recording_folders_lock.lock().await;
            // `CreateRecordingFolders`' catch-all: nothing here fails a guide
            // refresh, a recording or a configuration save.
            if let Err(error) = manager.sync_recording_folders(library.as_ref()).await {
                tracing::error!(%error, "live tv: error creating the recording folders");
            }
        };
        let pass = tokio::spawn(tracing::Instrument::instrument(
            ferrofin_db::request_time::inherited(sync),
            span,
        ));
        if let Err(error) = pass.await {
            tracing::error!(%error, "live tv: the recording folders pass failed");
        }
    }

    fn paths_being_recorded(&self) -> Vec<String> {
        self.active_recordings_lock()
            .values()
            .map(|recording| recording.path.display().to_string())
            .collect()
    }

    async fn start_dvr(&self) -> Result<(), ServiceError> {
        // Nothing is capturing yet, so a row still marked `InProgress` is one a
        // crash or restart abandoned. Left alone it would answer
        // `isInProgress=true` for ever and report a percentage that keeps
        // climbing; settle it by whether its file survived.
        for row in crate::dvr_repository::recording_rows(
            &self.db,
            &ferrofin_model::live_tv::RecordingQuery {
                is_in_progress: Some(true),
                ..ferrofin_model::live_tv::RecordingQuery::default()
            },
        )
        .await?
        {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            let path = row.path.as_deref().filter(|p| !p.is_empty());
            let kept = match path {
                Some(path) => {
                    tokio::fs::try_exists(path).await.unwrap_or(false)
                        && !crate::dvr::is_empty_file(std::path::Path::new(path)).await
                }
                None => false,
            };
            if kept {
                crate::dvr_repository::finish_recording(
                    &self.db,
                    id,
                    RecordingStatus::Completed,
                    path,
                )
                .await?;
            } else {
                crate::dvr_repository::delete_recording(&self.db, id).await?;
            }
            tracing::warn!(
                recording_id = row.id,
                kept,
                "live tv: settled a recording the last run left in progress"
            );
        }

        // C# `TimerManager.RestartTimers`: every persisted timer is re-armed,
        // so a restart mid-schedule still records. `GetAll()`, not the
        // Completed-excluding list view.
        for timer in self.all_timers().await? {
            self.arm_timer(&timer);
        }
        Ok(())
    }

    async fn shutdown(&self) {
        // The flag wakes every pending fire, which then ends (`spawn_fire`);
        // upstream's `TimerManager` is not disposed with the host, so its
        // timers are stopped here as `StopTimers` would.
        self.stopped.send_replace(true);
        self.stop_timers();
        // `RecordingsManager.Dispose` cancels every active recording, but does
        // not wait for it: here its settle writes to a database the host closes
        // next, so the wait is what keeps the next lifetime from re-arming its
        // timer. A fire past its arm already may register its capture a few
        // awaits later, so the cancel repeats until no fire holds a claim, which
        // it keeps until its timer has settled. The recorders look at their
        // cancel flag at this same interval.
        let cancelled = self.active_recordings_lock().len();
        loop {
            for recording in self.active_recordings_lock().values() {
                recording.cancel();
            }
            if self
                .firing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(crate::dvr::COPY_POLL_MS)).await;
        }
        // A settle that scheduled a retry armed it after the first stop.
        self.stop_timers();
        // `MediaSourceManager.Dispose`, which releases one consumer of each
        // stream: here every stream still open is closed.
        let open: Vec<LiveStreamHandle> = self
            .live_streams_lock()
            .drain()
            .map(|(_, handle)| handle)
            .collect();
        let closed = open.len();
        for handle in open {
            handle.close().await;
        }
        if cancelled > 0 || closed > 0 {
            tracing::info!(
                recordings = cancelled,
                live_streams = closed,
                "live tv: stopped the recordings and live streams for the server's shutdown"
            );
        }
    }

    async fn get_schedules_direct_countries(&self) -> Result<Vec<u8>, ServiceError> {
        self.schedules_direct.get_available_countries().await
    }
}

/// `LiveTvChannel.MediaType` for a stored channel's `ChannelType` column.
///
/// `ChannelType == ChannelType.Radio ? MediaType.Audio : MediaType.Video`.
fn radio_or_tv_media_type(channel_type: &str) -> &'static str {
    if channel_type == "Radio" {
        "Audio"
    } else {
        "Video"
    }
}

impl FerrofinLiveTvManager {
    /// Runs the guide's program query, returning the typed rows the DTO path
    /// consumes. Shared by `get_programs`, `get_program` and the channel
    /// current-program pass.
    async fn query_program_rows(
        &self,
        query: &InternalItemsQuery,
        now: DateTime<Utc>,
    ) -> Result<Vec<GuideProgramRow>, ServiceError> {
        let restrictions = self.user_restrictions(query).await?;
        program_rows_query(query, now, restrictions.as_ref())
            .build_query_as()
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)
    }

    /// The parental restrictions of `query`'s user, which a guide read applies
    /// over the programme or channel items, as upstream's
    /// `new InternalItemsQuery(user)` in `GetPrograms`,
    /// `GetRecommendedProgramsInternal`, `AddChannelInfo` and
    /// `GetInternalChannels` does; `None` without a user, a user nothing
    /// restricts, or an item layer.
    async fn user_restrictions(
        &self,
        query: &InternalItemsQuery,
    ) -> Result<Option<(&dyn ParentalRestrictions, InternalItemsQuery)>, ServiceError> {
        let Some(store) = self.item_store.get() else {
            return Ok(None);
        };
        Ok(store
            .restrictions
            .resolve(query)
            .await?
            .map(|resolved| (store.restrictions.as_ref(), resolved)))
    }

    /// Projects guide programme rows into `BaseItemDto`s: each airing's stored
    /// programme item runs through the DTO service, then the two upstream
    /// post-passes ([`Self::add_info_to_program_dto`],
    /// [`Self::add_recording_info`]).
    ///
    /// Upstream's guide reads project the stored `LiveTvProgram` items
    /// (`QueryItems`, `GetItemById`), so what the metadata editor wrote onto a
    /// programme shows here as on `/Items/{id}`. An airing with no stored item,
    /// or a manager without an item store, projects its guide row.
    async fn program_dtos(
        &self,
        rows: &[GuideProgramRow],
        options: &DtoOptions,
        user: Option<&UserEntity>,
    ) -> Result<Vec<BaseItemDto>, ServiceError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        let mut stored = match self.item_store.get() {
            Some(store) => Self::program_items_by_id(store, &ids).await?,
            None => HashMap::new(),
        };
        let view_id = self.live_tv_view_id().await;
        let entities: Vec<_> = rows
            .iter()
            .map(|r| {
                // Taken, not cloned: a guide row's id is its primary key, so
                // a page names each airing once.
                Uuid::parse_str(&r.id)
                    .ok()
                    .and_then(|id| stored.remove(&id))
                    .unwrap_or_else(|| program_entity(r, parse_dt, view_id))
            })
            .collect();
        let mut dtos = self
            .dto_service()?
            .get_base_item_dtos(&entities, options, user, None, true)
            .await?;
        // The rows are already in DTO order here, so the same two post-passes
        // the `/Items` seam runs by id run by position.
        let has_channel_info = options.fields.contains(&ItemFields::ChannelInfo);
        let has_channel_image = options.fields.contains(&ItemFields::ChannelImage);
        let tags = if has_channel_image {
            self.channel_image_tags(&program_channel_ids(rows.iter()))
                .await
        } else {
            HashMap::new()
        };
        for (dto, row) in dtos.iter_mut().zip(rows) {
            let tag = Uuid::parse_str(&row.channel_id)
                .ok()
                .and_then(|id| tags.get(&id));
            Self::apply_program_info(dto, row, has_channel_info, has_channel_image, tag);
        }
        let mut programs: Vec<_> = dtos.iter_mut().zip(rows).collect();
        self.add_recording_info(&mut programs).await?;
        Ok(dtos)
    }

    /// Port of `LiveTvManager.AddInfoToProgramDto`'s per-programme body
    /// (v10.11.8 src/Jellyfin.LiveTv/LiveTvManager.cs:535-576): the airing
    /// fields the DTO service does not project (`StartDate`, `EpisodeTitle`,
    /// the true-only flags), and — only when the `ChannelInfo`/`ChannelImage`
    /// field was requested — the owning channel's name/number/media type.
    ///
    /// Split out per-DTO because it has two callers that reach a programme by
    /// different routes: `/LiveTv/Programs`, where the rows arrive in DTO
    /// order, and the `DtoService` seam, where a programme is one item on an
    /// arbitrary `/Items` page and its row is found by id.
    fn apply_program_info(
        dto: &mut BaseItemDto,
        row: &GuideProgramRow,
        has_channel_info: bool,
        has_channel_image: bool,
        channel_image_tag: Option<&String>,
    ) {
        dto.start_date = parse_dt(&row.start_date);
        dto.episode_title.clone_from(&row.episode_title);
        // C# `dto.IsNews |= program.IsNews` on a null `bool?`: a false flag
        // stays null and is never serialized, so only true flags appear.
        let flag = |on: bool| on.then_some(true);
        dto.is_repeat = dto.is_repeat.or_else(|| flag(row.is_repeat));
        dto.is_movie = dto.is_movie.or_else(|| flag(row.is_movie));
        dto.is_series = dto.is_series.or_else(|| flag(row.is_series));
        dto.is_sports = dto.is_sports.or_else(|| flag(row.is_sports));
        dto.is_live = dto.is_live.or_else(|| flag(row.is_live));
        dto.is_news = dto.is_news.or_else(|| flag(row.is_news));
        dto.is_kids = dto.is_kids.or_else(|| flag(row.is_kids));
        dto.is_premiere = dto.is_premiere.or_else(|| flag(row.is_premiere));
        if has_channel_info || has_channel_image {
            dto.channel_name = Some(row.channel_name.clone());
            dto.media_type = if row.channel_media_kind == "Radio" {
                MediaType::Audio
            } else {
                MediaType::Video
            };
            dto.channel_number.clone_from(&row.channel_number);
            // `if (hasChannelImage && liveChannel.HasImage(ImageType.Primary))`.
            if has_channel_image {
                dto.channel_primary_image_tag = channel_image_tag.cloned();
            }
        }
    }

    /// Port of `LiveTvManager.AddRecordingInfo`: links each programme DTO to
    /// the timer that records it (its `ProgramId` names the programme, see
    /// [`Self::timer_program_ids`]), setting `TimerId`/`Status` (unless
    /// cancelled/errored) and `SeriesTimerId`.
    ///
    /// A programme whose timer gives no `SeriesTimerId`, or that has no timer,
    /// takes the first series timer (in `GetSeriesTimersInternal`'s name
    /// order) whose `SeriesId` equals its `ExternalSeriesId`, ignoring case:
    /// an airing the fan-out does not schedule, such as one on another
    /// channel, still shows the series recording it belongs to.
    async fn add_recording_info(
        &self,
        programs: &mut [(&mut BaseItemDto, &GuideProgramRow)],
    ) -> Result<(), ServiceError> {
        // One timer read for the page (upstream lazily loads the list once).
        let timers = self
            .scheduled_timers_for(programs.iter().map(|(_, row)| *row))
            .await?;
        // `seriesTimerList ??= …`: read once, only when a programme needs it.
        let mut series_timers = None;
        for (dto, row) in programs.iter_mut() {
            if Self::apply_recording_info(dto, row, &timers) {
                continue;
            }
            let Some(series_id) = row
                .external_series_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            else {
                continue;
            };
            if series_timers.is_none() {
                series_timers = Some(self.series_timers_by_name().await?);
            }
            if let Some((id, ..)) = series_timers
                .iter()
                .flatten()
                .find(|(_, _, s)| eq_ordinal_ignore_case(s, series_id))
            {
                dto.series_timer_id = Some(id.clone());
            }
        }
        Ok(())
    }

    /// The stored series timers with a listings series id, as `(Id, Name,
    /// SeriesId)`, ordered by name the way `GetSeriesTimersInternal` orders a
    /// default `SeriesTimerQuery` (see [`sort_series_timers`]); a stable sort,
    /// so a tie keeps the order they were stored in.
    async fn series_timers_by_name(&self) -> Result<Vec<(String, String, String)>, ServiceError> {
        let mut rows = crate::dvr_repository::series_timer_series_ids(&self.db).await?;
        rows.sort_by(|a, b| invariant_numeric_cmp(&a.1, &b.1));
        Ok(rows)
    }

    /// The `GetTimersAsync` timers (every one but the `Completed`) whose
    /// `ProgramId` names one of these programmes: all that
    /// [`Self::apply_recording_info`] can match on the page, in the same
    /// `StartDate` order, so its first match is upstream's `FirstOrDefault`.
    async fn scheduled_timers_for(
        &self,
        rows: impl Iterator<Item = &GuideProgramRow>,
    ) -> Result<Vec<TimerInfoDto>, ServiceError> {
        let ids: Vec<String> = rows.flat_map(Self::timer_program_ids).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(
            crate::dvr_repository::scheduled_timers_for_programs(&self.db, &ids)
                .await?
                .into_iter()
                .filter_map(|(id, data)| self.parse_stored_row("FerrofinLiveTvTimers", &id, &data))
                .collect(),
        )
    }

    /// The ids a timer's `ProgramId` names this programme by (ignoring ASCII
    /// case): its internal id in the `N` spelling, which `create_timer` and the
    /// series fan-out store, and the guide's own id, which a timer stored with
    /// `ProgramId` naming its listing carries. Upstream's `TimerInfo.ProgramId`
    /// is always the guide's id (`LiveTvDtoService.GetTimerInfo` takes
    /// `ExternalProgramId`, else the programme item's `ExternalId`).
    fn timer_program_ids(row: &GuideProgramRow) -> impl Iterator<Item = String> {
        Uuid::parse_str(&row.id)
            .ok()
            .map(|id| id.simple().to_string())
            .into_iter()
            .chain(row.external_id.clone())
    }

    /// [`Self::add_recording_info`]'s per-programme timer link, over an
    /// already-loaded timer list. Returns whether the timer gave the programme
    /// its `SeriesTimerId` (upstream's `foundSeriesTimer`).
    fn apply_recording_info(
        dto: &mut BaseItemDto,
        row: &GuideProgramRow,
        timers: &[TimerInfoDto],
    ) -> bool {
        let ids: Vec<String> = Self::timer_program_ids(row).collect();
        let timer = timers.iter().find(|t| {
            t.base
                .program_id
                .as_deref()
                .is_some_and(|p| ids.iter().any(|id| p.eq_ignore_ascii_case(id)))
        });
        let Some(timer) = timer else {
            return false;
        };
        if !matches!(
            timer.status,
            RecordingStatus::Cancelled | RecordingStatus::Error
        ) {
            dto.timer_id.clone_from(&timer.base.id);
            dto.status = Some(recording_status_name(timer.status));
        }
        if let Some(series_timer_id) = timer.series_timer_id.as_deref().filter(|s| !s.is_empty()) {
            dto.series_timer_id = Some(series_timer_id.to_owned());
            return true;
        }
        false
    }

    /// The read half of `LiveTvDtoService.GetTimerInfoDto` (v12.4
    /// LiveTvDtoService.cs:52-110), which upstream runs on every read of a
    /// timer (`LiveTvManager.GetTimers`), so the stored row is never changed.
    ///
    /// The guide programme the timer names becomes `ProgramInfo`
    /// (`GetBaseItemDto(program, new DtoOptions())`), with the timer's id and
    /// status unless it is cancelled or failed, its series timer, and for a
    /// series timer's timer the artwork [`Self::fill_images`] finds by the
    /// timer's name and the programme's series (`TimerInfo.SeriesId` is the
    /// programme's, `CopyProgramInfoToTimerInfo`). The channel gives its
    /// current name and logo tag, the run time is the timer's window, and the
    /// programme's item id is derived from its listing id ([`derive_program_id`]).
    async fn build_timer_dto(&self, timer: &mut TimerInfoDto) -> Result<(), ServiceError> {
        // `GetTimerInfoDto` builds a new DTO: the programme and the channel's
        // name and logo come only from this read, and it sets no parent
        // backdrop, so a stored or posted value of any of them is dropped.
        timer.program_info = None;
        timer.base.channel_name = None;
        timer.base.channel_primary_image_tag = None;
        timer.base.parent_backdrop_item_id = None;
        timer.base.parent_backdrop_image_tags = None;
        timer.run_time_ticks =
            Some((timer.base.end_date - timer.base.start_date).num_milliseconds() * 10_000);
        // `string.IsNullOrEmpty(info.SeriesTimerId) ? null : …`.
        timer.series_timer_id = timer.series_timer_id.take().filter(|id| !id.is_empty());
        derive_program_id(&mut timer.base);
        if let Some(program) = self.program_row_for_timer(&timer.base).await?
            && let Some(mut info) = self
                .program_dtos(std::slice::from_ref(&program), &DtoOptions::default(), None)
                .await?
                .pop()
        {
            if !matches!(
                timer.status,
                RecordingStatus::Cancelled | RecordingStatus::Error
            ) {
                info.timer_id.clone_from(&timer.base.id);
                info.status = Some(recording_status_name(timer.status));
            }
            info.series_timer_id.clone_from(&timer.series_timer_id);
            if timer.series_timer_id.is_some() {
                let has_backdrop = info
                    .parent_backdrop_image_tags
                    .as_ref()
                    .is_some_and(|tags| !tags.is_empty());
                self.fill_images(
                    timer.base.name.as_deref(),
                    program.external_series_id.as_deref(),
                    false,
                    has_backdrop,
                )
                .await?
                .onto_item(&mut info);
            }
            timer.program_info = Some(Box::new(info));
        }
        let channel_id = timer.base.channel_id;
        if !channel_id.is_nil()
            && let Some(channel) =
                crate::guide_repository::channel_row(&self.db, channel_id).await?
        {
            timer.base.channel_name = Some(channel.name);
            timer.base.channel_primary_image_tag = self
                .channel_image_tags(&[channel_id])
                .await
                .remove(&channel_id);
        }
        Ok(())
    }

    /// The read half of `LiveTvManager.GetSeriesTimers` and
    /// `LiveTvDtoService.GetSeriesTimerInfoDto` (v12.4 LiveTvManager.cs:909-955,
    /// LiveTvDtoService.cs:113-159), which build each series timer as it is
    /// read: the channel's current name (none without a channel), the
    /// programme's item id ([`derive_program_id`]), and the artwork
    /// [`Self::fill_images`] finds by the timer's name and `series_id`, its
    /// stored `SeriesTimerInfo.SeriesId`.
    async fn build_series_timer_dto(
        &self,
        timer: &mut SeriesTimerInfoDto,
        series_id: Option<&str>,
    ) -> Result<(), ServiceError> {
        // `GetSeriesTimerInfoDto` builds a new DTO, and sets neither.
        timer.base.channel_primary_image_tag = None;
        timer.image_tags.clear();
        derive_program_id(&mut timer.base);
        timer.base.channel_name = if timer.base.channel_id.is_nil() {
            None
        } else {
            crate::guide_repository::channel_row(&self.db, timer.base.channel_id)
                .await?
                .map(|channel| channel.name)
        };
        self.fill_images(timer.base.name.as_deref(), series_id, true, false)
            .await?
            .onto_series_timer(timer);
        Ok(())
    }

    /// Port of `LiveTvDtoService.FillImages` (v12.4 LiveTvDtoService.cs:161-360,
    /// both overloads): the artwork of the library series named `name`, for a
    /// timer card.
    ///
    /// The first `Series` of that name with a Thumb gives its Thumb and its
    /// Backdrop. The Primary is the first `Series` of that name with one when
    /// `series_primary` (the `SeriesTimerInfoDto` overload); otherwise, or
    /// failing that, the first guide programme with one in the listings series
    /// `series_id` (by `name` when there is none), whose Backdrop is taken too
    /// when neither the series nor the DTO (`has_backdrop`) has one. An image
    /// whose tag cannot be computed is left out, as upstream's catch does.
    ///
    /// A lookup whose only filter would be a blank name is not run: upstream's
    /// query then filters on nothing and takes the library's first series or
    /// programme. Whether to port that waits on the owner (gl-1790).
    async fn fill_images(
        &self,
        name: Option<&str>,
        series_id: Option<&str>,
        series_primary: bool,
        has_backdrop: bool,
    ) -> Result<ParentArtwork, ServiceError> {
        let mut art = ParentArtwork::default();
        let (Some(store), Some(images)) = (self.item_store.get(), self.images.get()) else {
            return Ok(art);
        };
        let processor = images.processor.as_ref();
        let name = name.map(str::trim).filter(|name| !name.is_empty());
        let series_id = series_id.map(str::trim).filter(|id| !id.is_empty());
        if let Some(name) = name
            && let Some(series) = first_with_image(
                store,
                BaseItemKind::Series,
                ImageType::Thumb,
                Some(name),
                None,
            )
            .await?
        {
            let stored = item_images(store, &series).await?;
            art.thumb = image_tag(processor, &series, &stored, ImageType::Thumb).await;
            art.backdrop = image_tag(processor, &series, &stored, ImageType::Backdrop).await;
        }
        let mut primary = None;
        if series_primary && let Some(name) = name {
            primary = first_with_image(
                store,
                BaseItemKind::Series,
                ImageType::Primary,
                Some(name),
                None,
            )
            .await?;
        }
        if primary.is_none() && (name.is_some() || series_id.is_some()) {
            primary = first_with_image(
                store,
                BaseItemKind::LiveTvProgram,
                ImageType::Primary,
                if series_id.is_none() { name } else { None },
                series_id,
            )
            .await?;
        }
        if let Some(item) = primary {
            let stored = item_images(store, &item).await?;
            art.primary = image_tag(processor, &item, &stored, ImageType::Primary).await;
            if !has_backdrop && art.backdrop.is_none() {
                art.backdrop = image_tag(processor, &item, &stored, ImageType::Backdrop).await;
            }
        }
        Ok(art)
    }

    // ---- DVR ------------------------------------------------------------

    /// The active-recording registry, locked. The guard never spans an
    /// `.await`.
    fn active_recordings_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, ActiveRecording>> {
        self.active_recordings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The armed-timer registry, locked. The guard never spans an `.await`.
    fn armed_timers_lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, Arc<std::sync::atomic::AtomicBool>>> {
        self.armed_timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The dashboard's Live TV options, or the defaults when nothing has been
    /// saved.
    ///
    /// A file that cannot be read or does not parse reads as the defaults too,
    /// as upstream's `BaseConfigurationManager.LoadConfiguration` falls back
    /// ("Error loading configuration file"), and is reported: a `warn` the
    /// first time it is met as it stands, `debug` while it stays so, since
    /// this runs per request (LOGGING.md). Upstream lets an `IOException`
    /// through instead; the readers here have no error to answer with, so a
    /// read error is reported and defaulted the same way. A missing file is
    /// a server never configured, and quiet.
    async fn live_tv_options(&self) -> LiveTvOptions {
        let path = &self.paths.options_file;
        if path.as_os_str().is_empty() {
            return LiveTvOptions::default();
        }
        let error = match tokio::fs::read_to_string(path).await {
            Ok(body) => match serde_json::from_str(&body) {
                Ok(options) => {
                    *self
                        .options_warned
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    return options;
                }
                Err(error) => error.to_string(),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Gone is not broken: a file put back broken is news again.
                *self
                    .options_warned
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return LiveTvOptions::default();
            }
            Err(error) => error.to_string(),
        };
        let modified = tokio::fs::metadata(path)
            .await
            .and_then(|meta| meta.modified())
            .ok();
        let seen = (path.clone(), modified);
        let first = self
            .options_warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(seen.clone())
            != Some(seen);
        if first {
            tracing::warn!(
                path = %path.display(),
                %error,
                "live tv: the Live TV options file cannot be used; using the defaults until it is fixed"
            );
        } else {
            tracing::debug!(
                path = %path.display(),
                %error,
                "live tv: the Live TV options file cannot be used; using the defaults"
            );
        }
        LiveTvOptions::default()
    }

    /// `CleanDatabase(newChannelIdList, [LiveTvChannel], …)` then
    /// `CleanDatabase(newProgramIdList, [LiveTvProgram], …)`: everything a
    /// guide refresh did not re-emit goes. With no listings provider left the
    /// kept programme set is empty and the whole guide drains, which is what
    /// removing a provider is supposed to do. Channels go first so a dropped
    /// channel takes its airings with it via the FK cascade.
    async fn clean_guide(
        &self,
        kept_channels: &HashSet<String>,
        kept_programs: &HashMap<Uuid, ProgramImages>,
    ) -> Result<(), ServiceError> {
        let stale: Vec<String> = crate::guide_repository::all_channel_ids(&self.db)
            .await?
            .into_iter()
            .filter(|id| !kept_channels.contains(id))
            .collect();
        if !stale.is_empty() {
            crate::guide_repository::delete_channels(&self.db, &stale).await?;
        }
        let stale: Vec<String> = crate::guide_repository::all_program_ids(&self.db)
            .await?
            .into_iter()
            .filter(|id| !Uuid::parse_str(id).is_ok_and(|id| kept_programs.contains_key(&id)))
            .collect();
        if !stale.is_empty() {
            crate::guide_repository::delete_programs(&self.db, &stale).await?;
        }
        Ok(())
    }

    /// `OnNamedConfigurationUpdated` for a save of a tuner or a listings
    /// provider, which upstream keeps in the `livetv` configuration. Its
    /// `async void` is waited for by nobody, so neither is this: the handler
    /// queues the guide refresh right after the save, and a client that hangs
    /// up during a pass must not lose it.
    fn spawn_recording_folders(&self) {
        if self.recording_library.get().is_none() {
            return;
        }
        let manager = self.clone();
        tokio::spawn(tracing::Instrument::instrument(
            async move { manager.create_recording_folders().await },
            tracing::info_span!(parent: None, "recording_folders", trigger = "api"),
        ));
    }

    /// `RecordingsManager.CreateRecordingFolders`, inside its catch-all: see
    /// [`crate::recording_folders`].
    ///
    /// One known limit: when a failed adoption left no `livetv.json` and this
    /// pass adds a library, the file it creates holds the defaults, and the
    /// seed, which skips an existing file, is not retried at the next boot.
    async fn sync_recording_folders(
        &self,
        library: &dyn RecordingLibrary,
    ) -> Result<(), ServiceError> {
        let pass = crate::recording_folders::RecordingFolders {
            library,
            data_dir: &self.paths.data_dir,
        };
        // Nothing is decided from a document that cannot be read: the defaults
        // `live_tv_options` answers for it would add a library at the default
        // path, and an empty list would settle what it inherited.
        let stored = self.stored_live_tv_options().await?;
        let on_file = stored.is_some();
        let options = stored.unwrap_or_default();
        let folders =
            crate::recording_folders::recording_folders(&options, &self.paths.data_dir).await;
        let mut created = options.media_locations_created;
        // No file yet settles nothing: an adoption whose seed failed retries
        // it on the next boot, and that list still has to be read.
        if on_file && !pass.is_settled().await {
            let kept = crate::recording_folders::RecordingFolders::settle_inherited_locations(
                created.clone(),
                &folders,
            );
            if kept != created {
                self.save_media_locations(&kept).await?;
                created = kept;
            }
            pass.mark_settled().await;
        }

        let added = pass.add_missing(&folders).await?;
        let Some((locations, to_remove)) =
            crate::recording_folders::updated_locations(&created, added, &folders)
        else {
            return Ok(());
        };
        self.save_media_locations(&locations).await?;
        if !on_file {
            // That made the file, so every entry in it is this server's own.
            pass.mark_settled().await;
        }
        for path in to_remove {
            pass.remove_from_libraries(&path).await?;
        }
        Ok(())
    }

    /// The stored Live TV options, `None` when there is no file yet. Unlike
    /// [`live_tv_options`](Self::live_tv_options), a file that cannot be read
    /// or parsed is an error.
    async fn stored_live_tv_options(&self) -> Result<Option<LiveTvOptions>, ServiceError> {
        let path = &self.paths.options_file;
        if path.as_os_str().is_empty() {
            return Ok(None);
        }
        let failed = |error: &dyn std::fmt::Display| {
            ServiceError::backend(format!("{}: {error}", path.display()))
        };
        match tokio::fs::read_to_string(path).await {
            Ok(body) => serde_json::from_str(&body)
                .map(Some)
                .map_err(|e| failed(&e)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(failed(&error)),
        }
    }

    /// `_config.SaveConfiguration("livetv", config)` after `CreateRecordingFolders`
    /// changed `MediaLocationsCreated`.
    ///
    /// Edits the stored document rather than writing the options back, so the
    /// members this manager does not model survive, and refuses one it cannot
    /// read: `live_tv_options` answered the defaults for that, and writing them
    /// would lose what is there.
    async fn save_media_locations(&self, locations: &[String]) -> Result<(), ServiceError> {
        let path = self.paths.options_file.clone();
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let lock = self.options_write_lock.get().cloned();
        let _save = match &lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let failed = |error: &dyn std::fmt::Display| {
            ServiceError::backend(format!("{}: {error}", path.display()))
        };
        let mut document = match tokio::fs::read_to_string(&path).await {
            Ok(body) => serde_json::from_str::<serde_json::Value>(&body).map_err(|e| failed(&e))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::to_value(LiveTvOptions::default()).map_err(|e| failed(&e))?
            }
            Err(error) => return Err(failed(&error)),
        };
        let Some(members) = document.as_object_mut() else {
            return Err(failed(&"not a JSON object"));
        };
        members.insert(
            "MediaLocationsCreated".to_owned(),
            serde_json::json!(locations),
        );
        let json = serde_json::to_vec_pretty(&document).map_err(|e| failed(&e))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| failed(&e))?;
        }
        let target = path.clone();
        tokio::task::spawn_blocking(move || {
            ferrofin_util::file_helper::atomic_write(&target, &json)
        })
        .await
        .map_err(|e| failed(&e))?
        .map_err(|e| failed(&e))
    }

    /// `RecordingsManager.GetActiveRecordingInfo(path)`: the capture writing
    /// `path` (compared as upstream does, `Ordinal`), unless it was told to
    /// stop or its timer is no longer `InProgress`.
    async fn active_recording_at(
        &self,
        path: &str,
    ) -> Result<Option<ActiveRecording>, ServiceError> {
        if path.trim().is_empty() {
            return Ok(None);
        }
        let Some(active) = self
            .active_recordings_lock()
            .values()
            .find(|recording| !recording.is_cancelled() && recording.path.to_string_lossy() == path)
            .cloned()
        else {
            return Ok(None);
        };
        let timer = self.get_timer(&active.timer_id).await?;
        Ok(timer
            .is_some_and(|timer| timer.status == RecordingStatus::InProgress)
            .then_some(active))
    }

    /// Port of `RecordingsManager.TriggerRefresh`. A failure is logged: the
    /// next scan finds the file anyway.
    async fn refresh_recording_path(&self, path: &str) {
        if let Some(library) = self.recording_library.get()
            && let Err(error) = library.refresh_path(path).await
        {
            tracing::warn!(path, %error, "live tv: could not refresh a recording's path");
        }
    }

    /// Every stored timer, whatever its status — C# `TimerManager.GetAll()`,
    /// which is what the restart path re-arms from. The trait's `get_timers`
    /// reads the same table, in the same order, minus the `Completed` rows.
    async fn all_timers(&self) -> Result<Vec<TimerInfoDto>, ServiceError> {
        self.json_list(
            "FerrofinLiveTvTimers",
            r#"SELECT "Id", "Data" FROM "FerrofinLiveTvTimers" ORDER BY "StartDate", rowid"#,
        )
        .await
    }

    /// Writes a timer through, DTO and promoted columns together, WITHOUT
    /// claiming the row is manual. A row that already exists keeps its stored
    /// `IsManual` — the flag is sticky-true, see `dvr_repository::upsert_timer`.
    async fn persist_timer(&self, timer: &TimerInfoDto) -> Result<String, ServiceError> {
        crate::dvr_repository::upsert_timer(&self.db, timer, false).await
    }

    /// Writes a timer through and raises `TimerInfo.IsManual`, on a fresh row
    /// and on one that already exists alike — the four upstream sites that set
    /// the flag (`DefaultLiveTvService.cs:178`, `:227`, `:255`, `:302`) are
    /// three updates and one insert.
    async fn persist_manual_timer(&self, timer: &TimerInfoDto) -> Result<String, ServiceError> {
        crate::dvr_repository::upsert_timer(&self.db, timer, true).await
    }

    /// Port of `DefaultLiveTvService.CancelTimerInternal` (v10.11.8
    /// DefaultLiveTvService.cs:168-197): the timer goes to `Cancelled`; one that
    /// nothing scheduled — or whose whole series timer is being cancelled — is
    /// deleted outright, and any capture it started stops. `TimerCancelled` is
    /// raised unless it was `Cancelled` already (`statusChanging`).
    ///
    /// `is_manual_cancellation` is upstream's third parameter (`:176-180`), and
    /// it is load-bearing rather than decorative: a person cancelling ONE
    /// showing of a series (`CancelTimerAsync` passes `true`, `:199-203`) leaves
    /// a `Cancelled` row flagged `IsManual`, and the next fan-out over that
    /// series timer sees the flag and leaves the showing alone
    /// (`ShouldCancelTimerForSeriesTimer`'s first arm, `:646`, plus the
    /// `else if (!existingTimer.IsManual)` that would otherwise reset it to
    /// `New`, `:751`). The fan-out's own tidy-up pass passes `false` (`:797`),
    /// because a timer the guide no longer justifies was never a person's
    /// choice.
    async fn cancel_timer_internal(
        &self,
        id: &str,
        is_series_cancelled: bool,
        is_manual_cancellation: bool,
    ) -> Result<(), ServiceError> {
        match self.get_timer(id).await? {
            Some(mut timer) => {
                let status_changing = timer.status != RecordingStatus::Cancelled;
                timer.status = RecordingStatus::Cancelled;
                if is_series_cancelled
                    || timer
                        .series_timer_id
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                {
                    self.delete_by_id(DELETE_TIMER_SQL, id).await?;
                } else if is_manual_cancellation {
                    self.persist_manual_timer(&timer).await?;
                } else {
                    self.persist_timer(&timer).await?;
                }
                if status_changing {
                    self.raise_timer_event(SessionMessageType::TimerCancelled, id, None);
                }
            }
            None => self.delete_by_id(DELETE_TIMER_SQL, id).await?,
        }
        self.disarm_timer(id);
        self.forget_row_state(id);
        self.cancel_recording(id);
        Ok(())
    }

    /// The tuner-facing external id of a channel, or `None` when the lineup does
    /// not hold it. This is `SeriesTimerInfo.ChannelId` upstream, published as
    /// the DTO's `ExternalChannelId` (`LiveTvDtoService.cs:137`).
    async fn channel_external_id(&self, channel_id: Uuid) -> Result<Option<String>, ServiceError> {
        crate::guide_repository::channel_external_id(&self.db, channel_id).await
    }

    /// The stored series timer with this id — the published DTO plus the two
    /// server-owned identity columns the DTO has no room for.
    async fn stored_series_timer(
        &self,
        id: &str,
    ) -> Result<Option<StoredSeriesTimer>, ServiceError> {
        Ok(crate::dvr_repository::series_timer_row(&self.db, id)
            .await?
            .and_then(|(data, external_id, series_id)| {
                self.parse_stored_row("FerrofinLiveTvSeriesTimers", id, &data)
                    .map(|dto| StoredSeriesTimer {
                        dto,
                        external_id,
                        series_id,
                    })
            }))
    }

    /// Every stored series timer as stored, in the query's order: upstream's
    /// `GetSeriesTimersInternal`, which the guide refresh walks, with none of
    /// what [`Self::build_series_timer_dto`] adds on a read.
    async fn stored_series_timers(
        &self,
        query: &ferrofin_model::live_tv::SeriesTimerQuery,
    ) -> Result<Vec<SeriesTimerInfoDto>, ServiceError> {
        let mut timers: Vec<SeriesTimerInfoDto> = self
            .json_list(
                "FerrofinLiveTvSeriesTimers",
                r#"SELECT "Id", "Data" FROM "FerrofinLiveTvSeriesTimers" ORDER BY rowid"#,
            )
            .await?;
        sort_series_timers(&mut timers, query);
        Ok(timers)
    }

    /// Writes a series timer through, DTO and identity columns together.
    async fn persist_series_timer(&self, stored: &StoredSeriesTimer) -> Result<(), ServiceError> {
        crate::dvr_repository::upsert_series_timer(
            &self.db,
            &stored.dto,
            &stored.external_id,
            stored.series_id.as_deref(),
        )
        .await
    }

    /// The ids of every timer this series timer scheduled.
    async fn timer_ids_for_series(&self, series_id: &str) -> Result<Vec<String>, ServiceError> {
        crate::dvr_repository::timer_ids_for_series(&self.db, series_id).await
    }

    /// "If any timers have already been manually created, make sure they don't
    /// get cancelled" — port of `DefaultLiveTvService.CreateSeriesTimer`'s
    /// adoption loop (v10.11.8 DefaultLiveTvService.cs:279-303): every existing
    /// timer for this programme (or this series) joins the new series timer and
    /// is flagged manual so the fan-out leaves it alone.
    async fn adopt_existing_timers(&self, stored: &StoredSeriesTimer) -> Result<(), ServiceError> {
        let series_id = stored.series_id.as_deref().unwrap_or_default();
        for mut timer in self.get_timers().await? {
            let by_program = matches_ignore_case(
                timer.base.program_id.as_deref(),
                stored.dto.base.program_id.as_deref(),
            ) || matches_ignore_case(
                timer.base.external_program_id.as_deref(),
                stored.dto.base.external_program_id.as_deref(),
            );
            // Upstream compares `TimerInfo.SeriesId`, which the wire DTO has no
            // field for, so the timer's own programme is asked for it instead —
            // the guide is where that id came from in the first place.
            let by_series = !by_program
                && !series_id.is_empty()
                && self
                    .program_row_for_timer(&timer.base)
                    .await?
                    .and_then(|row| row.external_series_id)
                    .is_some_and(|found| found.eq_ignore_ascii_case(series_id));
            if !(by_program || by_series) {
                continue;
            }
            if timer.base.id.is_none() {
                continue;
            }
            timer.series_timer_id = stored.dto.base.id.clone();
            timer.external_series_timer_id = Some(stored.external_id.clone());
            // `timer.IsManual = true` (:302) goes through the same write as the
            // rest of the row, because `upsert_timer` raises the flag.
            self.persist_manual_timer(&timer).await?;
        }
        Ok(())
    }

    /// Whether a series timer's fan-out should cancel this airing rather than
    /// record it.
    ///
    /// Port of `DefaultLiveTvService.ShouldCancelTimerForSeriesTimer` (v12.4
    /// DefaultLiveTvService.cs:644-669): the schedule arms
    /// ([`series_timer_schedule_cancels`]) first, then
    /// `seriesTimer.SkipEpisodesInLibrary && IsProgramAlreadyInLibrary(timer)`,
    /// so the library is asked only about an airing the schedule would record.
    /// The `IsManual` arm stays the caller's.
    async fn should_cancel_timer_for_series_timer(
        &self,
        series: &SeriesTimerInfoDto,
        program: &GuideProgramRow,
        timer: &TimerInfoDto,
    ) -> Result<bool, ServiceError> {
        if series_timer_schedule_cancels(series, program, timer) {
            return Ok(true);
        }
        Ok(series.skip_episodes_in_library && self.is_program_already_in_library(program).await?)
    }

    /// Whether the library already holds the episode this airing shows.
    ///
    /// Port of `DefaultLiveTvService.IsProgramAlreadyInLibrary` (v12.4
    /// DefaultLiveTvService.cs:964-1000). The timer's `Name`, `SeasonNumber`,
    /// `EpisodeNumber` and `EpisodeTitle` are the programme's
    /// (`CopyProgramInfoToTimerInfo`), so the guide row is read directly. The
    /// series are found by exact name (`Name = program.Name`, a `CleanName`
    /// match; a blank title drops the name filter and matches every series, as
    /// upstream's whitespace check does), and an episode counts only when it is
    /// not virtual and sits under one of them with the airing's season and
    /// episode numbers. Upstream also enters on an episode title alone, but then
    /// runs only the series lookup and answers false, so an airing without both
    /// numbers is answered false here without querying.
    ///
    /// With no item store attached (unit tests), there is no library to hold
    /// the episode, and the answer is false.
    async fn is_program_already_in_library(
        &self,
        program: &GuideProgramRow,
    ) -> Result<bool, ServiceError> {
        let (Some(season), Some(episode)) = (program.season_number, program.episode_number) else {
            return Ok(false);
        };
        let Some(store) = self.item_store.get() else {
            return Ok(false);
        };
        let series_ids = store
            .items
            .get_item_ids(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Series],
                name: Some(program.title.clone()),
                ..InternalItemsQuery::default()
            })
            .await?;
        if series_ids.is_empty() {
            return Ok(false);
        }
        let episodes = store
            .items
            .get_item_ids(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Episode],
                parent_index_number: Some(season),
                index_number: Some(episode),
                ancestor_ids: series_ids,
                drive_from_parent_subtree: true,
                is_virtual_item: Some(false),
                limit: Some(1),
                ..InternalItemsQuery::default()
            })
            .await?;
        Ok(!episodes.is_empty())
    }

    /// Port of `DefaultLiveTvService.UpdateTimersForSeriesTimer` (v12.2
    /// DefaultLiveTvService.cs:709-804): expand the series timer over the guide,
    /// add a timer for every future airing it should record, refresh the ones
    /// that already exist, and — when asked — drop the pending ones it no longer
    /// matches.
    ///
    /// Upstream saves and re-arms every timer it touches
    /// (`_timerManager.Add`/`Update`), and its duplicate sweep saves each
    /// cancelled repeat a second time. Here each timer is saved once, with
    /// the sweep's verdict, and only when it differs from its stored row; it
    /// is re-armed when it changed or has no arm, as
    /// [`refresh_timer`](Self::refresh_timer) does. The guide refresh runs
    /// this for every series timer, and saving the same rows again would
    /// rewrite and re-arm every showing each time (gl-1292).
    ///
    /// `TimerCreated` is raised for each timer it adds, one added as
    /// `Cancelled` included; a stored timer whose status this pass changes
    /// raises nothing, as upstream.
    async fn update_timers_for_series_timer(
        &self,
        stored: &StoredSeriesTimer,
        update_timer_settings: bool,
        delete_invalid_timers: bool,
    ) -> Result<(), ServiceError> {
        let candidates = self.timers_for_series(stored).await?;
        let mut all_ids: Vec<String> = Vec::with_capacity(candidates.len());
        // `enabledTimersForSeries` — the timers this pass left recordable, which
        // is what the duplicate-showing sweep below runs over.
        let mut enabled: Vec<EnabledShowing> = Vec::new();
        // Each timer the pass decided on, beside its stored row (`None` for a
        // new one), saved once the duplicate sweep has had its say.
        let mut decided: Vec<(Option<TimerInfoDto>, TimerInfoDto)> = Vec::new();
        for (program, mut timer) in candidates {
            let id = timer.base.id.clone().unwrap_or_default();
            all_ids.push(id.clone());
            let existing = self.find_or_adopt_series_child(&id, &timer).await?;
            match existing {
                None => {
                    if self
                        .should_cancel_timer_for_series_timer(&stored.dto, &program, &timer)
                        .await?
                    {
                        timer.status = RecordingStatus::Cancelled;
                    } else {
                        enabled.push((
                            program_show_id(&program),
                            timer.base.start_date,
                            timer.clone(),
                        ));
                    }
                    decided.push((None, timer));
                }
                Some(mut existing) => {
                    let existing_id = existing.base.id.clone().unwrap_or_default();
                    // "Only update if not currently active — test both new timer
                    // and existing in case Id's are different."
                    if self.active_recordings_lock().contains_key(&id)
                        || self.active_recordings_lock().contains_key(&existing_id)
                    {
                        continue;
                    }
                    let stored_row = existing.clone();
                    update_existing_timer_with_new_metadata(&mut existing, &timer);
                    let is_manual =
                        crate::dvr_repository::timer_is_manual(&self.db, &existing_id).await?;
                    if !is_manual
                        && self
                            .should_cancel_timer_for_series_timer(&stored.dto, &program, &timer)
                            .await?
                    {
                        existing.status = RecordingStatus::Cancelled;
                    } else if !is_manual {
                        existing.status = RecordingStatus::New;
                    }
                    if update_timer_settings {
                        existing.base.keep_until = stored.dto.base.keep_until;
                        existing.base.is_post_padding_required =
                            stored.dto.base.is_post_padding_required;
                        existing.base.is_pre_padding_required =
                            stored.dto.base.is_pre_padding_required;
                        existing.base.post_padding_seconds = stored.dto.base.post_padding_seconds;
                        existing.base.pre_padding_seconds = stored.dto.base.pre_padding_seconds;
                        existing.base.priority = stored.dto.base.priority;
                    }
                    existing.series_timer_id = stored.dto.base.id.clone();
                    existing.external_series_timer_id = Some(stored.external_id.clone());
                    if existing.status != RecordingStatus::Cancelled {
                        enabled.push((
                            program_show_id(&program),
                            existing.base.start_date,
                            existing.clone(),
                        ));
                    }
                    decided.push((Some(stored_row), existing));
                }
            }
        }

        // `SearchForDuplicateShowIds(enabledTimersForSeries)`: the same showing
        // scheduled more than once records only the first of them — and only
        // for a series timer that skips episodes already in the library
        // (v12.2 DefaultLiveTvService.cs:776-779, jellyfin/jellyfin PR 16220).
        if stored.dto.skip_episodes_in_library {
            for loser in duplicate_showings_to_cancel(&enabled) {
                let found = decided.iter_mut().find(|(_, t)| t.base.id == loser.base.id);
                if let Some((_, timer)) = found {
                    timer.status = RecordingStatus::Cancelled;
                }
            }
        }
        for (stored_row, timer) in &decided {
            self.save_and_rearm(stored_row.as_ref(), timer).await?;
        }

        if delete_invalid_timers {
            let series_id = stored.dto.base.id.clone().unwrap_or_default();
            let now = Utc::now();
            for id in self.timer_ids_for_series(&series_id).await? {
                if all_ids.iter().any(|kept| kept.eq_ignore_ascii_case(&id)) {
                    continue;
                }
                let Some(timer) = self.get_timer(&id).await? else {
                    continue;
                };
                if timer.status == RecordingStatus::New && timer.base.start_date > now {
                    // `CancelTimerInternal(timer.Id, false, false)` (:797): the
                    // guide moved, nobody asked for this — so it must NOT be
                    // flagged manual, or the row would become un-reschedulable.
                    self.cancel_timer_internal(&id, false, false).await?;
                }
            }
        }
        Ok(())
    }

    /// Port of `DefaultLiveTvService.GetTimersForSeries` (v10.11.8
    /// DefaultLiveTvService.cs:803-828) + `CreateTimer(LiveTvProgram, …)`
    /// (:833-880): every future airing of this series — matched on the listings
    /// series id, or on the programme title when the listings carry none, and
    /// pinned to the series timer's channel unless it records any channel.
    async fn timers_for_series(
        &self,
        stored: &StoredSeriesTimer,
    ) -> Result<Vec<(GuideProgramRow, TimerInfoDto)>, ServiceError> {
        let now = Utc::now();
        let rows = self
            .query_program_rows(&series_programs_query(stored, now), now)
            .await?;
        // C# `tempChannelCache`: one channel lookup per distinct channel, not one
        // per airing — a series timer over a week's guide walks the same one or
        // two channels dozens of times.
        let mut channel_cache: HashMap<Uuid, Option<String>> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut channel_external = None;
            if let Ok(channel_id) = Uuid::parse_str(&row.channel_id) {
                if let Some(cached) = channel_cache.get(&channel_id) {
                    channel_external = cached.clone();
                } else {
                    channel_external = self.channel_external_id(channel_id).await?;
                    channel_cache.insert(channel_id, channel_external.clone());
                }
            }
            let timer = series_child_timer(&row, stored, channel_external);
            out.push((row, timer));
        }
        Ok(out)
    }

    /// The timer already scheduled for this timer's programme, if any.
    async fn timer_for_program(
        &self,
        timer: &TimerInfoDto,
    ) -> Result<Option<TimerInfoDto>, ServiceError> {
        let Some(program_id) = timer
            .base
            .program_id
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return Ok(None);
        };
        // The first match that parses: upstream's list never holds a row that
        // does not, and one that does not must not hide the next.
        Ok(crate::dvr_repository::timers_for_program(
            &self.db,
            program_id,
            timer.base.external_program_id.as_deref(),
        )
        .await?
        .into_iter()
        .find_map(|(id, data)| self.parse_stored_row("FerrofinLiveTvTimers", &id, &data)))
    }

    /// The stored timer for a series child the fan-out derived as `timer`,
    /// under id `id`: by that id, else by its programme
    /// (`_timerManager.GetTimer(timer.Id) ?? GetTimerByProgramId(timer.ProgramId)`,
    /// v12.4 DefaultLiveTvService.cs:716-719), else one stored under its
    /// channel's previous external id, which this adopts and so writes
    /// ([`Self::rekeyed_series_child`]).
    async fn find_or_adopt_series_child(
        &self,
        id: &str,
        timer: &TimerInfoDto,
    ) -> Result<Option<TimerInfoDto>, ServiceError> {
        if let Some(found) = self.get_timer(id).await? {
            return Ok(Some(found));
        }
        if let Some(found) = self.timer_for_program(timer).await? {
            return Ok(Some(found));
        }
        self.rekeyed_series_child(timer).await
    }

    /// The child its series timer scheduled for `timer`'s showing while the
    /// showing's channel had another external id, carried over to the id
    /// `timer` derives (gl-1863).
    ///
    /// An airing's listing key ends in its channel's external id
    /// (`ListingsManager.GetProgramsAsync`: `program.Id += "_" + channel.Id`),
    /// and a child's id is derived from that key. So when a channel's id
    /// changes (v1.5.2 maps an HDHomeRun channel under `hdhr_{GuideNumber}`,
    /// where earlier releases used the M3U shape), neither the id nor the
    /// programme finds its children any more: a showing cancelled by hand was
    /// scheduled again, and a showing being recorded got a second timer that
    /// started a second capture. Upstream has no such lookup, and needs none:
    /// it derives the channel item's id and its airings' key suffix from the
    /// same `ChannelInfo.Id`, so when that id changes (an M3U tuner's URL is
    /// edited, say) the channel item changes too, and the old children are on
    /// another channel. This lookup matches only what v1.5.2's change left: a
    /// child of the same series timer on the same channel at the same start,
    /// not `Completed`, whose listing key is this airing's under another
    /// channel id.
    ///
    /// A child being captured keeps its id, which the fire guards
    /// ([`FiringClaim`] and the active recordings) are keyed on. It only takes
    /// the airing's new keys, so [`refresh_timers`](Self::refresh_timers) keeps
    /// it and the next pass finds it by programme. Any other child moves to the
    /// derived id with its status, its `IsManual` flag and its own settings, and
    /// the pass goes on as though it had been found by id.
    async fn rekeyed_series_child(
        &self,
        timer: &TimerInfoDto,
    ) -> Result<Option<TimerInfoDto>, ServiceError> {
        let (Some(series_timer_id), Some(key), Some(channel)) = (
            timer.series_timer_id.as_deref(),
            timer.base.external_program_id.as_deref(),
            timer.base.external_channel_id.as_deref(),
        ) else {
            return Ok(None);
        };
        // `{listing id}_`: the key without this channel's id.
        let Some(listing) = key.strip_suffix(channel) else {
            return Ok(None);
        };
        let found = crate::dvr_repository::series_timers_at(
            &self.db,
            series_timer_id,
            timer.base.channel_id,
            timer.base.start_date,
        )
        .await?
        .into_iter()
        .filter_map(|(id, data)| {
            self.parse_stored_row::<TimerInfoDto>("FerrofinLiveTvTimers", &id, &data)
                .map(|child| (id, child))
        })
        .find(|(_, child)| {
            child
                .base
                .external_program_id
                .as_deref()
                .is_some_and(|k| k != key && k.starts_with(listing))
        });
        let Some((old_id, mut child)) = found else {
            return Ok(None);
        };
        let capturing = self.is_capturing(&old_id);
        if capturing {
            update_existing_timer_with_new_metadata(&mut child, timer);
            self.persist_timer(&child).await?;
        } else {
            self.disarm_timer(&old_id);
            child.base.id.clone_from(&timer.base.id);
            child.base.external_id.clone_from(&timer.base.external_id);
            crate::dvr_repository::rekey_timer(&self.db, &old_id, &child).await?;
            self.forget_row_state(&old_id);
        }
        tracing::debug!(
            timer_id = old_id,
            capturing,
            "live tv: a series showing follows its channel's new external id"
        );
        Ok(Some(child))
    }

    /// One guide programme by id, or `None` when it is not in the guide.
    async fn program_row(&self, id: Uuid) -> Result<Option<GuideProgramRow>, ServiceError> {
        Ok(self
            .query_program_rows(
                &InternalItemsQuery {
                    item_ids: vec![id],
                    ..InternalItemsQuery::default()
                },
                Utc::now(),
            )
            .await?
            .pop())
    }

    /// The guide programme a timer names, by its internal id or the listing
    /// provider's own — a timer created from `Timers/Defaults` carries both.
    ///
    /// Takes the shared base DTO so the single-timer and series-timer paths can
    /// both ask (`GetProgramInfoFromCache` serves both upstream).
    ///
    /// By the listing provider's id this is `GetProgramInfoFromCache(programId)`
    /// (v12.4 DefaultLiveTvService.cs:604-614): a programme's own id is derived
    /// from it (`GetInternalProgramId`), so it is one keyed read, whatever
    /// channel the timer names.
    async fn program_row_for_timer(
        &self,
        timer: &ferrofin_model::live_tv::BaseTimerInfoDto,
    ) -> Result<Option<GuideProgramRow>, ServiceError> {
        if let Some(id) = timer
            .program_id
            .as_deref()
            .and_then(|p| Uuid::parse_str(p).ok())
            && let Some(row) = self.program_row(id).await?
        {
            return Ok(Some(row));
        }
        let Some(external) = timer
            .external_program_id
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        else {
            return Ok(None);
        };
        self.program_row(internal_program_id(external)).await
    }

    /// Arms (or re-arms) the system timer behind one recording timer.
    ///
    /// Port of `TimerManager.AddOrUpdateSystemTimer`: a finished or cancelled
    /// timer arms nothing, one whose start has already passed fires now, and
    /// anything else sleeps until `StartDate - PrePaddingSeconds`.
    fn arm_timer(&self, timer: &TimerInfoDto) {
        let Some(id) = timer.base.id.clone().filter(|id| !id.is_empty()) else {
            return;
        };
        self.disarm_timer(&id);
        if matches!(
            timer.status,
            RecordingStatus::Completed | RecordingStatus::Cancelled
        ) {
            return;
        }

        let start = timer.base.start_date
            - chrono::Duration::seconds(i64::from(timer.base.pre_padding_seconds));
        let delay = (start - Utc::now())
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
        tracing::info!(
            timer_id = id,
            name = timer.base.name.as_deref().unwrap_or_default(),
            in_seconds = delay.as_secs(),
            "live tv: recording timer armed"
        );
        self.schedule_fire(id, delay);
    }

    /// Registers timer `id` as armed and spawns the task that fires it after
    /// `delay`; [`disarm_timer`](Self::disarm_timer) stops it.
    fn schedule_fire(&self, id: String, delay: std::time::Duration) {
        // The flag is registered BEFORE the task exists, so a zero-delay timer
        // cannot fire before it is observable. A fire already pending for the
        // same id is stopped, so one timer never fires twice.
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if let Some(previous) = self
            .armed_timers_lock()
            .insert(id.clone(), Arc::clone(&cancelled))
        {
            previous.store(true, Ordering::SeqCst);
        }
        self.spawn_fire(id, delay, cancelled);
    }

    /// Spawns the task that fires timer `id` after `delay`, unless `cancelled`
    /// (the flag registered for it in `armed_timers`) is set first.
    fn spawn_fire(
        &self,
        id: String,
        delay: std::time::Duration,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) {
        // Disarming sets a flag the waiting task reads; it never aborts the
        // task. A `JoinHandle::abort` would be a live hazard: by the time
        // `cancel_timer` runs, the task may already BE the capture, and killing
        // it there would strand the active recording, leave the tuner open and
        // freeze the row at `InProgress`. Cancelling a capture is
        // `cancel_recording`'s job (C# `RecordingsManager.CancelRecording`);
        // this only stops one that has not started.
        let manager = self.clone();
        // A root of its own, whoever armed it: the capture it runs logs under
        // the timer's id.
        let span = tracing::info_span!(
            parent: None,
            "dvr_recording",
            timer_id = %id,
            trigger = "schedule"
        );
        let fire = async move {
            if !delay.is_zero() {
                // A shutdown wakes the wait, so a timer due in days does not
                // keep this lifetime's manager alive until then (gl-141).
                let mut stopped = manager.stopped.subscribe();
                tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    _ = stopped.wait_for(|stopped| *stopped) => return,
                }
            }
            // The system timer is one-shot: once it has fired it is no longer
            // armed, and — crucially — cancelling the recording timer from
            // here on must stop the CAPTURE (`RecordingsManager.CancelRecording`)
            // rather than abort the task that is running it. Only this task's
            // own flag is taken out: a timer re-armed meanwhile keeps its arm.
            {
                let mut armed = manager.armed_timers_lock();
                if cancelled.load(Ordering::SeqCst)
                    || !armed
                        .get(&id)
                        .is_some_and(|flag| Arc::ptr_eq(flag, &cancelled))
                {
                    return;
                }
                armed.remove(&id);
            }
            manager.on_timer_fired(id).await;
        };
        tokio::spawn(tracing::Instrument::instrument(fire, span));
    }

    /// Cancels the pending fire of one timer (C# `TimerManager.StopTimer`).
    ///
    /// A timer that has already fired is no longer armed, so this cannot touch
    /// the capture it started.
    fn disarm_timer(&self, id: &str) {
        if let Some(cancelled) = self.armed_timers_lock().remove(id) {
            cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Cancels the pending fire of every timer (C# `TimerManager.StopTimers`).
    fn stop_timers(&self) {
        for (_, cancelled) in self.armed_timers_lock().drain() {
            cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Whether timer `id` is being captured, from the claim its fire takes
    /// ([`FiringClaim`]) until it has settled.
    fn is_capturing(&self, id: &str) -> bool {
        self.active_recordings_lock().contains_key(id)
            || self
                .firing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(id)
    }

    /// Stops a capture in flight (C# `RecordingsManager.CancelRecording`).
    fn cancel_recording(&self, timer_id: &str) {
        if let Some(recording) = self.active_recordings_lock().get(timer_id) {
            tracing::info!(timer_id, "live tv: cancelling the recording in progress");
            recording.cancel();
        }
    }

    /// Runs one fired timer.
    ///
    /// Port of `DefaultLiveTvService.OnTimerManagerTimerFired`: a programme
    /// that has already ended is dropped, one already recording is left alone,
    /// and otherwise the guide is re-read and the capture starts.
    async fn on_timer_fired(&self, timer_id: String) {
        let data = match self.stored_data(SELECT_TIMER_SQL, &timer_id).await {
            Ok(data) => {
                self.read_retry_counts_lock().remove(&timer_id);
                data
            }
            // The database closes when a server lifetime ends, so this timer
            // belongs to a host an in-process restart tore down; the new host
            // re-armed every stored timer itself, and retrying this one would
            // record the programme twice.
            Err(error) if self.db.is_closed() => {
                tracing::debug!(
                    timer_id,
                    %error,
                    "live tv: a recording timer fired after its server stopped; ignoring it"
                );
                return;
            }
            Err(error) => {
                self.retry_unread_timer(timer_id, &error);
                return;
            }
        };
        // C# `TimerManager.TimerCallback` fires nothing for a timer that has
        // gone from the store since it was armed.
        let Some(data) = data else {
            tracing::debug!(
                timer_id,
                "live tv: the fired recording timer no longer exists"
            );
            return;
        };
        // Not `parse_stored_row`: its warning may already be spent on a list
        // read, and a recording missed for a broken row must say so when it
        // is missed (once per fire).
        let timer: TimerInfoDto = match serde_json::from_str(&data) {
            Ok(timer) => timer,
            Err(error) => {
                // No retry, so `read_retry_counts` needs nothing: the read
                // above succeeded and already cleared it.
                tracing::warn!(
                    timer_id,
                    %error,
                    "live tv: the fired recording timer's stored row does not parse; the recording is missed"
                );
                return;
            }
        };
        tracing::info!(
            timer_id,
            name = timer.base.name.as_deref().unwrap_or_default(),
            "live tv: recording timer fired"
        );
        let mut info = TimerRecordingInfo::from_timer(&timer);
        match self.program_row_for_timer(&timer.base).await {
            Ok(Some(program)) => apply_program_to_recording_info(&program, &mut info),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                timer_id,
                %error,
                "live tv: cannot re-read the guide for the fired recording timer; recording with the timer's own details"
            ),
        }

        if info.recording_end_date() <= Utc::now() {
            tracing::warn!(
                timer_id,
                "live tv: the recording timer fired but the programme has already ended"
            );
            if let Err(error) = self.delete_by_id(DELETE_TIMER_SQL, &timer_id).await {
                tracing::warn!(
                    timer_id,
                    %error,
                    "live tv: deleting the ended recording timer failed"
                );
            }
            return;
        }
        // `Skipping RecordStream because it's already in progress.` A timer
        // re-armed while its capture is starting fires again (a fired timer
        // has no arm, so a guide refresh re-arms it, `save_and_rearm`), and
        // the capture registers itself only after several awaits; the claim,
        // held until `record_stream` returns, makes the check and that
        // registration one step, so a showing is never captured twice.
        let Some(_firing) = FiringClaim::take(&self.firing, &timer_id) else {
            tracing::info!(timer_id, "live tv: that recording is already in progress");
            return;
        };
        // Checked under the claim: `shutdown` either sees the claim and
        // cancels this capture, or this fire sees the flag and stands down.
        if *self.stopped.borrow() {
            tracing::debug!(
                timer_id,
                "live tv: a recording timer fired as its server stopped; ignoring it"
            );
            return;
        }
        if self.active_recordings_lock().contains_key(&timer_id) {
            tracing::info!(timer_id, "live tv: that recording is already in progress");
            return;
        }
        // `record_stream` settles the timer itself; an error here is the
        // settle failing, which is the only thing left to report.
        if let Err(error) = self.record_stream(timer, info).await {
            tracing::error!(timer_id, %error, "live tv: settling the recording timer failed");
        }
    }

    /// Fires a timer whose row could not be read once more,
    /// [`RETRY_INTERVAL_SECONDS`](crate::dvr::RETRY_INTERVAL_SECONDS) from
    /// now, up to [`MAX_RETRY_COUNT`](crate::dvr::MAX_RETRY_COUNT) failed
    /// reads in a row (the interval and count of
    /// `RecordingsManager.RecordStream`'s capture retry, counted apart from
    /// it). Once that is spent the recording is missed, but the row stays, so
    /// the next boot re-arms it. A timer armed again meanwhile (an edit, a
    /// guide refresh) keeps that arm and is not retried.
    fn retry_unread_timer(&self, timer_id: String, error: &ServiceError) {
        /// What became of the retry.
        enum Retry {
            /// Armed again for attempt `.0`, under flag `.1`.
            Scheduled(u32, Arc<AtomicBool>),
            /// Someone else armed the timer while its read was failing.
            Superseded,
            /// The budget is spent.
            Exhausted,
        }
        let retry = {
            // Checked and registered under one lock, so a concurrent re-arm
            // is never cancelled by this retry.
            let mut armed = self.armed_timers_lock();
            if armed.contains_key(&timer_id) {
                Retry::Superseded
            } else {
                let mut counts = self.read_retry_counts_lock();
                let count = counts.entry(timer_id.clone()).or_insert(0);
                if *count < crate::dvr::MAX_RETRY_COUNT {
                    *count += 1;
                    let cancelled = Arc::new(AtomicBool::new(false));
                    armed.insert(timer_id.clone(), Arc::clone(&cancelled));
                    Retry::Scheduled(*count, cancelled)
                } else {
                    counts.remove(&timer_id);
                    Retry::Exhausted
                }
            }
        };
        match retry {
            Retry::Scheduled(attempt, cancelled) => {
                tracing::warn!(
                    timer_id,
                    %error,
                    attempt,
                    retry_in_seconds = crate::dvr::RETRY_INTERVAL_SECONDS,
                    "live tv: cannot read the fired recording timer; retrying"
                );
                self.spawn_fire(
                    timer_id,
                    std::time::Duration::from_secs(
                        crate::dvr::RETRY_INTERVAL_SECONDS.unsigned_abs(),
                    ),
                    cancelled,
                );
            }
            Retry::Superseded => tracing::debug!(
                timer_id,
                %error,
                "live tv: cannot read the fired recording timer, but it has been armed again"
            ),
            Retry::Exhausted => tracing::error!(
                timer_id,
                %error,
                "live tv: cannot read the fired recording timer; the recording is missed"
            ),
        }
    }

    /// The fire path's read-retry counts, locked. The guard never spans an
    /// `.await`.
    fn read_retry_counts_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, u32>> {
        self.read_retry_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Forgets the in-memory state kept for a stored timer or series timer
    /// row: its capture and read retry counts and whether it was reported as
    /// unparseable. A cancel or a delete ends all of them.
    fn forget_row_state(&self, id: &str) {
        self.retry_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        self.read_retry_counts_lock().remove(id);
        self.conflict_retries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        for rows in self
            .unparseable_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values_mut()
        {
            rows.remove(id);
        }
    }

    /// Captures one programme.
    ///
    /// Port of `RecordingsManager.RecordStream`: open the channel, choose the
    /// recorder, register the capture and write the row, copy until the
    /// programme ends or the timer is cancelled, then close the live stream and
    /// settle the timer (retry, complete, or drop).
    /// Captures one programme, and settles the timer however it ends.
    ///
    /// Port of `RecordingsManager.RecordStream`, whose whole body is inside one
    /// try/catch: every failure — the channel gone, the tuner busy, ffmpeg
    /// missing, a database hiccup — becomes a *failed recording* that retries,
    /// never an error that silently leaves a timer armed at nothing.
    async fn record_stream(
        &self,
        timer: TimerInfoDto,
        info: TimerRecordingInfo,
    ) -> Result<(), ServiceError> {
        if self.ownership.is_some() {
            let mut connection = self.db.writer().acquire().await.map_err(db_err)?;
            if let Err(error) = ferrofin_db::cluster_livetv::expire(&mut connection).await {
                tracing::warn!(%error, "live tv: expiring stale capture ownership rows failed");
            }
        }
        // Before the tuner opens: on PostgreSQL one pod owns the recording
        // and holds its tuner (HA-07). On SQLite there is no tuner ownership to
        // claim, and the existing capture path resolves the channel itself.
        let tuner_key = if self.ownership.is_some() {
            self.capture_tuner_key(&info).await
        } else {
            None
        };
        let active = Arc::clone(&self.active_recordings);
        let firing_id = info.id.clone();
        let channel_id = info.channel_id.to_string();
        let claims = match HeldCapture::acquire(
            self.ownership.as_ref(),
            &info.id,
            Some(channel_id.as_str()),
            tuner_key.as_deref(),
            CAPTURE_CLAIM_TTL_MS,
            move || {
                if let Some(recording) = active
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&firing_id)
                {
                    recording.cancel();
                }
            },
        )
        .await?
        {
            ClaimOutcome::Acquired(claims) => {
                self.conflict_retries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&info.id);
                claims
            }
            ClaimOutcome::RecordingHeldByPeer => {
                tracing::info!(
                    timer_id = %info.id,
                    "live tv: another pod owns this recording; retrying after its lease may expire"
                );
                self.retry_capture_later(&info);
                return Ok(());
            }
            ClaimOutcome::TunerBusy => {
                tracing::info!(
                    timer_id = %info.id,
                    tuner = tuner_key.as_deref().unwrap_or_default(),
                    "live tv: the tuner is held by another capture; retrying"
                );
                self.retry_capture_later(&info);
                return Ok(());
            }
        };
        let settled = self.record_owned(timer, info, &claims).await;
        claims.release().await;
        settled
    }

    /// Schedules another attempt for a timer whose claim was refused (another
    /// pod's recording or a busy tuner), while the programme is still on.
    fn retry_capture_later(&self, info: &TimerRecordingInfo) {
        if *self.stopped.borrow() || info.recording_end_date() <= Utc::now() {
            return;
        }
        let id = info.id.clone();
        let attempt = {
            let mut retries = self
                .conflict_retries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let attempt = retries.entry(id.clone()).or_insert(0);
            *attempt = attempt.saturating_add(1);
            *attempt
        };
        let multiplier = 1_u32 << (attempt.min(5) - 1);
        let delay = CAPTURE_CONFLICT_RETRY
            .saturating_mul(multiplier)
            .min(CAPTURE_CONFLICT_RETRY_MAX);
        tracing::info!(
            timer_id = %id,
            attempt,
            retry_in = ?delay,
            "live tv: retrying the recording's capture claim"
        );
        self.schedule_fire(id, delay);
    }

    /// The tuner a capture of `info` would hold, as the ownership's tuner
    /// key: the tuner host plus the channel, so one channel on one host is one
    /// tuner and different channels on different hosts do not conflict.
    /// `None` when the channel is unknown or gone (the open itself reports
    /// that).
    async fn capture_tuner_key(&self, info: &TimerRecordingInfo) -> Option<String> {
        match crate::guide_repository::channel_stream_source(&self.db, info.channel_id).await {
            Ok(Some((_, tuner_host_id))) => Some(format!("{tuner_host_id}:{}", info.channel_id)),
            Ok(None) => None,
            Err(error) => {
                // The capture itself re-reads the channel and turns a
                // resolution or database error into the normal failed-capture
                // retry budget and backoff.
                tracing::debug!(
                    channel_id = %info.channel_id,
                    %error,
                    "live tv: cannot read the channel's tuner for the capture claim"
                );
                None
            }
        }
    }

    /// [`record_stream`](Self::record_stream) once this pod owns the capture:
    /// the claim is held until it ends.
    async fn record_owned(
        &self,
        mut timer: TimerInfoDto,
        info: TimerRecordingInfo,
        claims: &HeldCapture,
    ) -> Result<(), ServiceError> {
        let options = self.live_tv_options().await;
        let (default_target, series_path) =
            crate::dvr::recording_path(&info, &options, &self.paths.data_dir);
        let active: Vec<ActiveRecording> =
            self.active_recordings_lock().values().cloned().collect();
        let unique_target = crate::dvr::ensure_file_unique(&default_target, &info.id, &active);
        // A takeover continues the previous owner's recording file from its
        // current length instead of creating a second file.
        let (target, append, reuse_recording) = if claims.is_takeover() {
            match crate::dvr_repository::in_progress_recording_for_timer(&self.db, &info.id).await {
                Ok(Some((recording_id, path))) => (PathBuf::from(path), true, Some(recording_id)),
                Ok(None) => (unique_target, false, None),
                Err(error) => {
                    tracing::warn!(
                        timer_id = %info.id,
                        %error,
                        "live tv: cannot read the previous recording row for takeover"
                    );
                    (unique_target, false, None)
                }
            }
        } else {
            (unique_target, false, None)
        };
        // `ReportFileSystemChangeBeginning(recordingPath)`, completed once the
        // empty-file cleanup and the refresh are done (`RecordingsManager.cs:342,400`).
        let write = SelfWrite::begin(self.self_writes.as_ref(), target.to_string_lossy());

        let capture = self
            .capture(
                &mut timer,
                &info,
                &target,
                (series_path.as_deref(), &options),
                claims,
                append,
                reuse_recording,
            )
            .await;
        let (recording_id, outcome) = match capture {
            Ok(captured) => captured,
            // Nothing was ever opened or registered, so there is nothing to
            // unwind — but the timer still has to settle, or it stays armed at
            // a recording that never happens.
            Err(error) => (None, Err(error)),
        };
        // The capture's ownership was taken over while it ran: the new owner
        // settles the timer, so this pod must not clobber its state or refresh
        // the path as complete. The partial file and its recording row stay
        // for the user (and the library scan) to see.
        if claims.lost() {
            tracing::warn!(
                timer_id = %info.id,
                path = %target.display(),
                "live tv: the capture's cluster ownership was lost; leaving the timer to its new owner"
            );
            return Ok(());
        }

        // Keep side effects behind the ownership fence: re-check the token
        // before touching the target or the library path, then settle under
        // the same fence in its transaction.
        if self.ownership.is_some() {
            let mut transaction = self.db.begin_row_write().await.map_err(|error| {
                ServiceError::backend(format!("live tv settlement transaction: {error}"))
            })?;
            let owned = claims.fence(&mut transaction).await?;
            if owned {
                let _ = transaction.commit().await;
            } else {
                let _ = transaction.rollback().await;
                tracing::warn!(
                    timer_id = %info.id,
                    "live tv: recording ownership was lost before settlement; discarding it"
                );
                return Ok(());
            }
        }
        // A zero-byte file is a failed capture, not a recording.
        if crate::dvr::is_empty_file(&target).await {
            let _ = tokio::fs::remove_file(&target).await;
        }
        // `TriggerRefresh(recordingPath)`: the capture has been deregistered,
        // so the item made as it started is now complete media, and probed.
        self.refresh_recording_path(&target.to_string_lossy()).await;
        let recorded = tokio::fs::try_exists(&target).await.unwrap_or(false);
        // External post-processors must not remain inside our own-write span.
        drop(write);
        self.settle_timer(
            timer,
            &info,
            recording_id,
            &target,
            recorded,
            outcome,
            Some(claims),
        )
        .await
    }

    /// Opens the channel, registers the capture and runs the recorder,
    /// unwinding both the live stream and the registry whatever happens.
    ///
    /// Reports the recording row it created (when it got that far) and how the
    /// capture itself ended.
    #[allow(clippy::too_many_arguments)]
    async fn capture(
        &self,
        timer: &mut TimerInfoDto,
        info: &TimerRecordingInfo,
        target: &std::path::Path,
        sidecars: (Option<&std::path::Path>, &LiveTvOptions),
        claims: &HeldCapture,
        append: bool,
        reuse_recording: Option<Uuid>,
    ) -> Result<(Option<Uuid>, Result<(), ServiceError>), ServiceError> {
        // The tuner source, opened if it needs opening.
        let sources = self.get_channel_media_sources(info.channel_id).await?;
        let Some(source) = sources.into_iter().next() else {
            return Err(ServiceError::not_found(format!(
                "live tv channel {}",
                info.channel_id
            )));
        };
        let mut live_stream_id = None;
        let opened = if source.requires_opening {
            let opened = self
                .open_channel_stream(info.channel_id, source.id.as_deref())
                .await?;
            live_stream_id.clone_from(&opened.live_stream_id);
            opened
        } else {
            source
        };

        // From here on the tuner is open: every exit goes through
        // `finish_capture`, which closes it and de-registers.
        let started = self
            .start_capture(
                timer,
                info,
                target,
                &opened,
                sidecars,
                claims,
                reuse_recording,
            )
            .await;
        let (recording_id, outcome) = match started {
            // Cancelled before the first byte: there is nothing to record.
            Ok((recording_id, cancel)) if cancel.load(Ordering::SeqCst) => {
                (Some(recording_id), Ok(()))
            }
            Ok((recording_id, cancel)) => {
                // The claim may have lapsed between its last heartbeat and the
                // capture's registration: stop it now rather than write beside
                // the pod that took over.
                if claims.lost() {
                    tracing::warn!(
                        timer_id = %info.id,
                        "live tv: the capture's cluster ownership was lost; stopping it"
                    );
                    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let outcome = self
                    .run_recorder(
                        info,
                        target,
                        &opened,
                        &cancel,
                        live_stream_id.as_deref(),
                        append,
                    )
                    .await;
                (Some(recording_id), outcome)
            }
            Err(error) => (None, Err(error)),
        };
        self.finish_capture(&info.id, live_stream_id.as_deref())
            .await;
        Ok((recording_id, outcome))
    }

    /// C# `OnStarted`: the timer's record of its file, the active-recording
    /// registry and the timer's status all move together, before the first
    /// byte is written.
    ///
    /// A timer cancelled since it fired is not started: the capture answered
    /// is cancelled already. Upstream's `AddOrUpdate` puts that timer back and
    /// records it (Jellyfin bug not ported, gl-2319).
    #[allow(clippy::too_many_arguments)]
    async fn start_capture(
        &self,
        timer: &mut TimerInfoDto,
        info: &TimerRecordingInfo,
        target: &std::path::Path,
        opened: &MediaSourceInfo,
        (series, options): (Option<&std::path::Path>, &LiveTvOptions),
        claims: &HeldCapture,
        reuse_recording: Option<Uuid>,
    ) -> Result<(Uuid, Arc<std::sync::atomic::AtomicBool>), ServiceError> {
        let _ = opened;
        let recording_id = reuse_recording.unwrap_or_else(Uuid::new_v4);
        let recording =
            ActiveRecording::new(info.id.clone(), target.to_path_buf()).with_info(info.clone());
        let cancel = recording.cancellation();
        let mut transaction = self.db.begin_row_write().await.map_err(|error| {
            ServiceError::backend(format!("live tv start transaction: {error}"))
        })?;
        if !claims.fence(&mut transaction).await? {
            let _ = transaction.rollback().await;
            return Err(ServiceError::busy(
                "the recording ownership was lost before the capture started",
                1,
            ));
        }
        if reuse_recording.is_some() {
            crate::dvr_repository::reopen_recording_on(&mut transaction, recording_id, target)
                .await?;
        } else {
            crate::dvr_repository::insert_recording_on(
                &mut transaction,
                recording_id,
                info,
                target,
                recording.started_at,
            )
            .await?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| ServiceError::backend(format!("live tv start commit: {error}")))?;
        self.active_recordings_lock()
            .insert(info.id.clone(), recording);
        timer.status = RecordingStatus::InProgress;
        // After the registration, so no cancel is missed: one before this
        // write leaves it nothing to update, one after it finds the capture.
        if !crate::dvr_repository::update_uncancelled_timer(&self.db, timer).await? {
            tracing::info!(
                timer_id = info.id,
                "live tv: the timer was cancelled or removed while its recording started; not recording it"
            );
            cancel.store(true, Ordering::SeqCst);
            return Ok((recording_id, cancel));
        }
        // The recorder makes the directory upstream before `OnStarted` runs,
        // so it is made here first; failing to make it is the recorder's to
        // report.
        if let Err(error) = crate::dvr::create_target_dir(target).await {
            tracing::debug!(path = %target.display(), %error, "live tv: no recording directory yet");
        }
        // The rest of upstream's `async void OnStarted`, in its order and
        // without the recorder waiting on it: `SaveRecordingMetadata` (the
        // NFO, then the images), `CreateRecordingFolders` (which makes a first
        // recording's directory a library), then `TriggerRefresh`, which gives
        // the file its library item while it is still being written.
        let manager = self.clone();
        let started = info.clone();
        let target_path = target.to_path_buf();
        let series_path = series.map(std::path::Path::to_path_buf);
        let (save_nfo, save_images) = (options.save_recording_nfo, options.save_recording_images);
        tokio::spawn(tracing::Instrument::instrument(
            async move {
                manager
                    .save_recording_metadata(
                        &started,
                        &target_path,
                        series_path.as_deref(),
                        (save_nfo, save_images),
                    )
                    .await;
                manager.create_recording_folders().await;
                manager
                    .refresh_recording_path(&target_path.to_string_lossy())
                    .await;
            },
            tracing::info_span!(
                parent: None,
                "recording_started",
                trigger = "schedule",
                timer_id = %info.id
            ),
        ));
        // `OnStarted` ends with `EnforceKeepUpTo`, which its `async void`
        // keeps from holding the recorder up.
        let manager = self.clone();
        let series_timer_id = timer.series_timer_id.clone();
        let series = series.map(std::path::Path::to_path_buf);
        tokio::spawn(tracing::Instrument::instrument(
            async move {
                if let Err(error) = manager
                    .enforce_keep_up_to(series_timer_id.as_deref(), series.as_deref())
                    .await
                {
                    tracing::error!(%error, "live tv: error deleting the recordings past a series timer's Keep up to");
                }
            },
            tracing::info_span!(
                parent: None,
                "keep_up_to",
                trigger = "schedule",
                timer_id = %info.id
            ),
        ));
        Ok((recording_id, cancel))
    }

    /// `SaveRecordingMetadata`: the NFO, then the images, as `save` asks. A
    /// failure is logged, as its catch-all logs it: a sidecar never fails a
    /// recording, and a failed NFO leaves the images unsaved.
    async fn save_recording_metadata(
        &self,
        info: &TimerRecordingInfo,
        target: &std::path::Path,
        series: Option<&std::path::Path>,
        (save_nfo, save_images): (bool, bool),
    ) {
        if save_nfo
            && let Err(error) = crate::recording_metadata::save_recording_nfo(
                info,
                target,
                series,
                &self.release_date_format,
                Utc::now(),
            )
            .await
        {
            tracing::warn!(
                path = %target.display(),
                %error,
                "live tv: could not save the recording's NFO"
            );
            return;
        }
        if save_images {
            self.save_recording_images(info, target).await;
        }
    }

    /// `SaveRecordingImages`: the guide programme's artwork copied beside the
    /// recording ([`recording_images`](crate::recording_metadata::recording_images)),
    /// each image made local first through the remote-image cache (the
    /// download half of `ConvertImageToLocal`). A failure is logged and the
    /// next image tried, as upstream's catch around each does.
    async fn save_recording_images(&self, info: &TimerRecordingInfo, recording: &std::path::Path) {
        let (Some(program), Some(store), Some(images)) = (
            info.program_item_id,
            self.item_store.get(),
            self.images.get(),
        ) else {
            return;
        };
        let rows = match store.items.get_image_infos(program).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(item_id = %program, %error, "live tv: could not read the programme images to save beside the recording");
                return;
            }
        };
        let chosen =
            crate::recording_metadata::recording_images(recording, info.is_program_series, &rows);
        for (image, name) in chosen {
            // A Live TV row holds what a guide supplied, so its local file is
            // read only in the metadata directory; upstream copies any.
            let local = if !image.is_local_file() {
                match images.providers.cached_remote_image(&image.path).await {
                    // Upstream's `ConvertImageToLocal` answers null here.
                    Err(ServiceError::NotFound(_)) => {
                        tracing::debug!(
                            item_id = %program,
                            image_type = ?image.image_type,
                            "live tv: no image to save beside the recording: Schedules Direct must not be asked for it"
                        );
                        continue;
                    }
                    cached => cached.map_err(|error| error.to_string()),
                }
            } else if ferrofin_traits::options::live_tv_image_is_internal(
                &image.path,
                &self.paths.metadata_dir.resolve(),
            )
            .await
            {
                Ok(image.path.clone())
            } else {
                Err("its file is outside the metadata directory".to_owned())
            };
            let local = match local {
                Ok(local) => local,
                Err(error) => {
                    tracing::warn!(
                        item_id = %program,
                        image_type = ?image.image_type,
                        %error,
                        "live tv: could not make a programme image local to save beside the recording"
                    );
                    continue;
                }
            };
            if let Err(error) =
                crate::recording_metadata::copy_recording_image(std::path::Path::new(&local), &name)
                    .await
            {
                tracing::warn!(
                    path = %name.display(),
                    image_type = ?image.image_type,
                    %error,
                    "live tv: could not copy a programme image beside the recording"
                );
            }
        }
    }

    /// Runs the recorder upstream's `GetRecorder` would have chosen.
    #[allow(clippy::too_many_arguments)]
    async fn run_recorder(
        &self,
        info: &TimerRecordingInfo,
        target: &std::path::Path,
        opened: &MediaSourceInfo,
        cancel: &std::sync::atomic::AtomicBool,
        live_stream_id: Option<&str>,
        append: bool,
    ) -> Result<(), ServiceError> {
        let _ = live_stream_id;
        // C# reads the buffered copy through the direct-stream provider rather
        // than back out over HTTP; the buffer file IS that provider here, and
        // a reader that joins a stream someone is already watching starts near
        // the live edge rather than replaying the backlog into the recording
        // (`LiveStream.GetStream`'s tail seek).
        let unique_id = opened
            .path
            .as_deref()
            .and_then(|p| p.split("/LiveTv/LiveStreamFiles/").nth(1))
            .and_then(|rest| rest.split('/').next())
            .map(ToOwned::to_owned);
        let buffer = match unique_id {
            Some(unique_id) => self.get_live_stream_file(&unique_id).await?,
            None => None,
        };
        let input = match buffer {
            Some(file) => RecordingInput::Buffer {
                path: file.path,
                opened_at: file.opened_at,
            },
            None => RecordingInput::Url {
                url: opened.path.clone().unwrap_or_default(),
                headers: opened.required_http_headers.clone(),
            },
        };

        let duration = (info.recording_end_date() - Utc::now())
            .to_std()
            .unwrap_or(std::time::Duration::ZERO);
        tracing::info!(
            timer_id = info.id,
            path = %target.display(),
            minutes = duration.as_secs() / 60,
            "live tv: recording started"
        );

        match RecorderKind::choose(opened) {
            RecorderKind::Direct => {
                crate::dvr::record_direct_with(
                    self.tuner_source.as_ref(),
                    &input,
                    target,
                    duration,
                    cancel,
                    append,
                )
                .await
            }
            RecorderKind::Encoded => match self.encoder.as_ref() {
                Some(encoder) => {
                    crate::dvr::record_encoded_with(
                        &encoder.encoder_path(),
                        opened,
                        &input,
                        target,
                        duration,
                        cancel,
                        append,
                    )
                    .await
                }
                None => Err(ServiceError::backend(
                    "this source needs remuxing to record, and no media encoder is configured"
                        .to_owned(),
                )),
            },
        }
    }

    /// Releases everything a capture held, however it ended.
    async fn finish_capture(&self, timer_id: &str, live_stream_id: Option<&str>) {
        if let Some(live_stream_id) = live_stream_id {
            // Logged and swallowed: the recording is what matters, and the
            // stream is torn down either way.
            if let Err(error) = self.close_channel_stream(live_stream_id).await {
                tracing::error!(%error, "live tv: closing the recording's live stream failed");
            }
        }
        self.active_recordings_lock().remove(timer_id);
    }

    /// Decides what a finished capture leaves behind: a retry, a completed
    /// recording, or nothing.
    ///
    /// Port of the tail of `RecordingsManager.RecordStream`, but a cancelled
    /// timer is never scheduled again and its `Cancelled` row stays, where
    /// upstream's retry and delete ignore a cancel that beat them (gl-2319).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn settle_timer(
        &self,
        mut timer: TimerInfoDto,
        info: &TimerRecordingInfo,
        recording_id: Option<Uuid>,
        target: &std::path::Path,
        recorded: bool,
        outcome: Result<(), ServiceError>,
        claims: Option<&HeldCapture>,
    ) -> Result<(), ServiceError> {
        let failed = outcome.is_err();
        if let Err(error) = outcome {
            tracing::error!(timer_id = info.id, %error, "live tv: the capture ended in error");
        }

        let retries = {
            let mut counts = self
                .retry_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *counts.entry(info.id.clone()).or_insert(0)
        };
        let mut transaction = self.db.begin_row_write().await.map_err(|error| {
            ServiceError::backend(format!("live tv settlement transaction: {error}"))
        })?;
        // The settlement is fenced on the recording ownership token inside the
        // same transaction: a new owner's takeover waits for this commit, and
        // a zombie whose token moved writes nothing.
        if let Some(claims) = claims
            && !claims.fence(&mut transaction).await?
        {
            let _ = transaction.rollback().await;
            tracing::warn!(
                timer_id = %info.id,
                "live tv: recording ownership was lost before settlement; discarding it"
            );
            return Ok(());
        }
        if failed && Utc::now() < info.end_date && retries < crate::dvr::MAX_RETRY_COUNT {
            // Try again shortly, without the pre-padding that has already
            // elapsed (C# `RetryIntervalSeconds`).
            let mut retry = timer.clone();
            retry.status = RecordingStatus::New;
            retry.base.pre_padding_seconds = 0;
            retry.base.start_date =
                Utc::now() + chrono::Duration::seconds(crate::dvr::RETRY_INTERVAL_SECONDS);
            if crate::dvr_repository::update_uncancelled_timer_on(&mut transaction, &retry).await? {
                // The failed attempt's row goes: upstream has no row at all
                // until the recording is in the library, and a fileless
                // "recording" per retry would fill the client's list with ten
                // ghosts.
                if let Some(recording_id) = recording_id {
                    crate::dvr_repository::delete_recording_on(&mut transaction, recording_id)
                        .await?;
                }
                transaction.commit().await.map_err(db_err)?;
                self.retry_counts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(info.id.clone(), retries + 1);
                self.arm_timer(&retry);
                return Ok(());
            }
            // Cancelled meanwhile: it settles as a capture that was stopped.
        }

        self.retry_counts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&info.id);
        match (recorded, recording_id) {
            (true, Some(recording_id)) => {
                let path = target.display().to_string();
                crate::dvr_repository::finish_recording_on(
                    &mut transaction,
                    recording_id,
                    RecordingStatus::Completed,
                    Some(path.as_str()),
                )
                .await?;
                timer.status = RecordingStatus::Completed;
                // Written over a cancel too, as upstream: a capture that was
                // stopped is a finished recording, and arms nothing.
                crate::dvr_repository::upsert_timer_on(&mut transaction, &timer, false).await?;
                transaction.commit().await.map_err(db_err)?;
                tracing::info!(timer_id = info.id, path = %target.display(), "live tv: recording completed");
                // Jellyfin v12.4 RecordingsManager.RecordStream calls
                // PostProcessRecording only after retaining the capture and
                // persisting Completed. A script failure must not retry capture
                // or remove an otherwise successful recording.
                let options = self.live_tv_options().await;
                match crate::recording_postprocess::run(&options, target).await {
                    Ok(Some(status)) => {
                        tracing::info!(
                            timer_id = info.id,
                            exit_code = status.code(),
                            "live tv: recording post-processing completed"
                        );
                        // The processor may replace the file, changing codecs or duration.
                        // Recording libraries need not have a filesystem watcher enabled.
                        self.refresh_recording_path(&target.to_string_lossy()).await;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::error!(timer_id = info.id, path = %target.display(), %error, "live tv: recording post-processing failed");
                    }
                }
            }
            // Nothing was captured: the row and the timer both go, as upstream
            // deletes a timer whose file never appeared. A `Cancelled` one
            // stays: without its mark the next guide refresh would schedule
            // that showing again.
            (_, recording_id) => {
                if let Some(recording_id) = recording_id {
                    crate::dvr_repository::delete_recording_on(&mut transaction, recording_id)
                        .await?;
                }
                sql::query(DELETE_UNCANCELLED_TIMER_SQL)
                    .bind(&info.id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(db_err)?;
                transaction.commit().await.map_err(db_err)?;
                self.forget_row_state(&info.id);
            }
        }
        Ok(())
    }

    /// Port of `RecordingsManager.EnforceKeepUpTo`: once a series timer's
    /// recording has started, its oldest finished recordings past the series
    /// timer's `KeepUpTo` are deleted, the one starting counted among those
    /// kept (`Skip(KeepUpTo - 1)`); then the oldest files in the series'
    /// folder past it. A file being recorded is never one of them, and the
    /// library's delete of a video leaves its folder while a capture is
    /// written there.
    async fn enforce_keep_up_to(
        &self,
        series_timer_id: Option<&str>,
        series_path: Option<&std::path::Path>,
    ) -> Result<(), ServiceError> {
        let (Some(series_timer_id), Some(series_path)) = (
            series_timer_id.filter(|id| !id.trim().is_empty()),
            series_path.filter(|path| !path.as_os_str().to_string_lossy().trim().is_empty()),
        ) else {
            return Ok(());
        };
        let Some(series_timer) = self.get_series_timer(series_timer_id).await? else {
            return Ok(());
        };
        let Some(keep) = series_timer
            .keep_up_to
            .checked_sub(1)
            .and_then(|keep| usize::try_from(keep).ok())
        else {
            return Ok(());
        };
        if *self.stopped.borrow() {
            return Ok(());
        }
        let _one_pass = self.keep_up_to_lock.lock().await;
        if *self.stopped.borrow() {
            return Ok(());
        }

        // A finished timer's file (upstream's `TimerInfo.RecordingPath`) is on
        // its recording row, the newest row first.
        let mut recording_paths: HashMap<String, String> = HashMap::new();
        let completed = ferrofin_model::live_tv::RecordingQuery {
            status: Some(RecordingStatus::Completed),
            ..ferrofin_model::live_tv::RecordingQuery::default()
        };
        for row in crate::dvr_repository::recording_rows(&self.db, &completed).await? {
            if let (Some(timer_id), Some(path)) = (
                row.timer_id,
                row.path.filter(|path| !path.trim().is_empty()),
            ) {
                recording_paths.entry(timer_id).or_insert(path);
            }
        }
        let mut finished = Vec::new();
        for timer in self.all_timers().await? {
            let of_series = timer
                .series_timer_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(series_timer_id));
            if timer.status != RecordingStatus::Completed || !of_series {
                continue;
            }
            let Some(id) = timer.base.id else { continue };
            let Some(path) = recording_paths.remove(&id) else {
                continue;
            };
            if file_exists(&path).await {
                finished.push((timer.base.end_date, id, path));
            }
        }
        // `OrderByDescending(EndDate)`, a stable sort as LINQ's is.
        finished.sort_by_key(|(end_date, ..)| std::cmp::Reverse(*end_date));
        for (_, timer_id, path) in finished.into_iter().skip(keep) {
            if *self.stopped.borrow() {
                return Ok(());
            }
            if self.paths_being_recorded().contains(&path) {
                continue;
            }
            // The span's `timer_id` is the capture starting, so the deleted
            // recording is named by its file alone.
            match self.delete_library_item_for_timer(&timer_id, &path).await {
                Ok(()) => tracing::info!(
                    path,
                    "live tv: deleted a recording past its series timer's Keep up to"
                ),
                Err(error) => {
                    tracing::error!(path, %error, "live tv: error deleting a recording");
                }
            }
        }

        match self.recording_library.get() {
            Some(library) => {
                self.enforce_keep_up_to_in_folder(library.as_ref(), series_path, keep)
                    .await
            }
            None => Ok(()),
        }
    }

    /// `EnforceKeepUpTo`'s pass over the series folder: its files that exist,
    /// newest `DateCreated` first, past the first `keep`, go with their items.
    async fn enforce_keep_up_to_in_folder(
        &self,
        library: &dyn RecordingLibrary,
        series_path: &std::path::Path,
        keep: usize,
    ) -> Result<(), ServiceError> {
        let Some(series) = library
            .find_by_path(&series_path.to_string_lossy(), true)
            .await?
        else {
            return Ok(());
        };
        let mut files = Vec::new();
        for (id, path) in library.files_under(series).await? {
            if file_exists(&path).await {
                files.push((id, path));
            }
        }
        for (id, path) in files.into_iter().skip(keep) {
            if self.paths_being_recorded().contains(&path) {
                continue;
            }
            // A recording is that item: its row goes with it, as a library
            // delete's `forget_recordings`.
            let deleted = match library.delete_item(id).await {
                Ok(()) => crate::dvr_repository::delete_recordings_at(&self.db, &path).await,
                Err(error) => Err(error),
            };
            match deleted {
                Ok(()) => tracing::info!(
                    item_id = %id,
                    path,
                    "live tv: deleted a series recording past its series timer's Keep up to"
                ),
                Err(error) => {
                    tracing::error!(item_id = %id, path, %error, "live tv: error deleting an item");
                }
            }
        }
        Ok(())
    }

    /// Port of `RecordingsManager.DeleteLibraryItemForTimer`: the library
    /// item at a finished timer's file goes with the file, else the file
    /// alone; then its recording rows and the timer.
    async fn delete_library_item_for_timer(
        &self,
        timer_id: &str,
        path: &str,
    ) -> Result<(), ServiceError> {
        let library = self.recording_library.get();
        let item = match library {
            Some(library) => library.find_by_path(path, false).await?,
            None => None,
        };
        match (library, item) {
            (Some(library), Some(item)) => library.delete_item(item).await?,
            _ => {
                if file_exists(path).await {
                    tokio::fs::remove_file(path).await.map_err(|error| {
                        ServiceError::from(crate::error::LiveTvError::io(
                            format!("delete {path}"),
                            error,
                        ))
                    })?;
                }
            }
        }
        crate::dvr_repository::delete_recordings_at(&self.db, path).await?;
        // `TimerManager.Delete`: the row, and any fire still armed.
        self.disarm_timer(timer_id);
        self.delete_by_id(DELETE_TIMER_SQL, timer_id).await
    }

    /// The open-live-stream map, locked. The guard never spans an `.await`.
    fn live_streams_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LiveStreamHandle>> {
        self.live_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The tuner host with this id.
    ///
    /// A channel outlives its deleted host until the guide refresh prunes it
    /// (migration 0046), and opening it meanwhile is upstream's
    /// `DefaultLiveTvService.GetChannelStream` finding no host:
    /// `ResourceNotFoundException("Tuner not found.")`, a 404.
    async fn tuner_host(&self, id: &str) -> Result<TunerHostInfo, ServiceError> {
        self.get_tuner_hosts()
            .await?
            .into_iter()
            .find(|t| t.id.as_deref() == Some(id))
            .ok_or_else(|| ServiceError::not_found("Tuner not found."))
    }

    /// The registered host that owns this tuner row.
    ///
    /// `TunerHostManager` only ever holds rows whose `Type` a registered host
    /// claims — [`LiveTvManager::save_tuner_host`] rejects the rest — so a miss
    /// here means the row predates the check or names a host that has been
    /// removed. Reporting it as not-found beats silently streaming it as M3U.
    fn host_for(
        &self,
        tuner: &TunerHostInfo,
    ) -> Result<&Arc<dyn crate::tuner_host::TunerHost>, ServiceError> {
        // No "m3u" default here either: `save_tuner_host` rejects a row whose
        // `Type` names no registered host, so a stored row always has one, and
        // guessing on the playback path would send an HDHomeRun row down the
        // M3U arm. `refresh_guide` reads the same field the same way.
        let type_id = tuner.type_.as_deref().unwrap_or_default();
        crate::tuner_host::find_host(&self.hosts, type_id)
            .ok_or_else(|| ServiceError::not_found(format!("tuner host type {type_id}")))
    }

    /// Starts the live stream the host chose, buffering it when it can be
    /// shared, and rewrites `source` to point at whatever a client should read.
    ///
    /// The three arms are upstream's three: `HdHomerunUdpStream` (which always
    /// buffers — there is no URL a client could read instead, only datagrams
    /// this server is receiving), `SharedHttpStream` (one tuner connection
    /// feeding every consumer through the temp file), and the bare `LiveStream`
    /// pass-through for a tuner whose stream cannot be shared.
    async fn start_live_stream(
        &self,
        kind: &crate::tuner_host::ChannelStreamKind,
        tuner: &TunerHostInfo,
        path: &str,
        source: &mut MediaSourceInfo,
    ) -> Result<
        (
            String,
            chrono::DateTime<Utc>,
            Arc<std::sync::atomic::AtomicBool>,
            LiveStreamKind,
        ),
        ServiceError,
    > {
        // A buffered stream is served from the local API URL, resolved before
        // the buffer opens so a failure leaves no buffer running unregistered.
        let opened = match kind {
            crate::tuner_host::ChannelStreamKind::LegacyUdp(plan) => {
                let base_url = self.local_api_url().await?;
                let transcode_dir = self.transcode_dir().await?;
                Some((
                    crate::hdhomerun::udp_stream::open_legacy_udp_stream(
                        plan,
                        &transcode_dir,
                        rand_lockkey(),
                    )
                    .await?,
                    base_url,
                ))
            }
            crate::tuner_host::ChannelStreamKind::Http => {
                let share = tuner.allow_stream_sharing
                    && source.protocol == MediaProtocol::Http
                    && !source.requires_looping
                    && self.can_share_stream(path, source).await;
                if share {
                    let base_url = self.local_api_url().await?;
                    let transcode_dir = self.transcode_dir().await?;
                    Some((
                        crate::stream::open_shared_http_stream(
                            self.tuner_source.as_ref(),
                            path,
                            &source.required_http_headers,
                            &transcode_dir,
                        )
                        .await?,
                        base_url,
                    ))
                } else {
                    None
                }
            }
        };

        let Some((opened, base_url)) = opened else {
            // The pass-through stream: nothing is buffered and the media source
            // keeps the tuner URL (C# bare `LiveStream`).
            return Ok((
                Uuid::new_v4().simple().to_string(),
                Utc::now(),
                Arc::new(std::sync::atomic::AtomicBool::new(true)),
                LiveStreamKind::Direct,
            ));
        };

        // Every consumer now reads the one buffered copy, not the tuner
        // (C# `SharedHttpStream.Open`).
        source.path = Some(format!(
            "{base_url}/LiveTv/LiveStreamFiles/{}/stream.{LIVE_STREAM_BUFFER_CONTAINER}",
            opened.unique_id
        ));
        source.protocol = MediaProtocol::Http;
        source.container = Some(LIVE_STREAM_BUFFER_CONTAINER.to_owned());
        Ok((
            opened.unique_id,
            opened.opened_at,
            opened.alive,
            LiveStreamKind::Shared {
                temp_path: opened.temp_path,
                task: opened.task,
            },
        ))
    }

    /// The per-source stamp `LiveTvMediaSourceProvider.GetMediaSourcesInternal`
    /// applies to every Live TV source it lists. An opened one keeps its own
    /// `BufferMs`: the open and its probe were the wait.
    fn stamp_source(source: &mut MediaSourceInfo) {
        source.type_ = MediaSourceType::Default;
        if source.buffer_ms.is_none() {
            source.buffer_ms = Some(DEFAULT_LIVE_STREAM_BUFFER_MS);
        }
    }

    /// Joins an open, shareable stream on `stream_id`, returning its media
    /// source once the consumer count has been raised.
    fn join_open_stream(&self, stream_id: &str) -> Option<MediaSourceInfo> {
        let mut open = self.live_streams_lock();
        let entry = open.values_mut().find(|entry| {
            entry.is_sharing()
                && entry
                    .original_stream_id
                    .as_deref()
                    .is_some_and(|original| original.eq_ignore_ascii_case(stream_id))
        })?;
        entry.consumer_count += 1;
        // The stored source is the one handed out at open time, i.e. before the
        // media-source manager probed it (C# hands back the same object the
        // probe mutated). The joiner's probe is a cache hit, so the two end up
        // reporting the same streams.
        tracing::info!(
            stream_id,
            consumers = entry.consumer_count,
            "live tv: joined an open live stream"
        );
        Some(entry.media_source.clone())
    }

    /// Rejects an open that would exceed the tuner host's simultaneous-stream
    /// limit (C# `M3UTunerHost.GetChannelStream`'s `LiveTvConflictException`).
    fn enforce_tuner_count(
        &self,
        tuner_host_id: &str,
        tuner_count: i32,
    ) -> Result<(), ServiceError> {
        if tuner_count <= 0 {
            return Ok(());
        }
        let open = self.live_streams_lock();
        // A stream whose tuner has already hung up occupies nothing: its
        // buffer is gone and no consumer can join it. Upstream counts those
        // too, and so runs out of tuners it is not using.
        // `string.Equals(i.TunerHostId, tunerHostId, OrdinalIgnoreCase)`, so a
        // stream opened before its host was re-posted in another case counts.
        let in_use = open
            .values()
            .filter(|entry| {
                entry.is_sharing()
                    && entry
                        .tuner_host_id
                        .as_deref()
                        .is_some_and(|id| eq_ordinal_ignore_case(id, tuner_host_id))
            })
            .count();
        if i64::try_from(in_use).unwrap_or(i64::MAX) >= i64::from(tuner_count) {
            return Err(ServiceError::Conflict(
                "M3U simultaneous stream limit has been reached.".to_owned(),
            ));
        }
        Ok(())
    }

    /// Whether the tuner's HTTP stream may be shared between consumers: the
    /// URL's extension decides, and a URL without one is settled by a `HEAD`
    /// probe of the `Content-Type` (C# `M3UTunerHost.GetChannelStream`).
    async fn can_share_stream(&self, path: &str, source: &MediaSourceInfo) -> bool {
        match crate::stream::extension_can_share(path) {
            Some(can_share) => can_share,
            None => self
                .tuner_source
                .content_type(path, &source.required_http_headers)
                .await
                .is_some_and(|content_type| crate::stream::mime_type_can_share(&content_type)),
        }
    }

    /// The directory a shared live stream's buffer is written to, prepared on
    /// the blocking pool: the preparation walks the whole transcode tree.
    async fn transcode_dir(&self) -> Result<PathBuf, ServiceError> {
        let path = self.paths.transcode_dir.resolve();
        if path.as_os_str().is_empty() {
            return Err(ServiceError::Backend(
                "live tv transcode path not wired".to_owned(),
            ));
        }
        ferrofin_traits::system::prepare_transcode_directory_off_runtime(path).await
    }

    /// The API base URL a live stream's buffered file is served from.
    async fn local_api_url(&self) -> Result<String, ServiceError> {
        self.local_api
            .get()
            .ok_or_else(|| ServiceError::Backend("live tv local api url not wired".to_owned()))?
            .get_api_url_for_local_access()
            .await
    }

    /// Reads the `Id` and JSON `Data` columns across all rows of `sql` (over
    /// `table`), deserializing each and skipping a row that does not parse.
    async fn json_list<T: DeserializeOwned>(
        &self,
        table: &'static str,
        sql: &'static str,
    ) -> Result<Vec<T>, ServiceError> {
        let rows = sql::query(sql)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                self.parse_stored_row(
                    table,
                    r.get::<String, _>("Id").as_str(),
                    r.get::<String, _>("Data").as_str(),
                )
            })
            .collect())
    }

    /// Reads and deserializes a single JSON `Data` column of `table` by id; a
    /// row that does not parse reads as absent.
    async fn json_get<T: DeserializeOwned>(
        &self,
        table: &'static str,
        sql: &'static str,
        id: &str,
    ) -> Result<Option<T>, ServiceError> {
        Ok(self
            .stored_data(sql, id)
            .await?
            .and_then(|d| self.parse_stored_row(table, id, &d)))
    }

    /// Reads a single JSON `Data` column by id, unparsed.
    async fn stored_data(
        &self,
        sql: &'static str,
        id: &str,
    ) -> Result<Option<String>, ServiceError> {
        sql::query_scalar(sql)
            .bind(id)
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)
    }

    /// Deserializes one stored `Data` blob, reporting a row that does not
    /// parse rather than letting it vanish (C# `ItemDataProvider` logs "Error
    /// deserializing" for a store that does not parse).
    ///
    /// The readers run per request, so a broken row is a `warn` the first time
    /// it is seen and a `debug` while it stays broken; once it parses again,
    /// breaking it again is reported again.
    fn parse_stored_row<T: DeserializeOwned>(
        &self,
        table: &'static str,
        row_id: &str,
        data: &str,
    ) -> Option<T> {
        let parsed = serde_json::from_str(data);
        let mut reported = self
            .unparseable_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match parsed {
            Ok(value) => {
                if let Some(rows) = reported.get_mut(table) {
                    rows.remove(row_id);
                }
                Some(value)
            }
            Err(error) => {
                let first = reported.entry(table).or_default().insert(row_id.to_owned());
                drop(reported);
                if first {
                    tracing::warn!(
                        table,
                        row_id,
                        %error,
                        "live tv: a stored row does not parse; skipping it until it is fixed"
                    );
                } else {
                    tracing::debug!(
                        table,
                        row_id,
                        %error,
                        "live tv: a stored row does not parse; skipping it"
                    );
                }
                None
            }
        }
    }

    /// Runs a `DELETE … WHERE "Id" = ?1` statement over a timer or series
    /// timer row, and forgets the in-memory state kept for that row.
    async fn delete_by_id(&self, sql: &'static str, id: &str) -> Result<(), ServiceError> {
        sql::query(sql)
            .bind(id)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        self.forget_row_state(id);
        Ok(())
    }
}

/// `File.Exists`: a file is there, following links; a directory is not.
async fn file_exists(path: &str) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

/// The guide query a series timer's fan-out runs (`GetTimersForSeries`): the
/// airings not over yet, by the listings series id or, when the listings
/// carry none, by title, on the series timer's channel unless it records any
/// channel.
fn series_programs_query(stored: &StoredSeriesTimer, now: DateTime<Utc>) -> InternalItemsQuery {
    let series_id = stored
        .series_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut query = InternalItemsQuery {
        min_end_date: Some(now),
        external_series_id: series_id.map(str::to_owned),
        order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
        ..InternalItemsQuery::default()
    };
    if series_id.is_none() {
        query.name.clone_from(&stored.dto.base.name);
    }
    if !stored.dto.record_any_channel {
        query.channel_ids = vec![stored.dto.base.channel_id];
    }
    query
}

/// The statement [`FerrofinLiveTvManager::query_program_rows`] runs for
/// `query`: [`PROGRAM_SELECT`] with its filters, order and page. Each guide row
/// is joined to the programme item the guide refresh stores under its id, which
/// the order reads as upstream's `ApplyOrder` reads the `LiveTvProgram` items.
fn program_rows_query(
    query: &InternalItemsQuery,
    now: DateTime<Utc>,
    restrictions: UserRestrictions<'_>,
) -> QueryBuilder<'static> {
    let mut qb = QueryBuilder::new(PROGRAM_SELECT);
    qb.push(r#" LEFT JOIN "BaseItems" item ON item."Id" = p."Id""#);
    push_program_filters(&mut qb, query, now, restrictions);
    push_program_order(&mut qb, query);
    push_program_paging(&mut qb, query.limit, query.start_index.unwrap_or(0));
    qb
}

/// Emits `WHERE` for the first predicate of a query and `AND` for each one
/// after it.
fn push_separator(qb: &mut QueryBuilder<'_>, first: &mut bool) {
    qb.push(if *first { " WHERE " } else { " AND " });
    *first = false;
}

/// Pushes the `WHERE` clause of a program query onto `qb`.
///
/// Port of the program-relevant arms of C#
/// `BaseItemRepository.TranslateQuery`: the channel scope, the start/end date
/// window (with `HasAired` *overriding* the end-date bounds exactly as upstream
/// does), the airing flag, the exact-name scope `librarySeriesId` sets, and the
/// genre scopes, by name and by id.
///
/// The classification flags (`IsMovie`/`IsSeries`/`IsNews`/`IsKids`/`IsSports`)
/// match the columns the guide refresh derives per listings provider:
/// `IsMovie`/`IsSeries` each their own, and `IsNews`/`IsKids`/`IsSports` as
/// upstream's tags, any one of the `true` ones and none of the `false` ones.
/// `SeriesTimerId` never reaches this builder: `get_programs` answers it with
/// the empty result upstream returns when the series-timer scope cannot be
/// built.
///
/// `restrictions` are the user's parental restrictions, from
/// [`FerrofinLiveTvManager::user_restrictions`].
fn push_program_filters(
    qb: &mut QueryBuilder<'_>,
    query: &InternalItemsQuery,
    now: DateTime<Utc>,
    restrictions: UserRestrictions<'_>,
) {
    let mut first = true;
    let now_db = datetime_to_db(now);

    if !query.item_ids.is_empty() {
        push_separator(qb, &mut first);
        qb.push(r#"p."Id" IN ("#);
        let mut list = qb.separated(",");
        for id in ferrofin_db::padded_in_list(&query.item_ids) {
            list.push_bind(guid_to_db(*id));
        }
        qb.push(")");
    }

    if !query.channel_ids.is_empty() {
        push_separator(qb, &mut first);
        qb.push(r#"p."ChannelId" IN ("#);
        let mut list = qb.separated(",");
        for id in ferrofin_db::padded_in_list(&query.channel_ids) {
            list.push_bind(guid_to_db(*id));
        }
        qb.push(")");
    }

    // C# `HasAired` *replaces* the end-date bound rather than intersecting it.
    let (mut min_end, mut max_end) = (query.min_end_date, query.max_end_date);
    match query.has_aired {
        Some(true) => max_end = Some(now),
        Some(false) => min_end = Some(now),
        None => {}
    }
    for (column, op, bound) in [
        (r#"p."StartDate""#, " >= ", query.min_start_date),
        (r#"p."StartDate""#, " <= ", query.max_start_date),
        (r#"p."EndDate""#, " >= ", min_end),
        (r#"p."EndDate""#, " <= ", max_end),
    ] {
        if let Some(bound) = bound {
            push_separator(qb, &mut first);
            qb.push(column).push(op).push_bind(datetime_to_db(bound));
        }
    }

    if let Some(is_airing) = query.is_airing {
        push_separator(qb, &mut first);
        if is_airing {
            qb.push(r#"(p."StartDate" <= "#)
                .push_bind(now_db.clone())
                .push(r#" AND p."EndDate" >= "#)
                .push_bind(now_db)
                .push(")");
        } else {
            // Not on now: `StartDate > now || EndDate < now`, as v12.2's
            // `TranslateQuery` has it since jellyfin/jellyfin#17588.
            qb.push(r#"(p."StartDate" > "#)
                .push_bind(now_db.clone())
                .push(r#" OR p."EndDate" < "#)
                .push_bind(now_db)
                .push(")");
        }
    }

    if let Some(series_id) = query
        .external_series_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        // `InternalItemsQuery.ExternalSeriesId` — the listings series id a
        // series timer's fan-out queries the guide with
        // (`DefaultLiveTvService.GetTimersForSeries`, v10.11.8
        // DefaultLiveTvService.cs:808).
        push_separator(qb, &mut first);
        qb.push(r#"p."ExternalSeriesId" = "#)
            .push_bind(series_id.to_owned());
    }

    if let Some(name) = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        // Upstream compares the item's CleanName with `GetCleanValue(name)`
        // (`TranslateQuery.cs:476-477`). SQLite's guide cache has no cleaned
        // column, so the title is cleaned here, as the genres are below. On
        // PostgreSQL both are read from their clean columns (`live_tv_clean`).
        push_separator(qb, &mut first);
        qb.push(r#"ferrofin_clean_value(p."Title") = "#)
            .push_bind(ferrofin_util::string_extensions::get_clean_value(name));
    }

    for (column, wanted) in [
        (r#"p."IsMovie""#, query.is_movie),
        (r#"p."IsSeries""#, query.is_series),
    ] {
        if let Some(wanted) = wanted {
            push_separator(qb, &mut first);
            qb.push(column).push(" = ").push_bind(wanted);
        }
    }

    push_program_tags(qb, query, &mut first);
    push_program_genres(qb, query, &mut first);

    if let Some(restrictions) = restrictions {
        push_separator(qb, &mut first);
        crate::guide_repository::push_item_restrictions(qb, r#"p."Id""#, restrictions);
    }
}

/// Pushes the `IsNews`/`IsKids`/`IsSports` scopes of a program query. They are
/// tag sugar upstream (v12.4 `TranslateQuery.cs:224-258`): a programme carries
/// ANY of the `true` flags' tags (`:665-670`) and none of the `false` ones'
/// (`:672-677`).
fn push_program_tags(qb: &mut QueryBuilder<'_>, query: &InternalItemsQuery, first: &mut bool) {
    let tags = [
        (r#"p."IsNews""#, query.is_news),
        (r#"p."IsKids""#, query.is_kids),
        (r#"p."IsSports""#, query.is_sports),
    ];
    // Bound, not literal: SQLite rates `= 1`/`= 0` likelier true than `= ?`,
    // which moves the plans the_category_flags_keep_the_guide_plans pins.
    if tags.iter().any(|(_, wanted)| *wanted == Some(true)) {
        push_separator(qb, first);
        qb.push("(");
        let mut any = qb.separated(" OR ");
        for (column, _) in tags.iter().filter(|(_, wanted)| *wanted == Some(true)) {
            any.push(*column)
                .push_unseparated(" = ")
                .push_bind_unseparated(true);
        }
        qb.push(")");
    }
    for (column, _) in tags.iter().filter(|(_, wanted)| *wanted == Some(false)) {
        push_separator(qb, first);
        qb.push(*column).push(" = ").push_bind(false);
    }
}

/// Pushes the genre scopes of a program query: by name and by id, each
/// keeping the airings with any one of the requested genres.
fn push_program_genres(qb: &mut QueryBuilder<'_>, query: &InternalItemsQuery, first: &mut bool) {
    if !query.genres.is_empty() {
        // `Genres` holds the XMLTV `<category>` list as a JSON array; upstream
        // matches any one of the requested genres by clean value
        // (`TranslateQuery.cs:658-662`).
        push_separator(qb, first);
        qb.push(
            r#"EXISTS (SELECT 1 FROM json_each(p."Genres") WHERE ferrofin_clean_value("value") IN ("#,
        );
        let mut list = qb.separated(",");
        for genre in ferrofin_db::padded_in_list(&query.genres) {
            list.push_bind(ferrofin_util::string_extensions::get_clean_value(genre));
        }
        qb.push("))");
    }

    if !query.genre_ids.is_empty() {
        // `WhereReferencedItem(Genre, GenreIds)` (v12.4 TranslateQuery.cs:653-656,
        // JellyfinQueryHelperExtensions.cs:130-152): the airings whose stored
        // item has a genre value equal to the clean name of a referenced item.
        // The guide refresh writes an airing's genres as `ItemValues` under the
        // guide row's id, so an airing whose item is not stored yet is not
        // listed, as upstream lists only the stored items.
        push_separator(qb, first);
        qb.push(
            r#"EXISTS (SELECT 1 FROM "ItemValuesMap" ivm JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId" WHERE ivm."ItemId" = p."Id" AND iv."Type" = "#,
        )
        .push_bind(i32::from(ferrofin_db::enums::ItemValueType::Genre))
        .push(r#" AND iv."CleanValue" IN (SELECT ref."CleanName" FROM "BaseItems" ref WHERE ref."Id" IN ("#);
        let mut list = qb.separated(",");
        for id in ferrofin_db::padded_in_list(&query.genre_ids) {
            list.push_bind(guid_to_db(*id));
        }
        qb.push(")))");
    }
}

/// Pushes the `ORDER BY` clause. With no key sent, C#
/// `LiveTvManager.GetPrograms` orders by start date "to take advantage of a
/// specialized index"; then `BaseItemRepository.ApplyOrder` (v12.4
/// QueryBuilding.cs:306-384) orders the stored programme items, with
/// `StartDate` read from the guide row.
///
/// [`push_apply_order`] applies them. No id key follows, as none does
/// upstream: a third key after `StartDate, SortName` tips SQLite's sort-cost
/// estimate, and the default order then scans and sorts the whole guide
/// instead of walking its start-date index and sorting each start's ties.
fn push_program_order(qb: &mut QueryBuilder<'_>, query: &InternalItemsQuery) {
    let start_date = [(ItemSortBy::StartDate, SortOrder::Ascending)];
    let requested = if query.order_by.is_empty() {
        &start_date[..]
    } else {
        &query.order_by[..]
    };
    let user = query.user_id().map(guid_to_db);
    push_apply_order(qb, requested, user.as_deref(), r#"p."StartDate""#);
}

/// Pushes `BaseItemRepository.ApplyOrder`'s `ORDER BY` (v12.4
/// QueryBuilding.cs:306-384) for `requested` over the stored item `item`, each
/// key [`push_item_sort_key`] with `start_date` for `StartDate`:
/// - `Default` is dropped, and no key left sorts by `SortName` alone;
/// - a leading `SortName` is followed by `Name` in its direction;
/// - `SortName` ascending breaks the last ties unless `SortName` or `Name` was
///   asked for;
/// - a `SeriesDatePlayed` key hands the order to `ApplySeriesDatePlayedOrder`:
///   the played date of the series the row is, which no programme or channel
///   is, then `SortName` ascending.
pub(crate) fn push_apply_order(
    qb: &mut QueryBuilder<'_>,
    requested: &[(ItemSortBy, SortOrder)],
    user: Option<&str>,
    start_date: &'static str,
) {
    let keys: Vec<&(ItemSortBy, SortOrder)> = requested
        .iter()
        .filter(|(by, _)| *by != ItemSortBy::Default)
        .collect();
    qb.push(" ORDER BY ");
    if keys.is_empty()
        || keys
            .iter()
            .any(|(by, _)| *by == ItemSortBy::SeriesDatePlayed)
    {
        qb.push(r#"item."SortName""#);
    } else {
        for (index, (by, order)) in keys.iter().enumerate() {
            if index > 0 {
                qb.push(", ");
            }
            // `SortOrder == Ascending ? ThenBy : ThenByDescending`.
            let direction = if *order == SortOrder::Ascending {
                " ASC"
            } else {
                " DESC"
            };
            push_item_sort_key(qb, *by, user, start_date);
            qb.push(direction);
            if index == 0 && *by == ItemSortBy::SortName {
                qb.push(r#", item."Name""#).push(direction);
            }
        }
        if keys
            .iter()
            .all(|(by, _)| !matches!(by, ItemSortBy::SortName | ItemSortBy::Name))
        {
            qb.push(r#", item."SortName" ASC"#);
        }
    }
}

/// Pushes what C# `OrderMapper.MapOrderByField` (v12.4 OrderMapper.cs:30-90)
/// sorts `by` on, over the stored programme or channel item `item`, as the
/// item repository's `translate_query` maps it for `/Items`.
///
/// `StartDate` reads `start_date`: a programme's guide row, which holds the
/// same instant and carries the index the default order walks, or a channel
/// item's own column. The user-data keys read `user`'s rows; without a user,
/// `DatePlayed` reads every user's, as upstream's does, and the others fall
/// back to `SortName` as `/Items` does (upstream reads the missing user's id
/// and fails). A programme or channel is never a folder and has no alternate
/// versions, so its played date is its own rows' and it is played when its
/// own row says so.
fn push_item_sort_key(
    qb: &mut QueryBuilder<'_>,
    by: ItemSortBy,
    user: Option<&str>,
    start_date: &'static str,
) {
    use ferrofin_db::enums::ItemValueType;

    if by == ItemSortBy::DatePlayed {
        qb.push(
            r#"(SELECT MAX(ud."LastPlayedDate") FROM "UserData" ud WHERE ud."ItemId" = item."Id""#,
        );
        if let Some(user) = user {
            qb.push(r#" AND ud."UserId" = "#).push_bind(user.to_owned());
        }
        qb.push(")");
        return;
    }
    if let Some(user) = user {
        let (head, tail) = match by {
            ItemSortBy::IsPlayed => ("(SELECT COUNT(*) > 0", r#" AND ud."Played" = 1)"#),
            ItemSortBy::IsUnplayed => ("(SELECT COUNT(*) = 0", r#" AND ud."Played" = 1)"#),
            // `UserData.Where(user).OrderBy(CustomDataKey).FirstOrDefault()`.
            ItemSortBy::PlayCount => (
                r#"(SELECT ud."PlayCount""#,
                r#" ORDER BY ud."CustomDataKey" LIMIT 1)"#,
            ),
            // `… .Select((bool?)f.IsFavorite).FirstOrDefault() ?? false`.
            ItemSortBy::IsFavoriteOrLiked => (
                r#"COALESCE((SELECT ud."IsFavorite""#,
                r#" ORDER BY ud."CustomDataKey" LIMIT 1), 0)"#,
            ),
            _ => ("", ""),
        };
        if !head.is_empty() {
            qb.push(head)
                .push(r#" FROM "UserData" ud WHERE ud."ItemId" = item."Id" AND ud."UserId" = "#)
                .push_bind(user.to_owned())
                .push(tail);
            return;
        }
    }
    // The first value of the type by its clean text.
    let value_type = match by {
        ItemSortBy::Artist => Some(ItemValueType::Artist),
        ItemSortBy::AlbumArtist => Some(ItemValueType::AlbumArtist),
        ItemSortBy::Studio => Some(ItemValueType::Studios),
        _ => None,
    };
    if let Some(value_type) = value_type {
        qb.push(format_args!(
            r#"(SELECT iv."CleanValue" FROM "ItemValuesMap" ivm
                CROSS JOIN "ItemValues" iv ON iv."ItemValueId" = ivm."ItemValueId"
                WHERE ivm."ItemId" = item."Id" AND iv."Type" = {}
                ORDER BY iv."CleanValue" LIMIT 1)"#,
            i32::from(value_type)
        ));
        return;
    }
    qb.push(match by {
        ItemSortBy::StartDate => start_date,
        ItemSortBy::Random => ferrofin_db::sqlite_random::RANDOM_SQL_EXPR,
        ItemSortBy::Runtime => r#"item."RunTimeTicks""#,
        ItemSortBy::DateCreated => r#"item."DateCreated""#,
        ItemSortBy::DateLastContentAdded => r#"item."DateLastMediaAdded""#,
        // `PremiereDate ?? MinValue.AddYears(ProductionYear - 1)`.
        ItemSortBy::PremiereDate => {
            r#"COALESCE(item."PremiereDate",
                CASE WHEN item."ProductionYear" IS NOT NULL
                     THEN printf('%04d-01-01 00:00:00', item."ProductionYear") END)"#
        }
        ItemSortBy::Album => r#"item."Album""#,
        ItemSortBy::CommunityRating => r#"item."CommunityRating""#,
        ItemSortBy::CriticRating => r#"item."CriticRating""#,
        ItemSortBy::ProductionYear => r#"item."ProductionYear""#,
        ItemSortBy::VideoBitRate => r#"item."TotalBitrate""#,
        ItemSortBy::ParentIndexNumber => r#"item."ParentIndexNumber""#,
        ItemSortBy::IndexNumber => r#"item."IndexNumber""#,
        ItemSortBy::IsFolder => r#"item."IsFolder""#,
        ItemSortBy::OfficialRating => r#"item."InheritedParentalRatingValue""#,
        ItemSortBy::SeriesSortName => r#"item."SeriesName""#,
        ItemSortBy::Name => r#"item."CleanName""#,
        // `AirTime`'s arm and `_ => e.SortName`.
        _ => r#"item."SortName""#,
    });
}

/// Pushes `LIMIT`/`OFFSET` for the requested page.
///
/// The count is a literal, never a bind: the guide's plan depends on it (a
/// small page of a filtered guide sorts a scan, where an unknown count walks
/// the start-date index, `the_category_flags_keep_the_guide_plans`), and the
/// planner reads no bound value (`ferrofin_db`'s `sqlite_plans`).
fn push_program_paging(qb: &mut QueryBuilder<'_>, limit: Option<i32>, start_index: i32) {
    if let Some(limit) = limit {
        qb.push(" LIMIT ").push(limit.max(0));
    } else if start_index > 0 {
        // SQLite has no bare OFFSET: -1 is its "no limit" sentinel.
        qb.push(" LIMIT -1");
    }
    if start_index > 0 {
        qb.push(" OFFSET ").push_bind(i64::from(start_index));
    }
}

/// The stored `Status` string for a [`RecordingStatus`].
fn recording_status_name(status: RecordingStatus) -> String {
    status.json_name().into_owned()
}

/// Parses a timestamp stored in the guide cache: the canonical storage format
/// (`yyyy-MM-dd HH:mm:ss.FFFFFFF`, UTC by convention — see
/// [`ferrofin_db::store`]), falling back to RFC-3339 for rows written before the
/// cache switched to the canonical format.
fn parse_dt(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|naive| naive.and_utc())
        .or_else(|| {
            DateTime::parse_from_rfc3339(s)
                .ok()
                .map(|dt| dt.with_timezone(&Utc))
        })
}

/// Maps a `sqlx` error into a [`ServiceError`] via `ferrofin-db`'s `DbError`, for
/// consistency with the repository layer's error text.
/// The `DELETE` that removes one timer row.
const DELETE_TIMER_SQL: &str = r#"DELETE FROM "FerrofinLiveTvTimers" WHERE "Id" = ?1"#;

/// [`DELETE_TIMER_SQL`], which leaves a cancelled timer.
const DELETE_UNCANCELLED_TIMER_SQL: &str =
    r#"DELETE FROM "FerrofinLiveTvTimers" WHERE "Id" = ?1 AND "Status" <> 'Cancelled'"#;

/// Reads one timer's stored `Data` by id.
const SELECT_TIMER_SQL: &str = r#"SELECT "Data" FROM "FerrofinLiveTvTimers" WHERE "Id" = ?1"#;

/// A file a warning was logged for: its path and its modification time
/// (`None` when it has none to read).
type WarnedFile = (PathBuf, Option<std::time::SystemTime>);

/// One stored series timer: the DTO clients see, plus the two server-owned
/// identity values the wire DTO has no field for.
///
/// Upstream these live on `SeriesTimerInfo` — `Id` (the external GUID, published
/// as the DTO's `ExternalId`) and `SeriesId` (the listings series id the fan-out
/// queries the guide with). See migration
/// `0024_livetv_series_timer_identity.sql`.
struct StoredSeriesTimer {
    /// The series timer as clients see it. Its `base.id` is the published,
    /// derived id and the row's primary key.
    dto: SeriesTimerInfoDto,
    /// `SeriesTimerInfo.Id`: the fresh GUID `CreateSeriesTimer` minted, which
    /// the published id is the MD5 of.
    external_id: String,
    /// `SeriesTimerInfo.SeriesId`: `program.ExternalSeriesId` at create time.
    series_id: Option<String>,
}

/// Whether two optional ids name the same thing, case-insensitively — C#'s
/// `string.Equals(a, b, StringComparison.OrdinalIgnoreCase)` over values that
/// are only meaningful when both are present and non-empty.
fn matches_ignore_case(a: Option<&str>, b: Option<&str>) -> bool {
    match (
        a.map(str::trim).filter(|v| !v.is_empty()),
        b.map(str::trim).filter(|v| !v.is_empty()),
    ) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// The day pattern a day list spells out, or `None` when it spells none.
///
/// Port of `LiveTvDtoService.GetDayPattern` (v10.11.8 LiveTvDtoService.cs:360-387).
/// It is recomputed on every read upstream, so the value a client posted is
/// never trusted: post `Days=[Sat,Sun]` with `DayPattern=Daily` and the answer
/// is `Weekends`.
fn day_pattern(days: &[DayOfWeek]) -> Option<ferrofin_model::live_tv::DayPattern> {
    use ferrofin_model::live_tv::DayPattern;
    match days.len() {
        7 => Some(DayPattern::Daily),
        2 if days.contains(&DayOfWeek::Saturday) && days.contains(&DayOfWeek::Sunday) => {
            Some(DayPattern::Weekends)
        }
        5 if [
            DayOfWeek::Monday,
            DayOfWeek::Tuesday,
            DayOfWeek::Wednesday,
            DayOfWeek::Thursday,
            DayOfWeek::Friday,
        ]
        .iter()
        .all(|d| days.contains(d)) =>
        {
            Some(DayPattern::Weekdays)
        }
        _ => None,
    }
}

/// Orders series timers the way `LiveTvManager.GetSeriesTimers` and
/// `GetSeriesTimersInternal` do (v12.4 LiveTvManager.cs:927-937 and 889-899),
/// comparing names with `SortExtensions`' invariant-culture numeric comparer.
///
/// The `Priority` branch's ascending arm really is `OrderByDescending(Priority)`
/// and its descending arm `OrderBy(Priority)` — upstream's inversion, ported
/// verbatim rather than "fixed", because clients ask for
/// `sortBy=Priority&sortOrder=Descending` and expect what Jellyfin returns.
fn sort_series_timers(
    timers: &mut [SeriesTimerInfoDto],
    query: &ferrofin_model::live_tv::SeriesTimerQuery,
) {
    let descending = query.sort_order == SortOrder::Descending;
    let by_priority = query
        .sort_by
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("Priority"));
    let by_name = |a: &SeriesTimerInfoDto, b: &SeriesTimerInfoDto| {
        let order = match (a.base.name.as_deref(), b.base.name.as_deref()) {
            (Some(x), Some(y)) => invariant_numeric_cmp(x, y),
            // `StringComparer.Compare` puts a null name before every string.
            (x, y) => x.is_some().cmp(&y.is_some()),
        };
        if descending { order.reverse() } else { order }
    };
    if by_priority {
        timers.sort_by(|a, b| {
            let priority = if descending {
                a.base.priority.cmp(&b.base.priority)
            } else {
                b.base.priority.cmp(&a.base.priority)
            };
            priority.then_with(|| by_name(a, b))
        });
    } else {
        timers.sort_by(by_name);
    }
}

/// The schedule arms of a series timer's cancel decision: whether the airing is
/// outside the timer's time of day, a repeat it skips, or on another channel.
///
/// The first arms of `DefaultLiveTvService.ShouldCancelTimerForSeriesTimer`
/// (v12.4 DefaultLiveTvService.cs:644-666). The `IsManual` arm is the caller's —
/// a hand-created timer is never cancelled, and only the caller knows whether
/// the stored row carries that flag — and the last arm, which asks the library,
/// is [`FerrofinLiveTvManager::should_cancel_timer_for_series_timer`]'s.
fn series_timer_schedule_cancels(
    series: &SeriesTimerInfoDto,
    program: &GuideProgramRow,
    timer: &TimerInfoDto,
) -> bool {
    if !series.record_any_time {
        let series_tod = series.base.start_date.time();
        let timer_tod = timer.base.start_date.time();
        let delta = (series_tod - timer_tod).num_minutes().abs();
        if delta >= 10 {
            return true;
        }
    }
    if series.record_new_only && program.is_repeat {
        return true;
    }
    !series.record_any_channel && timer.base.channel_id != series.base.channel_id
}

/// Refreshes a stored timer from the guide, keeping its status.
///
/// Port of `DefaultLiveTvService.UpdateExistingTimerWithNewMetadata` (v10.11.8
/// DefaultLiveTvService.cs:365-391), restricted to the fields the wire
/// `TimerInfoDto` carries — the richer programme facts upstream copies here have
/// no DTO field and are re-read from the guide when the recorder starts.
fn update_existing_timer_with_new_metadata(existing: &mut TimerInfoDto, updated: &TimerInfoDto) {
    existing.base.channel_id = updated.base.channel_id;
    existing
        .base
        .channel_name
        .clone_from(&updated.base.channel_name);
    existing
        .base
        .external_channel_id
        .clone_from(&updated.base.external_channel_id);
    existing.base.end_date = updated.base.end_date;
    existing.base.start_date = updated.base.start_date;
    existing.base.name.clone_from(&updated.base.name);
    existing.base.overview.clone_from(&updated.base.overview);
    existing
        .base
        .program_id
        .clone_from(&updated.base.program_id);
    existing
        .base
        .external_program_id
        .clone_from(&updated.base.external_program_id);
    existing.run_time_ticks = updated.run_time_ticks;
}

/// The identity a listings provider gives one SHOWING of a programme, which is
/// what duplicate-showing suppression groups on.
///
/// The value is computed at ingest (`CategoryClasses::show_id`) and stored on
/// the row, because upstream computes it from the airing's PRE-movie-reset
/// fields — a movie has had its episode number and episode title cleared by the
/// time it reaches this table, so re-deriving here would hash a different
/// string for exactly the rows a movie series-rule looks at. The fallback covers
/// rows written before the column existed, which no refresh has rewritten yet.
///
/// A guide's own programme id (`<episode-num system="dd_progid">`) is the
/// value when it carries one, as upstream's `else` arm takes it
/// (`ProgramClass::show_id`, gl-763).
fn program_show_id(program: &GuideProgramRow) -> String {
    if let Some(stored) = program.show_id.as_deref().filter(|s| !s.is_empty()) {
        return stored.to_owned();
    }
    derive_show_id(
        &program.title,
        program.episode_title.as_deref(),
        program.season_number,
        program.episode_number,
        program.is_series,
        program.is_repeat,
        parse_dt(&program.start_date),
    )
}

/// `XmlTvListingsProvider.GetProgramInfo`'s `ShowId` derivation (v10.11.8
/// XmlTvListingsProvider.cs:186-213), bugs included: the season and episode
/// branches REPLACE `uniqueString` rather than appending to it, so a programme
/// with an episode number hashes `"-{episode}"` alone. Ported verbatim, because
/// this value decides which showings a series timer drops.
fn derive_show_id(
    title: &str,
    episode_title: Option<&str>,
    season_number: Option<i32>,
    episode_number: Option<i32>,
    is_series: bool,
    is_repeat: bool,
    start: Option<DateTime<Utc>>,
) -> String {
    let mut unique = format!("{}{}", title, episode_title.unwrap_or_default());
    if let Some(season) = season_number {
        unique = format!("-{season}");
    }
    if let Some(episode) = episode_number {
        unique = format!("-{episode}");
    }
    let mut show_id = ferrofin_common::extensions::get_md5(&unique)
        .simple()
        .to_string();
    // "If we don't have valid episode info, assume it's a unique program,
    // otherwise recordings might be skipped."
    if is_series && !is_repeat && episode_number.unwrap_or(0) == 0 {
        show_id.push_str(&dotnet_ticks(start.unwrap_or_else(Utc::now)).to_string());
    }
    show_id
}

/// A UTC instant as .NET `DateTime.Ticks`: 100-nanosecond intervals since
/// `0001-01-01T00:00:00`, which is what `ShowId`'s uniqueness suffix appends.
pub(crate) fn dotnet_ticks(at: DateTime<Utc>) -> i64 {
    use ferrofin_util::ticks::UNIX_EPOCH_TICKS;
    UNIX_EPOCH_TICKS + at.timestamp_micros() * 10
}

/// One timer the fan-out left recordable, tagged with the showing it records:
/// `(ShowId, StartDate, timer)` — the three things
/// [`duplicate_showings_to_cancel`] groups and orders by.
type EnabledShowing = (String, DateTime<Utc>, TimerInfoDto);

/// Cancels every showing of a programme but the one to record, and returns the
/// timers that lost.
///
/// Port of `DefaultLiveTvService.SearchForDuplicateShowIds` +
/// `HandleDuplicateShowIds` (v12.2 DefaultLiveTvService.cs:671-707): timers
/// are grouped by `ShowId`, a blank group is skipped, a group of one is skipped,
/// a group whose key ends `"0000"` is skipped (upstream's guard for a
/// SchedulesDirect show id with no sub-key, jellyfin/jellyfin#5856), and in what
/// is left every showing after the first is cancelled.
///
/// Upstream orders the group
/// `OrderByDescending(t => GetLiveTvChannel(t).IsHD).ThenBy(t => t.StartDate)`
/// (v12.2 DefaultLiveTvService.cs:674), but that `IsHD` is the channel library
/// item's `BaseItem.IsHD` (`Height >= 720`, BaseItem.cs:404), and
/// `GuideManager.GetChannel` never sets a channel's `Height`: it is false for
/// every timer. The stable sort is therefore `StartDate` alone, so the stored
/// `IsHd` channel column (the tuner's `ChannelInfo.IsHD`) deliberately takes no
/// part here, and the earliest showing always wins.
fn duplicate_showings_to_cancel(enabled: &[EnabledShowing]) -> Vec<TimerInfoDto> {
    let mut groups: HashMap<&str, Vec<&EnabledShowing>> = HashMap::new();
    for entry in enabled {
        groups.entry(entry.0.as_str()).or_default().push(entry);
    }
    let mut losers = Vec::new();
    for (show_id, mut group) in groups {
        if show_id.trim().is_empty() || group.len() < 2 || show_id.ends_with("0000") {
            continue;
        }
        group.sort_by_key(|entry| entry.1);
        for entry in group.into_iter().skip(1) {
            losers.push(entry.2.clone());
        }
    }
    losers
}

/// The timer a series timer schedules for one guide airing.
///
/// Port of `DefaultLiveTvService.CreateTimer(LiveTvProgram, SeriesTimerInfo, …)`
/// (v10.11.8 DefaultLiveTvService.cs:833-880). The id is derived, not random:
/// `(seriesTimer.Id + parent.ExternalId).GetMD5()`, so re-running the fan-out
/// finds the timer it made last time instead of scheduling the airing twice.
fn series_child_timer(
    program: &GuideProgramRow,
    stored: &StoredSeriesTimer,
    channel_external: Option<String>,
) -> TimerInfoDto {
    let external_id = ferrofin_common::extensions::get_md5(&format!(
        "{}{}",
        stored.external_id,
        program.external_id.as_deref().unwrap_or_default()
    ))
    .simple()
    .to_string();
    let mut timer = TimerInfoDto {
        status: RecordingStatus::New,
        series_timer_id: stored.dto.base.id.clone(),
        external_series_timer_id: Some(stored.external_id.clone()),
        base: ferrofin_model::live_tv::BaseTimerInfoDto {
            id: Some(ferrofin_traits::stubs::internal_timer_id(&external_id)),
            external_id: Some(external_id),
            type_: Some("Timer".to_owned()),
            service_name: Some(ferrofin_traits::stubs::LIVE_TV_SERVICE_NAME.to_owned()),
            server_id: stored.dto.base.server_id.clone(),
            external_channel_id: channel_external,
            pre_padding_seconds: stored.dto.base.pre_padding_seconds,
            post_padding_seconds: stored.dto.base.post_padding_seconds,
            is_pre_padding_required: stored.dto.base.is_pre_padding_required,
            is_post_padding_required: stored.dto.base.is_post_padding_required,
            keep_until: stored.dto.base.keep_until,
            priority: stored.dto.base.priority,
            ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
        },
        ..TimerInfoDto::default()
    };
    // `CopyProgramInfoToTimerInfo(parent, timer, …)` — name, overview, window,
    // channel and the listing's own programme id all come from the guide.
    copy_program_into_timer(program, &mut timer);
    timer
}

/// What [`FerrofinLiveTvManager::fill_images`] found for a timer card:
/// `(item id, tag)` of its parent Thumb, Backdrop and Primary.
#[derive(Debug, Default)]
struct ParentArtwork {
    thumb: Option<(Uuid, String)>,
    backdrop: Option<(Uuid, String)>,
    primary: Option<(Uuid, String)>,
}

impl ParentArtwork {
    /// Writes the artwork onto a series timer, which `GetSeriesTimerInfoDto`
    /// builds new, so a field nothing was found for is cleared.
    fn onto_series_timer(self, timer: &mut SeriesTimerInfoDto) {
        let n = |(id, tag): (Uuid, String)| (id.simple().to_string(), tag);
        (timer.parent_thumb_item_id, timer.parent_thumb_image_tag) = self.thumb.map(n).unzip();
        let (id, tag) = self.backdrop.map(n).unzip();
        timer.base.parent_backdrop_item_id = id;
        timer.base.parent_backdrop_image_tags = tag.map(|tag| vec![tag]);
        (
            timer.parent_primary_image_item_id,
            timer.parent_primary_image_tag,
        ) = self.primary.map(n).unzip();
    }

    /// Writes the artwork onto a programme's DTO, which keeps what it has
    /// where nothing was found: `FillImages(BaseItemDto, …)` only assigns.
    fn onto_item(self, dto: &mut BaseItemDto) {
        if let Some((id, tag)) = self.thumb {
            dto.parent_thumb_item_id = Some(id);
            dto.parent_thumb_image_tag = Some(tag);
        }
        if let Some((id, tag)) = self.backdrop {
            dto.parent_backdrop_item_id = Some(id);
            dto.parent_backdrop_image_tags = Some(vec![tag]);
        }
        if let Some((id, tag)) = self.primary {
            dto.parent_primary_image_item_id = Some(id);
            dto.parent_primary_image_tag = Some(tag);
        }
    }
}

/// `GetItemList(new InternalItemsQuery { IncludeItemTypes = [kind], Name,
/// ExternalSeriesId, ImageTypes = [image], Limit = 1 }).FirstOrDefault()`, with
/// no user, as `FillImages` asks it.
async fn first_with_image(
    store: &LiveTvItemStore,
    kind: BaseItemKind,
    image: ImageType,
    name: Option<&str>,
    series_id: Option<&str>,
) -> Result<Option<BaseItemEntity>, ServiceError> {
    let query = InternalItemsQuery {
        include_item_types: vec![kind],
        name: name.map(str::to_owned),
        external_series_id: series_id.map(str::to_owned),
        image_types: vec![image],
        limit: Some(1),
        ..InternalItemsQuery::default()
    };
    Ok(store.items.get_item_list(&query).await?.into_iter().next())
}

/// The stored image rows of `item`.
async fn item_images(
    store: &LiveTvItemStore,
    item: &BaseItemEntity,
) -> Result<Vec<ItemImageInfo>, ServiceError> {
    match Uuid::parse_str(&item.id) {
        Ok(id) => store.items.get_image_infos(id).await,
        Err(_) => Ok(Vec::new()),
    }
}

/// `(item id, tag)` of `item`'s first `image_type` image among `images`
/// (`GetImageInfo(type, 0)`), or `None` when it has none or the tag cannot be
/// computed: upstream logs that and leaves the field unset.
async fn image_tag(
    processor: &dyn ImageProcessor,
    item: &BaseItemEntity,
    images: &[ItemImageInfo],
    image_type: ImageType,
) -> Option<(Uuid, String)> {
    let id = Uuid::parse_str(&item.id).ok()?;
    let image = images.iter().find(|image| image.image_type == image_type)?;
    match processor
        .get_image_cache_tag(item.path.as_deref(), image)
        .await
    {
        Ok(tag) => tag.map(|tag| (id, tag)),
        Err(error) => {
            tracing::debug!(%error, item_id = %id, "live tv: could not tag a timer's series image");
            None
        }
    }
}

/// The channels `rows` air on, for [`FerrofinLiveTvManager::channel_image_tags`].
fn program_channel_ids<'a>(rows: impl Iterator<Item = &'a GuideProgramRow>) -> Vec<Uuid> {
    rows.filter_map(|row| Uuid::parse_str(&row.channel_id).ok())
        .collect()
}

/// `dto.ProgramId = GetInternalProgramId(info.ProgramId)`, which
/// `GetTimerInfoDto` and `GetSeriesTimerInfoDto` run on every read: the item
/// id derived from the listing id, so a stored id from an older derivation
/// (the `İ` fold, gl-266) is not served. Without a listing id (an XMLTV airing
/// without a start, which upstream never lists) the stored id stays.
fn derive_program_id(timer: &mut ferrofin_model::live_tv::BaseTimerInfoDto) {
    if let Some(external) = timer
        .external_program_id
        .as_deref()
        .filter(|e| !e.is_empty())
    {
        timer.program_id = Some(internal_program_id(external).simple().to_string());
    }
}

/// Copies what the guide knows about a programme onto the timer that records it.
///
/// Port of `DefaultLiveTvService.CopyProgramInfoToTimerInfo`, restricted to the
/// fields the wire `TimerInfoDto` carries; the richer programme facts the
/// recorder needs travel on [`TimerRecordingInfo`] instead.
fn copy_program_into_timer(program: &GuideProgramRow, timer: &mut TimerInfoDto) {
    timer.base.name = Some(program.title.clone());
    timer.base.overview.clone_from(&program.overview);
    if let Some(start) = parse_dt(&program.start_date) {
        timer.base.start_date = start;
    }
    if let Some(end) = program.end_date.as_deref().and_then(parse_dt) {
        timer.base.end_date = end;
    }
    if let Ok(channel_id) = Uuid::parse_str(&program.channel_id) {
        timer.base.channel_id = channel_id;
    }
    timer.base.channel_name = Some(program.channel_name.clone());
    timer
        .base
        .external_program_id
        .clone_from(&program.external_id);
    // Upstream stores only the listing id and derives the item id from it on
    // each read; the stored item id follows the row so it cannot go stale when
    // that derivation changes (the `İ` fold, gl-266).
    if let Ok(program_id) = Uuid::parse_str(&program.id) {
        timer.base.program_id = Some(program_id.simple().to_string());
    }
    timer.run_time_ticks =
        Some((timer.base.end_date - timer.base.start_date).num_milliseconds() * 10_000);
}

/// Fills in the programme facts the recorder and the recording row need.
///
/// The other half of `CopyProgramInfoToTimerInfo` — the fields that have no
/// place on the wire DTO but decide the recording's name and folder.
fn apply_program_to_recording_info(program: &GuideProgramRow, info: &mut TimerRecordingInfo) {
    info.name.clone_from(&program.title);
    info.overview.clone_from(&program.overview);
    if let Some(start) = parse_dt(&program.start_date) {
        info.start_date = start;
    }
    if let Some(end) = program.end_date.as_deref().and_then(parse_dt) {
        info.end_date = end;
    }
    if let Ok(channel_id) = Uuid::parse_str(&program.channel_id) {
        info.channel_id = channel_id;
    }
    info.episode_title.clone_from(&program.episode_title);
    info.season_number = program.season_number;
    info.episode_number = program.episode_number;
    info.production_year = program.production_year;
    info.is_program_series = program.is_series;
    info.is_movie = program.is_movie;
    info.is_kids = program.is_kids;
    info.is_sports = program.is_sports;
    info.is_news = program.is_news;
    info.is_live = program.is_live;
    info.is_repeat = program.is_repeat;
    info.is_premiere = program.is_premiere;
    info.program_item_id = Uuid::parse_str(&program.id).ok();
    info.external_program_id.clone_from(&program.external_id);
    info.genres = program
        .genres
        .as_deref()
        .and_then(|g| serde_json::from_str(g).ok())
        .unwrap_or_default();
    info.official_rating.clone_from(&program.official_rating);
}

/// How far through a running capture is, as a percentage.
///
/// Port of `AddInfoToRecordingDto`'s `InProgress` branch: the padded window is
/// what is being recorded, so it is the window the percentage is of.
fn completion_percentage(info: &TimerRecordingInfo) -> Option<f64> {
    let start = info.start_date - chrono::Duration::seconds(i64::from(info.pre_padding_seconds));
    let end = info.recording_end_date();
    let total = (end - start).num_milliseconds();
    if total <= 0 {
        return None;
    }
    let elapsed = (Utc::now() - start).num_milliseconds();
    #[allow(clippy::cast_precision_loss)] // a percentage; millisecond precision is ample
    Some((elapsed as f64 / total as f64 * 100.0).clamp(0.0, 100.0))
}

/// The MD5 of the built-in Live TV service's C# type name, in `"N"` form —
/// the first half of every Live TV `LiveStreamId`.
///
/// Port of `LiveTvMediaSourceProvider.GetChannelStream`'s `idPrefix`. Computed
/// once: it is a constant of the port, not of the configuration.
fn live_tv_service_key() -> &'static str {
    static KEY: OnceLock<String> = OnceLock::new();
    KEY.get_or_init(|| {
        ferrofin_common::extensions::get_md5(LIVE_TV_SERVICE_TYPE_NAME)
            .simple()
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    mod channel_list;
    mod channel_rekey;
    mod guide_mirror;
    mod image_precache;
    mod jellyfin_timers;
    mod keep_up_to;
    mod postgres;
    mod program_list;
    mod programme_listing;
    mod recording_folders;
    mod recording_images;
    mod refresh_progress;
    mod refresh_stop;
    mod schedules_direct;

    use std::collections::HashMap;
    use std::sync::Arc;

    use chrono::Utc;
    use uuid::Uuid;

    use super::{
        DEFAULT_LIVE_STREAM_BUFFER_MS, GuideProgramRow, LiveTvPaths, day_pattern,
        duplicate_showings_to_cancel, live_tv_service_key, sort_series_timers,
    };
    use ferrofin_model::live_tv::{
        BaseTimerInfoDto, RecordingStatus, SeriesTimerInfoDto, TimerInfoDto,
    };

    /// The local API URL the tests' live streams and recordings are served
    /// from.
    struct LoopbackApi;

    #[async_trait::async_trait]
    impl ferrofin_traits::system::LocalApiAccess for LoopbackApi {
        async fn get_api_url_for_local_access(&self) -> Result<String, ServiceError> {
            Ok("http://127.0.0.1:8096".to_owned())
        }
    }

    use ferrofin_model::live_tv::{ListingsProviderInfo, TunerHostInfo};
    use ferrofin_traits::options::{DtoOptions, InternalItemsQuery};
    use ferrofin_traits::stubs::LiveTvManager;

    use ferrofin_model::dto::{DayOfWeek, SortOrder};
    use ferrofin_model::live_tv::ItemSortBy;

    use super::{DELETE_TIMER_SQL, FerrofinLiveTvManager, SourceFetcher, derive_show_id, parse_dt};

    use ferrofin_db::Database;
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_db::entities::users::UserEntity;
    use ferrofin_model::dto::BaseItemDto;
    use ferrofin_model::querying::ItemFields;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::stubs::LiveTvChannelQuery;

    /// A minimal [`ferrofin_traits::dto::DtoService`] for the manager tests:
    /// projects just the entity fields these tests assert (the REAL projection
    /// — user data, images, the kind hooks — is covered by
    /// `ferrofin-core`'s `dto_service` tests over the same synthetic entities).
    /// Field-gated values (`Etag`, `ProviderIds`, `SortName`, `DateCreated`)
    /// honour the gate so the `RemoveFields` list/detail split is observable.
    struct FakeDto;

    #[async_trait::async_trait]
    impl ferrofin_traits::dto::DtoService for FakeDto {
        async fn get_base_item_dto(
            &self,
            item: &BaseItemEntity,
            options: &DtoOptions,
            user: Option<&UserEntity>,
            owner_id: Option<Uuid>,
        ) -> Result<BaseItemDto, ServiceError> {
            Ok(self
                .get_base_item_dtos(std::slice::from_ref(item), options, user, owner_id, true)
                .await?
                .pop()
                .expect("one dto"))
        }
        async fn get_base_item_dtos(
            &self,
            items: &[BaseItemEntity],
            options: &DtoOptions,
            _user: Option<&UserEntity>,
            _owner_id: Option<Uuid>,
            _skip_visibility_check: bool,
        ) -> Result<Vec<BaseItemDto>, ServiceError> {
            Ok(items
                .iter()
                .map(|item| BaseItemDto {
                    id: Uuid::parse_str(&item.id).unwrap_or_default(),
                    name: item.name.clone(),
                    // `GetClientTypeName`, as the real projection maps it.
                    type_: if item.type_.ends_with("LiveTvChannel") {
                        ferrofin_model::data::BaseItemKind::TvChannel
                    } else {
                        ferrofin_model::data::BaseItemKind::Program
                    },
                    channel_id: item
                        .channel_id
                        .as_deref()
                        .and_then(|s| Uuid::parse_str(s).ok()),
                    end_date: item.end_date,
                    run_time_ticks: item.run_time_ticks,
                    index_number: item.index_number.and_then(|n| i32::try_from(n).ok()),
                    parent_index_number: item
                        .parent_index_number
                        .and_then(|n| i32::try_from(n).ok()),
                    production_year: item.production_year.and_then(|y| i32::try_from(y).ok()),
                    official_rating: item.official_rating.clone(),
                    genres: options.contains_field(ItemFields::Genres).then(|| {
                        item.genres
                            .as_deref()
                            .map_or_default(|g| g.split('|').map(str::to_owned).collect())
                    }),
                    overview: options
                        .contains_field(ItemFields::Overview)
                        .then(|| item.overview.clone())
                        .flatten(),
                    sort_name: options
                        .contains_field(ItemFields::SortName)
                        .then(|| item.sort_name.clone())
                        .flatten(),
                    etag: options
                        .contains_field(ItemFields::Etag)
                        .then(|| "fake-etag".to_owned()),
                    provider_ids: options
                        .contains_field(ItemFields::ProviderIds)
                        .then(HashMap::new),
                    date_created: options
                        .contains_field(ItemFields::DateCreated)
                        .then_some(item.date_created)
                        .flatten(),
                    ..BaseItemDto::default()
                })
                .collect())
        }
    }

    /// An in-memory [`SourceFetcher`] mapping URL → body for offline tests.
    struct FakeFetcher(HashMap<String, String>);

    #[async_trait::async_trait]
    impl SourceFetcher for FakeFetcher {
        async fn fetch(&self, url: &str) -> Result<String, ferrofin_traits::error::ServiceError> {
            self.0
                .get(url)
                .cloned()
                .ok_or_else(|| ferrofin_traits::error::ServiceError::Backend(format!("no {url}")))
        }
    }

    /// A [`SourceFetcher`] that never answers, counting how many callers got as
    /// far as asking. The shape of a wedged M3U/XMLTV source.
    #[derive(Default)]
    struct HangingFetcher(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl SourceFetcher for HangingFetcher {
        async fn fetch(&self, _url: &str) -> Result<String, ferrofin_traits::error::ServiceError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    /// A [`SourceFetcher`] whose bodies can be swapped between refreshes, for
    /// the tests that need a second pass to see different upstream content.
    struct SwappableFetcher(std::sync::Mutex<HashMap<String, String>>);

    #[async_trait::async_trait]
    impl SourceFetcher for SwappableFetcher {
        async fn fetch(&self, url: &str) -> Result<String, ferrofin_traits::error::ServiceError> {
            self.0
                .lock()
                .unwrap()
                .get(url)
                .cloned()
                .ok_or_else(|| ferrofin_traits::error::ServiceError::Backend(format!("no {url}")))
        }
    }

    async fn manager_with(fetcher: FakeFetcher) -> FerrofinLiveTvManager {
        manager_with_fetcher(std::sync::Arc::new(fetcher)).await
    }

    async fn manager_with_fetcher(
        fetcher: std::sync::Arc<dyn SourceFetcher>,
    ) -> FerrofinLiveTvManager {
        manager_on(ferrofin_db::test_support::test_db().await, fetcher)
    }

    fn manager_on(
        db: Database,
        fetcher: std::sync::Arc<dyn SourceFetcher>,
    ) -> FerrofinLiveTvManager {
        FerrofinLiveTvManager::new(
            db,
            fetcher,
            "srv".to_owned(),
            std::env::temp_dir().join("ferrofin-livetv-manager-tests"),
        )
        .with_dto(Arc::new(FakeDto))
    }

    /// `info` as an XMLTV provider: the dashboard's XMLTV page always posts
    /// `Type: "xmltv"`, and a missing type is no provider (404).
    fn as_xmltv(info: ListingsProviderInfo) -> ListingsProviderInfo {
        ListingsProviderInfo {
            type_: info.type_.or_else(|| Some("xmltv".to_owned())),
            ..info
        }
    }

    const M3U: &str = "#EXTM3U\n\
        #EXTINF:-1 tvg-id=\"one.tv\" tvg-chno=\"1\",Channel One\nhttp://tuner/one\n\
        #EXTINF:-1 tvg-id=\"two.tv\" tvg-chno=\"2\",Channel Two\nhttp://tuner/two\n";
    /// The `YYYYMMDD` an XMLTV test fixture should be dated `offset` days out.
    ///
    /// The guide refresh only ingests `[now - 1h, now - 1h + GuideDays)`, the way
    /// `GuideManager.RefreshChannelsInternal` does, so a fixture pinned to a
    /// literal calendar date silently empties itself once that date rolls past.
    /// Day 0 is *tomorrow*: that is inside the window whatever time of day the
    /// suite runs at, where today at 06:00 is not.
    fn guide_day(offset: i64) -> String {
        (chrono::Utc::now().date_naive() + chrono::Duration::days(1 + offset))
            .format("%Y%m%d")
            .to_string()
    }

    /// A fixture dated with [`guide_day`] instead of a literal date.
    fn dated(template: &str) -> String {
        template.replace("20260725", &guide_day(0))
    }

    const XMLTV: &str = "<tv>\
        <channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
        <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"one.tv\">\
        <title>Morning Show</title><desc>News.</desc><category>News</category></programme>\
        </tv>";

    #[tokio::test]
    async fn info_always_has_emby_service_and_is_enabled() {
        // No tuner host configured: the built-in "Emby" service is still
        // present and IsEnabled is true, mirroring DefaultLiveTvService.
        let mgr = manager_with(FakeFetcher(HashMap::from([(
            "http://tuner/playlist.m3u".to_owned(),
            M3U.to_owned(),
        )])))
        .await;
        let info = mgr.get_live_tv_info().await.expect("info");
        assert!(info.is_enabled);
        assert_eq!(info.services.len(), 1);
        assert_eq!(info.services[0].name.as_deref(), Some("Emby"));

        // A tuner host is not a service: the list stays exactly [Emby] (Jellyfin
        // lists ILiveTvServices, of which a stock server has one).
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        let info = mgr.get_live_tv_info().await.expect("info2");
        assert!(info.is_enabled);
        assert_eq!(info.services.len(), 1);
        assert_eq!(info.services[0].name.as_deref(), Some("Emby"));
    }

    #[tokio::test]
    async fn info_lists_the_users_allowed_live_tv_once_a_tuner_exists() {
        let db = ferrofin_db::test_support::test_db().await;
        let users: Arc<dyn ferrofin_traits::library::UserManager> = Arc::new(
            ferrofin_core::user_manager::FerrofinUserManager::new(db.clone()),
        );
        let allowed = users.create_user("tv").await.expect("user");
        let denied = users.create_user("radio").await.expect("user");
        let allowed_id = Uuid::parse_str(&allowed.id).expect("guid");
        let mut policy = users
            .get_user_dto(&allowed, None)
            .await
            .expect("dto")
            .policy
            .expect("policy");
        policy.enable_live_tv_access = true;
        users
            .update_policy(allowed_id, &policy)
            .await
            .expect("policy");
        let mut policy = users
            .get_user_dto(&denied, None)
            .await
            .expect("dto")
            .policy
            .expect("policy");
        policy.enable_live_tv_access = false;
        users
            .update_policy(Uuid::parse_str(&denied.id).expect("guid"), &policy)
            .await
            .expect("policy");

        let mgr = FerrofinLiveTvManager::new(
            db,
            // `M3UTunerHost.Validate` opens the playlist before the save.
            Arc::new(FakeFetcher(HashMap::from([(
                "http://tuner/playlist.m3u".to_owned(),
                M3U.to_owned(),
            )]))),
            "srv".to_owned(),
            std::env::temp_dir().join("ferrofin-livetv-manager-tests"),
        )
        .with_users(users);
        // `IsLiveTvEnabled`: the permission alone is not enough — a tuner host must exist.
        let enabled_users = mgr.get_live_tv_info().await.expect("info").enabled_users;
        assert!(enabled_users.is_empty(), "{enabled_users:?}");
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        // Ids are `ToString("N")`.
        assert_eq!(
            mgr.get_live_tv_info().await.expect("info").enabled_users,
            vec![allowed_id.simple().to_string()]
        );
    }

    #[tokio::test]
    async fn tuner_host_crud_roundtrips() {
        let mgr = manager_with(FakeFetcher(HashMap::from([(
            "http://tuner/playlist.m3u".to_owned(),
            M3U.to_owned(),
        )])))
        .await;
        // The synchronous flag the "Refresh Guide" task's hidden rule polls
        // tracks the store through every mutation, and so does the cached
        // answer the Live TV gate reads.
        mgr.db
            .enable_row_cache(ferrofin_db::row_cache::ROW_CACHE_TTL);
        assert!(!mgr.has_tuner_hosts(), "no host configured yet");
        assert!(!mgr.db.live_tv_tuner_hosts_exist().await.expect("gate"));
        let saved = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("save");
        let id = saved.id.clone().expect("id assigned");
        assert_eq!(saved.type_.as_deref(), Some("m3u"));
        assert!(mgr.has_tuner_hosts(), "saving a host reveals the task");
        assert!(
            mgr.db.live_tv_tuner_hosts_exist().await.expect("gate"),
            "saving a host reaches the gate"
        );

        let hosts = mgr.get_tuner_hosts().await.expect("list");
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].url.as_deref(), Some("http://tuner/playlist.m3u"));
        assert!(mgr.has_tuner_hosts());

        mgr.delete_tuner_host(&id).await.expect("delete");
        let tuner_hosts = mgr.get_tuner_hosts().await.expect("list2");
        assert!(tuner_hosts.is_empty(), "{tuner_hosts:?}");
        assert!(
            !mgr.has_tuner_hosts(),
            "deleting the last host hides the task again"
        );
        assert!(
            !mgr.db.live_tv_tuner_hosts_exist().await.expect("gate"),
            "deleting the last host reaches the gate"
        );
    }

    #[tokio::test]
    async fn tuner_host_without_url_is_rejected() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let err = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect_err("no url");
        assert!(matches!(
            err,
            ferrofin_traits::error::ServiceError::InvalidInput(_)
        ));
    }

    #[rstest::rstest]
    #[case::absent(None)]
    #[case::empty(Some(""))]
    #[case::blank(Some("   "))]
    #[case::unregistered(Some("nosuchtype"))]
    #[tokio::test]
    async fn a_tuner_type_no_host_claims_is_not_found(#[case] type_: Option<&str>) {
        // `TunerHostManager.SaveTunerHost`'s lookup is
        // `_tunerHosts.FirstOrDefault(i => string.Equals(info.Type, i.Type,
        // OrdinalIgnoreCase))` (v10.11.8 TunerHostManager.cs:63) with NO
        // carve-out: null, "" and "   " match neither "hdhomerun" nor "m3u",
        // so all four of these are `ResourceNotFoundException` — a 404.
        // Ferrofin briefly defaulted the first three to "m3u", which answered
        // 200 and stored a row where Jellyfin answered 404 (measured on the
        // parity pair 2026-08-30).
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let err = mgr
            .save_tuner_host(TunerHostInfo {
                type_: type_.map(str::to_owned),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect_err("a type no host claims must not be stored");
        assert!(
            matches!(err, ferrofin_traits::error::ServiceError::NotFound(_)),
            "{err}"
        );
        assert!(
            mgr.get_tuner_hosts().await.expect("list").is_empty(),
            "the rejected host must not have been persisted"
        );
    }

    #[tokio::test]
    async fn an_unregistered_tuner_type_is_not_found() {
        // `TunerHostManager.SaveTunerHost` (v10.11.8 TunerHostManager.cs:60-69)
        // resolves the provider first and throws `ResourceNotFoundException`
        // when nothing claims `info.Type` — Jellyfin answers 404 here.
        // Ferrofin used to default the unknown type to "m3u" and answer 200,
        // storing a tuner no host would ever read.
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let err = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("nosuchtype".to_owned()),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect_err("an unregistered type must not be stored");
        assert!(
            matches!(err, ferrofin_traits::error::ServiceError::NotFound(_)),
            "{err}"
        );
        assert!(
            mgr.get_tuner_hosts().await.expect("list").is_empty(),
            "the rejected host must not have been persisted"
        );
        assert!(!mgr.has_tuner_hosts());
    }

    /// A tuner host that reports a fixed set of devices from `DiscoverDevices`.
    struct DiscoveringHost(Vec<TunerHostInfo>);

    #[async_trait::async_trait]
    impl crate::tuner_host::TunerHost for DiscoveringHost {
        fn name(&self) -> &'static str {
            "Discovering"
        }
        fn type_id(&self) -> &'static str {
            "discovering"
        }
        async fn get_channels(
            &self,
            _tuner: &TunerHostInfo,
        ) -> Result<Vec<crate::tuner_host::TunerChannel>, ferrofin_traits::error::ServiceError>
        {
            Ok(Vec::new())
        }
        async fn discover_devices(
            &self,
            _duration_ms: u64,
        ) -> Result<Vec<TunerHostInfo>, ferrofin_traits::error::ServiceError> {
            Ok(self.0.clone())
        }
        async fn channel_media_sources(
            &self,
            _tuner: &TunerHostInfo,
            _channel: &crate::tuner_host::StoredChannel,
        ) -> Result<Vec<ferrofin_model::dto::MediaSourceInfo>, ferrofin_traits::error::ServiceError>
        {
            Ok(Vec::new())
        }
        async fn channel_stream(
            &self,
            _tuner: &TunerHostInfo,
            _channel: &crate::tuner_host::StoredChannel,
            _stream_id: Option<&str>,
        ) -> Result<crate::tuner_host::ChannelStream, ferrofin_traits::error::ServiceError>
        {
            Err(ferrofin_traits::error::ServiceError::backend("no"))
        }
    }

    /// `TunerHostManager.DiscoverTuners(newDevicesOnly)` (v10.11.8
    /// TunerHostManager.cs:102-121) filters the discovered devices against the
    /// `DeviceId`s already on a configured tuner host. Dropping the flag —
    /// which the handler did until the type list gained a second backend —
    /// reports an already-added device as a new one.
    #[tokio::test]
    async fn discovery_can_drop_the_devices_already_configured() {
        let device = |id: &str, url: &str| TunerHostInfo {
            type_: Some("discovering".to_owned()),
            device_id: Some(id.to_owned()),
            url: Some(url.to_owned()),
            ..TunerHostInfo::default()
        };
        let mgr = manager_with(FakeFetcher(HashMap::new()))
            .await
            .with_tuner_hosts(vec![Arc::new(DiscoveringHost(vec![
                device("AAAA1111", "http://one/"),
                device("BBBB2222", "http://two/"),
                // `Contains(tuner.DeviceId, OrdinalIgnoreCase)` never matches a
                // null, so a device that did not name itself is always new.
                TunerHostInfo {
                    type_: Some("discovering".to_owned()),
                    url: Some("http://three/".to_owned()),
                    ..TunerHostInfo::default()
                },
            ]))]);

        // Nothing configured: both flags report all three.
        assert_eq!(mgr.discover_tuners(0, false).await.expect("all").len(), 3);
        assert_eq!(mgr.discover_tuners(0, true).await.expect("new").len(), 3);

        // Configure the first device, in the OTHER case — the C# comparison is
        // `StringComparer.OrdinalIgnoreCase`.
        mgr.save_tuner_host(device("aaaa1111", "http://one/"))
            .await
            .expect("save");
        let all = mgr.discover_tuners(0, false).await.expect("all");
        assert_eq!(
            all.len(),
            3,
            "newDevicesOnly=false still reports every device"
        );
        let new_only = mgr.discover_tuners(0, true).await.expect("new");
        assert_eq!(
            new_only
                .iter()
                .map(|d| d.device_id.clone().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["BBBB2222".to_owned(), String::new()],
            "the configured device is dropped; the unnamed one is not"
        );
    }

    #[tokio::test]
    async fn the_advertised_tuner_types_are_the_registered_hosts() {
        // The exact bytes Jellyfin 10.11.8 answers on
        // `GET /LiveTv/TunerHosts/Types`, in its order (`OrderBy(i => i.Name)`).
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        assert_eq!(
            mgr.tuner_host_types()
                .into_iter()
                .map(|p| (p.name.unwrap_or_default(), p.id.unwrap_or_default()))
                .collect::<Vec<_>>(),
            vec![
                ("HD Homerun".to_owned(), "hdhomerun".to_owned()),
                ("M3U Tuner".to_owned(), "m3u".to_owned()),
            ]
        );
    }

    /// An HDHomeRun at `http://192.168.1.182`: its `discover.json` and a
    /// lineup of 4.1 `WCMH-DT` (HD), 4.2 `MeTV` and a DRM channel 9.9.
    fn hdhr_device() -> HashMap<String, String> {
        HashMap::from([
            (
                "http://192.168.1.182/discover.json".to_owned(),
                r#"{"FriendlyName":"HDHomeRun PRIME","ModelNumber":"HDHR3-CC","DeviceID":"FFFFFFFF",
                    "TunerCount":3,"BaseURL":"http://192.168.1.182:80",
                    "LineupURL":"http://192.168.1.182:80/lineup.json"}"#
                    .to_owned(),
            ),
            (
                "http://192.168.1.182:80/lineup.json".to_owned(),
                r#"[{"GuideNumber":"4.1","GuideName":"WCMH-DT","HD":1,
                     "VideoCodec":"MPEG2","AudioCodec":"AC3",
                     "URL":"http://192.168.1.111:5004/auto/v4.1"},
                    {"GuideNumber":"4.2","GuideName":"MeTV",
                     "VideoCodec":"MPEG2","AudioCodec":"AC3",
                     "URL":"http://192.168.1.111:5004/auto/v4.2"},
                    {"GuideNumber":"9.9","GuideName":"Scrambled","DRM":1,
                     "URL":"http://192.168.1.111:5004/auto/v9.9"}]"#
                    .to_owned(),
            ),
        ])
    }

    /// The HDHomeRun [`hdhr_device`] as the dashboard saves it.
    fn hdhr_tuner() -> TunerHostInfo {
        TunerHostInfo {
            type_: Some("hdhomerun".to_owned()),
            url: Some("http://192.168.1.182".to_owned()),
            ..TunerHostInfo::default()
        }
    }

    #[tokio::test]
    async fn a_hdhomerun_tuner_refreshes_through_the_hdhomerun_host() {
        // The dispatch bug this replaces: `refresh_guide` fed EVERY tuner's URL
        // to the M3U parser, so an HDHomeRun's `discover.json` parsed as a
        // playlist with no channels and no error at all.
        let mgr = manager_with(FakeFetcher(hdhr_device())).await;
        let saved = mgr.save_tuner_host(hdhr_tuner()).await.expect("save");
        // `IConfigurableTunerHost.Validate` ran and adopted the device id.
        assert_eq!(saved.device_id.as_deref(), Some("FFFFFFFF"));

        mgr.refresh_guide().await.expect("refresh");
        // Read back through the repository, not inline SQL (the SQL-boundary
        // ratchet): `channel_rows` is the lineup in stored order, and
        // `channel_stream_source` is the per-channel tuner facts.
        let rows = crate::guide_repository::channel_rows(
            &mgr.db,
            &LiveTvChannelQuery::default(),
            None,
            false,
        )
        .await
        .expect("channels");
        // The DRM row is dropped, and the identity is `hdhr_{GuideNumber}` —
        // NOT the M3U `m3u_{md5}{md5}` shape.
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "WCMH-DT");
        assert_eq!(rows[0].number.as_deref(), Some("4.1"));
        // No `TunerChannelId`, so no guide key is stored for the match.
        assert_eq!(rows[0].tvg_id, "");
        assert_eq!(rows[1].name, "MeTV");
        for (guide_number, is_hd) in [("4.1", Some(true)), ("4.2", Some(false))] {
            let external = format!("hdhr_{guide_number}");
            let (stored, tuner_id) = crate::guide_repository::channel_stream_source(
                &mgr.db,
                super::internal_channel_id(&external),
            )
            .await
            .expect("stream source")
            .expect("the channel exists under the id derived from its external id");
            assert_eq!(stored.external_id, external);
            // `HD` is absent on 4.2, so the flag is false — not "unknown".
            assert_eq!(stored.is_hd, is_hd);
            assert_eq!(stored.video_codec.as_deref(), Some("MPEG2"));
            assert_eq!(stored.audio_codec.as_deref(), Some("AC3"));
            assert_eq!(
                stored.path,
                format!("http://192.168.1.111:5004/auto/v{guide_number}")
            );
            assert_eq!(tuner_id, saved.id.clone().expect("id"));
        }

        // …and the media source is the HDHomeRun one, not the M3U one: an
        // HDHR3-CC does not transcode, so exactly the native profile exists.
        let channel_id = super::internal_channel_id("hdhr_4.1");
        let sources = mgr
            .get_channel_media_sources(channel_id)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert!(
            source
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("native_")),
            "{:?}",
            source.id
        );
        assert_eq!(source.container.as_deref(), Some("ts"));
        assert!(source.supports_direct_play);
        assert!(source.use_most_compatible_transcoding_profile);
        // `isHd` ⇒ the android-tv 1200 condition's dummy resolution.
        assert_eq!(source.media_streams[0].width, Some(1920));
        assert_eq!(source.media_streams[0].height, Some(1080));
        assert_eq!(source.media_streams[0].bit_rate, Some(15_000_000));
        assert_eq!(source.media_streams[1].bit_rate, Some(448_000));
    }

    #[tokio::test]
    async fn listing_provider_crud_roundtrips() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let saved = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("save");
        assert_eq!(saved.type_.as_deref(), Some("xmltv"));
        let id = saved.id.clone().expect("id");
        assert_eq!(mgr.get_listing_providers().await.expect("list").len(), 1);
        mgr.delete_listing_provider(&id).await.expect("delete");
        let listing_providers = mgr.get_listing_providers().await.expect("list2");
        assert!(listing_providers.is_empty(), "{listing_providers:?}");
    }

    /// `XmlTvListingsProvider.Validate` (v12.2 :333-349): a local guide path
    /// that is not a file is `FileNotFoundException` (`404`) and nothing is
    /// saved; an existing file and a URL whose scheme is in any case save.
    #[tokio::test]
    async fn an_xmltv_provider_must_name_an_existing_file_or_a_url() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let provider = |path: &str| {
            as_xmltv(ListingsProviderInfo {
                path: Some(path.to_owned()),
                ..ListingsProviderInfo::default()
            })
        };

        let missing = dir.path().join("missing.xml");
        let err = mgr
            .save_listing_provider(provider(missing.to_str().expect("utf-8")), false, false)
            .await
            .expect_err("refused");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        let listing_providers = mgr.get_listing_providers().await.expect("list");
        assert!(listing_providers.is_empty(), "{listing_providers:?}");

        let guide = dir.path().join("guide.xml");
        std::fs::write(&guide, XMLTV).expect("write");
        mgr.save_listing_provider(provider(guide.to_str().expect("utf-8")), false, false)
            .await
            .expect("an existing file");
        mgr.save_listing_provider(provider("HTTP://guide/xmltv.xml"), false, false)
            .await
            .expect("a URL");
        assert_eq!(mgr.get_listing_providers().await.expect("list").len(), 2);
    }

    /// `XmlTvListingsProvider.Validate` (v12.4 :333-349) tests the raw string:
    /// an empty or blank `Path` does not start with `http` and `File.Exists`
    /// is false for it, so the save is `FileNotFoundException` (`404`) and
    /// nothing is stored. Only a missing `Path` differs: upstream dereferences
    /// the null (a `500`), Ferrofin answers `400`.
    #[tokio::test]
    async fn an_xmltv_provider_with_an_empty_or_blank_path_is_not_found() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let provider = |path: Option<&str>| {
            as_xmltv(ListingsProviderInfo {
                path: path.map(str::to_owned),
                ..ListingsProviderInfo::default()
            })
        };

        for path in ["", " ", "\t"] {
            let err = mgr
                .save_listing_provider(provider(Some(path)), false, false)
                .await
                .expect_err("refused");
            assert!(
                matches!(err, ServiceError::NotFound(_)),
                "{path:?}: {err:?}"
            );
        }
        let err = mgr
            .save_listing_provider(provider(None), false, false)
            .await
            .expect_err("refused");
        assert!(matches!(err, ServiceError::InvalidInput(_)), "{err:?}");
        let listing_providers = mgr.get_listing_providers().await.expect("list");
        assert!(listing_providers.is_empty(), "{listing_providers:?}");
    }

    /// `XmlTvListingsProvider.GetXml` (v12.4 :63-161) rethrows what failed
    /// when no copy is cached: a file or directory that is not there is
    /// `FileNotFoundException` or `DirectoryNotFoundException`, a `404`
    /// (`ExceptionMiddleware.GetStatusCode`), and an empty path
    /// `ArgumentException`, a `400`. A directory (`UnauthorizedAccessException`)
    /// and a missing `Path` (`NullReferenceException`) stay `500`s. The
    /// lineups, the mapping options and a mapping save all read the guide's
    /// channels through it, the save before it stores anything. The answer leaves
    /// the path out, and a stale cached copy is still read. Stored directly: a
    /// save refuses these paths (`Validate`), an adopted `livetv.xml` does not.
    #[tokio::test]
    async fn a_local_guide_that_is_gone_is_not_found_and_an_empty_path_is_invalid() {
        let mgr = manager_with_fetcher(Arc::new(crate::fetch::ReqwestFetcher::new())).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let at = |name: &str| Some(dir.path().join(name).to_str().expect("utf-8").to_owned());
        let store = |path: Option<String>| {
            let mgr = mgr.clone();
            async move {
                mgr.store_listing_provider(as_xmltv(ListingsProviderInfo {
                    path,
                    ..ListingsProviderInfo::default()
                }))
                .await
                .expect("stored")
                .id
                .expect("id")
            }
        };
        for (path, status) in [
            (at("gone.xml"), 404),
            (at("gone/guide.xml"), 404),
            (Some(" ".to_owned()), 404),
            (Some(String::new()), 400),
            (None, 500),
            (Some(dir.path().to_str().expect("utf-8").to_owned()), 500),
        ] {
            let id = store(path.clone()).await;
            let errors = [
                mgr.get_lineups(Some(&id), Some("xmltv"), None, None)
                    .await
                    .expect_err("lineups"),
                mgr.get_channel_mapping_options(&id)
                    .await
                    .expect_err("options"),
                mgr.set_channel_mapping(&id, "1", "2")
                    .await
                    .expect_err("mapping"),
            ];
            for err in errors {
                let got = match err {
                    ServiceError::NotFound(_) => 404,
                    ServiceError::InvalidInput(_) => 400,
                    ServiceError::BackendSource(_) => 500,
                    _ => 0,
                };
                assert_eq!(got, status, "{path:?}: {err:?}");
                // A user who is not an administrator may read Lineups.
                if status == 404 {
                    assert!(!err.to_string().contains("gone"), "{err}");
                }
            }
            let stored = mgr.listing_provider_by_id(&id).await.expect("provider");
            assert_eq!(
                stored.channel_mappings.len(),
                0,
                "{path:?}: a save that fails stores nothing"
            );
        }

        // A stale copy is read in place of a file that is gone, as upstream's
        // catch returns the cached file.
        let id = store(at("gone.xml")).await;
        let cache_file = mgr.xmltv.cache_file_for_test(&id);
        std::fs::create_dir_all(cache_file.parent().expect("dir")).expect("cache dir");
        std::fs::write(&cache_file, XMLTV).expect("cached copy");
        std::fs::File::options()
            .write(true)
            .open(&cache_file)
            .expect("open")
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(2))
            .expect("stale");
        let lineups = mgr
            .get_lineups(Some(&id), Some("xmltv"), None, None)
            .await
            .expect("the stale copy");
        assert_eq!(lineups.len(), 1, "{lineups:?}");
    }

    /// `XmlTvListingsProvider.GetLanguage`: a guide is read in its provider's
    /// `PreferredLanguage`, else in the server's `PreferredMetadataLanguage`,
    /// read as it is when the guide is read.
    #[tokio::test]
    async fn a_guide_is_read_in_the_provider_or_the_server_language() {
        let guide = "<tv><channel id=\"a\">\
            <display-name lang=\"de\">Erstes</display-name>\
            <display-name lang=\"en\">First</display-name></channel></tv>";
        let server = Arc::new(std::sync::Mutex::new("de".to_owned()));
        let mgr = manager_with(FakeFetcher(HashMap::from([(
            "http://guide/xmltv.xml".to_owned(),
            guide.to_owned(),
        )])))
        .await
        .with_metadata_language({
            let server = Arc::clone(&server);
            Arc::new(move || server.lock().expect("lock").clone())
        });
        let name = |language: Option<&str>| {
            let mgr = mgr.clone();
            let provider = as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                preferred_language: language.map(str::to_owned),
                ..ListingsProviderInfo::default()
            });
            async move {
                mgr.provider_channels(&provider).await.expect("channels")[0]
                    .name
                    .clone()
            }
        };

        assert_eq!(name(Some("en")).await, "First");
        assert_eq!(name(None).await, "Erstes");
        assert_eq!(name(Some("  ")).await, "Erstes", "a blank one is none");
        *server.lock().expect("lock") = "en".to_owned();
        assert_eq!(name(None).await, "First", "the setting is read live");
    }

    /// `TunerHostManager.SaveTunerHost` runs `M3UTunerHost.Validate` first, so
    /// a tuner whose playlist does not open is refused and never stored.
    #[tokio::test]
    async fn an_m3u_tuner_whose_playlist_does_not_open_is_not_saved() {
        let mgr = manager_with_fetcher(Arc::new(crate::fetch::ReqwestFetcher::new())).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.m3u");
        let err = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some(missing.to_str().expect("utf-8").to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect_err("refused");
        assert!(matches!(err, ServiceError::NotFound(_)), "{err:?}");
        let tuner_hosts = mgr.get_tuner_hosts().await.expect("list");
        assert!(tuner_hosts.is_empty(), "{tuner_hosts:?}");
    }

    /// `ListingsManager.SaveListingProvider`'s id rule: a posted id matching a
    /// provider ignoring case replaces it under the posted spelling; one that
    /// matches nothing (an untrimmed one included) gets a fresh id.
    #[tokio::test]
    async fn a_reposted_provider_id_replaces_the_provider_as_spelled() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let provider = |id: Option<&str>, path: &str| {
            as_xmltv(ListingsProviderInfo {
                id: id.map(str::to_owned),
                path: Some(path.to_owned()),
                ..ListingsProviderInfo::default()
            })
        };
        let id = mgr
            .save_listing_provider(provider(None, "http://guide/a.xml"), false, false)
            .await
            .expect("save")
            .id
            .expect("id");

        let upper = id.to_uppercase();
        let replaced = mgr
            .save_listing_provider(provider(Some(&upper), "http://guide/b.xml"), false, false)
            .await
            .expect("replace");
        assert_eq!(replaced.id.as_deref(), Some(upper.as_str()));
        let listed = mgr.get_listing_providers().await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id.as_deref(), Some(upper.as_str()));
        assert_eq!(listed[0].path.as_deref(), Some("http://guide/b.xml"));

        let padded = format!(" {upper} ");
        let added = mgr
            .save_listing_provider(provider(Some(&padded), "http://guide/c.xml"), false, false)
            .await
            .expect("add");
        assert_ne!(added.id.as_deref(), Some(padded.as_str()));
        assert_eq!(mgr.get_listing_providers().await.expect("list").len(), 2);
    }

    /// `TunerHostManager.SaveTunerHost`: a posted id matching a stored host
    /// ignoring case replaces it (`config.TunerHosts[index] = info`), so the
    /// host keeps the posted spelling, and its channels follow it without
    /// changing their ids. An id `FindIndex` matches nothing with (padded with
    /// spaces) adds a host under a fresh id.
    #[tokio::test]
    async fn a_reposted_tuner_id_replaces_the_host_as_spelled() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        let mgr = manager_with(FakeFetcher(sources)).await;
        let tuner = |id: Option<&str>| TunerHostInfo {
            id: id.map(str::to_owned),
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        };
        let id = mgr
            .save_tuner_host(tuner(None))
            .await
            .expect("save")
            .id
            .expect("id");
        mgr.refresh_guide().await.expect("refresh");
        let channels_before = crate::guide_repository::all_channel_ids(&mgr.db)
            .await
            .expect("channels");
        assert_eq!(channels_before.len(), 2);

        let upper = id.to_uppercase();
        let replaced = mgr
            .save_tuner_host(tuner(Some(&upper)))
            .await
            .expect("replace");
        assert_eq!(replaced.id.as_deref(), Some(upper.as_str()));
        let listed = mgr.get_tuner_hosts().await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id.as_deref(), Some(upper.as_str()));

        let mut channels_after = crate::guide_repository::all_channel_ids(&mgr.db)
            .await
            .expect("channels");
        channels_after.sort();
        let mut expected = channels_before.clone();
        expected.sort();
        assert_eq!(channels_after, expected, "channel ids do not move");
        for channel in &channels_before {
            let channel = Uuid::parse_str(channel).expect("guid");
            let (_, host_id) = crate::guide_repository::channel_stream_source(&mgr.db, channel)
                .await
                .expect("read")
                .expect("channel");
            assert_eq!(host_id, upper, "every channel follows its host");
            mgr.tuner_host(&host_id).await.expect("the host is found");
        }

        // The same spelling again changes nothing but the host's settings.
        mgr.save_tuner_host(tuner(Some(&upper)))
            .await
            .expect("same");
        assert_eq!(mgr.get_tuner_hosts().await.expect("list").len(), 1);

        let padded = format!(" {upper} ");
        let added = mgr
            .save_tuner_host(tuner(Some(&padded)))
            .await
            .expect("add");
        assert_ne!(added.id.as_deref(), Some(padded.as_str()));
        assert_ne!(added.id.as_deref(), Some(upper.as_str()));
        assert_eq!(mgr.get_tuner_hosts().await.expect("list").len(), 2);
    }

    /// A fresh configuration-row id whose first hex digit is `lead`, so a test
    /// chooses how ids sort. Fresh, because the test managers share one XMLTV
    /// cache directory, whose files are named by the provider's id.
    fn id_led_by(lead: char) -> String {
        format!("{lead}{}", &Uuid::new_v4().simple().to_string()[1..])
    }

    /// Two fresh ids for the rows added first and second: the first sorts
    /// before the second when `first_sorts_first`, after it otherwise.
    fn first_and_second(first_sorts_first: bool) -> (String, String) {
        let (low, high) = (id_led_by('0'), id_led_by('f'));
        if first_sorts_first {
            (low, high)
        } else {
            (high, low)
        }
    }

    /// Stores an M3U tuner on `url` under `id`, unvalidated, so a test chooses
    /// how its id sorts against the order the tuners are added.
    async fn store_tuner_as(mgr: &FerrofinLiveTvManager, id: &str, url: &str) {
        let info = TunerHostInfo {
            id: Some(id.to_owned()),
            type_: Some("m3u".to_owned()),
            url: Some(url.to_owned()),
            ..TunerHostInfo::default()
        };
        let data = serde_json::to_string(&info).expect("json");
        crate::guide_repository::store_tuner_host(&mgr.db, None, id, url, "m3u", &data)
            .await
            .expect("tuner");
    }

    /// Stores `info` as an XMLTV provider under `id`, unvalidated, as
    /// [`store_tuner_as`] stores a tuner.
    async fn store_provider_as(mgr: &FerrofinLiveTvManager, id: &str, info: ListingsProviderInfo) {
        let info = as_xmltv(ListingsProviderInfo {
            id: Some(id.to_owned()),
            ..info
        });
        let path = info.path.clone().unwrap_or_default();
        let data = serde_json::to_string(&info).expect("json");
        crate::guide_repository::store_listing_provider(&mgr.db, None, id, "xmltv", &path, &data)
            .await
            .expect("provider");
    }

    /// Each stored channel's name, with its logo and its airings' titles.
    async fn guide_by_channel(
        mgr: &FerrofinLiveTvManager,
    ) -> std::collections::BTreeMap<String, (Option<String>, Vec<String>)> {
        let mut out: std::collections::BTreeMap<_, _> =
            crate::guide_repository::test_support::channel_logos(&mgr.db)
                .await
                .expect("channels")
                .into_iter()
                .map(|(name, logo)| (name, (logo, Vec::new())))
                .collect();
        for programme in crate::guide_repository::test_support::program_rows(&mgr.db)
            .await
            .expect("programmes")
        {
            let id = Uuid::parse_str(&programme.channel_id).expect("guid");
            let row = crate::guide_repository::channel_row(&mgr.db, id)
                .await
                .expect("read")
                .expect("channel");
            if let Some((_, titles)) = out.get_mut(&row.name) {
                titles.push(programme.title);
                titles.sort();
            }
        }
        out
    }

    /// `ListingsManager.SaveListingProvider` and `TunerHostManager.SaveTunerHost`
    /// append a new row (`[.. list, info]`) and replace a matched one in place
    /// (`list[index] = info`), so both lists read back in the order the rows
    /// were added whatever their ids, and a row saved again under another
    /// spelling of its id keeps its place.
    #[tokio::test]
    async fn tuners_and_listing_providers_read_back_in_the_order_they_were_added() {
        let ids = [id_led_by('f'), id_led_by('0'), id_led_by('8')];
        let mut sources = HashMap::new();
        for id in &ids {
            sources.insert(format!("http://tuner/{id}.m3u"), M3U.to_owned());
        }
        let mgr = manager_with(FakeFetcher(sources)).await;
        for id in &ids {
            store_tuner_as(&mgr, id, &format!("http://tuner/{id}.m3u")).await;
            store_provider_as(
                &mgr,
                id,
                ListingsProviderInfo {
                    path: Some(format!("http://guide/{id}.xml")),
                    ..ListingsProviderInfo::default()
                },
            )
            .await;
        }

        let first = ids[0].to_uppercase();
        mgr.save_tuner_host(TunerHostInfo {
            id: Some(first.clone()),
            type_: Some("m3u".to_owned()),
            url: Some(format!("http://tuner/{}.m3u", ids[0])),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner saved again");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                id: Some(first.clone()),
                path: Some("http://guide/again.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider saved again");

        let expected = [first.as_str(), ids[1].as_str(), ids[2].as_str()];
        let tuners: Vec<_> = mgr
            .get_tuner_hosts()
            .await
            .expect("tuners")
            .into_iter()
            .map(|t| t.id.unwrap_or_default())
            .collect();
        assert_eq!(tuners, expected);
        let providers = mgr.get_listing_providers().await.expect("providers");
        let provider_ids: Vec<_> = providers
            .iter()
            .map(|p| p.id.clone().unwrap_or_default())
            .collect();
        assert_eq!(provider_ids, expected);
        assert_eq!(providers[0].path.as_deref(), Some("http://guide/again.xml"));
    }

    /// `ListingsManager.GetProgramsAsync` takes a channel's airings from the
    /// first provider, in the order they were added, with any for it in the
    /// guide window; one that binds the channel with none falls through to the
    /// next. `AddProviderMetadata` lets each later provider's logo replace an
    /// earlier one's. Run with the ids both ways round, so no order of ids
    /// passes by chance.
    #[rstest::rstest]
    #[case::first_added_sorts_first(true)]
    #[case::first_added_sorts_last(false)]
    #[tokio::test]
    async fn a_channel_two_providers_bind_shows_the_first_one_with_airings(
        #[case] first_sorts_first: bool,
    ) {
        let (first, second) = first_and_second(first_sorts_first);
        let with_logo = |guide: String, url: &str| {
            guide.replacen(
                "<display-name>Channel One</display-name>",
                &format!("<display-name>Channel One</display-name><icon src=\"{url}\"/>"),
                1,
            )
        };
        // The first binds both channels but has an airing on Channel One only.
        let first_guide = with_logo(
            guide_of(&[("one.tv", 60, 120, "First One", "News")]),
            "http://img/first.png",
        );
        let second_guide = with_logo(
            guide_of(&[
                ("one.tv", 60, 120, "Second One", "News"),
                ("two.tv", 60, 120, "Second Two", "News"),
            ]),
            "http://img/second.png",
        );
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/first.xml".to_owned(), first_guide);
        sources.insert("http://guide/second.xml".to_owned(), second_guide);
        let mgr = manager_with(FakeFetcher(sources)).await;
        store_tuner_as(&mgr, &id_led_by('1'), "http://tuner/playlist.m3u").await;
        for (id, path) in [
            (&first, "http://guide/first.xml"),
            (&second, "http://guide/second.xml"),
        ] {
            let info = ListingsProviderInfo {
                path: Some(path.to_owned()),
                ..ListingsProviderInfo::default()
            };
            store_provider_as(&mgr, id, info).await;
        }

        mgr.refresh_guide().await.expect("refresh");

        let logo = Some("http://img/second.png".to_owned());
        assert_eq!(
            guide_by_channel(&mgr).await,
            std::collections::BTreeMap::from([
                (
                    "Channel One".to_owned(),
                    (logo, vec!["First One".to_owned()])
                ),
                (
                    "Channel Two".to_owned(),
                    (None, vec!["Second Two".to_owned()])
                ),
            ])
        );
    }

    /// `BaseTunerHost.GetChannels`: a channel two tuners of one type list (the
    /// same playlist twice) is the tuner added first's, so a provider enabled
    /// for only the other one binds none of them. Ids both ways round, as
    /// above.
    #[rstest::rstest]
    #[case::first_added_sorts_first(true)]
    #[case::first_added_sorts_last(false)]
    #[tokio::test]
    async fn a_channel_two_tuners_list_is_the_first_tuners(#[case] first_sorts_first: bool) {
        let (first, second) = first_and_second(first_sorts_first);
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), relative_guide());
        let mgr = manager_with(FakeFetcher(sources)).await;
        for id in [&first, &second] {
            store_tuner_as(&mgr, id, "http://tuner/playlist.m3u").await;
        }
        let only_second = ListingsProviderInfo {
            path: Some("http://guide/xmltv.xml".to_owned()),
            enable_all_tuners: false,
            enabled_tuners: vec![Some(second.clone())],
            ..ListingsProviderInfo::default()
        };
        store_provider_as(&mgr, &id_led_by('2'), only_second).await;

        mgr.refresh_guide().await.expect("refresh");

        let channels = crate::guide_repository::all_channel_ids(&mgr.db)
            .await
            .expect("channels");
        assert_eq!(channels.len(), 2);
        for id in channels {
            let id = Uuid::parse_str(&id).expect("guid");
            let (_, host) = crate::guide_repository::channel_stream_source(&mgr.db, id)
                .await
                .expect("read")
                .expect("channel");
            assert_eq!(host, first, "the channel is the first tuner's");
        }
        let programmes = crate::guide_repository::test_support::program_rows(&mgr.db)
            .await
            .expect("programmes");
        assert!(programmes.is_empty(), "{programmes:?}");
    }

    /// A guide with a news airing, a movie, and a series episode (xmltv_ns
    /// `0.5.` → S1E6), so every classification branch of
    /// `XmlTvListingsProvider.GetProgramInfo` is exercised.
    const CLASSIFIED_XMLTV: &str = "<tv>\
        <channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
        <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"one.tv\">\
        <title>Morning Show</title><category>News</category><previously-shown/></programme>\
        <programme start=\"20260725070000 +0000\" stop=\"20260725090000 +0000\" channel=\"one.tv\">\
        <title>Heat</title><sub-title>ignored for movies</sub-title><category>Movie</category>\
        <episode-num system=\"xmltv_ns\">0.5.</episode-num></programme>\
        <programme start=\"20260725090000 +0000\" stop=\"20260725093000 +0000\" channel=\"one.tv\">\
        <title>Bluey</title><sub-title>Keepy Uppy</sub-title><category>Kids</category>\
        <episode-num system=\"xmltv_ns\">0.5.</episode-num><new/><previously-shown/></programme>\
        <programme start=\"20260725093000 +0000\" stop=\"20260725100000 +0000\" channel=\"one.tv\">\
        <title>Late Talk</title><sub-title>With a guest</sub-title></programme>\
        </tv>";

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one guide, every classification branch
    async fn guide_refresh_classifies_programmes_like_the_xmltv_provider() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(CLASSIFIED_XMLTV));
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        // A provider posted without category lists gets Jellyfin's defaults.
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                news_categories: None,
                movie_categories: None,
                kids_categories: None,
                sports_categories: None,
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");

        let all = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("progs");
        assert_eq!(all.total_record_count, 4);
        let by_name = |name: &str| {
            all.items
                .iter()
                .find(|p| p.name.as_deref() == Some(name))
                .cloned()
                .expect(name)
        };

        let news = by_name("Morning Show");
        assert_eq!(
            news.type_,
            ferrofin_model::data::BaseItemKind::Program,
            "GetClientTypeName"
        );
        assert_eq!(news.is_news, Some(true));
        assert_eq!(
            // False flags are absent (`|=` on a null bool? stays null).
            (news.is_movie, news.is_series, news.is_kids),
            (None, None, None)
        );
        // `IsRepeat = IsPreviouslyShown && !IsNew`.
        assert_eq!(news.is_repeat, Some(true));
        // `RunTimeTicks = (EndDate - StartDate).Ticks`: one hour.
        assert_eq!(news.run_time_ticks, Some(36_000_000_000));
        assert_eq!(news.index_number, None);

        // A movie: IsSeries cleared, and with it the episode number and title.
        let movie = by_name("Heat");
        assert_eq!(movie.is_movie, Some(true));
        assert_eq!(movie.is_series, None);
        assert_eq!(movie.index_number, None);
        assert_eq!(movie.episode_title, None);

        // An episode: IsSeries from the episode number, S1E6 from `0.5.`, and
        // <new/> wins over <previously-shown/>.
        let kids = by_name("Bluey");
        assert_eq!((kids.is_kids, kids.is_series), (Some(true), Some(true)));
        assert_eq!(
            (kids.parent_index_number, kids.index_number),
            (Some(1), Some(6))
        );
        assert_eq!(kids.episode_title.as_deref(), Some("Keepy Uppy"));
        assert_eq!(kids.is_repeat, None);

        // A sub-title alone makes a series (`GuideManager.GetProgram` widens
        // IsSeries by the episode title).
        let talk = by_name("Late Talk");
        assert_eq!(talk.is_series, Some(true));
        assert_eq!(talk.index_number, None);

        // The guide filters read the same columns.
        for (query, expected) in [
            (
                InternalItemsQuery {
                    is_news: Some(true),
                    ..Default::default()
                },
                "Morning Show",
            ),
            (
                InternalItemsQuery {
                    is_movie: Some(true),
                    ..Default::default()
                },
                "Heat",
            ),
            (
                InternalItemsQuery {
                    is_kids: Some(true),
                    ..Default::default()
                },
                "Bluey",
            ),
        ] {
            let hits = mgr
                .get_programs(&query, &DtoOptions::default())
                .await
                .expect("filtered");
            assert_eq!(hits.total_record_count, 1, "{expected}");
            assert_eq!(hits.items[0].name.as_deref(), Some(expected));
        }
        assert_eq!(
            mgr.get_programs(
                &InternalItemsQuery {
                    is_sports: Some(true),
                    ..Default::default()
                },
                &DtoOptions::default()
            )
            .await
            .expect("sports")
            .total_record_count,
            0
        );
        assert_eq!(
            mgr.get_programs(
                &InternalItemsQuery {
                    is_series: Some(true),
                    ..Default::default()
                },
                &DtoOptions::default()
            )
            .await
            .expect("series")
            .total_record_count,
            2
        );
    }

    /// Flags and ratings as Jellyfin 12 reads them (`Jellyfin.XmlTv`
    /// 10.12.0-pre1, `XmlTvListingsProvider.GetProgramInfo`): `<live>` and
    /// `<premiere>` count in either form, the rating comes from `<rating>`
    /// alone, and programme child names are matched case-insensitively.
    const FLAGGED_XMLTV: &str = "<tv>\
        <channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
        <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"one.tv\">\
        <title>NFL Football</title><live/></programme>\
        <programme start=\"20260725070000 +0000\" stop=\"20260725090000 +0000\" channel=\"one.tv\">\
        <title>Cup Final</title><live>yes</live><premiere lang=\"en\">First showing</premiere>\
        <star-rating system=\"IMDb\"><value>7.2/10</value></star-rating></programme>\
        <programme start=\"20260725090000 +0000\" stop=\"20260725100000 +0000\" channel=\"one.tv\">\
        <Title>Shouted</Title><Rating system=\"VCHIP\"><Value>TV-14</Value></Rating></programme>\
        </tv>";

    #[tokio::test]
    async fn guide_refresh_reads_live_premiere_and_rating_like_jellyfin_12() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(FLAGGED_XMLTV));
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");

        let all = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("progs");
        let by_name = |name: &str| {
            all.items
                .iter()
                .find(|p| p.name.as_deref() == Some(name))
                .cloned()
                .expect(name)
        };

        // `IsLive = program.IsLive`, set by a `<live>` child in either form.
        let football = by_name("NFL Football");
        assert_eq!(football.is_live, Some(true));
        assert_eq!(football.is_premiere, None);

        // `IsPremiere = program.Premiere is not null`: a `<premiere>` with text
        // counts as much as `<premiere/>`. A star rating is not an
        // OfficialRating (`Ratings.FirstOrDefault()?.Value`).
        let final_ = by_name("Cup Final");
        assert_eq!(
            (final_.is_live, final_.is_premiere),
            (Some(true), Some(true))
        );
        assert_eq!(final_.official_rating, None);

        // Programme children are lower-cased before matching.
        let shouted = by_name("Shouted");
        assert_eq!(shouted.official_rating.as_deref(), Some("TV-14"));
        assert_eq!(shouted.is_live, None);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one lineup's life: refresh, delete, refresh
    async fn refresh_populates_channels_and_guide() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let mgr = manager_with(FakeFetcher(sources)).await;

        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");

        mgr.refresh_guide().await.expect("refresh");

        // Info reports enabled once a tuner is configured.
        assert!(mgr.get_live_tv_info().await.expect("info").is_enabled);

        let channels =
            channels_with_info(&mgr, &LiveTvChannelQuery::default(), &DtoOptions::default()).await;
        assert_eq!(channels.total_record_count, 2);
        assert_eq!(channels.items[0].name.as_deref(), Some("Channel One"));
        assert_eq!(channels.items[0].channel_number.as_deref(), Some("1"));

        let chan_id = channels.items[0].id;
        let (stream, _tuner) = crate::guide_repository::channel_stream_source(&mgr.db, chan_id)
            .await
            .expect("stream")
            .expect("channel");
        assert_eq!(stream.path, "http://tuner/one");

        // The guide programme binds to Channel One (tvg-id one.tv) only.
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("progs");
        assert_eq!(programs.total_record_count, 1);
        assert_eq!(programs.items[0].name.as_deref(), Some("Morning Show"));
        assert_eq!(programs.items[0].channel_id, Some(chan_id));

        // Refresh is idempotent: stable ids mean the counts don't grow.
        mgr.refresh_guide().await.expect("refresh2");
        assert_eq!(
            mgr.get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
                .await
                .expect("c2")
                .total_record_count,
            2
        );
        assert_eq!(
            mgr.get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
                .await
                .expect("p2")
                .total_record_count,
            1
        );

        // Deleting the tuner host leaves its channels and their programmes
        // listed, as `TunerHostManager.DeleteTunerHost` only edits the
        // configuration; the refresh it queues removes them
        // (`CleanDatabase`).
        let host_id = mgr
            .get_tuner_hosts()
            .await
            .expect("h")
            .pop()
            .unwrap()
            .id
            .unwrap();
        mgr.delete_tuner_host(&host_id).await.expect("del host");
        let tuner_hosts = mgr.get_tuner_hosts().await.expect("h2");
        assert!(tuner_hosts.is_empty(), "{tuner_hosts:?}");
        assert_eq!(
            mgr.get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
                .await
                .expect("c3")
                .total_record_count,
            2,
            "listed until the refresh"
        );
        assert_eq!(
            mgr.get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
                .await
                .expect("p3")
                .total_record_count,
            1,
            "airings stay with their channel"
        );
        // Meanwhile no tuner offers the channel a source, so its sources are
        // the item's own placeholder, to be opened
        // (`LiveTvMediaSourceProvider.GetMediaSourcesInternal`'s
        // `NotImplementedException` arm over `LiveTvChannel.GetMediaSources`)…
        let key = chan_id.simple().to_string();
        let sources = mgr
            .get_channel_media_sources(chan_id)
            .await
            .expect("the placeholder source");
        assert_eq!(
            sources,
            vec![ferrofin_model::dto::MediaSourceInfo {
                id: Some(key.clone()),
                name: Some("Channel One".to_owned()),
                is_infinite_stream: true,
                requires_opening: true,
                open_token: Some(format!("LiveTvChannel_{key}_{key}")),
                buffer_ms: Some(1500),
                ..ferrofin_model::dto::MediaSourceInfo::default()
            }]
        );
        // …and opening it is what fails: "Tuner not found.".
        for source_id in [None, Some(key.as_str())] {
            let err = mgr
                .open_channel_stream(chan_id, source_id)
                .await
                .expect_err("no tuner to open");
            assert!(
                matches!(&err, ServiceError::NotFound(m) if m == "Tuner not found."),
                "{err:?}"
            );
        }
        mgr.refresh_guide().await.expect("refresh3");
        assert_eq!(
            mgr.get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
                .await
                .expect("c4")
                .total_record_count,
            0,
            "the refresh removes a deleted tuner's channels"
        );
        assert_eq!(
            mgr.get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
                .await
                .expect("p4")
                .total_record_count,
            0
        );
    }

    /// A channel whose id contains an XML-escapable character must still bind
    /// its programmes. The M3U carries the raw `A&E.us` (M3U is not XML), the
    /// XMLTV carries `A&amp;E.us`; if the guide parser left the entity raw the
    /// `TvgId` join in `insert_programs` would find nothing and every programme
    /// on that channel would be silently dropped.
    #[tokio::test]
    async fn guide_binds_channels_whose_id_needs_xml_escaping() {
        const M3U_AMP: &str = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"A&E.us\" tvg-chno=\"9\",A&E\nhttp://tuner/ae\n";
        const XMLTV_AMP: &str = "<tv>\
            <channel id=\"A&amp;E.us\"><display-name>A&amp;E</display-name></channel>\
            <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"A&amp;E.us\">\
            <title>Storage Wars</title></programme>\
            </tv>";

        let mut sources = HashMap::new();
        sources.insert("http://tuner/ae.m3u".to_owned(), M3U_AMP.to_owned());
        sources.insert("http://guide/ae.xml".to_owned(), dated(XMLTV_AMP));
        let mgr = manager_with(FakeFetcher(sources)).await;

        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/ae.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/ae.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");

        let channels = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("chans");
        assert_eq!(channels.total_record_count, 1);

        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("progs");
        assert_eq!(
            programs.total_record_count, 1,
            "the escaped guide id must join the tuner's raw tvg-id"
        );
        assert_eq!(programs.items[0].name.as_deref(), Some("Storage Wars"));
        assert_eq!(programs.items[0].channel_id, Some(channels.items[0].id));
    }

    #[tokio::test]
    async fn bulk_guide_sync_inserts_every_channel_and_program() {
        // 150 channels and 5000 programmes exceed a single insert chunk in both
        // paths, so this exercises the chunk boundaries and asserts no rows are
        // lost. It also prints the sync wall-time for before/after comparison.
        use std::fmt::Write as _;
        let mut m3u = String::from("#EXTM3U\n");
        for c in 0..150 {
            let _ = write!(
                m3u,
                "#EXTINF:-1 tvg-id=\"ch{c}.tv\" tvg-chno=\"{c}\",Channel {c}\nhttp://tuner/{c}\n"
            );
        }
        let mut xmltv = String::from("<tv>");
        // The guide must DECLARE its channels: `ListingsManager.GetProgramsAsync`
        // resolves a tuner channel to an EPG channel through
        // `GetEpgChannelFromTunerChannel` and gives up when none matches, so a
        // document carrying only <programme> elements yields no listings at all.
        for c in 0..150 {
            let _ = write!(
                xmltv,
                "<channel id=\"ch{c}.tv\"><display-name>Channel {c}</display-name></channel>"
            );
        }
        for p in 0..5000u32 {
            let ch = p % 150;
            let day = guide_day(i64::from(p / 24 / 60 % 8));
            let hh = p / 60 % 24;
            let mm = p % 60;
            let _ = write!(
                xmltv,
                "<programme start=\"{day}{hh:02}{mm:02}00 +0000\" \
                 stop=\"{day}{hh:02}{mm:02}30 +0000\" channel=\"ch{ch}.tv\">\
                 <title>Show {p}</title></programme>"
            );
        }
        xmltv.push_str("</tv>");

        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), m3u);
        sources.insert("http://guide/xmltv.xml".to_owned(), xmltv);
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");

        let started = std::time::Instant::now();
        mgr.refresh_guide().await.expect("refresh");
        eprintln!(
            "bulk guide sync (150 ch / 5000 prog): {:?}",
            started.elapsed()
        );

        let channels = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("chans");
        assert_eq!(channels.total_record_count, 150);
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("progs");
        assert_eq!(programs.total_record_count, 5000);
    }

    /// One channel and one airing more than [`ferrofin_db::BATCH_BIND_CHUNK`]:
    /// the channel and programme upserts and the deletes by id each take more
    /// than one statement, and the lineup keeps its playlist order across the
    /// channel upsert's statements (gl-279).
    #[tokio::test]
    async fn guide_writes_and_deletes_cross_the_bind_chunk() {
        use std::fmt::Write as _;
        let count = ferrofin_db::BATCH_BIND_CHUNK + 1;
        // Names descend down the playlist, so only `SortIndex` keeps its order.
        let name = |c: usize| format!("Channel {:04}", count - c);
        let day = guide_day(0);
        let mut m3u = String::from("#EXTM3U\n");
        let mut xmltv = String::from("<tv>");
        for c in 0..count {
            let _ = write!(
                m3u,
                "#EXTINF:-1 tvg-id=\"ch{c}.tv\" tvg-chno=\"{c}\",{}\nhttp://tuner/{c}\n",
                name(c)
            );
            let _ = write!(
                xmltv,
                "<channel id=\"ch{c}.tv\"><display-name>{}</display-name></channel>\
                 <programme start=\"{day}060000 +0000\" stop=\"{day}070000 +0000\" \
                 channel=\"ch{c}.tv\"><title>Show {c}</title></programme>",
                name(c)
            );
        }
        xmltv.push_str("</tv>");
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), m3u);
        sources.insert("http://guide/xmltv.xml".to_owned(), xmltv);
        let mgr = manager_with(FakeFetcher(sources)).await;
        let host = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner")
            .id
            .expect("tuner id");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");

        let lineup = crate::guide_repository::tuner_lineup(&mgr.db, &host)
            .await
            .expect("lineup");
        let names: Vec<String> = lineup.into_iter().map(|row| row.name).collect();
        assert_eq!(names, Vec::from_fn(count, name));

        let programs = crate::guide_repository::all_program_ids(&mgr.db)
            .await
            .expect("programmes");
        assert_eq!(programs.len(), count);
        let mut conn = mgr.db.writer().acquire().await.expect("connection");
        crate::guide_repository::delete_programs_in(&mut conn, &programs)
            .await
            .expect("delete programmes");
        drop(conn);
        let left = crate::guide_repository::all_program_ids(&mgr.db)
            .await
            .expect("programmes left");
        assert!(left.is_empty(), "{} programmes left", left.len());

        let channels = crate::guide_repository::all_channel_ids(&mgr.db)
            .await
            .expect("channels");
        assert_eq!(channels.len(), count);
        crate::guide_repository::delete_channels(&mgr.db, &channels)
            .await
            .expect("delete channels");
        let left = crate::guide_repository::all_channel_ids(&mgr.db)
            .await
            .expect("channels left");
        assert!(left.is_empty(), "{} channels left", left.len());
    }

    /// Builds a two-channel guide whose airings sit at fixed offsets from *now*,
    /// so the airing/has-aired filters can be asserted without freezing the
    /// clock. Offsets are in minutes relative to the current instant.
    fn relative_guide() -> String {
        guide_of(&[
            // Already over, but inside the refresh's one-hour lead-in — an
            // airing that ended more than an hour ago is not in the guide
            // window at all, so upstream would not have it either and neither
            // does Ferrofin.
            ("one.tv", -55, -45, "Aired", "News"),
            ("one.tv", -30, 30, "Now Playing", "Drama"),
            ("one.tv", 120, 180, "Later", "Comedy"),
            ("two.tv", -10, 50, "Two Now", "News"),
        ])
    }

    /// A guide over the two [`M3U`] channels with `airings` as
    /// `(channel, from, to, title, genre)`, offsets in minutes from now.
    fn guide_of(airings: &[(&str, i64, i64, &str, &str)]) -> String {
        use std::fmt::Write as _;
        let now = chrono::Utc::now();
        let mut xml = String::from(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>",
        );
        for &(channel, from, to, title, genre) in airings {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title><category>{genre}</category></programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// A manager whose guide holds [`relative_guide`] over the two [`M3U`]
    /// channels.
    async fn manager_with_relative_guide() -> FerrofinLiveTvManager {
        manager_with_guide(relative_guide()).await
    }

    /// A manager whose guide is `guide` over the two [`M3U`] channels.
    async fn manager_with_guide(guide: String) -> FerrofinLiveTvManager {
        manager_with_guide_on(ferrofin_db::test_support::test_db().await, guide).await
    }

    /// [`manager_with_guide`], over `db`.
    async fn manager_with_guide_on(
        db: ferrofin_db::Database,
        guide: String,
    ) -> FerrofinLiveTvManager {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), guide);
        let mgr = manager_on(db, Arc::new(FakeFetcher(sources)));
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");
        mgr
    }

    /// The Live TV `UserView` the channel items must parent to. A fake because
    /// provisioning the row is `ferrofin-core`'s job (and its test's); what this
    /// test is about is that the guide refresh USES it.
    struct FixedLiveTvView(Uuid);

    #[async_trait::async_trait]
    impl ferrofin_traits::library::UserViewManager for FixedLiveTvView {
        async fn get_user_views(
            &self,
            _user_id: Uuid,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_media_folders(&self) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_user_root_children(
            &self,
            _user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_latest_items(
            &self,
            _query: &ferrofin_traits::options::LatestItemsQuery,
            _options: &DtoOptions,
        ) -> Result<Vec<(Option<BaseItemEntity>, Vec<BaseItemEntity>)>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_internal_live_tv_folder_id(&self) -> Result<Option<Uuid>, ServiceError> {
            Ok(Some(self.0))
        }
    }

    /// The stored `BaseItems` channel-item rows, id-ordered.
    async fn stored_channel_items(
        mgr: &FerrofinLiveTvManager,
    ) -> Vec<(String, Option<String>, Option<String>)> {
        crate::guide_repository::test_support::stored_channel_items(&mgr.db)
            .await
            .expect("channel items")
    }

    /// The wiring a channel-item test needs: a manager with an item store, a
    /// Live TV view row to parent to, and one M3U tuner in the lineup.
    struct ChannelItemLab {
        mgr: FerrofinLiveTvManager,
        persistence: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService>,
        items: Arc<dyn ferrofin_traits::persistence::ItemRepository>,
        view: Uuid,
        tuner: TunerHostInfo,
        /// The playlist and guide bodies, swappable between refreshes.
        sources: Arc<SwappableFetcher>,
    }

    async fn channel_item_lab() -> ChannelItemLab {
        item_lab(M3U, None).await
    }

    /// [`channel_item_lab`] over the playlist `m3u`, plus a listings provider
    /// serving `xmltv` when there is one.
    async fn item_lab(m3u: &str, xmltv: Option<String>) -> ChannelItemLab {
        item_lab_reading_through(m3u, xmltv, |items| items).await
    }

    /// [`item_lab`], with the guide refresh reading items through the
    /// repository `wrap` returns over the real one; the lab's own `items`
    /// stays the real one.
    async fn item_lab_reading_through(
        m3u: &str,
        xmltv: Option<String>,
        wrap: impl FnOnce(
            Arc<dyn ferrofin_traits::persistence::ItemRepository>,
        ) -> Arc<dyn ferrofin_traits::persistence::ItemRepository>,
    ) -> ChannelItemLab {
        item_lab_on(ferrofin_db::test_support::test_db().await, m3u, xmltv, wrap).await
    }

    /// [`item_lab_reading_through`], on `db`.
    async fn item_lab_on(
        db: Database,
        m3u: &str,
        xmltv: Option<String>,
        wrap: impl FnOnce(
            Arc<dyn ferrofin_traits::persistence::ItemRepository>,
        ) -> Arc<dyn ferrofin_traits::persistence::ItemRepository>,
    ) -> ChannelItemLab {
        let view = Uuid::from_u128(0x2b2b_ca16_aacc_8a14_d53a_11bb_829e_afa5);
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), m3u.to_owned());
        if let Some(xmltv) = &xmltv {
            sources.insert("http://guide/xmltv.xml".to_owned(), xmltv.clone());
        }
        let sources = Arc::new(SwappableFetcher(std::sync::Mutex::new(sources)));
        let mgr = manager_on(db, Arc::clone(&sources) as Arc<dyn SourceFetcher>);
        let item_type_lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::ItemTypeLookup::new());
        let persistence: Arc<dyn ferrofin_traits::persistence::ItemPersistenceService> = Arc::new(
            ferrofin_core::FerrofinItemPersistenceService::new(mgr.db.clone()),
        );
        let repository = Arc::new(ferrofin_core::FerrofinItemRepository::new(
            mgr.db.clone(),
            item_type_lookup,
        ));
        let items: Arc<dyn ferrofin_traits::persistence::ItemRepository> = repository.clone();
        let scorer = Arc::new(ferrofin_core::item_visibility::ItemVisibility::new(
            mgr.db.clone(),
            Arc::clone(&items),
            Arc::new(ferrofin_core::LocalizationManager::new("US")),
            String::new(),
        ));
        // The parent row has to exist: `BaseItems.ParentId` is a real foreign
        // key, which is exactly why upstream's `GetInternalLiveTvFolder()`
        // CREATES the view before a channel is stored under it.
        persistence
            .save_items(&[BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(view),
                type_: "MediaBrowser.Controller.Entities.UserView".to_owned(),
                name: Some("Live TV".to_owned()),
                is_folder: true,
                ..BaseItemEntity::default()
            }])
            .await
            .expect("live tv view");
        mgr.set_item_store(
            Arc::clone(&persistence),
            wrap(Arc::clone(&items)),
            Arc::new(FixedLiveTvView(view)),
            scorer,
            repository,
        );
        let tuner = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner");
        if xmltv.is_some() {
            mgr.save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("listings provider");
        }
        ChannelItemLab {
            mgr,
            persistence,
            items,
            view,
            tuner,
            sources,
        }
    }

    /// A guide refresh mirrors the lineup into `BaseItems` and removes the rows
    /// that left it.
    ///
    /// Port of `GuideManager.GetChannel`'s `CreateItem`/`UpdateItemAsync`
    /// (v10.11.8 GuideManager.cs:375-468) plus
    /// `CleanDatabase(newChannelIdList, [BaseItemKind.LiveTvChannel], …)`
    /// (:147). Without the first half `GET /Items/{channelId}` answers 404 for
    /// an id `GET /LiveTv/Channels` just handed the client; without the second,
    /// a removed tuner's channels haunt every recursive query for ever.
    #[tokio::test]
    async fn a_guide_refresh_stores_the_lineup_as_items_and_cleans_the_departed() {
        let lab = channel_item_lab().await;
        let (mgr, persistence) = (&lab.mgr, &lab.persistence);
        mgr.refresh_guide().await.expect("refresh");

        let lineup = channel_ids(mgr).await;
        assert_eq!(lineup.len(), 2);
        let stored = stored_channel_items(mgr).await;
        assert_eq!(
            stored.len(),
            2,
            "every channel in the lineup is an item row"
        );
        let parent = ferrofin_db::store::guid_to_db(lab.view);
        for (id, parent_id, top_parent_id) in &stored {
            assert!(
                lineup.contains(&Uuid::parse_str(id).expect("guid")),
                "a stored channel item is one of the lineup's channels"
            );
            // `item.ParentId = parentFolderId`, and the same id is the row's
            // TopParentId — which is what puts a channel in the recursive user
            // universe.
            assert_eq!(parent_id.as_deref(), Some(parent.as_str()));
            assert_eq!(top_parent_id.as_deref(), Some(parent.as_str()));
        }

        // A channel item whose channel is no longer in any tuner's lineup goes
        // on the next refresh — and only that one.
        let ghost = Uuid::new_v4();
        persistence
            .save_items(&[BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(ghost),
                type_: crate::projection::CHANNEL_TYPE_NAME.to_owned(),
                name: Some("Departed".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("ghost");
        assert_eq!(stored_channel_items(mgr).await.len(), 3);

        mgr.refresh_guide().await.expect("second refresh");
        let after = stored_channel_items(mgr).await;
        assert_eq!(after.len(), 2, "the departed channel item was cleaned");
        assert!(
            !after
                .iter()
                .any(|(id, ..)| Uuid::parse_str(id).ok() == Some(ghost))
        );
    }

    /// Each channel item's one ancestor is the Live TV view, as upstream's save
    /// writes `GetAncestorIds()` (`ItemPersistenceService.cs:321-322,
    /// 424-477`): the view is the channel's only parent and lies in no library.
    /// Every refresh writes them, so a channel an earlier build stored without
    /// them, and unchanged since, gets them; a stale ancestor goes.
    #[tokio::test]
    async fn a_guide_refresh_records_the_live_tv_view_as_each_channels_ancestor() {
        use crate::guide_repository::test_support::channel_ancestors;
        let lab = channel_item_lab().await;
        let (mgr, persistence) = (&lab.mgr, &lab.persistence);
        mgr.refresh_guide().await.expect("refresh");
        let view = ferrofin_db::store::guid_to_db(lab.view);
        let channels: Vec<String> = stored_channel_items(mgr)
            .await
            .into_iter()
            .map(|(id, ..)| id)
            .collect();
        assert_eq!(channels.len(), 2);
        let want: Vec<(String, String)> = channels
            .iter()
            .map(|id| (id.clone(), view.clone()))
            .collect();
        assert_eq!(channel_ancestors(&mgr.db).await.expect("read"), want);

        // One channel stored without its row, the other under a stale one.
        let stale = Uuid::new_v4();
        persistence
            .save_items(&[BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(stale),
                type_: "MediaBrowser.Controller.Entities.Folder".to_owned(),
                is_folder: true,
                ..BaseItemEntity::default()
            }])
            .await
            .expect("stale parent");
        let ids: Vec<Uuid> = channels
            .iter()
            .map(|id| Uuid::parse_str(id).expect("guid"))
            .collect();
        persistence.set_ancestors(ids[0], &[]).await.expect("clear");
        persistence
            .set_ancestors(ids[1], &[stale])
            .await
            .expect("stale");
        mgr.refresh_guide().await.expect("second refresh");
        assert_eq!(channel_ancestors(&mgr.db).await.expect("read"), want);
    }

    /// `TunerHostManager.DeleteTunerHost` queues a guide refresh, and that
    /// refresh's `CleanDatabase` passes remove the host's channel and programme
    /// items, the last host's included: the refresh has no early return for an
    /// empty tuner list. The programme items are what this adds to
    /// `an_empty_lineup_cleans_every_channel_item`: they belong to a listings
    /// provider that is still configured.
    #[tokio::test]
    async fn a_refresh_after_the_last_tuner_is_deleted_removes_its_items() {
        let lab = item_lab(M3U, Some(dated(XMLTV))).await;
        let mgr = &lab.mgr;
        mgr.refresh_guide().await.expect("refresh");
        assert_eq!(stored_channel_items(mgr).await.len(), 2);
        let found = stored_program_items(mgr).await;
        assert!(!found.is_empty(), "{found:?}");

        mgr.delete_tuner_host(lab.tuner.id.as_deref().expect("tuner id"))
            .await
            .expect("delete");
        // The delete leaves the items to the refresh, as upstream's does.
        assert_eq!(stored_channel_items(mgr).await.len(), 2);
        let found = stored_program_items(mgr).await;
        assert!(!found.is_empty(), "{found:?}");
        mgr.refresh_guide().await.expect("refresh after the delete");
        let found = stored_channel_items(mgr).await;
        assert!(found.is_empty(), "{found:?}");
        let found = stored_program_items(mgr).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// A channel that left the lineup and comes back gets its users' data
    /// back. `CleanDatabase` deleted its item, which parked the rows on the
    /// deletion placeholder. Upstream's first refresh of the recreated item
    /// re-attaches them (`MetadataService.SaveItemAsync` →
    /// `ReattachUserDataAsync`), and so does creating the item here.
    #[tokio::test]
    async fn a_channel_that_returns_to_the_lineup_gets_its_user_data_back() {
        use crate::guide_repository::test_support::{favorite_holder, seed_favorite};
        let lab = channel_item_lab().await;
        let (mgr, persistence) = (&lab.mgr, &lab.persistence);
        mgr.refresh_guide().await.expect("refresh");
        let users: Arc<dyn ferrofin_traits::library::UserManager> = Arc::new(
            ferrofin_core::user_manager::FerrofinUserManager::new(mgr.db.clone()),
        );
        let user = users.create_user("couch").await.expect("user");
        let channel = stored_channel_items(mgr).await[0].0.clone();
        let key = channel.to_lowercase();
        seed_favorite(&mgr.db, &channel, &user.id)
            .await
            .expect("favourite");

        // The channel leaves the lineup: its item goes, the favourite is parked.
        persistence
            .delete_items(&[Uuid::parse_str(&channel).expect("guid")])
            .await
            .expect("delete");
        let parked = favorite_holder(&mgr.db, &user.id, &key)
            .await
            .expect("read");
        assert_ne!(parked.as_deref(), Some(channel.as_str()), "parked");

        // It comes back: the recreated item takes the favourite again.
        mgr.refresh_guide().await.expect("refresh again");
        assert_eq!(
            favorite_holder(&mgr.db, &user.id, &key)
                .await
                .expect("read"),
            Some(channel)
        );
    }

    /// A guide refresh assigns only the properties it owns, onto the item it
    /// LOADED — everything else on a channel survives it.
    ///
    /// `GuideManager.GetChannel` (v10.11.8 GuideManager.cs:375-468) reads the
    /// item back with `GetItemById`, assigns Tags/ParentId/ChannelType/
    /// ServiceName/ExternalId/Number/Name onto it and persists with
    /// `UpdateItemAsync`. A channel item is a REAL item now, so
    /// `POST /Items/{channelId}` can write to it — and Ferrofin's `save_items`
    /// is a full-column upsert, so mirroring a freshly built entity instead
    /// would revert every edit at the next `RefreshGuide`, silently, on a 24h
    /// timer.
    #[tokio::test]
    async fn a_guide_refresh_does_not_revert_an_edited_channel() {
        let lab = channel_item_lab().await;
        let (mgr, persistence, items) = (&lab.mgr, &lab.persistence, &lab.items);
        mgr.refresh_guide().await.expect("refresh");
        let edited = Uuid::parse_str(&stored_channel_items(mgr).await[0].0).expect("guid");

        let mut row = channel_item(items, edited).await;
        row.overview = Some("Written by the metadata editor".to_owned());
        row.custom_rating = Some("PG".to_owned());
        row.is_locked = true;
        persistence.save_items(&[row]).await.expect("editor write");

        mgr.refresh_guide().await.expect("second refresh");
        let kept = channel_item(items, edited).await;
        assert_eq!(
            kept.overview.as_deref(),
            Some("Written by the metadata editor"),
            "a guide refresh must not revert an edited channel"
        );
        assert_eq!(kept.custom_rating.as_deref(), Some("PG"));
        assert!(kept.is_locked);
        // …and the fields the refresh DOES own are still the lineup's.
        assert_eq!(
            kept.parent_id.as_deref(),
            Some(ferrofin_db::store::guid_to_db(lab.view).as_str())
        );
        assert_eq!(
            kept.type_,
            crate::projection::CHANNEL_TYPE_NAME,
            "the refresh still owns the item's type"
        );
    }

    /// Each channel item's `Data` holds what Jellyfin serialises for a
    /// `LiveTvChannel` (`BaseItemMapper.cs:266-268`): `Number` and
    /// `ChannelType` are kept nowhere else in a Jellyfin database, so a
    /// returned Jellyfin reads a channel without them as unnumbered TV
    /// (gl-1966). A row an earlier build stored with no `Data` gets it at the
    /// next refresh, and a row Jellyfin wrote takes the lineup's number and
    /// keeps its other keys.
    #[tokio::test]
    async fn a_guide_refresh_stores_each_channels_number_and_type_in_its_data() {
        const LINEUP: &str = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"news.tv\" tvg-chno=\"101\",Test News\nhttp://tuner/news\n\
            #EXTINF:-1 tvg-id=\"jazz.fm\" tvg-chno=\"102\" radio=\"true\",Test Jazz\nhttp://tuner/jazz\n";
        let lab = item_lab(LINEUP, None).await;
        let (mgr, persistence, items) = (&lab.mgr, &lab.persistence, &lab.items);
        let by_name = || async {
            let mut rows = HashMap::new();
            for (id, ..) in stored_channel_items(mgr).await {
                let row = channel_item(items, Uuid::parse_str(&id).expect("guid")).await;
                rows.insert(row.name.clone().expect("name"), row);
            }
            rows
        };
        mgr.refresh_guide().await.expect("refresh");
        let rows = by_name().await;
        assert_eq!(
            rows["Test News"].data.as_deref(),
            Some(
                r#"{"Number":"101","ChannelType":"TV","IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"RemoteTrailers":[]}"#
            )
        );
        assert_eq!(
            rows["Test Jazz"].data.as_deref(),
            Some(
                r#"{"Number":"102","ChannelType":"Radio","IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"RemoteTrailers":[]}"#
            )
        );

        let mut earlier = rows["Test News"].clone();
        earlier.data = None;
        let mut jellyfin = rows["Test Jazz"].clone();
        jellyfin.data = Some(
            r#"{"Number":"99","ChannelType":"Radio","IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"DateLastSaved":"2026-11-27T00:09:50.4414863Z","RemoteTrailers":[]}"#
                .to_owned(),
        );
        persistence
            .save_items(&[earlier, jellyfin])
            .await
            .expect("rows as stored before");
        mgr.refresh_guide().await.expect("second refresh");
        let rows = by_name().await;
        assert_eq!(
            rows["Test News"].data.as_deref(),
            Some(
                r#"{"Number":"101","ChannelType":"TV","IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"RemoteTrailers":[]}"#
            ),
            "a row stored with no Data gets it at the next refresh"
        );
        let kept = ferrofin_db::item_data::parse_data(rows["Test Jazz"].data.as_deref());
        assert_eq!(kept["Number"], "102", "the refresh owns the number");
        assert_eq!(kept["ChannelType"], "Radio");
        assert_eq!(kept["DateLastSaved"], "2026-11-27T00:09:50.4414863Z");
    }

    /// `CleanDatabase` runs on an empty-but-successful lineup too.
    ///
    /// The upstream guard is the `cleanDatabase` flag, which ONLY a thrown
    /// `RefreshChannelsInternal` clears (v10.11.8 GuideManager.cs:130-134,
    /// :145-148) — never an empty lineup. Removing the last tuner leaves no
    /// lineup, so the next refresh sees an empty one and must take its channel
    /// rows and items with it rather than leave them answering
    /// `GET /Items/{id}` for ever. Ferrofin has no empty-because-failed case to
    /// confuse this with: a failed lineup fetch never reaches
    /// `replace_channels`, so the cached channel rows survive and the lineup
    /// read back is NOT empty.
    #[tokio::test]
    async fn an_empty_lineup_cleans_every_channel_item() {
        let lab = channel_item_lab().await;
        let mgr = &lab.mgr;
        mgr.refresh_guide().await.expect("refresh");
        assert_eq!(stored_channel_items(mgr).await.len(), 2);

        mgr.delete_tuner_host(lab.tuner.id.as_deref().expect("tuner id"))
            .await
            .expect("delete tuner");
        mgr.refresh_guide().await.expect("second refresh");
        assert!(
            stored_channel_items(mgr).await.is_empty(),
            "an empty lineup cleans every channel item"
        );
    }

    /// The stored `BaseItems` programme rows, id-ordered.
    async fn stored_program_items(
        mgr: &FerrofinLiveTvManager,
    ) -> Vec<(String, Option<String>, Option<String>, Option<String>)> {
        crate::guide_repository::test_support::stored_program_items(&mgr.db)
            .await
            .expect("programme items")
    }

    /// A programme's `ShowId` is the listings provider's, byte for byte.
    ///
    /// The expected value is not this test's invention: it is the `ShowId`
    /// column a real Jellyfin 10.11.8 wrote for the airing named
    /// "Parity Show 16 on parity1" in the parity lab's database. `GetMD5`
    /// hashes UTF-16LE bytes and wraps them in a .NET `Guid`, whose first three
    /// fields print little-endian — get either half wrong and a DVR series rule
    /// groups different showings than Jellyfin's would.
    #[test]
    fn a_show_id_matches_the_listings_provider_hash() {
        assert_eq!(
            derive_show_id(
                "Parity Show 16 on parity1",
                None,
                None,
                None,
                false,
                false,
                None
            ),
            "b99e02d458f3a83412cf9e878f0464aa"
        );
        // The episode branch REPLACES the accumulated string rather than
        // appending to it — upstream's code as written
        // (XmlTvListingsProvider.cs:186-213).
        assert_eq!(
            derive_show_id(
                "Ignored",
                Some("Also ignored"),
                Some(1),
                Some(6),
                true,
                false,
                None
            ),
            ferrofin_common::extensions::get_md5("-6")
                .simple()
                .to_string()
        );
    }

    /// A guide refresh mirrors the ingested airings into `BaseItems` and
    /// removes the rows that left the guide.
    ///
    /// Port of `GuideManager`'s `CreateItems(newPrograms, currentChannel, …)` /
    /// `UpdateItemsAsync(updatedPrograms, …)` (v10.11.8 GuideManager.cs:277-291)
    /// and the `CleanDatabase(newProgramIdList, [BaseItemKind.LiveTvProgram], …)`
    /// one line below the channel one (:147). Without it
    /// `GET /Items?recursive=true&includeItemTypes=LiveTvProgram` is empty and
    /// `GET /Items/{programId}` 404s for an id `GET /LiveTv/Programs` just
    /// handed the client.
    #[tokio::test]
    async fn a_guide_refresh_stores_its_airings_as_items_and_cleans_the_departed() {
        let lab = program_item_lab().await;
        let (mgr, persistence) = (&lab.mgr, &lab.persistence);
        mgr.refresh_guide().await.expect("refresh");

        let stored = stored_program_items(mgr).await;
        assert_eq!(stored.len(), 1, "the guide's one airing is an item");
        let channels = channel_ids(mgr).await;
        let view = ferrofin_db::store::guid_to_db(lab.view);
        let (id, parent_id, top_parent_id, presentation_key) = &stored[0];
        // `CreateItems(newPrograms, currentChannel, …)` — the CHANNEL is the
        // parent; `TopParentId` is the walk up to the Live TV view, and it is
        // what puts the airing inside the recursive user universe.
        assert!(
            channels
                .contains(&Uuid::parse_str(parent_id.as_deref().expect("parent")).expect("guid"))
        );
        assert_eq!(top_parent_id.as_deref(), Some(view.as_str()));
        // NULL, because the guide refresh calls `RefreshMetadata` on a CHANNEL
        // only (GuideManager.cs:305) and only `MetadataService` populates this
        // column. SQLite groups NULLs together, so the whole guide collapses to
        // one row on an unfiltered recursive page — which is what a real
        // 10.11.8 does.
        assert_eq!(presentation_key.as_deref(), None);

        // An airing the guide no longer carries goes on the next refresh — and
        // only that one.
        let ghost = Uuid::new_v4();
        persistence
            .save_items(&[BaseItemEntity {
                id: ferrofin_db::store::guid_to_db(ghost),
                type_: crate::projection::PROGRAM_TYPE_NAME.to_owned(),
                name: Some("Departed".to_owned()),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("ghost");
        assert_eq!(stored_program_items(mgr).await.len(), 2);

        mgr.refresh_guide().await.expect("second refresh");
        let after = stored_program_items(mgr).await;
        assert_eq!(after.len(), 1, "the departed airing was cleaned");
        assert_eq!(&after[0].0, id);
    }

    /// A guide refresh assigns only the properties the listing owns, onto the
    /// item it LOADED — everything else on a programme survives it.
    ///
    /// The programme half of `a_guide_refresh_does_not_revert_an_edited_channel`,
    /// and for the same reason: `GuideManager.GetProgram` (GuideManager.cs:473-640)
    /// assigns onto the item pulled out of `existingPrograms`, while Ferrofin's
    /// `save_items` is a full-column upsert that would revert every edit on the
    /// guide timer.
    #[tokio::test]
    async fn a_guide_refresh_does_not_revert_an_edited_programme() {
        let lab = program_item_lab().await;
        let (mgr, persistence, items) = (&lab.mgr, &lab.persistence, &lab.items);
        mgr.refresh_guide().await.expect("refresh");
        let edited = Uuid::parse_str(&stored_program_items(mgr).await[0].0).expect("guid");

        let mut row = channel_item(items, edited).await;
        row.custom_rating = Some("PG".to_owned());
        row.is_locked = true;
        persistence.save_items(&[row]).await.expect("editor write");
        // A stale etag, so the refresh merges the listing onto the row rather
        // than taking `GetProgram`'s fast path, which would leave it whole.
        persistence
            .save_provider_id(edited, "ProgramEtag", "xmltv-sha256-v1:STALE")
            .await
            .expect("stale etag");

        mgr.refresh_guide().await.expect("second refresh");
        let etag = persistence
            .provider_ids_for_items(&[edited])
            .await
            .expect("ids")
            .remove(&edited)
            .unwrap_or_default();
        assert!(
            etag.iter().all(|(_, value)| !value.ends_with("STALE")),
            "the listing was merged: {etag:?}"
        );
        let kept = channel_item(items, edited).await;
        assert_eq!(kept.custom_rating.as_deref(), Some("PG"));
        assert!(kept.is_locked);
        // …and the fields the listing DOES own are still the guide's.
        assert_eq!(kept.name.as_deref(), Some("Morning Show"));
        assert_eq!(kept.tags.as_deref(), Some("News"));
        assert_eq!(kept.genres.as_deref(), Some("News"));
        assert!(kept.is_virtual_item);
        assert_eq!(kept.unrated_type.as_deref(), Some("LiveTvProgram"));
        // `OnMetadataChanged` scores the merged item: the editor's rating.
        assert_eq!(kept.inherited_parental_rating_value, Some(us_score("PG")));
    }

    /// Each airing's genres become its `ItemValues` links, written in the
    /// batched form. An edited list stays while the listing's XMLTV etag is the
    /// stored one (`GetProgram`'s fast path, gl-763); once the listing is
    /// processed again, its list replaces the stored one.
    #[tokio::test]
    async fn a_guide_refresh_links_each_airings_genres_and_replaces_a_changed_list() {
        let lab = program_item_lab().await;
        let (mgr, persistence, items) = (&lab.mgr, &lab.persistence, &lab.items);
        mgr.refresh_guide().await.expect("refresh");
        let links = crate::guide_repository::test_support::program_genre_links(&mgr.db)
            .await
            .expect("links");
        let id = stored_program_items(mgr).await[0].0.clone();
        assert_eq!(links, [(id.clone(), "News".to_owned())]);

        // A stored list that no longer matches the listing, with its links.
        let airing = Uuid::parse_str(&id).expect("guid");
        let mut row = channel_item(items, airing).await;
        row.genres = Some("Drama".to_owned());
        persistence.save_items(&[row]).await.expect("stale genres");
        persistence
            .save_item_values(
                airing,
                &[(
                    i32::from(ferrofin_db::enums::ItemValueType::Genre),
                    "Drama".to_owned(),
                )],
            )
            .await
            .expect("stale links");

        mgr.refresh_guide().await.expect("second refresh");
        let links = crate::guide_repository::test_support::program_genre_links(&mgr.db)
            .await
            .expect("links");
        assert_eq!(
            links,
            [(id.clone(), "Drama".to_owned())],
            "the etag matched"
        );

        // A stored etag that no longer matches the listing's.
        persistence
            .save_provider_id(airing, "ProgramEtag", "xmltv-sha256-v1:STALE")
            .await
            .expect("stale etag");
        mgr.refresh_guide().await.expect("third refresh");
        let links = crate::guide_repository::test_support::program_genre_links(&mgr.db)
            .await
            .expect("links");
        assert_eq!(links, [(id, "News".to_owned())]);
    }

    /// The airings are read once the channels are bound, so a guide that lists
    /// its `<channel>` elements after the programmes (XMLTV allows either
    /// order) still binds, and only the mapped channels' airings inside the
    /// window are stored: an unmapped channel's and a far-future one's are
    /// dropped as they are read.
    #[tokio::test]
    async fn a_guide_whose_channels_follow_its_airings_binds_only_the_mapped_window() {
        use std::fmt::Write as _;
        let now = chrono::Utc::now();
        let mut xml = String::from("<tv>");
        for (channel, from, to, title) in [
            ("one.tv", -30, 30, "One Now"),
            ("two.tv", 60, 120, "Two Later"),
            ("three.tv", -30, 30, "Unmapped"),
            ("one.tv", 60 * 24 * 30, 60 * 24 * 30 + 60, "Next Month"),
        ] {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title></programme>"
            );
        }
        xml.push_str(
            "<channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>\
             <channel id=\"three.tv\"><display-name>Channel Three</display-name></channel>\
             </tv>",
        );
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), xml);
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");

        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs");
        let mut names: Vec<&str> = programs
            .items
            .iter()
            .filter_map(|p| p.name.as_deref())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["One Now", "Two Later"]);
    }

    /// The wiring a programme-item test needs: the channel lab plus a listings
    /// provider whose XMLTV covers the lineup.
    async fn program_item_lab() -> ChannelItemLab {
        item_lab(M3U, Some(dated(XMLTV))).await
    }

    /// One airing of [`RATED_AIRINGS`]: `(channel, from, to, title, category,
    /// rating)`, offsets in minutes from now.
    type RatedAiring = (
        &'static str,
        i64,
        i64,
        &'static str,
        &'static str,
        Option<&'static str>,
    );

    /// Two airings on now, one of them rated TV-MA, and the rest of Channel
    /// One's evening, one of it unrated and one News.
    const RATED_AIRINGS: &[RatedAiring] = &[
        ("one.tv", -10, 50, "Late Thriller", "Drama", Some("TV-MA")),
        ("one.tv", 120, 180, "Adult Drama", "Drama", Some("TV-MA")),
        ("one.tv", 180, 240, "Cartoon Hour", "Comedy", Some("TV-G")),
        ("one.tv", 240, 300, "Mystery Feature", "Drama", None),
        ("one.tv", 300, 360, "Evening News", "News", Some("TV-G")),
        ("two.tv", -5, 55, "Garden Hour", "Lifestyle", Some("TV-G")),
    ];

    /// [`RATED_AIRINGS`] as an XMLTV guide over the two [`M3U`] channels.
    fn rated_guide() -> String {
        use std::fmt::Write as _;
        let now = chrono::Utc::now();
        let mut xml = String::from(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>",
        );
        for &(channel, from, to, title, category, rating) in RATED_AIRINGS {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let rating = rating.map_or_else(String::new, |rating| {
                format!("<rating system=\"VCHIP\"><value>{rating}</value></rating>")
            });
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title><category>{category}</category>{rating}</programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// The US score of `rating`, as the lab's scorer reads it.
    fn us_score(rating: &str) -> i64 {
        i64::from(
            ferrofin_core::LocalizationManager::new("US")
                .get_rating_score(rating, None)
                .expect("a US rating")
                .score,
        )
    }

    /// The stored programme items, by name.
    async fn programmes_by_name(lab: &ChannelItemLab) -> HashMap<String, BaseItemEntity> {
        let mut by_name = HashMap::new();
        for (id, ..) in stored_program_items(&lab.mgr).await {
            let row = channel_item(&lab.items, Uuid::parse_str(&id).expect("guid")).await;
            by_name.insert(row.name.clone().unwrap_or_default(), row);
        }
        by_name
    }

    /// v12.2 `CreateItems`/`UpdateItemsAsync` score each item they save
    /// (`OnMetadataChanged`, jellyfin/jellyfin#18279), which is how a guide
    /// programme gets the score the parental filters read. A row stored
    /// before that, unscored and with no tags in `ItemValues`, takes both on
    /// the next refresh though its listing did not change.
    #[tokio::test]
    async fn a_guide_refresh_stores_each_airings_parental_score() {
        let lab = item_lab(M3U, Some(rated_guide())).await;
        lab.mgr.refresh_guide().await.expect("refresh");
        let stored = programmes_by_name(&lab).await;
        assert_eq!(stored.len(), RATED_AIRINGS.len());
        for (name, rating) in [("Adult Drama", "TV-MA"), ("Cartoon Hour", "TV-G")] {
            assert_eq!(
                stored[name].inherited_parental_rating_value,
                Some(us_score(rating)),
                "{name}"
            );
        }
        assert_eq!(
            stored["Mystery Feature"].inherited_parental_rating_value,
            None
        );

        let unscored = BaseItemEntity {
            inherited_parental_rating_value: None,
            ..stored["Adult Drama"].clone()
        };
        lab.persistence
            .save_items(&[unscored])
            .await
            .expect("an unscored row");
        let news = Uuid::parse_str(&stored["Evening News"].id).expect("guid");
        let genre = i32::from(ferrofin_db::enums::ItemValueType::Genre);
        lab.persistence
            .save_item_values_for_items(&[(news, vec![(genre, "News".to_owned())])])
            .await
            .expect("genres only");
        let news_ids = [news];
        let tagged = || crate::guide_repository::programs_with_tag_values(&lab.mgr.db, &news_ids);
        assert!(tagged().await.expect("read").is_empty());
        let db = &lab.mgr.db;
        crate::guide_repository::test_support::count_program_writes(db).await;
        let writes = || crate::guide_repository::test_support::take_program_writes(db);

        lab.mgr.refresh_guide().await.expect("second refresh");
        let (rows, links) = writes().await;
        assert_eq!(rows, 1, "the unscored row, and only it");
        assert!(links > 0, "the unindexed row's values");
        assert_eq!(
            programmes_by_name(&lab).await["Adult Drama"].inherited_parental_rating_value,
            Some(us_score("TV-MA")),
            "rescored"
        );
        assert!(
            tagged().await.expect("read").contains(&news),
            "tags indexed"
        );

        // Nothing changed since: the refresh scores every airing and writes none.
        lab.mgr.refresh_guide().await.expect("third refresh");
        assert_eq!(writes().await, (0, 0));
    }

    /// The names a guide read as `user` lists, in guide order.
    async fn guide_names(mgr: &FerrofinLiveTvManager, user: &Arc<UserEntity>) -> Vec<String> {
        mgr.get_programs(
            &InternalItemsQuery {
                user: Some(Arc::clone(user)),
                order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
                ..InternalItemsQuery::default()
            },
            &DtoOptions::default(),
        )
        .await
        .expect("programs")
        .items
        .into_iter()
        .filter_map(|dto| dto.name)
        .collect()
    }

    /// [`RATED_AIRINGS`] in start order.
    const EVERY_AIRING: [&str; 6] = [
        "Late Thriller",
        "Garden Hour",
        "Adult Drama",
        "Cartoon Hour",
        "Mystery Feature",
        "Evening News",
    ];

    /// [`EVERY_AIRING`] without `hidden`.
    fn airings_but(hidden: &[&str]) -> Vec<String> {
        EVERY_AIRING
            .iter()
            .filter(|name| !hidden.contains(name))
            .map(|name| (*name).to_owned())
            .collect()
    }

    /// An item lab whose guide holds [`RATED_AIRINGS`], refreshed, and a user
    /// nothing restricts yet, whom the guide shows every airing.
    async fn rated_guide_lab() -> (ChannelItemLab, Arc<UserEntity>) {
        let lab = item_lab(M3U, Some(rated_guide())).await;
        lab.mgr.refresh_guide().await.expect("refresh");
        let users = ferrofin_core::user_manager::FerrofinUserManager::new(lab.mgr.db.clone());
        let kid = ferrofin_traits::library::UserManager::create_user(&users, "kid")
            .await
            .expect("user");
        let kid = Arc::new(kid);
        assert_eq!(guide_names(&lab.mgr, &kid).await, airings_but(&[]));
        (lab, kid)
    }

    /// Saves one of `user`'s list-valued preferences.
    async fn set_preference(
        mgr: &FerrofinLiveTvManager,
        user: &UserEntity,
        kind: ferrofin_db::enums::PreferenceKind,
        values: &[&str],
    ) {
        let values: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
        ferrofin_core::user_entity_ext::set_preference(&mgr.db, &user.id, kind, &values)
            .await
            .expect("preference");
    }

    /// `user` with a TV-PG maximum rating.
    fn tv_pg(user: &UserEntity) -> Arc<UserEntity> {
        Arc::new(UserEntity {
            max_parental_rating_score: Some(us_score("TV-PG")),
            ..user.clone()
        })
    }

    /// Upstream's guide reads (`GetPrograms`, `GetRecommendedProgramsInternal`,
    /// `AddChannelInfo`) query the programme items with
    /// `new InternalItemsQuery(user)`, so a TV-PG limit hides the TV-MA
    /// airings from the guide, before its page is cut (the first row and the
    /// total are the visible ones), from the "On Now" pool before it is
    /// ranked, and from a channel's current programme.
    #[tokio::test]
    async fn the_guide_hides_what_a_users_maximum_rating_hides() {
        let (lab, kid) = rated_guide_lab().await;
        let mgr = &lab.mgr;
        let limited = tv_pg(&kid);
        let within = airings_but(&["Late Thriller", "Adult Drama"]);
        assert_eq!(guide_names(mgr, &limited).await, within);

        let page = mgr
            .get_programs(
                &InternalItemsQuery {
                    user: Some(Arc::clone(&limited)),
                    order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
                    limit: Some(1),
                    enable_total_record_count: true,
                    ..InternalItemsQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("page");
        assert_eq!(page.total_record_count, 4);
        let first: Vec<_> = page.items.into_iter().filter_map(|dto| dto.name).collect();
        assert_eq!(first, ["Garden Hour"]);

        let on_now = mgr
            .get_recommended_programs(
                &InternalItemsQuery {
                    user: Some(Arc::clone(&limited)),
                    is_airing: Some(true),
                    limit: Some(10),
                    ..InternalItemsQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("on now");
        let on_now: Vec<_> = on_now
            .items
            .into_iter()
            .filter_map(|dto| dto.name)
            .collect();
        assert_eq!(on_now, ["Garden Hour"]);

        let mut channels = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("channels")
            .items;
        mgr.add_channel_info(&mut channels, &DtoOptions::default(), Some(&limited))
            .await
            .expect("channel info");
        let current: Vec<_> = channels
            .iter()
            .map(|channel| {
                let program = channel.current_program.as_ref();
                program.and_then(|program| program.name.clone())
            })
            .collect();
        assert_eq!(current, [None, Some("Garden Hour".to_owned())]);
    }

    /// The same reads apply the user's blocked unrated kinds (the one airing
    /// with no rating) and blocked and allowed tags (the News airing carries
    /// the guide's News tag).
    #[tokio::test]
    async fn the_guide_hides_unrated_airings_and_blocked_tags() {
        use ferrofin_db::enums::PreferenceKind;
        let (lab, kid) = rated_guide_lab().await;
        let mgr = &lab.mgr;
        set_preference(
            mgr,
            &kid,
            PreferenceKind::BlockUnratedItems,
            &["LiveTvProgram"],
        )
        .await;
        assert_eq!(
            guide_names(mgr, &kid).await,
            airings_but(&["Mystery Feature"])
        );

        set_preference(mgr, &kid, PreferenceKind::BlockUnratedItems, &[]).await;
        set_preference(mgr, &kid, PreferenceKind::BlockedTags, &["News"]).await;
        assert_eq!(guide_names(mgr, &kid).await, airings_but(&["Evening News"]));

        // Allowed tags keep only the airings that carry one.
        set_preference(mgr, &kid, PreferenceKind::BlockedTags, &[]).await;
        set_preference(mgr, &kid, PreferenceKind::AllowedTags, &["News"]).await;
        assert_eq!(guide_names(mgr, &kid).await, ["Evening News"]);
    }

    /// A restricted guide read and its count probe each candidate airing's
    /// item by its key, with every rule on (a maximum rating, a blocked
    /// unrated kind, a blocked tag), and keep every step of the unrestricted
    /// plan: the restriction is a correlated `EXISTS`, never a scan.
    #[tokio::test]
    async fn a_restricted_guide_read_probes_the_programme_item_by_key() {
        use ferrofin_db::enums::PreferenceKind;
        let (lab, kid) = rated_guide_lab().await;
        let mgr = &lab.mgr;
        set_preference(
            mgr,
            &kid,
            PreferenceKind::BlockUnratedItems,
            &["LiveTvProgram"],
        )
        .await;
        set_preference(mgr, &kid, PreferenceKind::BlockedTags, &["News"]).await;
        let now = Utc::now();
        let query = InternalItemsQuery {
            user: Some(tv_pg(&kid)),
            channel_ids: channel_ids(mgr).await,
            min_end_date: Some(now),
            max_start_date: Some(now + chrono::Duration::hours(4)),
            order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
            ..InternalItemsQuery::default()
        };
        let restrictions = mgr.user_restrictions(&query).await.expect("resolve");
        let restrictions = restrictions.expect("a restricted user");
        let count = |restrictions| {
            let mut qb = super::QueryBuilder::new(super::PROGRAM_COUNT);
            super::push_program_filters(&mut qb, &query, now, restrictions);
            qb
        };
        let plan = |qb| crate::guide_repository::test_support::plan(&mgr.db, qb);
        for (restricted, unrestricted) in [
            (
                super::program_rows_query(&query, now, Some(&restrictions)),
                super::program_rows_query(&query, now, None),
            ),
            (count(Some(&restrictions)), count(None)),
        ] {
            let restricted = plan(restricted).await.expect("plan");
            for step in plan(unrestricted).await.expect("plan") {
                assert!(restricted.contains(&step), "{step} kept: {restricted:?}");
            }
            assert!(
                restricted.iter().any(
                    |d| d == "SEARCH bi EXISTS USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"
                ),
                "{restricted:?}"
            );
            assert!(
                !restricted.iter().any(|d| d.starts_with("SCAN")),
                "{restricted:?}"
            );
        }
    }

    /// An item's image rows, as `(type, path)`.
    async fn item_images(
        items: &Arc<dyn ferrofin_traits::persistence::ItemRepository>,
        id: Uuid,
    ) -> Vec<(ferrofin_model::entities::ImageType, String)> {
        items
            .get_image_infos(id)
            .await
            .expect("images")
            .into_iter()
            .map(|image| (image.image_type, image.path))
            .collect()
    }

    /// The image services for the artwork tests: a remote-image cache that
    /// records what it was asked to fetch, and a processor whose tag is the
    /// image's path.
    #[derive(Default)]
    struct ArtServices {
        cached: std::sync::Mutex<Vec<String>>,
        /// With a folder, a fetched URL is "downloaded" into it, named by its
        /// last segment and holding the URL, and the cache answers that file.
        downloads: Option<std::path::PathBuf>,
        /// URLs the cache fails to download.
        refused: Vec<String>,
        /// URLs Schedules Direct must not be asked for again.
        withdrawn: Vec<String>,
        /// The items saved after an image change.
        updated: std::sync::Mutex<Vec<Uuid>>,
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::providers::ProviderManager for ArtServices {
        async fn queue_refresh(
            &self,
            _item_id: Uuid,
            _options: &ferrofin_traits::providers::MetadataRefreshOptions,
            _priority: ferrofin_traits::providers::RefreshPriority,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn refresh_full_item(
            &self,
            _item_id: Uuid,
            _options: &ferrofin_traits::providers::MetadataRefreshOptions,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn refresh_single_item(
            &self,
            _item_id: Uuid,
            _options: &ferrofin_traits::providers::MetadataRefreshOptions,
        ) -> Result<ferrofin_traits::providers::ItemUpdateType, ServiceError> {
            Ok(ferrofin_traits::providers::ItemUpdateType::None)
        }
        async fn save_image_from_url(
            &self,
            _item_id: Uuid,
            _url: &str,
            _image_type: ferrofin_model::entities::ImageType,
            _image_index: Option<i32>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn cached_remote_image(&self, path: &str) -> Result<String, ServiceError> {
            self.cached.lock().expect("cache log").push(path.to_owned());
            if self.refused.iter().any(|url| url == path) {
                return Err(ServiceError::backend("refused"));
            }
            if self.withdrawn.iter().any(|url| url == path) {
                return Err(ServiceError::not_found("withdrawn"));
            }
            let Some(folder) = &self.downloads else {
                return Ok(format!("/cache/{}", path.len()));
            };
            let file = folder.join(path.rsplit('/').next().unwrap_or(path));
            std::fs::write(&file, path).map_err(|e| ServiceError::backend(e.to_string()))?;
            Ok(file.display().to_string())
        }
        async fn save_image(
            &self,
            _item_id: Uuid,
            _content: &[u8],
            _mime_type: &str,
            _image_type: ferrofin_model::entities::ImageType,
            _image_index: Option<i32>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_available_remote_images(
            &self,
            _item_id: Uuid,
            _query: &ferrofin_model::providers::RemoteImageQuery,
        ) -> Result<Vec<ferrofin_model::providers::RemoteImageInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_remote_image_provider_info(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::providers::ImageProviderInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn save_metadata(
            &self,
            _item_id: Uuid,
            _update_type: ferrofin_traits::providers::ItemUpdateType,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
        async fn get_external_id_infos(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::providers::ExternalIdInfo>, ServiceError> {
            Ok(Vec::new())
        }
        async fn get_all_metadata_plugins(
            &self,
        ) -> Result<Vec<ferrofin_model::configuration::MetadataPluginSummary>, ServiceError>
        {
            Ok(Vec::new())
        }
        async fn get_metadata_options(
            &self,
            _item_id: Uuid,
        ) -> Result<ferrofin_model::configuration::MetadataOptions, ServiceError> {
            Ok(ferrofin_model::configuration::MetadataOptions::default())
        }
        async fn get_refresh_queue(&self) -> Result<Vec<Uuid>, ServiceError> {
            Ok(Vec::new())
        }
        async fn update_to_repository(
            &self,
            item_id: Uuid,
            update_type: ferrofin_traits::providers::ItemUpdateType,
        ) -> Result<(), ServiceError> {
            assert_eq!(
                update_type,
                ferrofin_traits::providers::ItemUpdateType::ImageUpdate
            );
            self.updated.lock().expect("updates").push(item_id);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::drawing::ImageProcessor for ArtServices {
        fn supported_input_formats(&self) -> Vec<String> {
            Vec::new()
        }
        fn supports_image_collage_creation(&self) -> bool {
            false
        }
        fn supported_image_output_formats(&self) -> Vec<ferrofin_model::drawing::ImageFormat> {
            Vec::new()
        }
        async fn get_image_dimensions(
            &self,
            _path: &str,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ServiceError> {
            Err(ServiceError::backend("unused"))
        }
        async fn get_item_image_dimensions(
            &self,
            _item_id: Uuid,
            _info: &ferrofin_traits::options::ItemImageInfo,
        ) -> Result<ferrofin_model::drawing::ImageDimensions, ServiceError> {
            Err(ServiceError::backend("unused"))
        }
        async fn get_image_blur_hash(&self, _path: &str) -> Result<String, ServiceError> {
            Err(ServiceError::backend("unused"))
        }
        async fn get_image_blur_hash_sized(
            &self,
            _path: &str,
            _image_dimensions: ferrofin_model::drawing::ImageDimensions,
        ) -> Result<String, ServiceError> {
            Err(ServiceError::backend("unused"))
        }
        async fn get_image_cache_tag(
            &self,
            item_path: Option<&str>,
            image: &ferrofin_traits::options::ItemImageInfo,
        ) -> Result<Option<String>, ServiceError> {
            Ok(Some(match item_path {
                Some(owner) => format!("tag:{}@{owner}", image.path),
                None => format!("tag:{}", image.path),
            }))
        }
        async fn get_image_cache_tag_for_path(
            &self,
            _base_item_path: &str,
            _image_date_modified: chrono::DateTime<Utc>,
        ) -> Result<Option<String>, ServiceError> {
            Ok(None)
        }
        async fn process_image(
            &self,
            _options: &ferrofin_traits::options::ImageProcessingOptions,
        ) -> Result<ferrofin_traits::drawing::ProcessedImage, ServiceError> {
            Err(ServiceError::backend("unused"))
        }
        async fn create_image_collage(
            &self,
            _options: &ferrofin_traits::options::ImageCollageOptions,
            _library_name: Option<&str>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    /// A guide refresh gives channels and programmes the artwork the tuner and
    /// the guide supply, as remote image rows.
    ///
    /// Port of `ListingsManager.AddMetadata` (a matched channel takes the
    /// guide's `<icon>` over the playlist's `tvg-logo`), `GuideManager.GetChannel`
    /// (the channel's Primary image) and `GuideManager.UpdateImages` (a
    /// programme's `<icon>`, `<image type="still">` and `<image
    /// type="backdrop">` as its Primary, Thumb and Backdrop), v12.2.
    #[tokio::test]
    async fn a_guide_refresh_attaches_the_tuner_and_guide_artwork() {
        use ferrofin_model::entities::ImageType;
        const ART_M3U: &str = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"one.tv\" tvg-logo=\"http://img/one.png\",Channel One\nhttp://tuner/one\n\
            #EXTINF:-1 tvg-id=\"two.tv\" tvg-logo=\"http://img/two.png\",Channel Two\nhttp://tuner/two\n";
        const ART_XMLTV: &str = "<tv>\
            <channel id=\"one.tv\"><display-name>Channel One</display-name><icon src=\"http://img/one-guide.png\"/></channel>\
            <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>\
            <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" channel=\"one.tv\">\
            <title>Morning Show</title><icon src=\"http://img/show.png\"/>\
            <image type=\"still\">http://img/still.jpg</image><image type=\"backdrop\">http://img/back.jpg</image>\
            </programme>\
            <programme start=\"20260728060000 +0000\" stop=\"20260728070000 +0000\" channel=\"one.tv\">\
            <title>Later Show</title><icon src=\"http://img/later.png\"/></programme></tv>";
        // The second airing is three days out: in the guide, past `MaxCacheDays`.
        let xmltv = dated(ART_XMLTV).replace("20260728", &guide_day(3));
        let lab = item_lab(ART_M3U, Some(xmltv)).await;
        let art = Arc::new(ArtServices::default());
        lab.mgr.set_images(art.clone(), art.clone());
        lab.mgr.refresh_guide().await.expect("refresh");

        let channels = channel_ids(&lab.mgr).await;
        assert_eq!(
            item_images(&lab.items, channels[0]).await,
            [(ImageType::Primary, "http://img/one-guide.png".to_owned())],
            "a matched channel takes the guide's logo"
        );
        assert_eq!(
            item_images(&lab.items, channels[1]).await,
            [(ImageType::Primary, "http://img/two.png".to_owned())],
            "a guide channel without a logo leaves the playlist's"
        );
        let programs = lab
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![ferrofin_model::data::BaseItemKind::LiveTvProgram],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("programmes");
        assert_eq!(programs.len(), 2);
        let program = programs
            .iter()
            .find(|p| p.name.as_deref() == Some("Morning Show"))
            .and_then(|p| Uuid::parse_str(&p.id).ok())
            .expect("the morning show");
        // Listed by type: Primary, Backdrop, then Thumb.
        assert_eq!(
            item_images(&lab.items, program).await,
            [
                (ImageType::Primary, "http://img/show.png".to_owned()),
                (ImageType::Backdrop, "http://img/back.jpg".to_owned()),
                (ImageType::Thumb, "http://img/still.jpg".to_owned()),
            ]
        );

        // The morning show ends tomorrow, inside `MaxCacheDays`, so its three
        // images were pre-cached; the later show's waits for its first request,
        // as do the channel logos.
        let mut cached = art.cached.lock().expect("cache log").clone();
        cached.sort();
        assert_eq!(
            cached,
            [
                "http://img/back.jpg",
                "http://img/show.png",
                "http://img/still.jpg"
            ]
        );
        art.cached.lock().expect("cache log").clear();

        // A programme DTO asked for its channel's image carries the logo's tag.
        let dtos = lab
            .mgr
            .program_dtos(
                &crate::guide_repository::test_support::program_rows(&lab.mgr.db)
                    .await
                    .expect("rows"),
                &DtoOptions {
                    fields: vec![ItemFields::ChannelImage],
                    ..DtoOptions::default()
                },
                None,
            )
            .await
            .expect("programme dtos");
        assert_eq!(
            dtos[0].channel_primary_image_tag.as_deref(),
            Some("tag:http://img/one-guide.png")
        );

        // An unchanged guide leaves every image row, and the cache, alone.
        let before = lab.items.get_image_infos(program).await.expect("images");
        lab.mgr.refresh_guide().await.expect("second refresh");
        assert_eq!(
            lab.items.get_image_infos(program).await.expect("images"),
            before
        );
        assert!(art.cached.lock().expect("cache log").is_empty());
    }

    /// `ListingsManager.AddProviderMetadata`: only a provider enabled for the
    /// channel's tuner lends its logo, a blank one lends nothing, and a later
    /// provider's wins.
    #[test]
    fn a_tuner_channel_takes_the_logo_of_each_enabled_provider_in_turn() {
        use super::GuideSource;
        use crate::mapping::EpgChannel;
        use crate::xmltv::XmltvChannel;
        let guide_channel = |icon: Option<&str>| XmltvChannel {
            id: "one.tv".to_owned(),
            display_name: "Channel One".to_owned(),
            icon: icon.map(str::to_owned),
            ..XmltvChannel::default()
        };
        let provider = |all: bool, tuners: &[&str]| ListingsProviderInfo {
            enable_all_tuners: all,
            enabled_tuners: tuners.iter().map(|t| Some((*t).to_owned())).collect(),
            ..ListingsProviderInfo::default()
        };
        let mut lineups = vec![(
            "tuner-a".to_owned(),
            vec![crate::tuner_host::TunerChannel {
                external_id: "m3u_1".to_owned(),
                guide_key: "one.tv".to_owned(),
                name: "Channel One".to_owned(),
                image_url: Some("http://img/playlist.png".to_owned()),
                ..crate::tuner_host::TunerChannel::default()
            }],
        )];
        let logo = |lineups: &[(String, Vec<crate::tuner_host::TunerChannel>)]| {
            lineups[0].1[0].image_url.clone()
        };
        let xmltv = |channel: XmltvChannel| GuideSource::XmlTv {
            document: crate::xmltv_cache::XmlTvDocument::empty_for_test(),
            channels: vec![channel],
            on_air: std::collections::HashSet::new(),
        };
        // A provider for another tuner, and one whose channel has no logo.
        super::add_provider_metadata(
            &mut lineups,
            &[
                (
                    provider(false, &["tuner-b"]),
                    xmltv(guide_channel(Some("http://img/b.png"))),
                ),
                (provider(true, &[]), xmltv(guide_channel(Some("  ")))),
            ],
        );
        assert_eq!(logo(&lineups).as_deref(), Some("http://img/playlist.png"));
        // Two enabled providers: the later one's logo wins.
        super::add_provider_metadata(
            &mut lineups,
            &[
                (
                    provider(false, &["tuner-a"]),
                    xmltv(guide_channel(Some("http://img/first.png"))),
                ),
                (
                    provider(true, &[]),
                    xmltv(guide_channel(Some("http://img/second.png"))),
                ),
            ],
        );
        assert_eq!(logo(&lineups).as_deref(), Some("http://img/second.png"));
        // A Schedules Direct station's logo (`SchedulesDirect.GetChannels`'s
        // `ImageUrl = station.Logo.Url`) is lent the same way.
        super::add_provider_metadata(
            &mut lineups,
            &[(
                provider(true, &[]),
                GuideSource::SchedulesDirect {
                    channels: vec![EpgChannel {
                        id: "one.tv".to_owned(),
                        name: "Channel One".to_owned(),
                        number: "one.tv".to_owned(),
                        image_url: Some("http://img/station.png".to_owned()),
                    }],
                    programs: HashMap::new(),
                },
            )],
        );
        assert_eq!(logo(&lineups).as_deref(), Some("http://img/station.png"));
    }

    /// One stored channel item, whole.
    async fn channel_item(
        items: &Arc<dyn ferrofin_traits::persistence::ItemRepository>,
        id: Uuid,
    ) -> BaseItemEntity {
        items
            .get_item_list(&InternalItemsQuery {
                item_ids: vec![id],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("item")
            .pop()
            .expect("the channel item")
    }

    /// The ids of the channels in the lineup, in order.
    async fn channel_ids(mgr: &FerrofinLiveTvManager) -> Vec<Uuid> {
        crate::guide_repository::test_support::channel_ids(&mgr.db)
            .await
            .expect("channels")
            .iter()
            .map(|id| Uuid::parse_str(id).expect("guid"))
            .collect()
    }

    /// The id of the first channel in the lineup, by `SortIndex`.
    async fn first_channel_id(mgr: &FerrofinLiveTvManager) -> Uuid {
        channel_ids(mgr).await.remove(0)
    }

    /// The `{uniqueId}` segment of a `LiveStreamFiles` path.
    fn unique_id_of(path: &str) -> String {
        path.split("/LiveTv/LiveStreamFiles/")
            .nth(1)
            .expect("live stream path")
            .split('/')
            .next()
            .expect("unique id")
            .to_owned()
    }

    /// A manager over the relative guide whose tuner is an in-memory endless
    /// MPEG-TS broadcast, buffering into `transcode_dir`.
    async fn manager_with_tuner(
        transcode_dir: &std::path::Path,
        opens: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> FerrofinLiveTvManager {
        let tuner = crate::stream::tests::LoopingTuner {
            chunk: vec![0x47; 188],
            opens: Arc::clone(opens),
            // The fixture M3U's URLs carry no extension, so the share decision
            // falls through to the HEAD probe — as it does for a real IPTV
            // tuner that serves `/live` rather than `/live.ts`.
            content_type: Some("video/MP2T".to_owned()),
        };
        let mgr = manager_with_relative_guide()
            .await
            .with_tuner_source(Arc::new(tuner))
            .with_paths(LiveTvPaths {
                transcode_dir: transcode_dir.to_path_buf().into(),
                ..LiveTvPaths::default()
            });
        mgr.set_local_api_access(Arc::new(LoopbackApi));
        mgr
    }

    /// `LiveTvChannel.MediaType` — what the media-source manager's per-user
    /// `SupportsTranscoding`/`SupportsDirectStream` overwrite branches on
    /// (`MediaSourceManager.GetPlaybackMediaSources`, v12.4
    /// MediaSourceManager.cs:409-417). A channel or a DVR recording is not a
    /// `BaseItems` row here, so the Live TV manager is the only thing that can
    /// answer.
    #[tokio::test]
    async fn a_channel_reports_the_media_type_of_its_kind() {
        let mgr = manager_with_relative_guide().await;
        let channel = first_channel_id(&mgr).await;
        assert_eq!(
            mgr.live_tv_media_type(channel).await.expect("type"),
            Some("Video".to_owned()),
            "a television channel is MediaType.Video"
        );
        // The radio arm: a `radio="true"` playlist entry, through the same M3U
        // host and the same refresh, so `ChannelType == Radio ? Audio : Video`
        // is exercised end to end rather than by hand-editing the stored row.
        let mut sources = HashMap::new();
        sources.insert(
            "http://tuner/radio.m3u".to_owned(),
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"jazz.fm\" radio=\"true\",Jazz FM\nhttp://tuner/jazz\n"
                .to_owned(),
        );
        let radio_mgr = manager_with(FakeFetcher(sources)).await;
        radio_mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some("http://tuner/radio.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner");
        radio_mgr.refresh_guide().await.expect("refresh");
        let radio = first_channel_id(&radio_mgr).await;
        assert_eq!(
            radio_mgr.live_tv_media_type(radio).await.expect("type"),
            Some("Audio".to_owned()),
            "a radio channel is MediaType.Audio"
        );
        // An id that is no channel has no media type, and the caller must
        // then leave the source as it was built. A recording is a library
        // item, with its own.
        assert_eq!(
            mgr.live_tv_media_type(Uuid::from_u128(0xfeed))
                .await
                .expect("type"),
            None
        );
    }

    #[tokio::test]
    async fn a_channel_media_source_is_unopened_and_carries_its_open_token() {
        let mgr = manager_with_relative_guide().await;
        let channel = first_channel_id(&mgr).await;
        let sources = mgr
            .get_channel_media_sources(channel)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        // `CreateMediaSourceInfo`: the raw tuner URL, opened on demand.
        assert_eq!(source.path.as_deref(), Some("http://tuner/one"));
        assert!(source.requires_opening && source.requires_closing);
        assert!(source.is_infinite_stream);
        assert_eq!(source.buffer_ms, Some(DEFAULT_LIVE_STREAM_BUFFER_MS));
        assert_eq!(
            source.id.as_deref(),
            Some(
                ferrofin_common::extensions::get_md5("http://tuner/one")
                    .simple()
                    .to_string()
                    .as_str()
            ),
            "the source id is the MD5 of the tuner path, as upstream derives it"
        );
        // Two placeholder streams whose real indexes nothing knows yet.
        assert_eq!(source.media_streams.len(), 2);
        assert!(source.media_streams.iter().all(|s| s.index == -1));
        assert_eq!(
            source
                .required_http_headers
                .get("User-Agent")
                .map(String::as_str),
            Some(crate::stream::DEFAULT_TUNER_USER_AGENT)
        );
        assert_eq!(
            source.open_token.as_deref(),
            Some(
                format!(
                    "LiveTvChannel_{}_{}",
                    channel.simple(),
                    source.id.clone().unwrap_or_default()
                )
                .as_str()
            )
        );
        // An unknown id is not a channel.
        let channel_media_sources = mgr
            .get_channel_media_sources(Uuid::from_u128(0xdead))
            .await
            .expect("sources");
        assert!(
            channel_media_sources.is_empty(),
            "{channel_media_sources:?}"
        );
    }

    #[tokio::test]
    async fn opening_a_channel_shares_one_tuner_connection_until_the_last_consumer_closes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager_with_tuner(dir.path(), &opens).await;
        let channel = first_channel_id(&mgr).await;
        let source_id = mgr
            .get_channel_media_sources(channel)
            .await
            .expect("sources")[0]
            .id
            .clone();

        let opened = mgr
            .open_channel_stream(channel, source_id.as_deref())
            .await
            .expect("open");
        let path = opened.path.clone().expect("path");
        assert!(
            path.starts_with("http://127.0.0.1:8096/LiveTv/LiveStreamFiles/")
                && path.ends_with("/stream.ts"),
            "the opened source must play the buffered copy: {path}"
        );
        assert_eq!(opened.container.as_deref(), Some("ts"));
        assert!(opened.requires_closing);
        assert!(opened.path_is_private, "stays set once buffered");
        // `GetMediaSourcesInternal` stamps the sources it lists, not opened ones.
        assert_eq!(opened.buffer_ms, None);
        let live_id = opened.live_stream_id.clone().expect("live stream id");
        assert_eq!(
            live_id,
            format!(
                "{}_{}",
                live_tv_service_key(),
                source_id.clone().unwrap_or_default()
            )
        );

        // The buffer exists and is being written.
        let unique_id = unique_id_of(&path);
        let file = mgr
            .get_live_stream_file(&unique_id)
            .await
            .expect("lookup")
            .expect("open stream");
        assert!(file.path.exists());

        // A second open of the same source JOINS the stream: one tuner, two
        // consumers (C# `ConsumerCount++`).
        let joined = mgr
            .open_channel_stream(channel, source_id.as_deref())
            .await
            .expect("join");
        assert_eq!(joined.live_stream_id.as_deref(), Some(live_id.as_str()));
        assert_eq!(joined.path.as_deref(), Some(path.as_str()));
        assert!(joined.path_is_private);
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The first close only decrements; the stream stays up for the other.
        mgr.close_channel_stream(&live_id).await.expect("close");
        assert!(
            mgr.get_live_stream_file(&unique_id)
                .await
                .expect("lookup")
                .is_some()
        );

        // The last close drops the tuner and deletes the buffer.
        mgr.close_channel_stream(&live_id).await.expect("close");
        assert!(
            mgr.get_live_stream_file(&unique_id)
                .await
                .expect("lookup")
                .is_none()
        );
        assert!(!file.path.exists(), "the buffer must be deleted");
        // Closing an unknown id is a no-op, never an error.
        mgr.close_channel_stream("nope").await.expect("close");
    }

    #[tokio::test]
    async fn a_tuner_at_its_stream_limit_rejects_a_second_channel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager_with_tuner(dir.path(), &opens).await;
        // One tuner: a second, DIFFERENT source on the same host must be
        // refused (C# `LiveTvConflictException`).
        let mut tuner = mgr.get_tuner_hosts().await.expect("tuners").remove(0);
        tuner.tuner_count = 1;
        mgr.save_tuner_host(tuner).await.expect("save");

        let channels = channel_ids(&mgr).await;
        let (first, second) = (channels[0], channels[1]);
        let first_source = mgr.get_channel_media_sources(first).await.expect("sources")[0]
            .id
            .clone();
        let second_source = mgr
            .get_channel_media_sources(second)
            .await
            .expect("sources")[0]
            .id
            .clone();

        let opened = mgr
            .open_channel_stream(first, first_source.as_deref())
            .await
            .expect("open");
        let error = mgr
            .open_channel_stream(second, second_source.as_deref())
            .await
            .expect_err("the tuner is busy");
        assert!(
            matches!(error, ServiceError::Conflict(ref m) if m.contains("simultaneous stream limit")),
            "{error}"
        );

        // Re-posted under its id in another case, the tuner is still busy with
        // the stream opened under the old spelling (`OrdinalIgnoreCase`).
        let mut tuner = mgr.get_tuner_hosts().await.expect("tuners").remove(0);
        tuner.id = tuner.id.map(|id| id.to_uppercase());
        mgr.save_tuner_host(tuner).await.expect("re-post");
        let error = mgr
            .open_channel_stream(second, second_source.as_deref())
            .await
            .expect_err("the tuner is still busy");
        assert!(
            matches!(error, ServiceError::Conflict(ref m) if m.contains("simultaneous stream limit")),
            "{error}"
        );
        mgr.close_channel_stream(&opened.live_stream_id.unwrap_or_default())
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn a_stream_the_tuner_forbids_sharing_stays_a_pass_through() {
        let dir = tempfile::tempdir().expect("temp dir");
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager_with_tuner(dir.path(), &opens).await;
        let mut tuner = mgr.get_tuner_hosts().await.expect("tuners").remove(0);
        tuner.allow_stream_sharing = false;
        mgr.save_tuner_host(tuner).await.expect("save");

        let channel = first_channel_id(&mgr).await;
        let source_id = mgr
            .get_channel_media_sources(channel)
            .await
            .expect("sources")[0]
            .id
            .clone();
        let opened = mgr
            .open_channel_stream(channel, source_id.as_deref())
            .await
            .expect("open");
        // Nothing is buffered: the media source keeps the tuner URL and the
        // `LiveStreamFiles` route has no file to serve.
        assert_eq!(opened.path.as_deref(), Some("http://tuner/one"));
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(
            mgr.get_live_stream_file("anything")
                .await
                .expect("lookup")
                .is_none()
        );
        mgr.close_channel_stream(&opened.live_stream_id.unwrap_or_default())
            .await
            .expect("close");
    }

    #[tokio::test]
    async fn opening_a_shared_stream_without_the_wiring_fails_loudly() {
        // A shareable tuner, but no transcode directory: there is nowhere to
        // buffer to, and that must be said out loud rather than silently
        // handing back a source that plays nothing.
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager_with_tuner(std::path::Path::new(""), &opens).await;
        let channel = first_channel_id(&mgr).await;
        let error = mgr
            .open_channel_stream(channel, Some("some-source"))
            .await
            .expect_err("no transcode path");
        assert!(error.to_string().contains("transcode path"), "{error}");
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// A manager over the relative guide whose tuner is an in-memory endless
    /// broadcast and whose DVR writes under `root`.
    async fn manager_with_dvr(root: &std::path::Path) -> FerrofinLiveTvManager {
        manager_with_dvr_on(root, Arc::new(looping_tuner())).await
    }

    /// An in-memory endless broadcast.
    fn looping_tuner() -> crate::stream::tests::LoopingTuner {
        crate::stream::tests::LoopingTuner {
            chunk: vec![0x47; 188],
            opens: Arc::default(),
            content_type: Some("video/MP2T".to_owned()),
        }
    }

    /// [`manager_with_dvr`], recording from `tuner`.
    async fn manager_with_dvr_on(
        root: &std::path::Path,
        tuner: Arc<dyn crate::stream::TunerStreamSource>,
    ) -> FerrofinLiveTvManager {
        let mgr = manager_with_relative_guide()
            .await
            .with_tuner_source(tuner)
            .with_paths(LiveTvPaths {
                transcode_dir: root.join("transcodes").into(),
                data_dir: root.join("data"),
                options_file: root.join("named").join("livetv.json"),
                ..LiveTvPaths::default()
            });
        mgr.set_local_api_access(Arc::new(LoopbackApi));
        mgr
    }

    /// The completion path, including partial captures retained after the last
    /// retry, runs the hook exactly once. Neither a failing hook nor a failed
    /// spawn may turn a retained recording into another capture attempt.
    #[cfg(unix)]
    #[rstest::rstest]
    #[case(true, false, false, false)]
    #[case(true, true, false, false)]
    #[case(true, false, true, false)]
    #[case(false, false, false, false)]
    #[case(true, true, false, true)]
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one recorder fixture, every completion outcome
    #[allow(clippy::fn_params_excessive_bools)] // independent capture, spawn and retry cases
    async fn recording_postprocess_follows_retained_completion(
        #[case] recorded: bool,
        #[case] capture_failed: bool,
        #[case] spawn_failed: bool,
        #[case] retry: bool,
    ) {
        let dir = tempfile::tempdir().expect("directory");
        let mgr = manager_with_dvr(dir.path()).await;
        let target = dir.path().join("recording with 'quotes'.ts");
        let marker = dir.path().join("processed");
        let script = dir.path().join("processor.sh");
        std::fs::write(&target, b"retained capture").expect("capture");
        std::fs::write(&script, "printf '%s' \"$1\" >> \"$2\"\nexit 37\n").expect("script");
        let options = ferrofin_model::live_tv::LiveTvOptions {
            recording_post_processor: Some(if spawn_failed {
                dir.path().join("missing").display().to_string()
            } else {
                "/bin/sh".to_owned()
            }),
            recording_post_processor_arguments: Some(format!(
                "{} \"{{path}}\" {}",
                script.display(),
                marker.display()
            )),
            ..ferrofin_model::live_tv::LiveTvOptions::default()
        };
        std::fs::create_dir_all(dir.path().join("named")).expect("named directory");
        std::fs::write(
            dir.path().join("named/livetv.json"),
            serde_json::to_vec(&options).expect("options"),
        )
        .expect("write options");
        let info = crate::dvr::TimerRecordingInfo {
            id: "postprocess-test".to_owned(),
            // A failed capture after its end is retained, rather than retried.
            end_date: Utc::now() + chrono::Duration::seconds(if retry { 600 } else { -1 }),
            ..crate::dvr::TimerRecordingInfo::default()
        };
        let timer = TimerInfoDto {
            base: BaseTimerInfoDto {
                id: Some(info.id.clone()),
                ..BaseTimerInfoDto::default()
            },
            status: RecordingStatus::InProgress,
            ..TimerInfoDto::default()
        };
        mgr.persist_timer(&timer).await.expect("timer");
        let recording_id = Uuid::new_v4();
        crate::dvr_repository::insert_recording(&mgr.db, recording_id, &info, &target, Utc::now())
            .await
            .expect("recording");
        let outcome = if capture_failed {
            Err(ServiceError::backend("capture failed".to_owned()))
        } else {
            Ok(())
        };
        mgr.settle_timer(
            timer,
            &info,
            Some(recording_id),
            &target,
            recorded,
            outcome,
            None,
        )
        .await
        .expect("settled regardless of hook failure");
        if retry {
            mgr.disarm_timer(&info.id);
            assert_eq!(
                mgr.get_timer(&info.id)
                    .await
                    .expect("timer")
                    .expect("retry")
                    .status,
                RecordingStatus::New
            );
            assert!(
                crate::dvr_repository::recording_row(&mgr.db, recording_id)
                    .await
                    .expect("row")
                    .is_none()
            );
            assert!(
                !marker.exists(),
                "a retried capture must not invoke the hook"
            );
        } else if recorded {
            assert_eq!(
                mgr.get_timer(&info.id)
                    .await
                    .expect("timer")
                    .expect("retained")
                    .status,
                RecordingStatus::Completed
            );
            let row = crate::dvr_repository::recording_row(&mgr.db, recording_id)
                .await
                .expect("row")
                .expect("retained");
            assert_eq!(row.status, "Completed");
            assert_eq!(
                std::fs::read(&target).expect("capture retained"),
                b"retained capture"
            );
            if spawn_failed {
                assert!(!marker.exists());
            } else {
                assert_eq!(
                    std::fs::read_to_string(&marker).expect("hook ran once"),
                    target.to_string_lossy()
                );
            }
        } else {
            assert!(mgr.get_timer(&info.id).await.expect("timer").is_none());
            assert!(
                crate::dvr_repository::recording_row(&mgr.db, recording_id)
                    .await
                    .expect("row")
                    .is_none()
            );
            assert!(
                !marker.exists(),
                "an empty capture must not invoke the hook"
            );
        }
    }

    /// A manager whose `LiveTvOptions` file holds `guide_days`, or none at all.
    async fn manager_with_guide_days(days: Option<i32>) -> FerrofinLiveTvManager {
        let root =
            std::env::temp_dir().join(format!("ferrofin-guide-days-{}", Uuid::new_v4().simple()));
        let named = root.join("named");
        std::fs::create_dir_all(&named).expect("mkdir");
        if days.is_some() {
            // Serialize a whole `LiveTvOptions`, which is what
            // `POST /System/Configuration/livetv` writes — a hand-trimmed
            // fragment does not deserialize, and `live_tv_options` would
            // silently hand back the defaults.
            let options = ferrofin_model::live_tv::LiveTvOptions {
                guide_days: days,
                ..ferrofin_model::live_tv::LiveTvOptions::default()
            };
            std::fs::write(
                named.join("livetv.json"),
                serde_json::to_string(&options).expect("serialize options"),
            )
            .expect("write options");
        }
        manager_with(FakeFetcher(HashMap::new()))
            .await
            .with_paths(LiveTvPaths {
                transcode_dir: root.join("transcodes").into(),
                data_dir: root.join("data"),
                options_file: named.join("livetv.json"),
                ..LiveTvPaths::default()
            })
    }

    /// `GuideManager.GetGuideInfo` is `now .. now + GetGuideDays()`, and
    /// `GetGuideDays` is `GuideDays.HasValue ? Clamp(value, 1, 14) : 7`
    /// (v10.11.8 GuideManager.cs:82-92, 161-168). The handler used to answer a
    /// hardcoded 7 days and could not read the setting at all — it took no
    /// state — so the dashboard's "Guide days" control changed nothing.
    #[rstest::rstest]
    #[case(None, 7)]
    #[case(Some(7), 7)]
    #[case(Some(14), 14)]
    #[case(Some(1), 1)]
    // Clamped, not rejected: upstream uses Math.Clamp, so an out-of-range value
    // still yields a usable window.
    #[case(Some(100), 14)]
    #[case(Some(0), 1)]
    #[case(Some(-5), 1)]
    #[tokio::test]
    async fn guide_info_window_follows_the_configured_guide_days(
        #[case] configured: Option<i32>,
        #[case] expected_days: i64,
    ) {
        let mgr = manager_with_guide_days(configured).await;
        let before = chrono::Utc::now();
        let info = mgr.get_guide_info().await.expect("guide info");
        let after = chrono::Utc::now();
        assert!(info.start_date >= before && info.start_date <= after);
        assert_eq!(
            info.end_date - info.start_date,
            chrono::Duration::days(expected_days),
            "GuideDays={configured:?}"
        );
    }

    /// The advertised window and the window the refresh actually ingests read
    /// the same setting — an advertised fortnight over a stored week is how a
    /// client ends up scrolling into an empty guide.
    #[tokio::test]
    async fn the_ingest_window_and_the_advertised_window_agree() {
        for days in [None, Some(1), Some(14), Some(100)] {
            let mgr = manager_with_guide_days(days).await;
            let advertised = mgr.get_guide_info().await.expect("guide info");
            let ingested = mgr.guide_days().await;
            assert_eq!(
                advertised.end_date - advertised.start_date,
                chrono::Duration::days(ingested),
                "GuideDays={days:?}"
            );
        }
    }

    /// The guide programme airing right now on the first channel.
    async fn now_playing(mgr: &FerrofinLiveTvManager) -> GuideProgramRow {
        mgr.query_program_rows(&InternalItemsQuery::default(), chrono::Utc::now())
            .await
            .expect("rows")
            .into_iter()
            .find(|r| r.title == "Now Playing")
            .expect("now playing")
    }

    #[tokio::test]
    async fn timer_defaults_describe_the_programme_they_would_record() {
        let mgr = manager_with_relative_guide().await;
        let program = now_playing(&mgr).await;
        let program_id = Uuid::parse_str(&program.id).expect("guid");

        let defaults = mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        // The standing defaults (C# `GetNewTimerDefaultsAsync`).
        assert!(defaults.record_any_time);
        assert!(!defaults.record_any_channel);
        assert_eq!(defaults.days.len(), 7);
        assert_eq!(
            defaults.day_pattern,
            Some(ferrofin_model::live_tv::DayPattern::Daily)
        );
        assert_eq!(
            defaults.base.keep_until,
            ferrofin_model::live_tv::KeepUntil::UntilDeleted
        );
        assert_eq!(defaults.base.service_name.as_deref(), Some("Emby"));
        // …and the programme's own identity on top.
        assert_eq!(defaults.base.name.as_deref(), Some("Now Playing"));
        assert_eq!(
            defaults.base.channel_id,
            Uuid::parse_str(&program.channel_id).expect("guid")
        );
        assert_eq!(
            defaults.base.program_id.as_deref(),
            Some(program_id.simple().to_string().as_str()),
            "the client posts this back, so it must name the programme the way a DTO does"
        );
        assert_eq!(defaults.base.external_program_id, program.external_id);
        assert_eq!(
            defaults.base.start_date,
            parse_dt(&program.start_date).unwrap()
        );
        // `LiveTvManager.GetNewTimerDefaultsInternal` nulls the SeriesTimerInfo's
        // EXTERNAL id, but `LiveTvDtoService.GetSeriesTimerInfoDto` then derives
        // the DTO id from it unconditionally — so the id is a fixed hash of
        // "emby" + "" + "4", not null.
        assert_eq!(
            defaults.base.id.as_deref(),
            Some("eb075d6a62e2edc6b764a304633d33c0")
        );
        // ...and `ServerId` is set on every timer DTO the service builds.
        assert!(defaults.base.server_id.is_some());

        // Without a programme, just the standing defaults.
        let bare = mgr.get_new_timer_defaults(None).await.expect("defaults");
        assert_eq!(bare.base.name, None);
        assert_eq!(bare.base.program_id, None);
        assert!(bare.base.server_id.is_some());
    }

    /// `GetNewTimerDefaults(programId)` reads the stored programme item
    /// (`GetItemById`, v12.4 LiveTvManager.cs:1083-1110): the Name, Overview
    /// and EndDate the metadata editor saved on it are the defaults' (gl-1690).
    /// An airing whose item is not stored keeps its guide row's.
    #[tokio::test]
    async fn timer_defaults_take_the_stored_programme_item() {
        use ferrofin_db::store::guid_to_db;
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let lab = item_lab(M3U, Some(relative_guide())).await;
        let art = Arc::new(ArtServices::default());
        lab.mgr.set_images(art.clone(), art.clone());
        lab.mgr.refresh_guide().await.expect("refresh");
        let program = now_playing(&lab.mgr).await;
        let program_id = Uuid::parse_str(&program.id).expect("guid");
        // A library series named as the edit, whose Thumb `FillImages`
        // finds by the defaults' name.
        let series = Uuid::new_v4();
        lab.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(series),
                type_: "MediaBrowser.Controller.Entities.TV.Series".to_owned(),
                name: Some("Edited Title".to_owned()),
                clean_name: Some("edited title".to_owned()),
                sort_name: Some("edited title".to_owned()),
                is_folder: true,
                ..BaseItemEntity::default()
            }])
            .await
            .expect("series");
        lab.persistence
            .save_item_images(
                series,
                &[ItemImageInfo {
                    path: "http://img/edited-thumb.png".to_owned(),
                    image_type: ImageType::Thumb,
                    ..ItemImageInfo::default()
                }],
            )
            .await
            .expect("thumb");
        // Whole seconds: the stored column keeps microseconds.
        let end = chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() + 3 * 3600, 0)
            .expect("end");
        let mut row = lab
            .items
            .retrieve_item(program_id)
            .await
            .expect("read")
            .expect("stored");
        row.name = Some("Edited Title".to_owned());
        row.overview = Some("Edited overview.".to_owned());
        row.end_date = Some(end);
        lab.persistence
            .save_items(std::slice::from_ref(&row))
            .await
            .expect("editor write");

        let defaults = lab
            .mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        assert_eq!(defaults.base.name.as_deref(), Some("Edited Title"));
        assert_eq!(defaults.base.overview.as_deref(), Some("Edited overview."));
        assert_eq!(defaults.base.end_date, end);
        assert_eq!(
            defaults.base.start_date,
            parse_dt(&program.start_date).expect("start"),
            "the start is the airing's"
        );
        assert_eq!(
            defaults.parent_thumb_item_id,
            Some(series.simple().to_string()),
            "FillImages looks the edited name up"
        );

        // `if (program.EndDate.HasValue)`: an item with no end keeps the
        // standing default, not the guide row's; a cleared overview stays
        // cleared (`info.Overview = program.Overview`).
        row.end_date = None;
        row.overview = None;
        lab.persistence
            .save_items(&[row])
            .await
            .expect("editor write");
        let endless = lab
            .mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        let standing = lab
            .mgr
            .get_new_timer_defaults(None)
            .await
            .expect("defaults");
        assert_eq!(endless.base.end_date, standing.base.end_date);
        assert_eq!(endless.base.overview, None);

        lab.persistence
            .delete_items(&[program_id])
            .await
            .expect("delete");
        let unstored = lab
            .mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        assert_eq!(unstored.base.name.as_deref(), Some("Now Playing"));
        assert_eq!(
            Some(unstored.base.end_date),
            program.end_date.as_deref().and_then(parse_dt)
        );
    }

    #[tokio::test]
    async fn a_second_timer_for_the_same_programme_is_a_conflict_until_the_first_is_cancelled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        // A programme far enough out that its timer never fires during the
        // test: a timer takes its programme's start, whatever the body says.
        let later = airings_of(&mgr, "Later").await.remove(0);
        let timer = timer_from_defaults(&defaults_for(&mgr, &later).await);

        let id = mgr.create_timer(timer.clone()).await.expect("create");
        assert_ne!(id, "");
        let error = mgr
            .create_timer(timer.clone())
            .await
            .expect_err("the programme is already scheduled");
        assert!(
            matches!(error, ServiceError::InvalidInput(ref m) if m.contains("already exists")),
            "{error}"
        );

        // Cancelling a manual timer removes it, so the programme is free again.
        mgr.cancel_timer(&id).await.expect("cancel");
        assert!(mgr.get_timer(&id).await.expect("get").is_none());
        let again = mgr.create_timer(timer).await.expect("re-create");
        assert_ne!(again, "");
        mgr.cancel_timer(&again).await.expect("cancel");
    }

    #[tokio::test]
    async fn the_timer_query_selects_by_channel_and_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let channels = channel_ids(&mgr).await;
        for (index, channel) in channels.iter().enumerate() {
            let hours = i64::try_from(index).expect("a handful of channels");
            let timer = TimerInfoDto {
                status: RecordingStatus::New,
                base: BaseTimerInfoDto {
                    channel_id: *channel,
                    name: Some(format!("Timer {index}")),
                    start_date: chrono::Utc::now() + chrono::Duration::hours(6 + hours),
                    end_date: chrono::Utc::now() + chrono::Duration::hours(7 + hours),
                    ..BaseTimerInfoDto::default()
                },
                ..TimerInfoDto::default()
            };
            mgr.create_timer(timer).await.expect("create");
        }

        let all = mgr
            .get_timers_matching(&ferrofin_model::live_tv::TimerQuery::default())
            .await
            .expect("timers");
        assert_eq!(all.len(), 2);
        // Ordered by start date, as `GetTimersInternal` orders them.
        assert!(all[0].base.start_date <= all[1].base.start_date);

        let on_first = mgr
            .get_timers_matching(&ferrofin_model::live_tv::TimerQuery {
                channel_id: Some(channels[0].simple().to_string()),
                ..ferrofin_model::live_tv::TimerQuery::default()
            })
            .await
            .expect("timers");
        assert_eq!(on_first.len(), 1);
        assert_eq!(on_first[0].base.channel_id, channels[0]);

        // Nothing is recording yet, so `isActive=true` is empty and
        // `isScheduled=true` is everything.
        let timers_matching = mgr
            .get_timers_matching(&ferrofin_model::live_tv::TimerQuery {
                is_active: Some(true),
                ..ferrofin_model::live_tv::TimerQuery::default()
            })
            .await
            .expect("timers");
        assert!(timers_matching.is_empty(), "{timers_matching:?}");
        assert_eq!(
            mgr.get_timers_matching(&ferrofin_model::live_tv::TimerQuery {
                is_scheduled: Some(true),
                ..ferrofin_model::live_tv::TimerQuery::default()
            })
            .await
            .expect("timers")
            .len(),
            2
        );
        for timer in all {
            mgr.cancel_timer(&timer.base.id.unwrap_or_default())
                .await
                .expect("cancel");
        }
    }

    /// Port of `GetActiveRecordingInfo`'s two exclusions: a capture whose
    /// cancel flag is set, and one whose timer is not `InProgress` (or is
    /// gone), are not active recordings.
    #[tokio::test]
    async fn only_a_live_capture_of_an_in_progress_timer_is_an_active_recording() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        for (id, status) in [
            ("recording", RecordingStatus::InProgress),
            ("stopping", RecordingStatus::InProgress),
            ("finished", RecordingStatus::Completed),
        ] {
            let timer = TimerInfoDto {
                base: BaseTimerInfoDto {
                    id: Some(id.to_owned()),
                    start_date: Utc::now() + chrono::Duration::minutes(600),
                    end_date: Utc::now() + chrono::Duration::minutes(660),
                    ..BaseTimerInfoDto::default()
                },
                status,
                ..TimerInfoDto::default()
            };
            mgr.persist_timer(&timer).await.expect("plant");
        }
        for id in ["recording", "stopping", "finished", "no-timer-row"] {
            let path = dir.path().join(format!("{id}.ts"));
            mgr.active_recordings_lock().insert(
                id.to_owned(),
                crate::dvr::ActiveRecording::new(id.to_owned(), path),
            );
        }
        mgr.cancel_recording("stopping");

        let expected = dir.path().join("recording.ts").display().to_string();
        assert_eq!(
            mgr.active_recording_paths().await.expect("paths"),
            vec![expected.clone()]
        );
        // `Video.IsActiveRecording`, the one check every caller makes.
        for (path, recording) in [
            (expected, true),
            (dir.path().join("stopping.ts").display().to_string(), false),
            (dir.path().join("finished.ts").display().to_string(), false),
            (dir.path().join("elsewhere.ts").display().to_string(), false),
            (String::new(), false),
        ] {
            assert_eq!(
                mgr.is_active_recording(&path).await.expect("lookup"),
                recording,
                "{path:?}"
            );
        }
        // A failed lookup is the caller's to handle; a blank path is never
        // looked up, as upstream returns null for it.
        mgr.db.pool().close().await;
        let recording = dir.path().join("recording.ts").display().to_string();
        assert!(mgr.is_active_recording(&recording).await.is_err());
        for blank in ["", "  "] {
            assert!(!mgr.is_active_recording(blank).await.expect("no lookup"));
        }
    }

    /// A [`looping_tuner`] that answers an open only once the test lets it, so
    /// the test can act between a timer's fire and its capture.
    struct GatedTuner {
        broadcast: crate::stream::tests::LoopingTuner,
        /// Told when an open has begun.
        opening: tokio::sync::Notify,
        /// Lets that open answer.
        answer: tokio::sync::Notify,
        /// The answer is an error.
        fails: bool,
    }

    #[async_trait::async_trait]
    impl crate::stream::TunerStreamSource for GatedTuner {
        async fn open(
            &self,
            url: &str,
            headers: &HashMap<String, String>,
        ) -> Result<Box<dyn crate::stream::TunerStreamBody>, ServiceError> {
            self.opening.notify_one();
            self.answer.notified().await;
            if self.fails {
                return Err(ServiceError::backend("the tuner is busy".to_owned()));
            }
            self.broadcast.open(url, headers).await
        }

        async fn content_type(
            &self,
            url: &str,
            headers: &HashMap<String, String>,
        ) -> Option<String> {
            self.broadcast.content_type(url, headers).await
        }
    }

    /// A timer cancelled after it has fired and before its capture is
    /// registered (the tuner is still opening) stays cancelled: a manual one is
    /// gone, one showing of a series keeps its `Cancelled` row. Nothing is
    /// recorded, the tuner is closed again, and a tuner that fails then brings
    /// no retry (gl-2319).
    #[rstest::rstest]
    #[case::manual(false, false)]
    #[case::series_showing(true, false)]
    #[case::manual_and_the_tuner_fails(false, true)]
    #[case::series_showing_and_the_tuner_fails(true, true)]
    #[tokio::test]
    async fn a_timer_cancelled_while_its_capture_starts_is_not_recorded(
        #[case] of_series: bool,
        #[case] fails: bool,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let tuner = Arc::new(GatedTuner {
            broadcast: looping_tuner(),
            opening: tokio::sync::Notify::new(),
            answer: tokio::sync::Notify::new(),
            fails,
        });
        let mgr = manager_with_dvr_on(dir.path(), tuner.clone()).await;
        // On now, so its timer fires at once.
        let defaults = defaults_for(&mgr, &now_playing(&mgr).await).await;
        let timer_id = if of_series {
            mgr.create_series_timer(defaults).await.expect("series");
            let mut showings = mgr.get_timers().await.expect("timers");
            assert_eq!(showings.len(), 1, "{showings:?}");
            showings.remove(0).base.id.expect("id")
        } else {
            mgr.create_timer(timer_from_defaults(&defaults))
                .await
                .expect("create")
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), tuner.opening.notified())
            .await
            .expect("the timer must fire and open the tuner");
        assert!(mgr.active_recordings_lock().is_empty(), "not started yet");

        mgr.cancel_timer(&timer_id).await.expect("cancel");
        tuner.answer.notify_one();

        // The fire holds its claim until it has settled its timer.
        let settled =
            wait_for(|| async { mgr.firing.lock().unwrap().is_empty().then_some(()) }).await;
        let timers: Vec<_> = mgr
            .all_timers()
            .await
            .expect("timers")
            .into_iter()
            .map(|timer| timer.status)
            .collect();
        let expected: &[RecordingStatus] = if of_series {
            &[RecordingStatus::Cancelled]
        } else {
            &[]
        };
        assert_eq!(timers, expected, "the cancel must stand");
        assert!(settled.is_some(), "the capture must stop itself");
        assert!(mgr.active_recordings_lock().is_empty());
        assert!(mgr.armed_timers_lock().is_empty(), "no retry is armed");
        assert!(mgr.live_streams_lock().is_empty(), "the tuner is closed");
        let recordings = recording_rows(&mgr, None).await;
        assert!(recordings.is_empty(), "{recordings:?}");
        assert!(
            !crate::dvr::default_recording_path(
                &ferrofin_model::live_tv::LiveTvOptions::default(),
                &dir.path().join("data"),
            )
            .exists(),
            "no file, nor a folder for one"
        );
    }

    /// A capture that fails as its timer is cancelled settles as one the cancel
    /// stopped: what it recorded is kept, a showing of which nothing was
    /// recorded stays `Cancelled`, and neither is tried again (gl-2319).
    #[rstest::rstest]
    #[case::partly_recorded(true, RecordingStatus::Completed)]
    #[case::nothing_recorded(false, RecordingStatus::Cancelled)]
    #[tokio::test]
    async fn a_capture_that_fails_as_it_is_cancelled_is_not_retried(
        #[case] recorded: bool,
        #[case] settles_as: RecordingStatus,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let (id, mut timer) = stored_fire_test_timer(&mgr).await;
        timer.series_timer_id = Some("a series".to_owned());
        timer.status = RecordingStatus::InProgress;
        mgr.persist_timer(&timer).await.expect("started");
        let info = crate::dvr::TimerRecordingInfo::from_timer(&timer);
        let target = dir.path().join("partial.ts");
        let recording = Uuid::new_v4();
        crate::dvr_repository::insert_recording(&mgr.db, recording, &info, &target, Utc::now())
            .await
            .expect("recording");
        mgr.cancel_timer(&id).await.expect("cancel");

        let failure = Err(ServiceError::backend("the tuner hung up".to_owned()));
        mgr.settle_timer(
            timer,
            &info,
            Some(recording),
            &target,
            recorded,
            failure,
            None,
        )
        .await
        .expect("settle");

        let timer = mgr.get_timer(&id).await.expect("read").expect("row");
        assert_eq!(timer.status, settles_as);
        assert!(!mgr.armed_timers_lock().contains_key(&id), "no retry");
        assert_eq!(capture_retries_of(&mgr, &id), None);
        let kept: Vec<_> = recording_rows(&mgr, None)
            .await
            .into_iter()
            .map(|row| row.status)
            .collect();
        let expected: &[&str] = if recorded { &["Completed"] } else { &[] };
        assert_eq!(kept, expected);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_a_timer_mid_capture_releases_it_on_a_real_runtime() {
        // On a multi-thread runtime the firing task and the cancel really do
        // run at once. Disarming must stop only a PENDING fire — an abort here
        // would strand the active recording, leave the tuner open and freeze
        // the row at `InProgress` for ever.
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let program = now_playing(&mgr).await;
        let defaults = mgr
            .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults");
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");

        let path = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .ok()
                .flatten()
        })
        .await
        .expect("the capture must start");
        // `Video.IsActiveRecording`'s source: the file being written, once
        // the timer row says `InProgress`.
        let active = wait_for(|| async {
            let paths = mgr.active_recording_paths().await.expect("paths");
            (!paths.is_empty()).then_some(paths)
        })
        .await;
        assert_eq!(active, Some(vec![path.clone()]));
        mgr.cancel_timer(&timer_id).await.expect("cancel");

        let released = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .expect("path")
                .is_none()
                .then_some(())
        })
        .await;
        assert!(
            released.is_some(),
            "the capture must be released, not orphaned"
        );
        let active_recording_paths = mgr.active_recording_paths().await.expect("paths");
        assert!(
            active_recording_paths.is_empty(),
            "{active_recording_paths:?}"
        );
        // `finish_capture` releases the active entry before `settle_timer`
        // finishes the async database writes. Wait for that second phase too:
        // seeing no active path does not yet mean the recording row has settled.
        let settled = wait_for(|| async {
            recording_rows(&mgr, Some(true))
                .await
                .is_empty()
                .then_some(())
        })
        .await;
        assert!(
            settled.is_some(),
            "nothing may still report itself as recording"
        );
        let _ = tokio::fs::remove_file(path).await;
    }

    /// gl-141: the end of a server lifetime disarms the pending timers, stops
    /// the capture in flight and has settled it when `shutdown` returns, before
    /// the database closes: upstream's `RecordingsManager.Dispose` cancels it,
    /// and `RecordStream` settles a cancelled capture as `Completed`. The next
    /// lifetime's `start_dvr` then finds nothing to re-arm into a second
    /// capture of the same showing. Every open live stream is closed, a
    /// pending fire ends at once instead of holding the manager until it is
    /// due, and a timer that fires afterwards records nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_stops_the_lifetimes_captures_and_timers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let rows = mgr
            .query_program_rows(&InternalItemsQuery::default(), chrono::Utc::now())
            .await
            .expect("rows");
        let mut timer_ids = Vec::new();
        for title in ["Now Playing", "Later"] {
            let program = rows.iter().find(|r| r.title == title).expect(title);
            let defaults = mgr
                .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
                .await
                .expect("defaults");
            timer_ids.push(
                mgr.create_timer(timer_from_defaults(&defaults))
                    .await
                    .expect("create"),
            );
        }
        let path = wait_for(|| async {
            mgr.get_active_recording_path(&timer_ids[0])
                .await
                .ok()
                .flatten()
        })
        .await
        .expect("the capture must start");
        wait_for(|| async {
            tokio::fs::metadata(&path)
                .await
                .ok()
                .filter(|m| m.len() > 0)
        })
        .await
        .expect("the capture must write");
        assert!(mgr.armed_timers_lock().contains_key(&timer_ids[1]));
        // A consumer outside the DVR: only the shutdown closes its stream.
        let channel = first_channel_id(&mgr).await;
        let source = mgr
            .get_channel_media_sources(channel)
            .await
            .expect("sources")[0]
            .id
            .clone();
        mgr.open_channel_stream(channel, source.as_deref())
            .await
            .expect("open");

        mgr.shutdown().await;

        assert!(mgr.active_recordings_lock().is_empty());
        assert!(mgr.armed_timers_lock().is_empty());
        assert!(mgr.live_streams_lock().is_empty());
        let status = |timers: &[TimerInfoDto], id: &str| {
            timers
                .iter()
                .find(|t| t.base.id.as_deref() == Some(id))
                .map(|t| t.status)
        };
        let timers = mgr.all_timers().await.expect("timers");
        assert_eq!(
            status(&timers, &timer_ids[0]),
            Some(RecordingStatus::Completed),
            "{timers:?}"
        );
        // The pending fire woke and ended, letting its manager clone go.
        assert!(
            wait_for(|| async { (Arc::strong_count(&mgr.stopped) == 1).then_some(()) })
                .await
                .is_some(),
            "a pending fire still holds the manager"
        );

        // A timer that fires after the shutdown starts no capture.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            mgr.on_timer_fired(timer_ids[1].clone()),
        )
        .await
        .expect("a fire after the shutdown must stand down");
        assert!(mgr.active_recordings_lock().is_empty());
        let timers = mgr.all_timers().await.expect("timers");
        assert_ne!(
            status(&timers, &timer_ids[1]),
            Some(RecordingStatus::InProgress)
        );
        let recordings = recording_rows(&mgr, None).await;
        assert_eq!(recordings.len(), 1, "{recordings:?}");
        let _ = tokio::fs::remove_file(path).await;
    }

    #[tokio::test]
    async fn a_timer_whose_channel_has_gone_retries_instead_of_dying_quietly() {
        // A capture can fail before it ever starts — the channel deleted, every
        // tuner busy, no transcode directory. Upstream turns that into a failed
        // recording that retries; a timer that just vanished from the schedule
        // would be a silent data loss.
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let program = now_playing(&mgr).await;
        let mut defaults = mgr
            .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults");
        // A channel that is not in the lineup: the open cannot succeed. The
        // programme ids go too, or `CopyProgramInfoToTimerInfo` would put the
        // real channel back.
        defaults.base.channel_id = Uuid::from_u128(0xdead_beef);
        defaults.base.program_id = None;
        defaults.base.external_program_id = None;
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");

        let retried = wait_for(|| async {
            let timer = mgr.get_timer(&timer_id).await.expect("get")?;
            // The retry re-arms it for a minute out, with the elapsed
            // pre-padding dropped.
            (timer.status == RecordingStatus::New
                && timer.base.start_date > chrono::Utc::now()
                && timer.base.pre_padding_seconds == 0)
                .then_some(())
        })
        .await;
        assert!(
            retried.is_some(),
            "a failed capture must reschedule the timer"
        );
        // …and no ghost recording is left behind for it.
        assert!(
            recording_rows(&mgr, None).await.is_empty(),
            "a failed attempt leaves no fileless recording"
        );
        mgr.cancel_timer(&timer_id).await.expect("cancel");
    }

    /// A self-write guard recording each call, in order.
    #[derive(Default)]
    struct RecordingWrites(std::sync::Mutex<Vec<String>>);

    impl ferrofin_traits::library::SelfWriteGuard for RecordingWrites {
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

    /// `RecordingsManager.RecordStream` brackets the recording from the moment
    /// its file is chosen until it is settled (`RecordingsManager.cs:342,400`):
    /// begun while the capture runs, completed once it has stopped.
    #[tokio::test]
    async fn a_recording_is_bracketed_while_it_is_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let writes = Arc::new(RecordingWrites::default());
        let mgr = manager_with_dvr(dir.path())
            .await
            .with_self_writes(writes.clone());
        let program = now_playing(&mgr).await;
        let program_id = Uuid::parse_str(&program.id).expect("guid");
        let defaults = mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");
        let path = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .expect("path")
        })
        .await
        .expect("a capture is in progress");
        assert_eq!(
            writes.0.lock().unwrap().clone(),
            [format!("begin {path}")],
            "begun, not yet complete, while it records"
        );
        mgr.cancel_timer(&timer_id).await.expect("cancel");
        let completed = wait_for(|| async {
            writes
                .0
                .lock()
                .unwrap()
                .contains(&format!("complete {path} false"))
                .then_some(())
        })
        .await;
        assert!(completed.is_some(), "{:?}", writes.0.lock().unwrap());
    }

    /// `RecordingsManager.RecordStream`'s `OnStarted` saves the guide's
    /// metadata beside the recording (`RecordingsMetadataManager
    /// .SaveRecordingMetadata`, with "Save EPG metadata to NFO files" on by
    /// default): a programme that is neither a series nor a movie gets a
    /// locked `<movie>` NFO, dated in UTC.
    #[tokio::test]
    async fn a_started_recording_gets_its_guide_nfo_beside_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let program = now_playing(&mgr).await;
        let defaults = mgr
            .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults");
        let before = chrono::Utc::now() - chrono::Duration::seconds(2);
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");
        let path = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .expect("path")
        })
        .await
        .expect("a capture is in progress");
        let nfo = std::path::Path::new(&path).with_extension("nfo");
        // The recorder creates the NFO before writing it, as upstream's
        // `FileMode.CreateNew` does, so wait for the whole document.
        let body = wait_for(|| async {
            tokio::fs::read_to_string(&nfo)
                .await
                .ok()
                .filter(|body| body.ends_with("</movie>"))
        })
        .await
        .expect("the recording's complete NFO");
        let after = chrono::Utc::now() + chrono::Duration::seconds(2);
        mgr.cancel_timer(&timer_id).await.expect("cancel");

        let head = "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n\
                    <movie>\n  <title>Now Playing</title>\n  <dateadded>";
        assert!(body.starts_with(head), "{body}");
        let tail = "</dateadded>\n  <plot />\n  <genre>Drama</genre>\n  \
                    <lockdata>true</lockdata>\n</movie>";
        assert!(body.ends_with(tail), "{body}");
        let added = chrono::NaiveDateTime::parse_from_str(
            &body[head.len()..body.len() - tail.len()],
            "%Y-%m-%d %H:%M:%S",
        )
        .expect("dateadded")
        .and_utc();
        assert!(before <= added && added <= after, "{added} is not UTC now");
    }

    /// With "Save EPG metadata to NFO files" off, a recording gets no NFO.
    #[tokio::test]
    async fn a_recording_gets_no_nfo_when_the_option_is_off() {
        let dir = tempfile::tempdir().expect("temp dir");
        let named = dir.path().join("named");
        std::fs::create_dir_all(&named).expect("mkdir");
        let options = ferrofin_model::live_tv::LiveTvOptions {
            save_recording_nfo: false,
            ..ferrofin_model::live_tv::LiveTvOptions::default()
        };
        std::fs::write(
            named.join("livetv.json"),
            serde_json::to_string(&options).expect("serialize options"),
        )
        .expect("write options");
        let mgr = manager_with_dvr(dir.path()).await;
        let program = now_playing(&mgr).await;
        let defaults = mgr
            .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults");
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");
        let path = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .expect("path")
        })
        .await
        .expect("a capture is in progress");
        // The NFO, when on, is written within a fraction of this.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        mgr.cancel_timer(&timer_id).await.expect("cancel");
        assert!(!std::path::Path::new(&path).with_extension("nfo").exists());
    }

    #[tokio::test]
    async fn a_timer_on_a_programme_airing_now_records_it_and_the_recording_is_playable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mgr = manager_with_dvr(dir.path()).await;
        let program = now_playing(&mgr).await;
        let program_id = Uuid::parse_str(&program.id).expect("guid");
        let defaults = mgr
            .get_new_timer_defaults(Some(program_id))
            .await
            .expect("defaults");
        // The programme started in the past, so the timer fires immediately —
        // which is the whole point: `arm_timer` must not wait for a start that
        // has already gone by.
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("create");

        // The capture registers itself before the first byte is written, and
        // is an active recording once its timer says `InProgress`. It is keyed
        // by the TIMER's id, which is what `/LiveTv/LiveRecordings/{id}/stream`
        // takes.
        let active_path = wait_for(|| async {
            let path = mgr.get_active_recording_path(&timer_id).await.ok()??;
            mgr.is_active_recording(&path)
                .await
                .expect("lookup")
                .then_some(path)
        })
        .await
        .expect("the timer must have started a recording");
        assert!(
            std::path::Path::new(&active_path)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ts")),
            "{active_path}"
        );
        assert!(
            std::path::Path::new(&active_path).starts_with(dir.path().join("data")),
            "the recording must land under the data directory: {active_path}"
        );

        // `AddInfoToRecordingDto`: the library item of that file carries the
        // capture's timer, status and progress, and its channel.
        let mut recording = BaseItemDto::default();
        mgr.add_info_to_recording_dto(&active_path, &mut recording)
            .await
            .expect("recording info");
        assert_eq!(recording.status.as_deref(), Some("InProgress"));
        assert_eq!(recording.timer_id.as_deref(), Some(timer_id.as_str()));
        assert!(recording.start_date.is_some() && recording.end_date.is_some());
        assert!(
            recording.completion_percentage.is_some_and(|p| p >= 0.0),
            "an in-progress recording reports how far through it is"
        );
        assert!(recording.channel_name.is_some(), "{recording:?}");
        // Any other file is left as it is.
        let mut other = BaseItemDto::default();
        mgr.add_info_to_recording_dto("/elsewhere/other.ts", &mut other)
            .await
            .expect("recording info");
        assert_eq!(other.status, None);
        assert_eq!(
            mgr.get_recording_media_sources("/elsewhere/other.ts")
                .await
                .expect("sources"),
            []
        );

        // PlaybackInfo on the recording reaches it through the EncoderPath.
        let sources = mgr
            .get_recording_media_sources(&active_path)
            .await
            .expect("sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(
            sources[0].encoder_path.as_deref(),
            Some(format!("http://127.0.0.1:8096/LiveTv/LiveRecordings/{timer_id}/stream").as_str())
        );
        assert_eq!(sources[0].path.as_deref(), Some(active_path.as_str()));
        assert!(sources[0].is_infinite_stream);
        assert!(!sources[0].supports_direct_play);

        // Deleting the recording stops the capture writing it and, with it,
        // the tuner, and takes the file.
        mgr.delete_recording_file(&active_path)
            .await
            .expect("delete the file");
        assert!(!std::path::Path::new(&active_path).exists());
        let stopped = wait_for(|| async {
            mgr.get_active_recording_path(&timer_id)
                .await
                .expect("path")
                .is_none()
                .then_some(())
        })
        .await;
        assert!(stopped.is_some(), "the delete must stop the capture");
        assert!(!mgr.is_active_recording(&active_path).await.expect("lookup"));
        mgr.delete_recording_file(&active_path)
            .await
            .expect("a file already gone is no error");
        // A file outside the recording folders is no recording's.
        let elsewhere = dir.path().join("elsewhere.ts");
        std::fs::write(&elsewhere, b"not recorded").expect("file");
        mgr.delete_recording_file(&elsewhere.to_string_lossy())
            .await
            .expect("delete");
        assert!(elsewhere.exists());
    }

    /// The timer a client creates from `Timers/Defaults` — the same JSON the
    /// parity harness POSTs straight back.
    fn timer_from_defaults(defaults: &SeriesTimerInfoDto) -> TimerInfoDto {
        let json = serde_json::to_string(defaults).expect("serialize");
        serde_json::from_str(&json).expect("a SeriesTimerInfoDto body binds as a TimerInfoDto")
    }

    /// The timers' records of their captures, those in progress or not as
    /// `in_progress` asks (every one for `None`).
    async fn recording_rows(
        mgr: &FerrofinLiveTvManager,
        in_progress: Option<bool>,
    ) -> Vec<crate::projection::RecordingRow> {
        crate::dvr_repository::recording_rows(
            &mgr.db,
            &ferrofin_model::live_tv::RecordingQuery {
                is_in_progress: in_progress,
                ..ferrofin_model::live_tv::RecordingQuery::default()
            },
        )
        .await
        .expect("recording rows")
    }

    /// Polls `f` until it yields a value, up to a few seconds.
    async fn wait_for<T, F, Fut>(mut f: F) -> Option<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Option<T>>,
    {
        for _ in 0..200 {
            if let Some(value) = f().await {
                return Some(value);
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        None
    }

    /// The programme titles a query returns, in the order it returned them.
    async fn titles(mgr: &FerrofinLiveTvManager, query: &InternalItemsQuery) -> Vec<String> {
        mgr.get_programs(query, &DtoOptions::default())
            .await
            .expect("programs")
            .items
            .into_iter()
            .filter_map(|item| item.name)
            .collect()
    }

    /// The guide's programme query, a time window over a page of channels,
    /// reads programmes off the `(ChannelId, StartDate)` index, and plans
    /// alike at every length its padded channel list takes (gl-1243): the
    /// list's length must not move it to another index.
    #[tokio::test]
    async fn the_program_query_plans_alike_at_every_padded_channel_count() {
        let mgr = manager_with_relative_guide().await;
        let now = Utc::now();
        let mut plans = Vec::new();
        for n in (1..=ferrofin_db::PADDED_LIST_MAX.ilog2()).map(|k| 1_u128 << k) {
            let query = InternalItemsQuery {
                channel_ids: (1..=n).map(Uuid::from_u128).collect(),
                min_end_date: Some(now),
                max_start_date: Some(now + chrono::Duration::hours(4)),
                order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
                limit: Some(100),
                ..InternalItemsQuery::default()
            };
            let plan = crate::guide_repository::test_support::plan(
                &mgr.db,
                super::program_rows_query(&query, now, None),
            )
            .await
            .expect("plan");
            plans.push((n, plan));
        }
        assert!(
            plans[0].1.iter().any(|d| d.starts_with(
                "SEARCH p USING INDEX FerrofinIX_LiveTvPrograms_ChannelId_StartDate (ChannelId=?"
            )),
            "programmes by channel, then start date: {:?}",
            plans[0].1
        );
        for (n, plan) in &plans[1..] {
            assert_eq!(plan, &plans[0].1, "{n} channels against 2");
        }
    }

    /// A timer that names its programme only by the listing provider's id finds
    /// it as `GetProgramInfoFromCache(programId)` does: one keyed read of the id
    /// `GetInternalProgramId` derives, whatever the listing id's case and
    /// with no channel named, not a read of the channel's whole guide
    /// (gl-1293).
    #[tokio::test]
    async fn a_timer_finds_its_programme_by_the_listing_id_alone() {
        let mgr = manager_with_series_guide().await;
        let airing = airings_of(&mgr, "Recurring")
            .await
            .pop()
            .expect("an airing");
        let external = airing.external_id.clone().expect("a listing id");
        let shouted = external.to_uppercase();
        assert_ne!(shouted, external, "the listing id has letters to fold");
        let timer = ferrofin_model::live_tv::BaseTimerInfoDto {
            program_id: Some("not-a-guid".to_owned()),
            external_program_id: Some(shouted),
            ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
        };
        let found = mgr.program_row_for_timer(&timer).await.expect("lookup");
        assert_eq!(found.map(|row| row.id), Some(airing.id.clone()));
        let unknown = ferrofin_model::live_tv::BaseTimerInfoDto {
            external_program_id: Some(format!("{external}-gone")),
            ..timer
        };
        let found = mgr.program_row_for_timer(&unknown).await.expect("lookup");
        assert!(
            found.is_none(),
            "a listing id the guide lacks finds nothing"
        );

        if ferrofin_db::test_support::is_sqlite(&mgr.db) {
            let query = InternalItemsQuery {
                item_ids: vec![super::internal_program_id(&external)],
                ..InternalItemsQuery::default()
            };
            let plan = crate::guide_repository::test_support::plan(
                &mgr.db,
                super::program_rows_query(&query, Utc::now(), None),
            )
            .await
            .expect("plan");
            assert!(
                plan.iter().any(|d| d
                    .starts_with("SEARCH p USING INDEX sqlite_autoindex_FerrofinLiveTvPrograms")
                    && d.ends_with("(Id=?)")),
                "the programme by its key: {plan:?}"
            );
        }
    }

    /// A series timer's fan-out reads only its own channel's airings, off the
    /// `(ChannelId, StartDate)` index, whether it matches on the listings
    /// series id or on the title. So a series timer that does not record any
    /// channel (upstream's default) never walks the guide for its unindexed
    /// `ExternalSeriesId` or its cleaned title (gl-1293).
    #[tokio::test]
    async fn a_series_fan_out_reads_its_channel_off_the_channel_index() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");
        let mut stored = mgr
            .stored_series_timer(&st_id)
            .await
            .expect("read")
            .expect("stored series timer");
        assert!(!stored.dto.record_any_channel);
        for series_id in [None, Some("EP0001".to_owned())] {
            stored.series_id.clone_from(&series_id);
            let now = Utc::now();
            let query = super::series_programs_query(&stored, now);
            let plan = crate::guide_repository::test_support::plan(
                &mgr.db,
                super::program_rows_query(&query, now, None),
            )
            .await
            .expect("plan");
            assert!(
                plan.iter().any(|d| d.starts_with(
                    "SEARCH p USING INDEX FerrofinIX_LiveTvPrograms_ChannelId_StartDate (ChannelId=?"
                )),
                "series id {series_id:?}: {plan:?}"
            );
        }
    }

    #[tokio::test]
    async fn program_query_orders_by_start_date_and_scopes_to_channels() {
        let mgr = manager_with_relative_guide().await;
        assert_eq!(
            titles(&mgr, &InternalItemsQuery::default()).await,
            ["Aired", "Now Playing", "Two Now", "Later"],
            "the default order is start-date ascending"
        );

        let two = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("channels")
            .items
            .into_iter()
            .find(|c| c.name.as_deref() == Some("Channel Two"))
            .expect("channel two")
            .id;
        let query = InternalItemsQuery {
            channel_ids: vec![two],
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&mgr, &query).await, ["Two Now"]);
    }

    #[tokio::test]
    async fn program_query_applies_the_airing_window() {
        let mgr = manager_with_relative_guide().await;
        let now = chrono::Utc::now();

        let airing = InternalItemsQuery {
            is_airing: Some(true),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&mgr, &airing).await, ["Now Playing", "Two Now"]);

        // Not on now: `StartDate > now || EndDate < now`, as v12.2's
        // `TranslateQuery` has it since jellyfin/jellyfin#17588.
        let not_airing = InternalItemsQuery {
            is_airing: Some(false),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&mgr, &not_airing).await, ["Aired", "Later"]);

        // HasAired replaces the end-date bound: everything that has finished.
        let aired = InternalItemsQuery {
            has_aired: Some(true),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&mgr, &aired).await, ["Aired"]);

        // An explicit window keeps only the airings wholly inside it.
        let window = InternalItemsQuery {
            min_start_date: Some(now),
            max_end_date: Some(now + chrono::Duration::hours(4)),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(&mgr, &window).await, ["Later"]);
    }

    #[tokio::test]
    async fn program_query_pages_and_counts() {
        let mgr = manager_with_relative_guide().await;

        let limited = InternalItemsQuery {
            limit: Some(2),
            ..InternalItemsQuery::default()
        };
        let page = mgr
            .get_programs(&limited, &DtoOptions::default())
            .await
            .expect("page");
        assert_eq!(page.items.len(), 2, "Limit truncates the page");
        assert_eq!(
            page.total_record_count, 4,
            "the total still counts every match"
        );

        let offset = InternalItemsQuery {
            start_index: Some(2),
            limit: Some(1),
            ..InternalItemsQuery::default()
        };
        let page = mgr
            .get_programs(&offset, &DtoOptions::default())
            .await
            .expect("page2");
        assert_eq!(page.start_index, 2);
        assert_eq!(page.total_record_count, 4);
        assert_eq!(
            page.items.first().and_then(|i| i.name.clone()).as_deref(),
            Some("Two Now"),
            "StartIndex skips into the start-date order"
        );

        // No paging: the count is the item count, not a second query.
        let all = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("all");
        assert_eq!(all.total_record_count, 4);
        assert_eq!(all.start_index, 0);
    }

    /// The sort reads the stored programme items, as upstream's does, so the
    /// guide is refreshed with an item store.
    #[tokio::test]
    async fn program_query_sorts_filters_by_genre_and_by_name() {
        let lab = item_lab(M3U, Some(relative_guide())).await;
        lab.mgr.refresh_guide().await.expect("refresh");
        let mgr = &lab.mgr;

        let descending = InternalItemsQuery {
            order_by: vec![(ItemSortBy::StartDate, SortOrder::Descending)],
            ..InternalItemsQuery::default()
        };
        assert_eq!(
            titles(mgr, &descending).await,
            ["Later", "Two Now", "Now Playing", "Aired"]
        );

        let by_title = InternalItemsQuery {
            order_by: vec![(ItemSortBy::Name, SortOrder::Ascending)],
            ..InternalItemsQuery::default()
        };
        assert_eq!(
            titles(mgr, &by_title).await,
            ["Aired", "Later", "Now Playing", "Two Now"]
        );

        // Genres come from the XMLTV <category> list and match case-insensitively.
        let news = InternalItemsQuery {
            genres: vec!["news".to_owned()],
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(mgr, &news).await, ["Aired", "Two Now"]);

        // The exact-name scope `librarySeriesId` sets.
        let named = InternalItemsQuery {
            name: Some("two now".to_owned()),
            ..InternalItemsQuery::default()
        };
        assert_eq!(titles(mgr, &named).await, ["Two Now"]);
    }

    /// Name and genre filters compare clean values on both sides, as upstream
    /// matches `CleanName == GetCleanValue(name)` and genre `CleanValue`s
    /// (`BaseItemRepository.TranslateQuery.cs:476-477,658-662`). SQLite's own
    /// `LOWER()` folds ASCII only, so a Cyrillic or accented title never
    /// matched, and punctuation still told titles apart.
    #[tokio::test]
    async fn program_name_and_genre_filters_match_clean_values() {
        let mgr = manager_with_guide(guide_of(&[
            ("one.tv", -10, 50, "Новости", "Новости"),
            ("one.tv", 60, 120, "Élan vital", "Émission"),
            ("two.tv", -10, 50, "Bob's Burgers", "Animation"),
        ]))
        .await;
        for (name, expected) in [
            ("Новости", "Новости"),
            ("ÉLAN VITAL", "Élan vital"),
            ("Bob\u{2019}s Burgers", "Bob's Burgers"),
        ] {
            let named = InternalItemsQuery {
                name: Some(name.to_owned()),
                ..InternalItemsQuery::default()
            };
            assert_eq!(titles(&mgr, &named).await, [expected], "name {name}");
        }
        for (genre, expected) in [("Новости", "Новости"), ("émission", "Élan vital")]
        {
            let genres = InternalItemsQuery {
                genres: vec![genre.to_owned()],
                ..InternalItemsQuery::default()
            };
            assert_eq!(titles(&mgr, &genres).await, [expected], "genre {genre}");
        }
    }

    #[tokio::test]
    async fn timer_crud_roundtrips() {
        use ferrofin_model::live_tv::{BaseTimerInfoDto, TimerInfoDto};
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        let ch = uuid::Uuid::new_v4();
        let timer = TimerInfoDto {
            base: BaseTimerInfoDto {
                channel_id: ch,
                name: Some("Record the news".to_owned()),
                // Not yet due: a timer whose programme has ended fires at once
                // and is deleted.
                start_date: Utc::now() + chrono::Duration::hours(6),
                end_date: Utc::now() + chrono::Duration::hours(7),
                ..BaseTimerInfoDto::default()
            },
            ..TimerInfoDto::default()
        };

        let id = mgr.create_timer(timer).await.expect("create");
        assert_ne!(id, "");
        let timers = mgr.get_timers().await.expect("list");
        assert_eq!(timers.len(), 1);
        assert_eq!(timers[0].base.channel_id, ch);
        assert_eq!(timers[0].base.name.as_deref(), Some("Record the news"));

        let got = mgr.get_timer(&id).await.expect("get").expect("some");
        assert_eq!(got.base.id.as_deref(), Some(id.as_str()));

        mgr.cancel_timer(&id).await.expect("cancel");
        let timers = mgr.get_timers().await.expect("list2");
        assert!(timers.is_empty(), "{timers:?}");
    }

    /// A guide whose one channel airs the same title several times in the
    /// future — what a series timer's fan-out actually needs, and what the
    /// parity fixture's XMLTV also looks like (no `episode-num`, so the listings
    /// carry no series id and the fan-out matches on the title).
    fn series_guide() -> String {
        use std::fmt::Write as _;
        let now = chrono::Utc::now();
        let mut xml = String::from(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>",
        );
        for (channel, from, to, title) in [
            // Already over: `MinEndDate = UtcNow` must exclude it.
            ("one.tv", -120, -60, "Recurring"),
            ("one.tv", 60, 120, "Recurring"),
            ("one.tv", 1500, 1560, "Recurring"),
            ("one.tv", 2940, 3000, "Recurring"),
            // Same title, other channel: only reachable with RecordAnyChannel.
            ("two.tv", 90, 150, "Recurring"),
            ("one.tv", 200, 260, "Something Else"),
        ] {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title><category>Drama</category></programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// A manager whose guide holds [`series_guide`] over the two [`M3U`] channels.
    async fn manager_with_series_guide() -> FerrofinLiveTvManager {
        manager_with_guide(series_guide()).await
    }

    /// The guide rows on the first channel whose title matches, start-date ascending.
    async fn airings_of(mgr: &FerrofinLiveTvManager, title: &str) -> Vec<GuideProgramRow> {
        mgr.query_program_rows(
            &InternalItemsQuery {
                name: Some(title.to_owned()),
                order_by: vec![(ItemSortBy::StartDate, SortOrder::Ascending)],
                ..InternalItemsQuery::default()
            },
            Utc::now(),
        )
        .await
        .expect("guide")
    }

    /// The `Timers/Defaults` body a client posts back verbatim to create a
    /// series timer — including its constant `Id`, which is the whole point.
    async fn defaults_for(
        mgr: &FerrofinLiveTvManager,
        program: &GuideProgramRow,
    ) -> SeriesTimerInfoDto {
        mgr.get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults")
    }

    async fn all_series_timers(mgr: &FerrofinLiveTvManager) -> Vec<SeriesTimerInfoDto> {
        mgr.get_series_timers(&ferrofin_model::live_tv::SeriesTimerQuery::default())
            .await
            .expect("list")
    }

    #[tokio::test]
    async fn series_timer_crud_and_cascade() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");
        assert_eq!(all_series_timers(&mgr).await.len(), 1);

        // The fan-out scheduled a timer per FUTURE airing of that title on that
        // channel, and only those — the aired one and the other channel's are out.
        let timers = mgr.get_timers().await.expect("timers");
        assert_eq!(
            timers.len(),
            3,
            "one timer per future airing on this channel"
        );
        assert!(
            timers
                .iter()
                .all(|t| t.series_timer_id.as_deref() == Some(st_id.as_str())),
            "every timer the fan-out made belongs to the series timer"
        );
        // …and the three showings share a ShowId, so only the EARLIEST records:
        // `SearchForDuplicateShowIds` cancels the rest.
        let mut by_start: Vec<_> = timers.iter().collect();
        by_start.sort_by_key(|t| t.base.start_date);
        assert_eq!(by_start[0].status, RecordingStatus::New);
        assert!(
            by_start[1..]
                .iter()
                .all(|t| t.status == RecordingStatus::Cancelled),
            "a repeat showing of the same ShowId is cancelled, not recorded twice"
        );

        mgr.cancel_series_timer(&st_id).await.expect("cancel st");
        let found = all_series_timers(&mgr).await;
        assert!(found.is_empty(), "{found:?}");
        assert!(
            mgr.get_timers().await.expect("t2").is_empty(),
            "cancelling a series timer drops its timers"
        );
        assert!(
            matches!(
                mgr.cancel_series_timer(&st_id).await,
                Err(ServiceError::NotFound(_))
            ),
            "cancelling an unknown series timer is a 404, not a silent 204"
        );
    }

    /// The duplicate-showing sweep runs only for a series timer that skips
    /// episodes already in the library.
    ///
    /// Jellyfin 12 gates `SearchForDuplicateShowIds(enabledTimersForSeries)` on
    /// `seriesTimer.SkipEpisodesInLibrary` (v12.2
    /// src/Jellyfin.LiveTv/DefaultLiveTvService.cs:776-779, jellyfin/jellyfin
    /// PR 16220): with jellyfin-web's "Don't record episodes that are already
    /// in my library" cleared, every airing of a `ShowId` records. Turning it
    /// off on a timer the sweep already thinned brings the cancelled showings
    /// back, because the fan-out resets every non-manual existing timer to
    /// `New` first.
    #[tokio::test]
    async fn the_duplicate_sweep_runs_only_when_skipping_library_episodes() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let mut body = defaults_for(&mgr, future).await;
        body.skip_episodes_in_library = false;
        let st_id = mgr.create_series_timer(body).await.expect("create st");

        let statuses = |timers: Vec<TimerInfoDto>| {
            let mut by_start = timers;
            by_start.sort_by_key(|t| t.base.start_date);
            by_start.into_iter().map(|t| t.status).collect::<Vec<_>>()
        };
        assert_eq!(
            statuses(mgr.get_timers().await.expect("timers")),
            [RecordingStatus::New; 3],
            "without SkipEpisodesInLibrary every showing of the ShowId records"
        );

        let mut stored = mgr
            .get_series_timer(&st_id)
            .await
            .expect("get st")
            .expect("st row");
        stored.skip_episodes_in_library = true;
        mgr.update_series_timer(&st_id, stored.clone())
            .await
            .expect("skip on");
        assert_eq!(
            statuses(mgr.get_timers().await.expect("timers")),
            [
                RecordingStatus::New,
                RecordingStatus::Cancelled,
                RecordingStatus::Cancelled
            ],
            "with it, only the earliest showing of the ShowId records"
        );

        stored.skip_episodes_in_library = false;
        mgr.update_series_timer(&st_id, stored)
            .await
            .expect("skip off");
        assert_eq!(
            statuses(mgr.get_timers().await.expect("timers")),
            [RecordingStatus::New; 3],
            "clearing it again brings the swept showings back"
        );
    }

    /// A series timer that skips episodes already in the library cancels the
    /// airing of an episode the library holds, and only that one.
    ///
    /// Port of the last arm of `DefaultLiveTvService.ShouldCancelTimerForSeriesTimer`
    /// and of `IsProgramAlreadyInLibrary` (v12.4
    /// src/Jellyfin.LiveTv/DefaultLiveTvService.cs:668, :964-1000): a series
    /// named like the programme, holding a non-virtual episode with the
    /// airing's season and episode numbers. A virtual (missing) episode, the
    /// same numbers under another series, and an airing with an episode number
    /// and title but no season all still record. Turning the setting off brings the
    /// cancelled airing back, and on again cancels it, so both the new-timer
    /// and the existing-timer arms ask the library.
    #[tokio::test]
    async fn a_series_timer_skips_the_episodes_already_in_the_library() {
        let lab = item_lab(M3U, Some(library_episodes_guide())).await;
        lab.mgr.refresh_guide().await.expect("refresh");
        stock_series_library(&lab.persistence).await;

        let airings = airings_of(&lab.mgr, "Recurring").await;
        assert_eq!(airings.len(), 4, "the four airings are in the guide");
        let mut body = defaults_for(&lab.mgr, &airings[0]).await;
        body.record_any_time = true;
        body.record_new_only = false;
        body.skip_episodes_in_library = true;
        let st_id = lab.mgr.create_series_timer(body).await.expect("create st");

        let statuses = |timers: Vec<TimerInfoDto>| {
            let mut by_start = timers;
            by_start.sort_by_key(|t| t.base.start_date);
            by_start.into_iter().map(|t| t.status).collect::<Vec<_>>()
        };
        let skipping = [
            RecordingStatus::Cancelled,
            RecordingStatus::New,
            RecordingStatus::New,
            RecordingStatus::New,
        ];
        assert_eq!(
            statuses(lab.mgr.get_timers().await.expect("timers")),
            skipping,
            "only S1E1, which the library holds, is skipped"
        );

        let mut stored = lab
            .mgr
            .get_series_timer(&st_id)
            .await
            .expect("get st")
            .expect("st row");
        stored.skip_episodes_in_library = false;
        lab.mgr
            .update_series_timer(&st_id, stored.clone())
            .await
            .expect("skip off");
        assert_eq!(
            statuses(lab.mgr.get_timers().await.expect("timers")),
            [RecordingStatus::New; 4],
            "without SkipEpisodesInLibrary every airing records"
        );

        stored.skip_episodes_in_library = true;
        lab.mgr
            .update_series_timer(&st_id, stored)
            .await
            .expect("skip on");
        assert_eq!(
            statuses(lab.mgr.get_timers().await.expect("timers")),
            skipping,
            "an existing timer is cancelled again once the setting is back on"
        );
    }

    /// The guide [`a_series_timer_skips_the_episodes_already_in_the_library`]
    /// records from: four airings of `Recurring` on `one.tv`, a day apart.
    fn library_episodes_guide() -> String {
        use std::fmt::Write as _;
        let now = Utc::now();
        let mut xml = String::from(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>",
        );
        for (from, numbers) in [
            // S1E1: in the library.
            (60, "<episode-num system=\"xmltv_ns\">0.0.</episode-num>"),
            // S1E2: the library has it only as a virtual (missing) episode.
            (1500, "<episode-num system=\"xmltv_ns\">0.1.</episode-num>"),
            // S2E3: only another series has an S2E3.
            (2940, "<episode-num system=\"xmltv_ns\">1.2.</episode-num>"),
            // An episode number and title but no season: upstream needs both
            // numbers, so the library's S1E5 does not count.
            (
                4380,
                "<sub-title>Pilot</sub-title><episode-num system=\"xmltv_ns\">.4.</episode-num>",
            ),
        ] {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(from + 60)).format("%Y%m%d%H%M%S");
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"one.tv\">\
                 <title>Recurring</title>{numbers}<category>Drama</category></programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// The library [`a_series_timer_skips_the_episodes_already_in_the_library`]
    /// checks against: the series `Recurring` with S1E1, a virtual S1E2 and
    /// S1E5, and the series `Elsewhere` with S2E3.
    async fn stock_series_library(
        persistence: &Arc<dyn ferrofin_traits::persistence::ItemPersistenceService>,
    ) {
        use ferrofin_db::store::guid_to_db;
        let id = |n: u128| Uuid::from_u128(0x5e71_0000_0000_0000_0000_0000_0000_0000 | n);
        let (series, other) = (id(1), id(2));
        let row = |item: Uuid, type_: &str, name: &str| BaseItemEntity {
            id: guid_to_db(item),
            type_: format!("MediaBrowser.Controller.Entities.TV.{type_}"),
            name: Some(name.to_owned()),
            ..BaseItemEntity::default()
        };
        let episode =
            |item: Uuid, parent: Uuid, season: i64, number: i64, virtual_: bool| BaseItemEntity {
                parent_id: Some(guid_to_db(parent)),
                parent_index_number: Some(season),
                index_number: Some(number),
                is_virtual_item: virtual_,
                ..row(item, "Episode", "Episode")
            };
        persistence
            .save_items(&[
                BaseItemEntity {
                    is_folder: true,
                    ..row(series, "Series", "Recurring")
                },
                BaseItemEntity {
                    is_folder: true,
                    ..row(other, "Series", "Elsewhere")
                },
                episode(id(3), series, 1, 1, false),
                episode(id(4), series, 1, 2, true),
                episode(id(5), other, 2, 3, false),
                episode(id(6), series, 1, 5, false),
            ])
            .await
            .expect("library");
        for (item, parent) in [
            (id(3), series),
            (id(4), series),
            (id(5), other),
            (id(6), series),
        ] {
            persistence
                .set_ancestors(item, &[parent])
                .await
                .expect("ancestors");
        }
    }

    /// A future airing of the series guide, and a timer factory on its channel.
    async fn refresh_test_airing(mgr: &FerrofinLiveTvManager) -> GuideProgramRow {
        airings_of(mgr, "Recurring")
            .await
            .into_iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing")
    }

    /// A one-hour stored timer on the airing's channel, with its id.
    fn refresh_test_timer(
        airing: &GuideProgramRow,
        name: &str,
        status: RecordingStatus,
        program: Option<String>,
        start: chrono::DateTime<Utc>,
    ) -> (String, ferrofin_model::live_tv::TimerInfoDto) {
        use ferrofin_model::live_tv::{BaseTimerInfoDto, TimerInfoDto};
        let id = Uuid::new_v4().simple().to_string();
        let dto = TimerInfoDto {
            base: BaseTimerInfoDto {
                id: Some(id.clone()),
                channel_id: Uuid::parse_str(&airing.channel_id).expect("channel"),
                program_id: program,
                name: Some(name.to_owned()),
                start_date: start,
                end_date: start + chrono::Duration::hours(1),
                ..BaseTimerInfoDto::default()
            },
            status,
            ..TimerInfoDto::default()
        };
        (id, dto)
    }

    /// Every stored timer by id.
    async fn timers_by_id(
        mgr: &FerrofinLiveTvManager,
    ) -> HashMap<String, ferrofin_model::live_tv::TimerInfoDto> {
        mgr.all_timers()
            .await
            .expect("timers")
            .into_iter()
            .filter_map(|t| t.base.id.clone().map(|id| (id, t)))
            .collect()
    }

    /// `RefreshGuide` ends with `RefreshTimers` (v12.2 `GuideManager.cs:164`,
    /// `DefaultLiveTvService.cs:88-117`): over every timer but the `Completed`
    /// ones, one that has ended (and is not recording) is deleted, one whose
    /// programme has left the guide is deleted, one with no programme is left
    /// alone, and the rest take the refreshed programme's facts.
    #[tokio::test]
    async fn a_guide_refresh_tidies_and_refreshes_the_timers() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let past = Utc::now() - chrono::Duration::hours(3);
        let future = Utc::now() + chrono::Duration::hours(3);
        let gone_program = Some(Uuid::new_v4().to_string());
        let (ended, ended_dto) =
            refresh_test_timer(&airing, "ended", RecordingStatus::Cancelled, None, past);
        let (gone, gone_dto) =
            refresh_test_timer(&airing, "gone", RecordingStatus::New, gone_program, future);
        let (stale, stale_dto) = refresh_test_timer(
            &airing,
            "stale name",
            RecordingStatus::New,
            Some(airing.id.clone()),
            future,
        );
        let (unlinked, unlinked_dto) =
            refresh_test_timer(&airing, "unlinked", RecordingStatus::New, None, future);
        for dto in [&ended_dto, &gone_dto, &stale_dto, &unlinked_dto] {
            mgr.persist_timer(dto).await.expect("seed timer");
        }

        mgr.refresh_guide().await.expect("refresh");

        let after = timers_by_id(&mgr).await;
        assert!(!after.contains_key(&ended), "an ended timer is deleted");
        assert!(
            !after.contains_key(&gone),
            "a timer whose programme left is deleted"
        );
        assert_eq!(
            after[&unlinked].base.name.as_deref(),
            Some("unlinked"),
            "a timer with no programme is left alone"
        );
        assert_eq!(
            after[&stale].base.name.as_deref(),
            Some(airing.title.as_str()),
            "a live timer takes the refreshed programme's name"
        );
        assert!(
            mgr.armed_timers_lock().contains_key(&stale),
            "and is re-armed"
        );
    }

    /// A timer whose stored programme id no longer names a row (the id an
    /// older fold of the listing id derived, gl-266) is found by its listing id
    /// and takes the row's id, so the guide links it again. Upstream stores
    /// only the listing id and derives the item id on read, so it never goes
    /// stale there.
    #[tokio::test]
    async fn a_guide_refresh_relinks_a_timer_by_its_listing_id() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let future = Utc::now() + chrono::Duration::hours(3);
        let (id, mut dto) = refresh_test_timer(
            &airing,
            "re-keyed",
            RecordingStatus::New,
            Some(Uuid::new_v4().simple().to_string()),
            future,
        );
        dto.base.external_program_id.clone_from(&airing.external_id);
        mgr.persist_timer(&dto).await.expect("seed timer");

        mgr.refresh_guide().await.expect("refresh");

        let row_id = Uuid::parse_str(&airing.id).expect("guid");
        assert_eq!(
            timers_by_id(&mgr).await[&id].base.program_id,
            Some(row_id.simple().to_string())
        );
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs")
            .items;
        let programme = programs.iter().find(|p| p.id == row_id).expect("airing");
        assert_eq!(programme.timer_id.as_deref(), Some(id.as_str()));
    }

    /// A timer's `ProgramId` is derived from its listing id on each read
    /// (`GetTimerInfoDto`), before any guide refresh relinks the stored one.
    #[tokio::test]
    async fn a_timer_serves_the_programme_id_its_listing_id_derives() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let future = Utc::now() + chrono::Duration::hours(3);
        let (id, mut dto) = refresh_test_timer(
            &airing,
            "re-keyed",
            RecordingStatus::New,
            Some(Uuid::new_v4().simple().to_string()),
            future,
        );
        dto.base.external_program_id.clone_from(&airing.external_id);
        mgr.persist_timer(&dto).await.expect("seed timer");

        let served = mgr
            .get_timers_matching(&ferrofin_model::live_tv::TimerQuery::default())
            .await
            .expect("timers")
            .into_iter()
            .find(|t| t.base.id.as_deref() == Some(id.as_str()))
            .expect("listed");
        let row_id = Uuid::parse_str(&airing.id).expect("guid");
        assert_eq!(served.base.program_id, Some(row_id.simple().to_string()));
        assert!(served.program_info.is_some(), "the guide row is found");
    }

    /// A series timer's `ProgramId` is derived from its listing id on each
    /// read (`GetSeriesTimerInfoDto`), so one stored under an older
    /// derivation's id (gl-266) is served with the current one.
    #[tokio::test]
    async fn a_series_timer_serves_the_programme_id_its_listing_id_derives() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let id = mgr
            .create_series_timer(defaults_for(&mgr, &airing).await)
            .await
            .expect("series timer");
        let mut stored = mgr
            .stored_series_timer(&id)
            .await
            .expect("read")
            .expect("row");
        stored.dto.base.program_id = Some(Uuid::new_v4().simple().to_string());
        mgr.persist_series_timer(&stored).await.expect("store");

        let served = all_series_timers(&mgr)
            .await
            .into_iter()
            .find(|t| t.base.id.as_deref() == Some(id.as_str()))
            .expect("listed");
        let row_id = Uuid::parse_str(&airing.id).expect("guid");
        assert_eq!(served.base.program_id, Some(row_id.simple().to_string()));
    }

    /// `RefreshTimers` calls `_timerManager.Update` for every live timer, not
    /// only one the guide changed, so a timer whose arm was lost is armed again
    /// by the next guide refresh even when its programme is as it was.
    #[tokio::test]
    async fn a_guide_refresh_rearms_a_timer_the_guide_left_unchanged() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let future = Utc::now() + chrono::Duration::hours(3);
        let (id, dto) = refresh_test_timer(
            &airing,
            "lost arm",
            RecordingStatus::New,
            Some(airing.id.clone()),
            future,
        );
        mgr.persist_timer(&dto).await.expect("seed timer");
        mgr.refresh_guide().await.expect("refresh");
        let refreshed = timers_by_id(&mgr).await[&id].clone();
        let arm = Arc::clone(&mgr.armed_timers_lock()[&id]);

        // Unchanged and still armed: the arm stays as it is.
        mgr.refresh_guide().await.expect("refresh again");
        assert!(Arc::ptr_eq(&arm, &mgr.armed_timers_lock()[&id]));

        // The arm is lost; the next refresh finds the programme as it was.
        mgr.disarm_timer(&id);
        assert!(!mgr.armed_timers_lock().contains_key(&id));
        mgr.refresh_guide().await.expect("second refresh");
        assert_eq!(
            timers_by_id(&mgr).await[&id],
            refreshed,
            "the guide changed nothing"
        );
        assert!(
            mgr.armed_timers_lock().contains_key(&id),
            "the unchanged timer is armed again"
        );
    }

    /// What `RefreshTimers` must leave alone: `Completed` rows (recordings
    /// reference them; `GetTimersAsync` excludes them), an ended timer whose
    /// capture is still running (`GetActiveRecordingPath`), one whose programme
    /// left the guide while its capture starts or runs, and a showing
    /// cancelled by hand, which stays cancelled and unarmed.
    #[tokio::test]
    async fn a_guide_refresh_keeps_completed_recording_and_cancelled_timers() {
        let mgr = manager_with_series_guide().await;
        let airing = refresh_test_airing(&mgr).await;
        let past = Utc::now() - chrono::Duration::hours(3);
        let future = Utc::now() + chrono::Duration::hours(3);
        let (completed, completed_dto) =
            refresh_test_timer(&airing, "completed", RecordingStatus::Completed, None, past);
        let (completed_gone, completed_gone_dto) = refresh_test_timer(
            &airing,
            "completed, programme gone",
            RecordingStatus::Completed,
            Some(Uuid::new_v4().to_string()),
            future,
        );
        let (recording, recording_dto) = refresh_test_timer(
            &airing,
            "recording",
            RecordingStatus::InProgress,
            None,
            past,
        );
        let (cancelled, cancelled_dto) = refresh_test_timer(
            &airing,
            "cancelled",
            RecordingStatus::Cancelled,
            Some(airing.id.clone()),
            future,
        );
        let gone = || Some(Uuid::new_v4().to_string());
        let (starting, starting_dto) =
            refresh_test_timer(&airing, "starting", RecordingStatus::New, gone(), future);
        let (recording_gone, recording_gone_dto) = refresh_test_timer(
            &airing,
            "recording, programme gone",
            RecordingStatus::InProgress,
            gone(),
            future,
        );
        for dto in [
            &completed_dto,
            &completed_gone_dto,
            &recording_dto,
            &cancelled_dto,
            &starting_dto,
            &recording_gone_dto,
        ] {
            mgr.persist_timer(dto).await.expect("seed timer");
        }
        let dir = tempfile::tempdir().expect("tmp");
        for id in [&recording, &recording_gone] {
            mgr.active_recordings_lock().insert(
                id.clone(),
                crate::dvr::ActiveRecording::new(id.clone(), dir.path().join(format!("{id}.ts"))),
            );
        }
        let _fired = super::FiringClaim::take(&mgr.firing, &starting).expect("claim");

        mgr.refresh_guide().await.expect("refresh");

        let after = timers_by_id(&mgr).await;
        assert!(after.contains_key(&completed), "a completed timer is kept");
        assert!(
            after.contains_key(&completed_gone),
            "a completed timer is never refreshed"
        );
        assert!(
            after.contains_key(&recording),
            "an ended timer that is still recording is kept"
        );
        for id in [&starting, &recording_gone] {
            assert!(
                after.contains_key(id),
                "a capture keeps its timer when the programme leaves the guide"
            );
        }
        assert_eq!(after[&cancelled].status, RecordingStatus::Cancelled);
        assert!(
            !mgr.armed_timers_lock().contains_key(&cancelled),
            "a hand-cancelled showing is not armed"
        );
    }

    /// A guide refresh RE-EXPANDS every series timer over the airings it just
    /// ingested.
    ///
    /// `RefreshGuide` ends with `coreService.RefreshSeriesTimers(ct)` (v10.11.8
    /// src/Jellyfin.LiveTv/Guide/GuideManager.cs:150-156), which runs
    /// `UpdateTimersForSeriesTimer(timer, false, true)` over every stored rule
    /// (DefaultLiveTvService.cs:78-86). Ferrofin ran the fan-out only on create
    /// and edit, so a rule stopped producing timers as soon as the rolling guide
    /// window moved past the airings it was created against — which is a series
    /// recording that silently stops recording.
    #[tokio::test]
    async fn a_guide_refresh_re_expands_every_series_timer() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");
        let before = mgr.get_timers().await.expect("timers");
        assert!(!before.is_empty(), "the create-time fan-out made timers");

        // Drop every timer row the create-time fan-out made, WITHOUT touching
        // the series timer — the state a rolling guide leaves behind once its
        // airings have aged out and the rule has never been re-expanded. The
        // rows are deleted rather than CANCELLED on purpose: `cancel_timer`
        // stamps `IsManual`, which the next fan-out is required to honour, and
        // the test would then measure that guard instead of the re-expansion.
        for timer in &before {
            let id = timer.base.id.clone().expect("timer id");
            mgr.delete_by_id(DELETE_TIMER_SQL, &id)
                .await
                .expect("delete timer row");
        }
        let found = mgr.get_timers().await.expect("t");
        assert!(found.is_empty(), "{found:?}");

        // A refresh alone brings them back — no client call, no edit.
        mgr.refresh_guide().await.expect("second refresh");
        let after = mgr.get_timers().await.expect("timers again");
        assert_eq!(
            after.len(),
            before.len(),
            "a guide refresh re-expands the series timer over the refreshed guide"
        );
        assert!(
            after
                .iter()
                .all(|t| t.series_timer_id.as_deref() == Some(st_id.as_str())),
            "and every timer it re-made still belongs to the series timer"
        );
    }

    /// Every guide refresh re-expands every series timer, so a fan-out over a
    /// guide that has not moved must leave each showing as it is. Nothing is
    /// rewritten and no arm is replaced, as `refresh_timer` treats an
    /// unchanged timer (gl-898). That includes a repeat the duplicate sweep
    /// cancels, which the pass first puts back to `New`. A showing that lost
    /// its arm is armed again, and one the fan-out changes is written once and
    /// re-armed (gl-1292).
    #[tokio::test]
    async fn a_fan_out_over_an_unchanged_guide_rewrites_and_rearms_nothing() {
        use ferrofin_db::test_support::writes::{record_table_writes, take_writes};

        /// The timers and series timers written since the last call.
        async fn writes(mgr: &FerrofinLiveTvManager) -> usize {
            take_writes(&mgr.db).await.len()
        }
        /// The series timer's showings' statuses, earliest first.
        async fn statuses(mgr: &FerrofinLiveTvManager) -> Vec<RecordingStatus> {
            let mut timers = mgr.get_timers().await.expect("timers");
            timers.sort_by_key(|t| t.base.start_date);
            timers.iter().map(|t| t.status).collect()
        }

        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");
        let created = statuses(&mgr).await;
        assert_eq!(
            created,
            [
                RecordingStatus::New,
                RecordingStatus::Cancelled,
                RecordingStatus::Cancelled
            ],
            "the first showing records and its repeats are duplicates"
        );
        let mut timers = mgr.get_timers().await.expect("timers");
        timers.sort_by_key(|t| t.base.start_date);
        let recorded = timers[0].base.id.clone().expect("id");
        let arm = Arc::clone(&mgr.armed_timers_lock()[&recorded]);
        let mut stored = mgr
            .stored_series_timer(&st_id)
            .await
            .expect("read")
            .expect("stored series timer");

        for table in ["FerrofinLiveTvTimers", "FerrofinLiveTvSeriesTimers"] {
            record_table_writes(&mgr.db, table, "NULL").await;
        }
        mgr.update_timers_for_series_timer(&stored, false, true)
            .await
            .expect("fan-out");
        assert_eq!(
            writes(&mgr).await,
            0,
            "an unchanged showing is not rewritten"
        );
        assert!(
            Arc::ptr_eq(&arm, &mgr.armed_timers_lock()[&recorded]),
            "and keeps its arm"
        );
        assert_eq!(statuses(&mgr).await, created);

        mgr.disarm_timer(&recorded);
        mgr.update_timers_for_series_timer(&stored, false, true)
            .await
            .expect("fan-out");
        assert!(
            mgr.armed_timers_lock().contains_key(&recorded),
            "a showing that lost its arm is armed again"
        );

        stored.dto.base.pre_padding_seconds += 60;
        let arm = Arc::clone(&mgr.armed_timers_lock()[&recorded]);
        // Forget what the fan-out before wrote.
        writes(&mgr).await;
        mgr.update_timers_for_series_timer(&stored, true, true)
            .await
            .expect("fan-out");
        assert_eq!(
            writes(&mgr).await,
            3,
            "each showing the series timer's new padding changes is written once"
        );
        assert!(
            !Arc::ptr_eq(&arm, &mgr.armed_timers_lock()[&recorded]),
            "and the one to record is re-armed"
        );
        assert_eq!(statuses(&mgr).await, created);
        assert!(
            mgr.get_timers()
                .await
                .expect("timers")
                .iter()
                .all(|t| t.base.pre_padding_seconds == stored.dto.base.pre_padding_seconds)
        );
    }

    /// The `IsManual` contract, end to end: a person cancels ONE showing of a
    /// series by hand, then edits the series timer — and the showing they
    /// cancelled must STAY cancelled, with the next one promoted in its place.
    ///
    /// `CancelTimerAsync` passes `isManualCancellation: true`
    /// (v10.11.8 DefaultLiveTvService.cs:199-203), which sets `timer.IsManual`
    /// on the surviving `Cancelled` row (`:176-180`); the next
    /// `UpdateTimersForSeriesTimer` copies that flag onto the candidate
    /// (`:745`) and both of the arms that could revive it are guarded on it
    /// (`ShouldCancelTimerForSeriesTimer`'s first arm `:646`, and the
    /// `else if (!existingTimer.IsManual)` at `:751`).
    ///
    /// The regression this pins: the flag was only ever written on INSERT, so
    /// cancelling a child — always an UPDATE, because a child keeps its
    /// `SeriesTimerId` and is not deleted — never raised it, and the next edit
    /// of the series timer put the showing back to `New` and recorded it.
    #[tokio::test]
    async fn a_hand_cancelled_showing_stays_cancelled_across_the_next_fan_out() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");

        let mut timers = mgr.get_timers().await.expect("timers");
        timers.sort_by_key(|t| t.base.start_date);
        assert_eq!(timers.len(), 3);
        assert_eq!(timers[0].status, RecordingStatus::New);
        let hand_cancelled = timers[0].base.id.clone().expect("id");
        let next_up = timers[1].base.id.clone().expect("id");

        // The person cancels the earliest showing.
        mgr.cancel_timer(&hand_cancelled).await.expect("cancel");
        assert!(
            crate::dvr_repository::timer_is_manual(&mgr.db, &hand_cancelled)
                .await
                .expect("flag"),
            "a hand cancel flags the surviving row IsManual"
        );

        // …then edits the series timer, which re-runs the whole fan-out.
        let mut edit = mgr
            .get_series_timer(&st_id)
            .await
            .expect("get st")
            .expect("row");
        edit.base.pre_padding_seconds = 90;
        mgr.update_series_timer(&st_id, edit).await.expect("update");

        let after: HashMap<String, RecordingStatus> = mgr
            .all_timers()
            .await
            .expect("after")
            .into_iter()
            .filter_map(|t| t.base.id.clone().map(|id| (id, t.status)))
            .collect();
        assert_eq!(
            after.get(&hand_cancelled),
            Some(&RecordingStatus::Cancelled),
            "the fan-out must not resurrect a showing the user cancelled by hand"
        );
        assert_eq!(
            after.get(&next_up),
            Some(&RecordingStatus::New),
            "with the earliest showing off the table the next one records instead"
        );
    }

    /// The fan-out's own tidy-up pass is NOT a manual cancellation
    /// (`CancelTimerInternal(timer.Id, false, false)`, v10.11.8
    /// DefaultLiveTvService.cs:797): a timer the guide no longer justifies is
    /// cancelled but must NOT be flagged `IsManual`, or the next fan-out would
    /// treat a machine decision as the user's and could never revive it.
    #[tokio::test]
    async fn the_fan_out_tidy_up_is_not_a_manual_cancellation() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");
        // A pending timer claiming this series timer that the guide never
        // produced: exactly what `deleteInvalidTimers` sweeps.
        let orphan = TimerInfoDto {
            base: BaseTimerInfoDto {
                id: Some("orphan-timer".to_owned()),
                name: Some("Not in the guide".to_owned()),
                start_date: Utc::now() + chrono::Duration::minutes(600),
                end_date: Utc::now() + chrono::Duration::minutes(660),
                ..BaseTimerInfoDto::default()
            },
            status: RecordingStatus::New,
            series_timer_id: Some(st_id.clone()),
            ..TimerInfoDto::default()
        };
        mgr.persist_timer(&orphan).await.expect("plant");

        let mut edit = mgr
            .get_series_timer(&st_id)
            .await
            .expect("get st")
            .expect("row");
        edit.base.post_padding_seconds = 30;
        mgr.update_series_timer(&st_id, edit).await.expect("update");

        // It keeps its `SeriesTimerId`, so `CancelTimerInternal` updates rather
        // than deletes it — the row survives as `Cancelled`.
        let swept = mgr
            .get_timer("orphan-timer")
            .await
            .expect("get")
            .expect("still there");
        assert_eq!(
            swept.status,
            RecordingStatus::Cancelled,
            "the tidy-up pass cancels a pending timer the guide no longer justifies"
        );
        assert!(
            !crate::dvr_repository::timer_is_manual(&mgr.db, "orphan-timer")
                .await
                .expect("flag"),
            "…and does NOT flag it manual — only a person's own cancel does that"
        );
    }

    /// `CancelSeriesTimerAsync` walks `_timerManager.GetAll()` (v10.11.8
    /// DefaultLiveTvService.cs:149-152) — not the `Completed`-excluding
    /// `GetTimersAsync` — so a child that has ALREADY recorded is deleted with
    /// the rest. Skipping it left an orphan row pointing at a series timer that
    /// no longer exists, invisible to `GET /LiveTv/Timers` (which does filter
    /// `Completed`) and therefore invisible to the parity probe as well.
    #[tokio::test]
    async fn cancelling_a_series_timer_removes_its_completed_children_too() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create st");

        let mut timers = mgr.get_timers().await.expect("timers");
        timers.sort_by_key(|t| t.base.start_date);
        let recorded = timers.first().cloned().expect("a child");
        let recorded_id = recorded.base.id.clone().expect("id");
        let mut done = recorded;
        done.status = RecordingStatus::Completed;
        mgr.persist_timer(&done).await.expect("complete it");
        assert!(
            mgr.get_timers()
                .await
                .expect("filtered")
                .iter()
                .all(|t| t.base.id.as_deref() != Some(recorded_id.as_str())),
            "the filtered view already hides it — which is why this needed a test"
        );

        mgr.cancel_series_timer(&st_id).await.expect("cancel st");
        assert!(
            mgr.all_timers().await.expect("all").is_empty(),
            "no orphan child survives its series timer, Completed or not"
        );
    }

    /// The data-loss regression: `GET /LiveTv/Timers/Defaults` hands every
    /// programme the SAME `Id` (`internal_series_timer_id("")`), and clients post
    /// that body straight back. Honouring it made every "record series" overwrite
    /// the last one. The id is the server's to mint.
    #[tokio::test]
    async fn two_creates_from_the_same_defaults_body_make_two_series_timers() {
        let mgr = manager_with_series_guide().await;
        let recurring = airings_of(&mgr, "Recurring").await;
        let other = airings_of(&mgr, "Something Else").await;
        let first = recurring
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("future airing");
        let mut a = defaults_for(&mgr, first).await;
        a.base.priority = 42;
        let b = defaults_for(&mgr, other.first().expect("other")).await;
        let posted_id = a.base.id.clone();
        assert_eq!(posted_id, b.base.id, "the defaults id is the same constant");

        let id_a = mgr.create_series_timer(a).await.expect("a");
        let id_b = mgr.create_series_timer(b).await.expect("b");
        assert_ne!(id_a, id_b, "two creates, two rows");
        assert_ne!(Some(id_a.clone()), posted_id, "the posted id is discarded");
        assert_eq!(all_series_timers(&mgr).await.len(), 2);

        // …and the published id really is the MD5 of the minted external id.
        let stored = mgr
            .stored_series_timer(&id_a)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            id_a,
            ferrofin_traits::stubs::internal_series_timer_id(&stored.external_id)
        );
        assert_eq!(
            stored.dto.base.external_id.as_deref(),
            Some(stored.external_id.as_str())
        );
        assert!(
            stored.dto.base.external_channel_id.is_some(),
            "ExternalChannelId is the tuner-facing channel id, not null"
        );
        assert_eq!(
            stored.dto.base.priority, 0,
            "the posted Priority is discarded on create (LiveTvManager.cs:1145-1147)"
        );
        assert!(
            id_a.len() == 32
                && id_a
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
        );
    }

    /// A programme the guide does not have is a rejected create, not a phantom
    /// row (C# throws `InvalidOperationException("SeriesId for program not found")`).
    #[tokio::test]
    async fn create_series_timer_rejects_an_unknown_programme() {
        let mgr = manager_with_series_guide().await;
        let err = mgr
            .create_series_timer(SeriesTimerInfoDto::default())
            .await
            .expect_err("no programme");
        assert!(matches!(err, ServiceError::InvalidInput(_)));
        let found = all_series_timers(&mgr).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// `UpdateSeriesTimerAsync` copies a fixed whitelist and no-ops on an id
    /// nothing matches — it never mints a row, and it never renames one.
    #[tokio::test]
    async fn update_series_timer_copies_only_the_whitelist() {
        use ferrofin_model::live_tv::KeepUntil;
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("future airing");
        let id = mgr
            .create_series_timer(defaults_for(&mgr, future).await)
            .await
            .expect("create");
        let before = mgr.get_series_timer(&id).await.expect("get").expect("row");
        assert_eq!(
            before.base.priority, 0,
            "create takes Priority from the standing defaults, not the posted body"
        );

        let mut posted = before.clone();
        posted.base.pre_padding_seconds = 120;
        posted.base.is_pre_padding_required = true;
        posted.base.priority = 7;
        posted.keep_up_to = 3;
        posted.base.keep_until = KeepUntil::UntilSpaceNeeded;
        posted.days = vec![DayOfWeek::Saturday, DayOfWeek::Sunday];
        posted.base.name = Some("RENAMED".to_owned());
        posted.base.overview = Some("RENAMED".to_owned());
        posted.day_pattern = Some(ferrofin_model::live_tv::DayPattern::Daily);
        mgr.update_series_timer(&id, posted).await.expect("update");

        let after = mgr
            .get_series_timer(&id)
            .await
            .expect("get2")
            .expect("row2");
        assert_eq!(after.base.pre_padding_seconds, 120);
        assert!(after.base.is_pre_padding_required);
        assert_eq!(after.base.priority, 7);
        assert_eq!(after.keep_up_to, 3);
        assert_eq!(after.base.keep_until, KeepUntil::UntilSpaceNeeded);
        assert_eq!(after.base.name, before.base.name, "Name is not updatable");
        assert_eq!(after.base.overview, before.base.overview);
        assert_eq!(
            after.day_pattern,
            Some(ferrofin_model::live_tv::DayPattern::Weekends),
            "DayPattern is recomputed from Days, never the client's"
        );
        assert_eq!(after.base.id, before.base.id);
        assert_eq!(after.base.external_id, before.base.external_id);

        // An id nothing matches writes nothing at all.
        let ghost = "0000000000000000000000000000dead";
        mgr.update_series_timer(ghost, after)
            .await
            .expect("no-op update");
        assert!(mgr.get_series_timer(ghost).await.expect("g").is_none());
        assert_eq!(all_series_timers(&mgr).await.len(), 1);
    }

    /// `UpdateTimerAsync` takes the four padding fields and discards the rest of
    /// the posted DTO; an unknown id is a `404`, not a phantom timer.
    #[tokio::test]
    async fn update_timer_takes_only_the_padding_fields() {
        let mgr = manager_with_series_guide().await;
        let airings = airings_of(&mgr, "Recurring").await;
        let future = airings
            .iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("future airing");
        let defaults = defaults_for(&mgr, future).await;
        let id = mgr
            .create_timer(TimerInfoDto {
                base: defaults.base.clone(),
                ..TimerInfoDto::default()
            })
            .await
            .expect("create timer");
        let before = mgr.get_timer(&id).await.expect("get").expect("row");

        let mut posted = before.clone();
        posted.base.pre_padding_seconds = 300;
        posted.base.post_padding_seconds = 600;
        posted.base.is_pre_padding_required = true;
        posted.base.is_post_padding_required = true;
        posted.base.name = Some("MUTATED".to_owned());
        posted.base.priority = 42;
        posted.status = RecordingStatus::Cancelled;
        posted.base.start_date = before.base.start_date + chrono::Duration::days(365);
        mgr.update_timer(&id, posted).await.expect("update");

        let after = mgr.get_timer(&id).await.expect("get2").expect("row2");
        assert_eq!(after.base.pre_padding_seconds, 300);
        assert_eq!(after.base.post_padding_seconds, 600);
        assert!(after.base.is_pre_padding_required && after.base.is_post_padding_required);
        assert_eq!(after.base.name, before.base.name);
        assert_eq!(after.base.priority, before.base.priority);
        assert_eq!(after.status, before.status);
        assert_eq!(after.base.start_date, before.base.start_date);

        let ghost = "00000000000000000000000000009999";
        assert!(matches!(
            mgr.update_timer(ghost, after).await,
            Err(ServiceError::NotFound(_))
        ));
        assert!(mgr.get_timer(ghost).await.expect("g").is_none());
    }

    /// `SearchForDuplicateShowIds`' three skips and its earliest-wins rule.
    #[test]
    fn duplicate_showings_keep_the_earliest_and_honour_the_skips() {
        let showing = |show_id: &str, minutes: i64| {
            let start =
                parse_dt("2026-07-25T06:00:00Z").expect("dt") + chrono::Duration::minutes(minutes);
            (
                show_id.to_owned(),
                start,
                TimerInfoDto {
                    base: ferrofin_model::live_tv::BaseTimerInfoDto {
                        id: Some(format!("{show_id}-{minutes}")),
                        start_date: start,
                        ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
                    },
                    ..TimerInfoDto::default()
                },
            )
        };
        let ids = |v: Vec<TimerInfoDto>| {
            let mut out: Vec<String> = v
                .into_iter()
                .map(|t| t.base.id.unwrap_or_default())
                .collect();
            out.sort();
            out
        };

        // Three showings of one programme, posted out of order: the earliest
        // records, the two later ones are cancelled.
        let group = [showing("aa", 120), showing("aa", 0), showing("aa", 60)];
        assert_eq!(
            ids(duplicate_showings_to_cancel(&group)),
            ["aa-120", "aa-60"]
        );
        // A lone showing is not a duplicate…
        let found = duplicate_showings_to_cancel(&[showing("aa", 0)]);
        assert!(found.is_empty(), "{found:?}");
        // …a blank ShowId groups nothing (upstream skips the empty key)…
        let found = duplicate_showings_to_cancel(&[showing("", 0), showing("", 60)]);
        assert!(found.is_empty(), "{found:?}");
        // …and neither does one ending "0000" (jellyfin/jellyfin#5856).
        let found = duplicate_showings_to_cancel(&[showing("ab0000", 0), showing("ab0000", 60)]);
        assert!(found.is_empty(), "{found:?}");
        // Different programmes never suppress each other.
        let found = duplicate_showings_to_cancel(&[showing("aa", 0), showing("bb", 60)]);
        assert!(found.is_empty(), "{found:?}");
    }

    /// `GetDayPattern` and `GetSeriesTimers`' ordering, against the C# as the
    /// oracle — including upstream's inverted priority arm.
    #[test]
    fn day_pattern_and_series_timer_ordering_match_upstream() {
        use ferrofin_model::live_tv::{DayPattern, SeriesTimerQuery};
        assert_eq!(day_pattern(&[]), None);
        assert_eq!(
            day_pattern(&[DayOfWeek::Saturday, DayOfWeek::Sunday]),
            Some(DayPattern::Weekends)
        );
        assert_eq!(
            day_pattern(&[DayOfWeek::Monday, DayOfWeek::Wednesday]),
            None
        );
        assert_eq!(
            day_pattern(&[
                DayOfWeek::Monday,
                DayOfWeek::Tuesday,
                DayOfWeek::Wednesday,
                DayOfWeek::Thursday,
                DayOfWeek::Friday
            ]),
            Some(DayPattern::Weekdays)
        );
        assert_eq!(
            day_pattern(&[
                DayOfWeek::Sunday,
                DayOfWeek::Monday,
                DayOfWeek::Tuesday,
                DayOfWeek::Wednesday,
                DayOfWeek::Thursday,
                DayOfWeek::Friday,
                DayOfWeek::Saturday
            ]),
            Some(DayPattern::Daily)
        );
        // A 5-day list that is not Mon–Fri spells no pattern.
        assert_eq!(
            day_pattern(&[
                DayOfWeek::Sunday,
                DayOfWeek::Monday,
                DayOfWeek::Tuesday,
                DayOfWeek::Wednesday,
                DayOfWeek::Thursday
            ]),
            None
        );

        let timer = |name: &str, priority: i32| SeriesTimerInfoDto {
            base: ferrofin_model::live_tv::BaseTimerInfoDto {
                name: Some(name.to_owned()),
                priority,
                ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
            },
            ..SeriesTimerInfoDto::default()
        };
        let names = |v: &[SeriesTimerInfoDto]| {
            v.iter()
                .map(|t| t.base.name.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let mut v = vec![timer("B", 0), timer("A", 9), timer("C", 9)];
        sort_series_timers(&mut v, &SeriesTimerQuery::default());
        assert_eq!(names(&v), ["A", "B", "C"], "no sortBy: by name ascending");

        sort_series_timers(
            &mut v,
            &SeriesTimerQuery {
                sort_by: Some("priority".to_owned()),
                sort_order: SortOrder::Ascending,
            },
        );
        assert_eq!(
            names(&v),
            ["A", "C", "B"],
            "upstream's ascending arm is OrderByDescending(Priority).ThenByString(Name)"
        );
        sort_series_timers(
            &mut v,
            &SeriesTimerQuery {
                sort_by: Some("Priority".to_owned()),
                sort_order: SortOrder::Descending,
            },
        );
        assert_eq!(
            names(&v),
            ["B", "C", "A"],
            "…and its descending arm is OrderBy(Priority).ThenByStringDescending(Name)"
        );
    }

    /// v12.4's `SortExtensions` compares whole names under invariant-culture
    /// numeric ordering (gl-510): leading zeros tie, so the stable sort keeps
    /// their order either way, a later number outranks an earlier difference
    /// of case, and a null name comes first.
    #[test]
    fn series_timer_names_sort_by_invariant_numeric_ordering() {
        use ferrofin_model::live_tv::SeriesTimerQuery;
        let timer = |name: &str| SeriesTimerInfoDto {
            base: ferrofin_model::live_tv::BaseTimerInfoDto {
                name: Some(name.to_owned()),
                ..ferrofin_model::live_tv::BaseTimerInfoDto::default()
            },
            ..SeriesTimerInfoDto::default()
        };
        let names = |v: &[SeriesTimerInfoDto]| {
            v.iter()
                .map(|t| t.base.name.clone().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let mut v = vec![
            timer("Show 007"),
            timer("the Show 2"),
            timer("Show 7"),
            timer("The Show 1"),
        ];
        sort_series_timers(&mut v, &SeriesTimerQuery::default());
        assert_eq!(
            names(&v),
            ["Show 007", "Show 7", "The Show 1", "the Show 2"]
        );
        sort_series_timers(
            &mut v,
            &SeriesTimerQuery {
                sort_by: None,
                sort_order: SortOrder::Descending,
            },
        );
        assert_eq!(
            names(&v),
            ["the Show 2", "The Show 1", "Show 007", "Show 7"]
        );
        let mut v = vec![timer(""), SeriesTimerInfoDto::default()];
        sort_series_timers(&mut v, &SeriesTimerQuery::default());
        assert_eq!(
            v[0].base.name, None,
            "a null name sorts before an empty one"
        );
    }

    // ---- Channel query/projection (plan A) --------------------------------

    /// `get_channels` plus the `AddChannelInfo` pass the DTO service runs for
    /// it.
    ///
    /// In production this is one call: upstream's `DtoService.GetBaseItemDtos`
    /// buckets `item is LiveTvChannel` and finishes the DTOs through
    /// `LivetvManager.AddChannelInfo` (v10.11.8 DtoService.cs:168-192), and
    /// `FerrofinDtoService` does the same. These tests project through
    /// `FakeDto`, which has no Live TV seam, so the second half is applied here
    /// — the same two steps in the same order, over the same options the list
    /// path strips.
    async fn channels_with_info(
        mgr: &FerrofinLiveTvManager,
        query: &LiveTvChannelQuery,
        options: &DtoOptions,
    ) -> ferrofin_model::querying::QueryResult<BaseItemDto> {
        let mut page = mgr.get_channels(query, options).await.expect("channels");
        let mut list_options = options.clone();
        crate::projection::remove_fields(&mut list_options);
        mgr.add_channel_info(&mut page.items, &list_options, None)
            .await
            .expect("channel info");
        page
    }

    /// [`channels_with_info`]'s single-channel twin (the detail path strips
    /// nothing).
    async fn channel_with_info(
        mgr: &FerrofinLiveTvManager,
        id: Uuid,
        options: &DtoOptions,
    ) -> Option<BaseItemDto> {
        let mut dto = vec![mgr.get_channel(id, None, options).await.expect("get")?];
        mgr.add_channel_info(&mut dto, options, None)
            .await
            .expect("channel info");
        dto.pop()
    }

    /// The list path: `AddChannelInfo` fields land, the four detail fields are
    /// stripped (`RemoveFields`), and each channel carries its currently-airing
    /// programme from the one page-wide airing query.
    #[tokio::test]
    async fn channel_list_attaches_channel_info_and_current_program() {
        let mgr = manager_with_relative_guide().await;
        let channels =
            channels_with_info(&mgr, &LiveTvChannelQuery::default(), &DtoOptions::default()).await;
        assert_eq!(channels.total_record_count, 2);
        assert_eq!(channels.start_index, 0);

        let one = &channels.items[0];
        assert_eq!(one.name.as_deref(), Some("Channel One"));
        assert_eq!(one.number.as_deref(), Some("1"));
        assert_eq!(one.channel_number.as_deref(), Some("1"));
        assert_eq!(
            one.channel_type,
            Some(ferrofin_model::live_tv::ChannelType::Tv)
        );
        // RemoveFields ran on the list even though all fields were requested.
        assert_eq!(one.etag, None, "Etag is stripped on the list path");

        let program = one.current_program.as_deref().expect("current program");
        assert_eq!(program.name.as_deref(), Some("Now Playing"));
        assert_eq!(program.channel_id, Some(one.id));
        assert_eq!(program.etag, None, "programme DTOs are stripped too");
        assert!(program.run_time_ticks.is_some());

        // Channel Two's airing is News-classified; only true flags appear.
        let two = &channels.items[1];
        let two_program = two.current_program.as_deref().expect("two's program");
        assert_eq!(two_program.name.as_deref(), Some("Two Now"));
        assert_eq!(two_program.is_news, Some(true));
        assert_eq!(two_program.is_movie, None);
    }

    /// `addCurrentProgram=false` suppresses the airing query entirely.
    #[tokio::test]
    async fn channel_list_can_skip_the_current_program() {
        let mgr = manager_with_relative_guide().await;
        let options = DtoOptions {
            add_current_program: false,
            ..DtoOptions::default()
        };
        let channels = mgr
            .get_channels(&LiveTvChannelQuery::default(), &options)
            .await
            .expect("channels");
        assert!(
            channels.items.iter().all(|c| c.current_program.is_none()),
            "no current program when the option is off"
        );
    }

    /// Type filter, the flag filters (channels carry no movie/news flags, so a
    /// `true` filter matches nothing) and paging with the true total.
    #[tokio::test]
    async fn channel_list_filters_and_pages() {
        let mgr = manager_with_relative_guide().await;

        let radio = mgr
            .get_channels(
                &LiveTvChannelQuery {
                    channel_type: Some(ferrofin_model::live_tv::ChannelType::Radio),
                    ..LiveTvChannelQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("radio");
        assert_eq!(radio.total_record_count, 0);

        let movies = mgr
            .get_channels(
                &LiveTvChannelQuery {
                    is_movie: Some(true),
                    ..LiveTvChannelQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("movies");
        assert_eq!(
            movies.total_record_count, 0,
            "no guide programme classifies as a movie, so no channel aggregates the flag"
        );

        let page = mgr
            .get_channels(
                &LiveTvChannelQuery {
                    start_index: Some(1),
                    limit: Some(5),
                    ..LiveTvChannelQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("page");
        assert_eq!(page.total_record_count, 2, "total is pre-paging");
        assert_eq!(page.start_index, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].name.as_deref(), Some("Channel Two"));
    }

    /// Favourite filter + favourite-first sorting over a real `UserData` row.
    #[tokio::test]
    async fn channel_favorites_filter_and_sort_first() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        let db = ferrofin_db::test_support::test_db().await;
        let users: Arc<dyn ferrofin_traits::library::UserManager> = Arc::new(
            ferrofin_core::user_manager::FerrofinUserManager::new(db.clone()),
        );
        let user = users.create_user("couch").await.expect("user");
        let mgr = FerrofinLiveTvManager::new(
            db.clone(),
            Arc::new(FakeFetcher(sources)),
            "srv".to_owned(),
            std::env::temp_dir().join("ferrofin-livetv-manager-tests"),
        )
        .with_dto(Arc::new(FakeDto));
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.refresh_guide().await.expect("refresh");

        // Favourite Channel Two the way the playstate endpoint stores it.
        let two = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("channels")
            .items
            .into_iter()
            .find(|c| c.name.as_deref() == Some("Channel Two"))
            .expect("two");
        let two_db = ferrofin_db::store::guid_to_db(two.id);
        // `UserData.ItemId` is FK-bound to `BaseItems`; satisfy it with a
        // minimal row so the favourite write lands (a real favourite on a
        // channel needs the same backing row — see the ChannelUserData note).
        crate::guide_repository::test_support::seed_base_item_stub(&db, &two_db)
            .await
            .expect("base item row");
        crate::guide_repository::test_support::seed_favorite(&db, &two_db, &user.id)
            .await
            .expect("user data");

        let favorites = mgr
            .get_channels(
                &LiveTvChannelQuery {
                    user: Some(Arc::new(user.clone())),
                    is_favorite: Some(true),
                    ..LiveTvChannelQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("favorites");
        assert_eq!(favorites.total_record_count, 1);
        assert_eq!(favorites.items[0].name.as_deref(), Some("Channel Two"));

        let sorted = mgr
            .get_channels(
                &LiveTvChannelQuery {
                    user: Some(Arc::new(user.clone())),
                    enable_favorite_sorting: true,
                    ..LiveTvChannelQuery::default()
                },
                &DtoOptions::default(),
            )
            .await
            .expect("sorted");
        assert_eq!(
            sorted.items[0].name.as_deref(),
            Some("Channel Two"),
            "favourites sort first, then SortName"
        );
    }

    /// The default channel order follows Jellyfin 12's `CreateSortName`
    /// (`{0:0000000000.00000}`): six-digit numbers sort numerically, and
    /// subchannels that agree to one decimal still sort by number.
    #[tokio::test]
    async fn channels_sort_by_number_like_jellyfin_12() {
        let m3u = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"a\" tvg-chno=\"100010\",Hundred Ten\nhttp://tuner/a\n\
            #EXTINF:-1 tvg-id=\"b\" tvg-chno=\"10002\",Ten Two\nhttp://tuner/b\n\
            #EXTINF:-1 tvg-id=\"c\" tvg-chno=\"10001\",Ten One\nhttp://tuner/c\n\
            #EXTINF:-1 tvg-id=\"d\" tvg-chno=\"4.12\",Alpha\nhttp://tuner/d\n\
            #EXTINF:-1 tvg-id=\"e\" tvg-chno=\"4.11\",Zulu\nhttp://tuner/e\n";
        // The order is the stored channel items' `SortName` (gl-1681).
        let lab = item_lab(m3u, None).await;
        lab.mgr.refresh_guide().await.expect("refresh");

        let names: Vec<String> = lab
            .mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("channels")
            .items
            .into_iter()
            .filter_map(|c| c.name)
            .collect();
        assert_eq!(
            names,
            ["Zulu", "Alpha", "Ten One", "Ten Two", "Hundred Ten"],
            "4.11 < 4.12 < 10001 < 10002 < 100010"
        );
    }

    /// The single-channel path keeps every requested field (no `RemoveFields`)
    /// and carries the `ExternalServiceId` provider id.
    #[tokio::test]
    async fn single_channel_keeps_detail_fields() {
        let mgr = manager_with_relative_guide().await;
        let id = mgr
            .get_channels(&LiveTvChannelQuery::default(), &DtoOptions::default())
            .await
            .expect("channels")
            .items[0]
            .id;

        let channel = channel_with_info(&mgr, id, &DtoOptions::default())
            .await
            .expect("some");
        assert_eq!(channel.etag.as_deref(), Some("fake-etag"));
        assert_eq!(
            channel
                .provider_ids
                .as_ref()
                .and_then(|p| p.get("ExternalServiceId"))
                .map(String::as_str),
            Some("Emby")
        );
        // The current programme still attaches — with the four fields stripped.
        let program = channel.current_program.as_deref().expect("program");
        assert_eq!(program.name.as_deref(), Some("Now Playing"));
        assert_eq!(program.etag, None);

        assert!(
            mgr.get_channel(Uuid::new_v4(), None, &DtoOptions::default())
                .await
                .expect("get")
                .is_none(),
            "unknown channel is None"
        );
    }

    /// A channel keeps its first-seen `DateCreated` across guide refreshes
    /// (upstream stamps it only on a NEW item).
    #[tokio::test]
    async fn channel_date_created_survives_refresh() {
        let mgr = manager_with_relative_guide().await;
        // Pin a sentinel first-seen instant, then refresh again.
        crate::guide_repository::test_support::pin_channel_dates(
            &mgr.db,
            "2000-01-01 00:00:00.0000000",
        )
        .await
        .expect("pin");
        mgr.refresh_guide().await.expect("refresh again");
        let kept = crate::guide_repository::test_support::channel_dates(&mgr.db)
            .await
            .expect("read");
        assert!(!kept.is_empty(), "{kept:?}");
        assert!(
            kept.iter().all(|d| d == "2000-01-01 00:00:00.0000000"),
            "refresh must not restamp DateCreated: {kept:?}"
        );
    }

    /// A guide of `channel`'s `(from, to, title)` airings, offsets in minutes
    /// from `now`. Pass the same `now` to guides one test compares: an
    /// airing's id is built from its start.
    fn channel_guide(
        now: chrono::DateTime<Utc>,
        channel: &str,
        airings: &[(i64, i64, &str)],
    ) -> String {
        use std::fmt::Write as _;
        let mut xml = format!(
            "<tv><channel id=\"{channel}\"><display-name>{channel}</display-name></channel>"
        );
        for &(from, to, title) in airings {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title></programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// Each listings provider is authoritative for the channels it binds and
    /// for nothing else (`GuideManager.CleanDatabase`, scoped to the
    /// provider): its write removes the airings of its own channels that it no
    /// longer lists, even when another provider could not be read and the
    /// refresh's own clean-up is skipped, and leaves that provider's channel
    /// alone. An airing listed again keeps its first-seen `DateCreated`; one
    /// listed for the first time is stamped by the refresh.
    #[tokio::test]
    async fn a_provider_replaces_only_its_own_channels_airings() {
        let first = "2000-01-01 00:00:00.0000000";
        let now = Utc::now();
        let one = |airings: &[(i64, i64, &str)]| channel_guide(now, "one.tv", airings);
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert(
            "http://guide/one.xml".to_owned(),
            one(&[(60, 120, "Dropped"), (120, 180, "Kept")]),
        );
        sources.insert(
            "http://guide/two.xml".to_owned(),
            channel_guide(now, "two.tv", &[(60, 120, "Other Provider")]),
        );
        let fetcher = Arc::new(SwappableFetcher(std::sync::Mutex::new(sources)));
        let mgr = manager_with_fetcher(Arc::clone(&fetcher) as Arc<dyn SourceFetcher>).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        let mut providers = Vec::new();
        for path in ["http://guide/one.xml", "http://guide/two.xml"] {
            providers.push(
                mgr.save_listing_provider(
                    as_xmltv(ListingsProviderInfo {
                        path: Some(path.to_owned()),
                        ..ListingsProviderInfo::default()
                    }),
                    false,
                    false,
                )
                .await
                .expect("provider")
                .id
                .expect("provider id"),
            );
        }
        mgr.refresh_guide().await.expect("refresh");
        crate::guide_repository::test_support::pin_program_dates(&mgr.db, Some(first))
            .await
            .expect("pin");

        // The first provider's guide drops an airing and adds one; the second's
        // becomes unreadable, so the refresh skips its own clean-up.
        {
            let mut sources = fetcher.0.lock().unwrap();
            sources.insert(
                "http://guide/one.xml".to_owned(),
                one(&[(120, 180, "Kept"), (180, 240, "Added")]),
            );
            sources.insert(
                "http://guide/two.xml".to_owned(),
                "<tv><programme".to_owned(),
            );
        }
        for provider in &providers {
            mgr.xmltv.invalidate(provider).await;
        }
        mgr.refresh_guide().await.expect("refresh again");

        let stored = crate::guide_repository::test_support::program_dates(&mgr.db)
            .await
            .expect("airings");
        let listed: Vec<(&str, &str)> = stored
            .iter()
            .map(|(title, channel, _)| (title.as_str(), channel.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("Added", "one.tv"),
                ("Kept", "one.tv"),
                ("Other Provider", "two.tv")
            ]
        );
        let date = |title: &str| {
            stored
                .iter()
                .find(|(t, _, _)| t == title)
                .and_then(|(_, _, date)| date.clone())
        };
        assert_eq!(date("Kept").as_deref(), Some(first));
        assert_eq!(date("Other Provider").as_deref(), Some(first));
        assert!(
            date("Added").is_some_and(|added| added != first),
            "a new airing is stamped by the refresh that first lists it: {stored:?}"
        );
    }

    /// A guide write dropped before it finishes leaves the stored guide as it
    /// was, so a provider whose airings cannot all be read back writes nothing.
    #[tokio::test]
    async fn an_unfinished_guide_write_leaves_the_stored_guide() {
        use super::{CategoryClasses, GuideWrite, ProgramRow, XmltvProgramme, xmltv_program_rows};

        let mgr = manager_with_relative_guide().await;
        let before = crate::guide_repository::test_support::program_dates(&mgr.db)
            .await
            .expect("airings");
        let channel = crate::guide_repository::test_support::channel_ids(&mgr.db)
            .await
            .expect("channels")
            .remove(0);
        let by_epg_channel =
            HashMap::from([("one.tv".to_owned(), vec![(channel, "external".to_owned())])]);
        let classes = CategoryClasses::from_provider(&ListingsProviderInfo::default());
        let intruder = XmltvProgramme {
            channel_id: "one.tv".to_owned(),
            start: chrono::DateTime::parse_from_rfc3339("2030-01-01T06:00:00+00:00").ok(),
            title: "Intruder".to_owned(),
            ..XmltvProgramme::default()
        };

        let mut write = GuideWrite::begin(&mgr.db).await.expect("begin");
        let mut rows: Vec<ProgramRow<'_>> =
            xmltv_program_rows(&intruder, &by_epg_channel, &classes).collect();
        write.upsert(&mut rows).await.expect("upsert");
        assert_eq!(
            write.written.len(),
            1,
            "the airing was written inside the transaction"
        );
        drop(write);

        assert_eq!(
            crate::guide_repository::test_support::program_dates(&mgr.db)
                .await
                .expect("airings"),
            before
        );
    }

    /// An airing a refresh lists again unchanged keeps its row untouched, so
    /// re-reading a guide that barely moved does not rewrite every airing on
    /// the database's one writer. A changed listing is still written, and an
    /// airing stored before `DateCreated` existed still takes the write's
    /// instant.
    #[tokio::test]
    async fn a_guide_write_rewrites_only_the_airings_that_changed() {
        use super::{CategoryClasses, GuideWrite, XmltvProgramme, xmltv_program_rows};
        use crate::guide_repository::test_support::{
            channel_ids, pin_program_dates, program_dates, program_rows,
        };
        use ferrofin_db::test_support::writes::{record_writes, take_writes};

        /// Writes `airings` in a guide write of their own, answering how many
        /// rows that write inserted or updated.
        async fn write(
            mgr: &FerrofinLiveTvManager,
            airings: &[&XmltvProgramme],
            by_epg_channel: &HashMap<String, Vec<(String, String)>>,
        ) -> usize {
            let classes = CategoryClasses::from_provider(&ListingsProviderInfo::default());
            // Forget what `pin_program_dates` wrote.
            take_writes(&mgr.db).await;
            let mut write = GuideWrite::begin(&mgr.db).await.expect("begin");
            let mut rows: Vec<_> = airings
                .iter()
                .flat_map(|airing| xmltv_program_rows(airing, by_epg_channel, &classes))
                .collect();
            write.upsert(&mut rows).await.expect("upsert");
            write
                .finish(&[], &mut std::collections::HashSet::new())
                .await
                .expect("finish");
            take_writes(&mgr.db).await.len()
        }

        let mgr = manager_with_relative_guide().await;
        for event in ["INSERT", "UPDATE"] {
            let event = format!(r#"{event} ON "FerrofinLiveTvPrograms""#);
            record_writes(&mgr.db, &event, "TRUE", "NULL").await;
        }
        let channel = channel_ids(&mgr.db).await.expect("channels").remove(0);
        let by_epg_channel =
            HashMap::from([("one.tv".to_owned(), vec![(channel, "external".to_owned())])]);
        let mut airing = XmltvProgramme {
            channel_id: "one.tv".to_owned(),
            start: chrono::DateTime::parse_from_rfc3339("2030-01-01T06:00:00+00:00").ok(),
            title: "Rerun".to_owned(),
            ..XmltvProgramme::default()
        };

        let earlier = XmltvProgramme {
            title: "Earlier listing".to_owned(),
            ..airing.clone()
        };
        assert_eq!(
            write(&mgr, &[&earlier, &airing], &by_epg_channel).await,
            1,
            "a new airing, listed twice, is one row written once"
        );
        assert_eq!(
            write(&mgr, &[&airing], &by_epg_channel).await,
            0,
            "an airing listed again unchanged is not rewritten"
        );

        airing.desc = Some("Now with a description".to_owned());
        assert_eq!(
            write(&mgr, &[&airing], &by_epg_channel).await,
            1,
            "a changed airing"
        );
        let overview = |rows: Vec<crate::projection::ProgramRow>| {
            rows.into_iter()
                .find(|row| row.title == "Rerun")
                .and_then(|row| row.overview)
        };
        assert_eq!(
            overview(program_rows(&mgr.db).await.expect("airings")).as_deref(),
            Some("Now with a description")
        );

        pin_program_dates(&mgr.db, None).await.expect("unpin");
        assert_eq!(
            write(&mgr, &[&airing], &by_epg_channel).await,
            1,
            "an airing without a DateCreated takes the write's instant"
        );
        let date = program_dates(&mgr.db)
            .await
            .expect("airings")
            .into_iter()
            .find(|(title, _, _)| title == "Rerun")
            .and_then(|(_, _, date)| date);
        assert!(date.is_some(), "the NULL DateCreated healed");
    }

    #[test]
    fn each_repeated_id_is_kept_once_where_it_is_last() {
        let [a, b, c] = [1, 2, 3].map(Uuid::from_u128);
        assert_eq!(
            super::last_of_each([a, b, a, c, a, b].into_iter()),
            [(4, a), (5, b), (3, c)]
        );
    }

    /// One statement that lists an airing twice (one channel, one start) stores
    /// what writing the listings one after the other does, in every column: the
    /// later listing, also where it lacks what the earlier one had.
    #[tokio::test]
    async fn an_airing_listed_twice_keeps_its_later_listing_whole() {
        use super::{CategoryClasses, GuideWrite, XmltvProgramme, xmltv_program_rows};
        use ferrofin_db::test_support::rows::sorted_rows;

        let start = |hour: u32| {
            chrono::DateTime::parse_from_rfc3339(&format!("2030-01-01T{hour:02}:00:00Z")).ok()
        };
        let listings = [
            XmltvProgramme {
                channel_id: "one.tv".to_owned(),
                start: start(6),
                stop: start(7),
                title: "First listing".to_owned(),
                sub_title: Some("An episode".to_owned()),
                desc: Some("Described".to_owned()),
                categories: vec!["Series".to_owned(), "News".to_owned()],
                icon: Some("http://icon".to_owned()),
                year: Some(1999),
                episode_num: Some("1.2.".to_owned()),
                program_id: Some("EP01".to_owned()),
                season_number: Some(2),
                episode_number: Some(3),
                is_new: true,
                is_premiere: true,
                is_live: true,
                rating: Some("TV-PG".to_owned()),
                ..XmltvProgramme::default()
            },
            XmltvProgramme {
                channel_id: "one.tv".to_owned(),
                start: start(7),
                title: "Another airing".to_owned(),
                ..XmltvProgramme::default()
            },
            XmltvProgramme {
                channel_id: "one.tv".to_owned(),
                start: start(6),
                title: "Later listing".to_owned(),
                ..XmltvProgramme::default()
            },
        ];

        let mut stored = Vec::new();
        for in_one_statement in [false, true] {
            let mgr = manager_with_relative_guide().await;
            let channels = crate::guide_repository::test_support::channel_ids(&mgr.db)
                .await
                .expect("channels");
            let by_epg_channel = HashMap::from([(
                "one.tv".to_owned(),
                vec![(channels[0].clone(), "external".to_owned())],
            )]);
            let classes = CategoryClasses::from_provider(&ListingsProviderInfo::default());
            let mut write = GuideWrite::begin(&mgr.db).await.expect("begin");
            "2030-01-01 00:00:00.0000000".clone_into(&mut write.now);
            let mut rows: Vec<_> = listings
                .iter()
                .flat_map(|airing| xmltv_program_rows(airing, &by_epg_channel, &classes))
                .collect();
            assert_eq!(rows[0].id, rows[2].id, "one airing");
            // What only Schedules Direct fills.
            let first = &mut rows[0].listing;
            first.audio = Some(1);
            first.is_hd = Some(true);
            first.original_air_date = Some("1999-01-01 00:00:00".to_owned());
            first.series_zap2it = Some("EP01".to_owned());
            if in_one_statement {
                write.upsert(&mut rows).await.expect("upsert");
            } else {
                for row in rows {
                    write.upsert(&mut vec![row]).await.expect("upsert");
                }
            }
            // The refresh's own airings go, so only these are left.
            write
                .finish(&channels, &mut std::collections::HashSet::new())
                .await
                .expect("finish");
            stored.push(sorted_rows(&mgr.db, r#"SELECT * FROM "FerrofinLiveTvPrograms""#).await);
        }
        let later = stored[0]
            .iter()
            .find(|row| row["Title"] == "\"Later listing\"")
            .expect("the later listing");
        for column in ["EndDate", "Overview", "Genres", "Audio", "SeriesZap2It"] {
            assert_eq!(later[column], "NULL", "{column}");
        }
        assert_eq!(stored[0], stored[1]);
    }

    /// A lineup that lists one channel twice in a statement stores its later
    /// entry whole, at that entry's place, as if the earlier one were not there.
    #[tokio::test]
    async fn a_channel_listed_twice_keeps_its_later_entry_whole() {
        use crate::tuner_host::TunerChannel;
        use ferrofin_db::test_support::rows::sorted_rows;

        let channel = |id: &str, name: &str| TunerChannel {
            external_id: id.to_owned(),
            name: name.to_owned(),
            url: format!("http://{name}"),
            ..TunerChannel::default()
        };
        let first = TunerChannel {
            guide_key: "first.tv".to_owned(),
            number: Some("7".to_owned()),
            image_url: Some("http://logo".to_owned()),
            is_radio: true,
            is_hd: Some(true),
            video_codec: Some("h264".to_owned()),
            audio_codec: Some("aac".to_owned()),
            // An id is folded before it is hashed, so this is the later one's.
            ..channel("M3U_ONE", "first")
        };
        let (another, later) = (channel("m3u_two", "another"), channel("m3u_one", "later"));

        let mut stored = Vec::new();
        for earlier in [channel("m3u_three", "unrelated"), first] {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let lineup = [earlier, another.clone(), later.clone()];
            let written = mgr
                .replace_channels("tuner", &lineup, &mut super::LeftOut::default())
                .await
                .expect("save");
            let mut rows = sorted_rows(&mgr.db, r#"SELECT * FROM "FerrofinLiveTvChannels""#).await;
            assert_eq!(
                rows.len(),
                written.len(),
                "each stored channel is named once"
            );
            rows.retain(|row| row["Name"] != "\"unrelated\"");
            let created: std::collections::HashSet<_> = rows
                .iter_mut()
                .map(|row| row.remove("DateCreated").expect("a column"))
                .collect();
            assert_eq!(created.len(), 1, "one time for the statement");
            assert!(!created.contains("NULL"));
            stored.push(rows);
        }
        let entry = stored[1]
            .iter()
            .find(|row| row["Name"] == "\"later\"")
            .expect("the later entry");
        for column in ["Number", "ImageUrl", "IsHd", "VideoCodec", "AudioCodec"] {
            assert_eq!(entry[column], "NULL", "{column}");
        }
        assert_eq!(entry["SortIndex"], "2");
        assert_eq!(stored[0], stored[1]);
    }

    /// The upsert's unchanged-row guard compares, pairwise, exactly the
    /// columns its `SET` takes from the listing, so a column added to one
    /// cannot be missed by the other.
    #[test]
    fn the_programme_upsert_guard_compares_every_column_it_sets() {
        let (set, guard) = (super::PROGRAM_UPSERT_SET, super::PROGRAM_UPSERT_GUARD);
        let assigned: Vec<&str> = set
            .split("=excluded.")
            .skip(1)
            .filter_map(|rest| rest.split('"').nth(1))
            .collect();
        let (stored, listed) = guard
            .split_once(" IS NOT ")
            .expect("a row-value comparison");
        let names = |tuple: &str, prefix: &str| -> Vec<String> {
            let inner = tuple.rsplit('(').next().unwrap_or_default();
            inner
                .split(')')
                .next()
                .unwrap_or_default()
                .split(',')
                .map(|name| {
                    let name = name.trim();
                    name.trim_prefix(prefix).trim_matches('"').to_owned()
                })
                .collect()
        };
        assert_eq!(assigned.len(), 30, "{assigned:?}");
        // Every other assignment copies its own column from the listing; the
        // one left over is `DateCreated`'s COALESCE.
        for name in &assigned {
            assert!(
                set.contains(&format!("\"{name}\"=excluded.\"{name}\"")),
                "{name}"
            );
        }
        assert_eq!(set.matches("\"=").count(), assigned.len() + 1, "{set}");
        assert_eq!(names(stored, ""), assigned);
        assert_eq!(names(listed, "excluded."), assigned);
    }

    /// The spool is read back a batch at a time, and a line that is not an
    /// airing fails the read rather than being skipped: the write it feeds
    /// is then dropped and rolls back.
    #[tokio::test]
    async fn the_spool_reads_back_in_batches_and_refuses_a_damaged_line() {
        use super::{XmltvProgramme, read_spooled};
        use std::io::{Seek as _, Write as _};

        let airing = |title: &str| XmltvProgramme {
            channel_id: "one.tv".to_owned(),
            title: title.to_owned(),
            ..XmltvProgramme::default()
        };
        let spool_of = |lines: &[String]| {
            let mut file = tempfile::tempfile().expect("spool");
            for line in lines {
                writeln!(file, "{line}").expect("write");
            }
            file.rewind().expect("rewind");
            std::io::BufReader::new(file)
        };
        let json = |title: &str| serde_json::to_string(&airing(title)).expect("json");

        let spool = spool_of(&[json("A"), json("B"), json("C")]);
        let (spool, first) = read_spooled(spool, 2).await.expect("first batch");
        let (spool, second) = read_spooled(spool, 2).await.expect("second batch");
        let (_, third) = read_spooled(spool, 2).await.expect("past the end");
        assert_eq!(first, [airing("A"), airing("B")]);
        assert_eq!(second, [airing("C")]);
        assert_eq!(third, Vec::<XmltvProgramme>::new());

        let damaged = spool_of(&[json("A"), "{\"channel_id\":".to_owned()]);
        assert!(read_spooled(damaged, 2).await.is_err());
    }

    /// The channel kind filters match upstream's split: `isMovie`/`isSeries`
    /// read the channel item's aggregated columns, `isKids` its aggregated
    /// "Kids" tag, and `isNews`/`isSports` its "News"/"Sports" tags, which
    /// the guide never writes: without an editor's tag, `true` matches nothing.
    #[tokio::test]
    async fn channel_kind_filters_follow_the_guide_aggregation() {
        let lab = item_lab(M3U, Some(dated(CLASSIFIED_XMLTV))).await;
        lab.mgr.refresh_guide().await.expect("refresh");
        let mgr = lab.mgr.clone();

        // Every classified programme airs on Channel One; Channel Two is bare.
        let names = |result: ferrofin_model::querying::QueryResult<BaseItemDto>| {
            result
                .items
                .into_iter()
                .filter_map(|c| c.name)
                .collect::<Vec<_>>()
        };
        let with = |query: LiveTvChannelQuery| {
            let mgr = mgr.clone();
            async move {
                mgr.get_channels(&query, &DtoOptions::default())
                    .await
                    .expect("channels")
            }
        };
        assert_eq!(
            names(
                with(LiveTvChannelQuery {
                    is_movie: Some(true),
                    ..LiveTvChannelQuery::default()
                })
                .await
            ),
            ["Channel One"]
        );
        assert_eq!(
            names(
                with(LiveTvChannelQuery {
                    is_movie: Some(false),
                    ..LiveTvChannelQuery::default()
                })
                .await
            ),
            ["Channel Two"]
        );
        assert_eq!(
            names(
                with(LiveTvChannelQuery {
                    is_series: Some(true),
                    ..LiveTvChannelQuery::default()
                })
                .await
            ),
            ["Channel One"]
        );
        assert_eq!(
            names(
                with(LiveTvChannelQuery {
                    is_kids: Some(true),
                    ..LiveTvChannelQuery::default()
                })
                .await
            ),
            ["Channel One"]
        );
        // News/Sports are channel tags the guide never writes: true matches
        // nothing, false everything, even though Channel One airs news.
        let found = names(
            with(LiveTvChannelQuery {
                is_news: Some(true),
                ..LiveTvChannelQuery::default()
            })
            .await,
        );
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            with(LiveTvChannelQuery {
                is_news: Some(false),
                ..LiveTvChannelQuery::default()
            })
            .await
            .total_record_count,
            2
        );
    }

    // ---- Programme projection (plan B) ------------------------------------

    /// The list path strips the four detail fields and only sends
    /// `ChannelName`/`ChannelNumber`/`MediaType` when the `ChannelInfo` field
    /// was requested (Jellyfin sends none of them on a default list).
    #[tokio::test]
    async fn program_list_gates_channel_info_on_the_field() {
        let mgr = manager_with_relative_guide().await;

        // Default list options: no fields at all (the handler's
        // `program_dto_options` starts empty like C# `DtoOptions{Fields}`).
        let bare = DtoOptions {
            fields: Vec::new(),
            ..DtoOptions::default()
        };
        let plain = mgr
            .get_programs(&InternalItemsQuery::default(), &bare)
            .await
            .expect("programs");
        let now_playing = plain
            .items
            .iter()
            .find(|p| p.name.as_deref() == Some("Now Playing"))
            .expect("now playing");
        assert_eq!(now_playing.channel_name, None, "ChannelInfo not requested");
        assert_eq!(now_playing.channel_number, None);
        assert_eq!(now_playing.overview, None, "Overview is field-gated");
        assert!(now_playing.start_date.is_some());
        assert!(now_playing.run_time_ticks.is_some());

        // All-fields list: ChannelInfo is in the set, but RemoveFields still
        // strips Etag/CanDelete/CanDownload/DisplayPreferencesId.
        let all = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs all");
        let with_info = all
            .items
            .iter()
            .find(|p| p.name.as_deref() == Some("Now Playing"))
            .expect("now playing");
        assert_eq!(with_info.channel_name.as_deref(), Some("Channel One"));
        assert_eq!(with_info.channel_number.as_deref(), Some("1"));
        assert_eq!(
            with_info.media_type,
            ferrofin_model::data::MediaType::Video,
            "ChannelInfo substitutes the channel's media type"
        );
        assert_eq!(with_info.etag, None, "Etag is stripped on the list path");
    }

    /// The single programme keeps every requested field — no `RemoveFields` on
    /// `GetProgram` — and an unknown id is `None`.
    #[tokio::test]
    async fn single_program_keeps_detail_fields() {
        let mgr = manager_with_relative_guide().await;
        let id = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs")
            .items
            .into_iter()
            .find(|p| p.name.as_deref() == Some("Two Now"))
            .expect("two now")
            .id;

        let program = mgr
            .get_program(id, None, &DtoOptions::default())
            .await
            .expect("get")
            .expect("some");
        assert_eq!(program.etag.as_deref(), Some("fake-etag"));
        assert_eq!(program.channel_name.as_deref(), Some("Channel Two"));
        assert_eq!(program.is_news, Some(true), "News category classifies");

        assert!(
            mgr.get_program(Uuid::new_v4(), None, &DtoOptions::default())
                .await
                .expect("get")
                .is_none()
        );
    }

    /// Two channels' guide where "Recurring" and "Something Else" carry
    /// episode numbers, so their listings have a series id, and "Movie Night"
    /// carries none. "Recurring" airs twice on the first channel and once on
    /// the second.
    fn episode_guide() -> String {
        use std::fmt::Write as _;
        let now = Utc::now();
        let mut xml = String::from(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <channel id=\"two.tv\"><display-name>Channel Two</display-name></channel>",
        );
        for (channel, from, to, title, episode) in [
            ("one.tv", 60, 120, "Recurring", Some("0.0.")),
            ("one.tv", 1500, 1560, "Recurring", Some("0.1.")),
            ("two.tv", 90, 150, "Recurring", Some("0.2.")),
            ("one.tv", 200, 260, "Something Else", Some("0.0.")),
            ("one.tv", 300, 400, "Movie Night", None),
        ] {
            let start = (now + chrono::Duration::minutes(from)).format("%Y%m%d%H%M%S");
            let stop = (now + chrono::Duration::minutes(to)).format("%Y%m%d%H%M%S");
            let episode = episode.map_or_else(String::new, |e| {
                format!("<episode-num system=\"xmltv_ns\">{e}</episode-num>")
            });
            let _ = write!(
                xml,
                "<programme start=\"{start} +0000\" stop=\"{stop} +0000\" channel=\"{channel}\">\
                 <title>{title}</title>{episode}</programme>"
            );
        }
        xml.push_str("</tv>");
        xml
    }

    /// `LiveTvManager.GetPrograms`' `SeriesTimerId`: the series timer whose
    /// internal id matches (ignoring case) scopes the guide to its `SeriesId`,
    /// the listings series id its programme carried. An unknown timer, or one
    /// with no series id, answers nothing ("Better to return nothing than
    /// every program in the database"), and a blank value scopes nothing.
    #[tokio::test]
    async fn series_timer_id_scopes_the_guide_to_the_timers_series() {
        let mgr = manager_with_guide(episode_guide()).await;
        let titles = |query: InternalItemsQuery| {
            let mgr = &mgr;
            async move {
                let mut names: Vec<String> = mgr
                    .get_programs(&query, &DtoOptions::default())
                    .await
                    .expect("programs")
                    .items
                    .into_iter()
                    .filter_map(|p| p.name)
                    .collect();
                names.sort();
                names
            }
        };
        let scoped = |id: &str| InternalItemsQuery {
            series_timer_id: Some(id.to_owned()),
            ..InternalItemsQuery::default()
        };

        let first = airings_of(&mgr, "Recurring").await;
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, &first[0]).await)
            .await
            .expect("create st");
        for id in [st_id.clone(), st_id.to_uppercase()] {
            assert_eq!(
                titles(scoped(&id)).await,
                ["Recurring", "Recurring", "Recurring"],
                "{id}"
            );
        }
        assert!(
            titles(scoped("not-a-timer")).await.is_empty(),
            "unknown timer"
        );

        // A series timer whose programme carried no series id scopes nothing.
        let movie = airings_of(&mgr, "Movie Night").await;
        let movie_st = mgr
            .create_series_timer(defaults_for(&mgr, &movie[0]).await)
            .await
            .expect("create movie st");
        assert!(titles(scoped(&movie_st)).await.is_empty(), "no series id");

        for blank in ["", "   "] {
            assert_eq!(
                titles(scoped(blank)).await.len(),
                5,
                "a blank seriesTimerId must not blank the guide ({blank:?})"
            );
        }
    }

    /// `AddRecordingInfo` links a programme to the timer that records it, made
    /// the way a client makes one: the `Timers/Defaults` body posted back,
    /// whose `ProgramId` is the programme's internal id (gl-1352), or a body
    /// naming it by another spelling of that id. A series
    /// timer's airings carry its `SeriesTimerId`; a cancelled timer keeps that
    /// link but drops `TimerId`/`Status` (upstream's `!= Cancelled && != Error`
    /// gate).
    #[tokio::test]
    async fn program_dtos_link_their_recording_timer() {
        let mgr = manager_with_series_guide().await;
        let manual = airings_of(&mgr, "Something Else").await.remove(0);
        let manual_id = Uuid::parse_str(&manual.id).expect("guid");
        let defaults = defaults_for(&mgr, &manual).await;
        assert_eq!(
            defaults.base.program_id,
            Some(manual_id.simple().to_string()),
            "the body names the programme by its internal id"
        );
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults))
            .await
            .expect("timer");

        // The fan-out schedules every future airing on this channel, and the
        // sweep cancels the repeats of the first.
        let (series, other_channel): (Vec<_>, Vec<_>) = airings_of(&mgr, "Recurring")
            .await
            .into_iter()
            .filter(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .partition(|r| r.channel_id == manual.channel_id);
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, &series[0]).await)
            .await
            .expect("series timer");
        let child_id = mgr
            .get_timers()
            .await
            .expect("timers")
            .into_iter()
            .find(|t| t.status == RecordingStatus::New && t.series_timer_id.is_some())
            .and_then(|t| t.base.id)
            .expect("the first airing's timer");

        // Any id that names the programme resolves to it, as upstream's
        // `GetTimerInfo` resolves it: a hyphenated, upper-case id links, and a
        // second body naming the programme by its listing id alone is the
        // conflict `GetTimerByProgramId` finds.
        let other = &other_channel[0];
        let mut hyphenated = defaults_for(&mgr, other).await;
        hyphenated.base.program_id = Some(
            Uuid::parse_str(&other.id)
                .expect("guid")
                .hyphenated()
                .to_string()
                .to_uppercase(),
        );
        hyphenated.base.external_program_id = None;
        let other_timer = mgr
            .create_timer(timer_from_defaults(&hyphenated))
            .await
            .expect("hyphenated body");
        let mut by_listing = defaults_for(&mgr, other).await;
        by_listing.base.program_id = None;
        assert!(
            matches!(
                mgr.create_timer(timer_from_defaults(&by_listing)).await,
                Err(ServiceError::InvalidInput(_))
            ),
            "one timer per programme"
        );

        let links = |programs: &[BaseItemDto], row: &GuideProgramRow| {
            let id = Uuid::parse_str(&row.id).expect("guid");
            let p = programs.iter().find(|p| p.id == id).expect("programme");
            (
                p.timer_id.clone(),
                p.status.clone(),
                p.series_timer_id.clone(),
            )
        };
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs")
            .items;
        assert_eq!(
            links(&programs, &manual),
            (Some(timer_id.clone()), Some("New".to_owned()), None)
        );
        assert_eq!(
            links(&programs, &series[0]),
            (Some(child_id), Some("New".to_owned()), Some(st_id.clone()))
        );
        assert!(series.len() > 1, "the fixture has repeats");
        for repeat in &series[1..] {
            assert_eq!(links(&programs, repeat), (None, None, Some(st_id.clone())));
        }
        assert_eq!(
            links(&programs, other),
            (Some(other_timer), Some("New".to_owned()), None)
        );

        // A manual timer outside any series timer is deleted on cancel, so its
        // programme links nothing.
        mgr.cancel_timer(&timer_id).await.expect("cancel");
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs")
            .items;
        assert_eq!(links(&programs, &manual), (None, None, None));
    }

    /// gl-1680: `AddRecordingInfo`'s fallback. A programme whose own timer
    /// gives no `SeriesTimerId`, or that has no timer, takes the first series
    /// timer by name whose `SeriesId` is its `ExternalSeriesId`: the airing on
    /// the other channel, which the fan-out does not schedule, shows the
    /// series timer through `/LiveTv/Programs` and through the `/Items` seam.
    /// Another series, or a programme with no series id, gets none.
    #[tokio::test]
    async fn guide_airings_of_a_recorded_series_carry_its_series_timer() {
        let mgr = manager_with_guide(episode_guide()).await;
        let recurring = airings_of(&mgr, "Recurring").await;
        let other = recurring
            .iter()
            .find(|r| r.channel_id != recurring[0].channel_id)
            .expect("the airing on the other channel");
        let other_id = Uuid::parse_str(&other.id).expect("guid");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, &recurring[0]).await)
            .await
            .expect("series timer");

        let links = || {
            let mgr = &mgr;
            async move {
                let programs = mgr
                    .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
                    .await
                    .expect("programs")
                    .items;
                let link = |title: &str, id: Option<Uuid>| {
                    let p = programs
                        .iter()
                        .find(|p| {
                            p.name.as_deref() == Some(title) && id.is_none_or(|id| p.id == id)
                        })
                        .expect("programme");
                    (
                        p.timer_id.clone(),
                        p.status.clone(),
                        p.series_timer_id.clone(),
                    )
                };
                [
                    link("Recurring", Some(other_id)),
                    link("Something Else", None),
                    link("Movie Night", None),
                ]
            }
        };
        assert_eq!(
            links().await,
            [
                (None, None, Some(st_id.clone())),
                (None, None, None),
                (None, None, None)
            ]
        );
        let mut dtos = vec![BaseItemDto {
            id: other_id,
            ..BaseItemDto::default()
        }];
        mgr.add_info_to_program_dto(&mut dtos, &DtoOptions::default(), None)
            .await
            .expect("the /Items seam");
        assert_eq!(dtos[0].series_timer_id.as_deref(), Some(st_id.as_str()));

        // Stored second, first by name.
        let mut named = defaults_for(&mgr, &recurring[0]).await;
        named.base.name = Some("A Recurring".to_owned());
        let first_by_name = mgr.create_series_timer(named).await.expect("second");
        assert_eq!(links().await[0], (None, None, Some(first_by_name.clone())));

        // A timer's own series timer wins over the first by name.
        let first_id = Uuid::parse_str(&recurring[0].id)
            .expect("guid")
            .simple()
            .to_string();
        for mut timer in mgr.get_timers().await.expect("timers") {
            if timer
                .base
                .program_id
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case(&first_id))
            {
                timer.series_timer_id = Some(st_id.clone());
                mgr.persist_timer(&timer).await.expect("store");
            }
        }
        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs")
            .items;
        let first = programs
            .iter()
            .find(|p| p.id.simple().to_string() == first_id)
            .expect("the first airing");
        assert_eq!(first.series_timer_id.as_deref(), Some(st_id.as_str()));

        // A manual timer carries no series timer, so the fallback still runs.
        let timer_id = mgr
            .create_timer(timer_from_defaults(&defaults_for(&mgr, other).await))
            .await
            .expect("manual timer");
        assert_eq!(
            links().await[0],
            (Some(timer_id), Some("New".to_owned()), Some(first_by_name))
        );
    }

    /// gl-1745: `get_timers_matching` builds each timer as `GetTimerInfoDto`
    /// does, from the guide and the channel as they are now. A live timer's
    /// programme carries the timer's id and status, a cancelled one's only its
    /// series timer. A timer whose programme left the guide has no
    /// `ProgramInfo`, one whose channel is gone no `ChannelName`, and an empty
    /// series timer id is none. The run time is the window's, and the stored
    /// row keeps none of what the read added.
    #[tokio::test]
    async fn timers_are_built_from_the_guide_and_the_channel_on_read() {
        let mgr = manager_with_series_guide().await;
        let future = airings_of(&mgr, "Recurring")
            .await
            .into_iter()
            .find(|r| parse_dt(&r.start_date).is_some_and(|s| s > Utc::now()))
            .expect("a future airing");
        let st_id = mgr
            .create_series_timer(defaults_for(&mgr, &future).await)
            .await
            .expect("series timer");
        let ids: Vec<String> = mgr
            .get_timers()
            .await
            .expect("timers")
            .into_iter()
            .filter_map(|t| t.base.id)
            .collect();
        let [live, cancelled, orphan, ..] = ids.as_slice() else {
            panic!("the fan-out schedules three airings: {ids:?}");
        };
        mgr.cancel_timer(cancelled).await.expect("cancel");
        let mut gone = mgr.get_timer(orphan).await.expect("read").expect("row");
        gone.base.program_id = Some(Uuid::new_v4().simple().to_string());
        gone.base.external_program_id = None;
        gone.base.channel_id = Uuid::new_v4();
        gone.series_timer_id = Some(String::new());
        assert!(
            gone.base.channel_name.is_some(),
            "the stored name, copied at creation"
        );
        mgr.persist_timer(&gone).await.expect("store");

        let listed = mgr
            .get_timers_matching(&ferrofin_model::live_tv::TimerQuery::default())
            .await
            .expect("timers");
        let find = |id: &str| {
            listed
                .iter()
                .find(|t| t.base.id.as_deref() == Some(id))
                .expect("listed")
        };
        let timer = find(live);
        let info = timer.program_info.as_deref().expect("the programme");
        assert_eq!(
            (info.timer_id.as_deref(), info.status.as_deref()),
            (Some(live.as_str()), Some("New"))
        );
        assert_eq!(info.series_timer_id.as_deref(), Some(st_id.as_str()));
        let channel = crate::guide_repository::channel_row(&mgr.db, timer.base.channel_id)
            .await
            .expect("read")
            .expect("the channel");
        assert_eq!(
            timer.base.channel_name.as_deref(),
            Some(channel.name.as_str())
        );
        assert_eq!(
            timer.run_time_ticks,
            Some((timer.base.end_date - timer.base.start_date).num_milliseconds() * 10_000)
        );

        let info = find(cancelled)
            .program_info
            .as_deref()
            .expect("the programme");
        assert_eq!(
            (info.timer_id.as_deref(), info.status.as_deref()),
            (None, None)
        );
        assert_eq!(info.series_timer_id.as_deref(), Some(st_id.as_str()));

        let timer = find(orphan);
        assert!(timer.program_info.is_none());
        assert!(timer.base.channel_name.is_none());
        assert!(timer.series_timer_id.is_none());

        let stored = mgr.get_timer(live).await.expect("read").expect("row");
        assert!(
            stored.program_info.is_none(),
            "the read writes nothing back"
        );
    }

    /// gl-853: `fill_images` over the real item repository, branch by branch.
    /// A library series with only a Thumb gives its Thumb; the Primary and
    /// the Backdrop then come from the airing of the listings series (the
    /// series-timer overload looks for a series Primary first and finds
    /// none), by its series id or, without one, by its name. A DTO with a
    /// backdrop of its own keeps it. A blank name runs no lookup by name, so
    /// only a series id finds anything. Once the series has a Primary, the
    /// series-timer overload takes it, and with it no airing backdrop.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one fixture, every branch
    async fn fill_images_finds_the_series_and_airing_artwork() {
        use super::ParentArtwork;
        use ferrofin_db::store::guid_to_db;
        use ferrofin_model::data::BaseItemKind;
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let xmltv = dated(
            "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>\
             <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" \
             channel=\"one.tv\"><title>Show</title>\
             <episode-num system=\"xmltv_ns\">0.1.</episode-num>\
             <icon src=\"http://img/show.png\"/>\
             <image type=\"backdrop\">http://img/back.jpg</image></programme></tv>",
        );
        let lab = item_lab(M3U, Some(xmltv)).await;
        let art = Arc::new(ArtServices::default());
        lab.mgr.set_images(art.clone(), art.clone());
        lab.mgr.refresh_guide().await.expect("refresh");
        let airing = lab
            .items
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::LiveTvProgram],
                ..InternalItemsQuery::default()
            })
            .await
            .expect("programmes")
            .remove(0);
        let airing_id = Uuid::parse_str(&airing.id).expect("guid");
        let series_id = airing
            .external_series_id
            .clone()
            .expect("an episode's series");
        let show = Uuid::new_v4();
        lab.persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(show),
                type_: "MediaBrowser.Controller.Entities.TV.Series".to_owned(),
                name: Some("Show".to_owned()),
                clean_name: Some("show".to_owned()),
                sort_name: Some("show".to_owned()),
                is_folder: true,
                ..BaseItemEntity::default()
            }])
            .await
            .expect("series");
        let image = |path: &str, image_type| ItemImageInfo {
            path: path.to_owned(),
            image_type,
            ..ItemImageInfo::default()
        };
        let thumb = image("http://img/thumb.png", ImageType::Thumb);
        lab.persistence
            .save_item_images(show, std::slice::from_ref(&thumb))
            .await
            .expect("thumb");

        let ids = |art: &ParentArtwork| {
            (
                art.thumb.as_ref().map(|found| found.0),
                art.backdrop.as_ref().map(|found| found.0),
                art.primary.as_ref().map(|found| found.0),
            )
        };
        let lookup = |name, series, series_primary, has_backdrop| {
            lab.mgr
                .fill_images(name, series, series_primary, has_backdrop)
        };
        let full = lookup(Some("Show"), Some(series_id.as_str()), true, false)
            .await
            .expect("art");
        assert_eq!(ids(&full), (Some(show), Some(airing_id), Some(airing_id)));
        assert_eq!(
            full.thumb.as_ref().map(|found| found.1.as_str()),
            Some("tag:http://img/thumb.png")
        );
        assert!(
            full.primary
                .as_ref()
                .is_some_and(|found| found.1.starts_with("tag:http://img/show.png")),
            "{full:?}"
        );
        assert!(
            full.backdrop
                .as_ref()
                .is_some_and(|found| found.1.starts_with("tag:http://img/back.jpg")),
            "{full:?}"
        );
        let by_name = lookup(Some("Show"), None, false, false).await.expect("art");
        assert_eq!(
            ids(&by_name),
            (Some(show), Some(airing_id), Some(airing_id))
        );
        let kept = lookup(Some("Show"), Some(series_id.as_str()), false, true)
            .await
            .expect("art");
        assert_eq!(ids(&kept), (Some(show), None, Some(airing_id)));
        let blank = lookup(Some("  "), Some(series_id.as_str()), true, false)
            .await
            .expect("art");
        assert_eq!(ids(&blank), (None, Some(airing_id), Some(airing_id)));
        let nothing = lookup(Some(""), None, true, false).await.expect("art");
        assert_eq!(ids(&nothing), (None, None, None));

        lab.persistence
            .save_item_images(
                show,
                &[thumb, image("http://img/poster.png", ImageType::Primary)],
            )
            .await
            .expect("primary");
        let series_primary = lookup(Some("Show"), Some(series_id.as_str()), true, false)
            .await
            .expect("art");
        assert_eq!(ids(&series_primary), (Some(show), None, Some(show)));
        let program_primary = lookup(Some("Show"), Some(series_id.as_str()), false, false)
            .await
            .expect("art");
        assert_eq!(
            ids(&program_primary),
            (Some(show), Some(airing_id), Some(airing_id))
        );
    }

    /// A series timer is built new, so what nothing was found for is cleared;
    /// a programme's DTO keeps its own values where nothing was found.
    #[test]
    fn parent_artwork_clears_a_series_timer_and_assigns_onto_an_item() {
        use super::ParentArtwork;
        let id = Uuid::from_u128(7);
        let mut timer = SeriesTimerInfoDto {
            parent_thumb_item_id: Some("stale".to_owned()),
            parent_primary_image_tag: Some("stale".to_owned()),
            ..SeriesTimerInfoDto::default()
        };
        timer.base.parent_backdrop_image_tags = Some(vec!["stale".to_owned()]);
        ParentArtwork {
            thumb: Some((id, "t".to_owned())),
            ..ParentArtwork::default()
        }
        .onto_series_timer(&mut timer);
        assert_eq!(
            (
                timer.parent_thumb_item_id.as_deref(),
                timer.parent_thumb_image_tag.as_deref()
            ),
            (Some("00000000000000000000000000000007"), Some("t"))
        );
        assert_eq!(timer.parent_primary_image_tag, None);
        assert_eq!(timer.base.parent_backdrop_image_tags, None);

        let mut item = BaseItemDto {
            parent_backdrop_item_id: Some(id),
            parent_backdrop_image_tags: Some(vec!["own".to_owned()]),
            ..BaseItemDto::default()
        };
        ParentArtwork {
            primary: Some((id, "p".to_owned())),
            ..ParentArtwork::default()
        }
        .onto_item(&mut item);
        assert_eq!(
            item.parent_backdrop_image_tags,
            Some(vec!["own".to_owned()])
        );
        assert_eq!(
            (
                item.parent_primary_image_item_id,
                item.parent_primary_image_tag.as_deref()
            ),
            (Some(id), Some("p"))
        );
    }

    /// gl-1256: a programme page parses only the timers it can link, the
    /// scheduled (not `Completed`) ones for its own programmes. The other
    /// rows are corrupt here, so any read of them would be recorded as a row
    /// that does not parse. The page's timer still links whatever the case of
    /// its `ProgramId` (upstream's `OrdinalIgnoreCase`).
    #[tokio::test]
    async fn program_dtos_parse_only_the_pages_scheduled_timers() {
        use ferrofin_model::live_tv::{BaseTimerInfoDto, RecordingStatus, TimerInfoDto};
        let mgr = manager_with_relative_guide().await;
        let rows = mgr
            .query_program_rows(&InternalItemsQuery::default(), chrono::Utc::now())
            .await
            .expect("rows");
        let target = rows
            .iter()
            .find(|r| r.title == "Now Playing")
            .expect("now playing row");
        let external_id = target.external_id.clone().expect("external id");
        let upper = external_id.to_ascii_uppercase();
        assert_ne!(upper, external_id, "the case-folding path is exercised");
        let channel_id = Uuid::parse_str(&target.channel_id).expect("guid");
        let timer = |id: &str, program_id: &str, status| TimerInfoDto {
            status,
            base: BaseTimerInfoDto {
                id: Some(id.to_owned()),
                channel_id,
                program_id: Some(program_id.to_owned()),
                start_date: chrono::Utc::now() + chrono::Duration::hours(6),
                end_date: chrono::Utc::now() + chrono::Duration::hours(7),
                ..BaseTimerInfoDto::default()
            },
            ..TimerInfoDto::default()
        };
        mgr.persist_timer(&timer("scheduled", &upper, RecordingStatus::New))
            .await
            .expect("scheduled");
        for (id, program_id, status) in [
            ("done", external_id.as_str(), RecordingStatus::Completed),
            ("elsewhere", "not-on-this-page", RecordingStatus::New),
        ] {
            mgr.persist_timer(&timer(id, program_id, status))
                .await
                .expect("stored");
            crate::dvr_repository::test_support::corrupt_timer_data(&mgr.db, id)
                .await
                .expect("corrupt");
        }

        let programs = mgr
            .get_programs(&InternalItemsQuery::default(), &DtoOptions::default())
            .await
            .expect("programs");
        let linked = programs
            .items
            .iter()
            .find(|p| p.name.as_deref() == Some("Now Playing"))
            .expect("linked");
        assert_eq!(linked.timer_id.as_deref(), Some("scheduled"));
        assert_eq!(linked.status.as_deref(), Some("New"));
        let parsed_broken = mgr
            .unparseable_rows
            .lock()
            .expect("unparseable rows")
            .get("FerrofinLiveTvTimers")
            .cloned()
            .unwrap_or_default();
        assert!(parsed_broken.is_empty(), "{parsed_broken:?}");
    }

    /// Countries come off the shared fetcher and cache under the manager's own
    /// cache directory (`{cache}/sd-countries.json`, as upstream).
    #[tokio::test]
    async fn schedules_direct_countries_come_from_the_shared_fetcher_and_cache_dir() {
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let mut map = HashMap::new();
        map.insert(
            format!("{}/available/countries", crate::schedules_direct::API_URL),
            r#"{"Europe":[{"shortName":"GBR"}]}"#.to_owned(),
        );
        let db = ferrofin_db::test_support::test_db().await;
        let mgr = FerrofinLiveTvManager::new(
            db,
            std::sync::Arc::new(FakeFetcher(map)),
            "srv".to_owned(),
            cache_dir.path(),
        );

        let bytes = mgr
            .get_schedules_direct_countries()
            .await
            .expect("countries");
        assert_eq!(bytes, br#"{"Europe":[{"shortName":"GBR"}]}"#);
        // The disk cache lands in the manager's cache directory.
        assert_eq!(
            std::fs::read(cache_dir.path().join("sd-countries.json")).expect("cache file"),
            bytes
        );
        // Debug stays free of the fetcher and cache internals.
        assert!(format!("{mgr:?}").contains("srv"));
    }

    // ---- tuner-host / listings-provider administration -------------------

    /// A manager over the two-channel M3U and the one-channel XMLTV guide,
    /// with the tuner host and listings provider already saved.
    async fn mapping_manager() -> (FerrofinLiveTvManager, String, String) {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        // A second playlist, for the tests that save another tuner.
        sources.insert("http://tuner/other.m3u".to_owned(), M3U.to_owned());
        // `dated`, not the literal fixture: the refresh ingests only
        // `[now - 1h, now - 1h + GuideDays)`, so a fixture pinned to a calendar
        // date silently empties itself once that date rolls past.
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let mgr = manager_with(FakeFetcher(sources)).await;
        let tuner = mgr
            .save_tuner_host(TunerHostInfo {
                // `SaveTunerHost` resolves the host by `Type` first and 404s when nothing
                // claims it (v10.11.8 TunerHostManager.cs:60-69), so the fixture names the
                // M3U host this playlist belongs to.
                type_: Some("m3u".to_owned()),
                url: Some("http://tuner/playlist.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner");
        let provider = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider");
        mgr.refresh_guide().await.expect("refresh");
        (
            mgr,
            tuner.id.expect("tuner id"),
            provider.id.expect("provider id"),
        )
    }

    #[tokio::test]
    async fn config_ids_are_minted_the_way_guid_tostring_n_does() {
        let (_mgr, tuner_id, provider_id) = mapping_manager().await;
        // `Guid.NewGuid().ToString("N", InvariantCulture)` — 32 lowercase hex,
        // no dashes (TunerHostManager.cs:85, ListingsManager.cs:69). The old
        // uppercase-hyphenated form is what a client round-trips into
        // `?providerId=` and `?id=`, so it is visible, not cosmetic.
        for id in [&tuner_id, &provider_id] {
            assert_eq!(id.len(), 32, "{id}");
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn a_supplied_id_is_honored_only_when_it_names_an_existing_row() {
        let (mgr, tuner_id, _) = mapping_manager().await;
        // `index == -1` → a fresh guid, whatever the client asked for.
        let invented = mgr
            .save_tuner_host(TunerHostInfo {
                // `SaveTunerHost` resolves the host by `Type` first and 404s when nothing
                // claims it (v10.11.8 TunerHostManager.cs:60-69), so the fixture names the
                // M3U host this playlist belongs to.
                type_: Some("m3u".to_owned()),
                id: Some("not-a-configured-host".to_owned()),
                url: Some("http://tuner/other.m3u".to_owned()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("save");
        assert_ne!(invented.id.as_deref(), Some("not-a-configured-host"));
        assert_eq!(mgr.get_tuner_hosts().await.expect("hosts").len(), 2);

        // An existing id — in a different case — updates that row in place
        // (`Array.FindIndex(..., OrdinalIgnoreCase)`), it does not add a third.
        mgr.save_tuner_host(TunerHostInfo {
            // `SaveTunerHost` resolves the host by `Type` first and 404s when nothing
            // claims it (v10.11.8 TunerHostManager.cs:60-69), so the fixture names the
            // M3U host this playlist belongs to.
            type_: Some("m3u".to_owned()),
            id: Some(tuner_id.to_ascii_uppercase()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            friendly_name: Some("renamed".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("update");
        let hosts = mgr.get_tuner_hosts().await.expect("hosts");
        assert_eq!(hosts.len(), 2);
        assert!(
            hosts
                .iter()
                .any(|h| h.friendly_name.as_deref() == Some("renamed"))
        );
    }

    #[tokio::test]
    async fn deletes_match_the_id_case_insensitively() {
        let (mgr, tuner_id, provider_id) = mapping_manager().await;
        // C# filters both lists with `StringComparison.OrdinalIgnoreCase`; the
        // stored key is a BINARY-collated TEXT primary key, so a case-differing
        // id used to 204 and delete nothing.
        mgr.delete_listing_provider(&provider_id.to_ascii_uppercase())
            .await
            .expect("delete provider");
        let listing_providers = mgr.get_listing_providers().await.expect("providers");
        assert!(listing_providers.is_empty(), "{listing_providers:?}");
        mgr.delete_tuner_host(&tuner_id.to_ascii_uppercase())
            .await
            .expect("delete tuner");
        let tuner_hosts = mgr.get_tuner_hosts().await.expect("hosts");
        assert!(tuner_hosts.is_empty(), "{tuner_hosts:?}");
    }

    #[tokio::test]
    async fn reset_tuner_validates_the_service_prefix() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        // `LiveTvManager.ResetTuner` splits `{service key}_{tuner id}` and
        // throws `ArgumentException("Service not found.")` — 400 — when the
        // first segment names no registered service.
        assert_eq!(live_tv_service_key(), "af999c25a00715699361240d4c6c7a53");
        mgr.reset_tuner(&format!("{}_1", live_tv_service_key()))
            .await
            .expect("known service");
        // OrdinalIgnoreCase.
        mgr.reset_tuner(&format!(
            "{}_tuner0",
            live_tv_service_key().to_ascii_uppercase()
        ))
        .await
        .expect("known service, upper");
        // A bare prefix with no `_` is where the C# indexes `parts[1]` of a
        // one-element split and crashes; Ferrofin no-ops rather than 500.
        mgr.reset_tuner(live_tv_service_key())
            .await
            .expect("bare prefix");
        assert!(matches!(
            mgr.reset_tuner("abc").await,
            Err(ServiceError::InvalidInput(_))
        ));
    }

    #[tokio::test]
    async fn channel_mapping_options_matches_the_lineup_against_the_guide() {
        let (mgr, _tuner_id, provider_id) = mapping_manager().await;
        let opts = mgr
            .get_channel_mapping_options(&provider_id)
            .await
            .expect("options");

        assert_eq!(opts.provider_name.as_deref(), Some("XmlTV"));
        assert_eq!(opts.mappings, Vec::new());
        // `XmlTvListingsProvider.GetChannels` → the guide's `<channel>` list.
        assert_eq!(opts.provider_channels.len(), 1);
        assert_eq!(opts.provider_channels[0].id.as_deref(), Some("one.tv"));
        assert_eq!(
            opts.provider_channels[0].name.as_deref(),
            Some("Channel One")
        );

        // `GetTunerChannelMapping`: "{Number} {Name}", the external
        // `ChannelInfo.Id`, and the provider columns only where a guide channel
        // matched (channel two has no counterpart in this guide).
        assert_eq!(opts.tuner_channels.len(), 2);
        assert_eq!(
            opts.tuner_channels[0].name.as_deref(),
            Some("1 Channel One")
        );
        assert_eq!(
            opts.tuner_channels[0].id.as_deref(),
            Some(
                crate::mapping::m3u_channel_id("http://tuner/playlist.m3u", "http://tuner/one")
                    .as_str()
            )
        );
        assert_eq!(
            opts.tuner_channels[0].provider_channel_id.as_deref(),
            Some("one.tv")
        );
        assert_eq!(
            opts.tuner_channels[0].provider_channel_name.as_deref(),
            Some("Channel One")
        );
        assert_eq!(
            opts.tuner_channels[1].name.as_deref(),
            Some("2 Channel Two")
        );
        assert!(opts.tuner_channels[1].provider_channel_id.is_none());

        // An unresolvable provider id is 404, not a 200 with an empty DTO.
        assert!(matches!(
            mgr.get_channel_mapping_options("nope").await,
            Err(ServiceError::NotFound(_))
        ));
        assert!(matches!(
            mgr.get_channel_mapping_options("").await,
            Err(ServiceError::NotFound(_))
        ));
    }

    /// A null channel mapping (gl-1677) is left out of the options' `Mappings`
    /// and matches nothing in a mapping save, which keeps it as stored.
    #[tokio::test]
    async fn a_null_channel_mapping_is_listed_nowhere_and_kept_by_a_save() {
        use ferrofin_model::dto::NameValuePair;
        let (mgr, _tuner_id, provider_id) = mapping_manager().await;
        let mut provider = mgr
            .listing_provider_by_id(&provider_id)
            .await
            .expect("provider");
        provider.channel_mappings = vec![None, Some(NameValuePair::new("m3u_kept", "one.tv"))];
        mgr.store_listing_provider(provider).await.expect("stored");

        let opts = mgr
            .get_channel_mapping_options(&provider_id)
            .await
            .expect("options");
        assert_eq!(opts.mappings, [NameValuePair::new("m3u_kept", "one.tv")]);

        let two = crate::mapping::m3u_channel_id("http://tuner/playlist.m3u", "http://tuner/two");
        mgr.set_channel_mapping(&provider_id, &two, "one.tv")
            .await
            .expect("map");
        let stored = mgr
            .listing_provider_by_id(&provider_id)
            .await
            .expect("provider")
            .channel_mappings;
        assert_eq!(
            stored,
            [
                None,
                Some(NameValuePair::new("m3u_kept", "one.tv")),
                Some(NameValuePair::new(&two, "one.tv")),
            ]
        );
    }

    #[tokio::test]
    async fn set_channel_mapping_moves_the_listings_and_a_self_map_unmaps() {
        let (mgr, _tuner_id, provider_id) = mapping_manager().await;
        let two = crate::mapping::m3u_channel_id("http://tuner/playlist.m3u", "http://tuner/two");

        // Before: the guide's one airing binds to channel one only.
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );

        let row = mgr
            .set_channel_mapping(&provider_id, &two, "one.tv")
            .await
            .expect("map")
            .expect("a lineup channel");
        // The response is the RESOLVED row, not an echo of the request.
        assert_eq!(row.id.as_deref(), Some(two.as_str()));
        assert_eq!(row.name.as_deref(), Some("2 Channel Two"));
        assert_eq!(row.provider_channel_id.as_deref(), Some("one.tv"));
        assert_eq!(row.provider_channel_name.as_deref(), Some("Channel One"));

        // The rebuild is the QUEUED task's work, not the POST's (upstream
        // `CancelIfRunningAndQueue`, ported one layer out as
        // `handlers::live_tv::queue_guide_refresh`) — so the test runs it, the
        // way the queued task would.
        mgr.refresh_guide().await.expect("queued refresh");

        // And it has an EFFECT: the airing now binds to both channels, because
        // the guide join runs through `GetEpgChannelFromTunerChannel`.
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            2
        );
        let stored = mgr.get_listing_providers().await.expect("p")[0]
            .channel_mappings
            .clone();
        assert_eq!(stored.len(), 1);
        let stored = stored[0].as_ref().expect("a mapping");
        assert_eq!(stored.name.as_deref(), Some(two.as_str()));
        assert_eq!(stored.value.as_deref(), Some("one.tv"));

        // Re-posting the SAME pair TOGGLES it off — `channelMappingExists`
        // suppresses the re-add after the unconditional removal
        // (ListingsManager.cs:233-249). Verified against the live Jellyfin
        // 10.11.8 lab, which goes [] on the second identical POST.
        mgr.set_channel_mapping(&provider_id, &two, "one.tv")
            .await
            .expect("re-post");
        mgr.refresh_guide().await.expect("queued refresh");
        let providers = mgr.get_listing_providers().await.expect("p");
        let channel_mappings = &providers[0].channel_mappings;
        assert!(channel_mappings.is_empty(), "{channel_mappings:?}");
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );
        // Map it back so the unmap gesture below has something to remove.
        mgr.set_channel_mapping(&provider_id, &two, "one.tv")
            .await
            .expect("remap");
        mgr.refresh_guide().await.expect("queued refresh");
        assert_eq!(
            mgr.get_listing_providers().await.expect("p")[0]
                .channel_mappings
                .len(),
            1
        );

        // Mapping a channel onto ITSELF is the C# unmap gesture: the pair is
        // removed and none stored, and the listings go back with it.
        mgr.set_channel_mapping(&provider_id, &two, &two)
            .await
            .expect("unmap");
        mgr.refresh_guide().await.expect("queued refresh");
        let providers = mgr.get_listing_providers().await.expect("p");
        let channel_mappings = &providers[0].channel_mappings;
        assert!(channel_mappings.is_empty(), "{channel_mappings:?}");
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );

        // A tuner channel that is not in the lineup has no row to answer
        // with (the handler's 404), though its pair is stored as upstream's is.
        assert!(matches!(
            mgr.set_channel_mapping(&provider_id, "m3u_bogus", "one.tv")
                .await,
            Ok(None)
        ));
        assert!(
            mgr.get_listing_providers().await.expect("p")[0]
                .channel_mappings
                .iter()
                .flatten()
                .any(|pair| pair.name.as_deref() == Some("m3u_bogus"))
        );
        assert!(matches!(
            mgr.set_channel_mapping("nope", &two, "one.tv").await,
            Err(ServiceError::NotFound(_))
        ));
    }

    /// `ListingsManager.GetChannelsForListingsProvider` reads every tuner live
    /// (`GetChannels(enableCache: false)`), not the lineup the last guide
    /// refresh stored: a channel or a tuner added since then can be mapped at
    /// once, a tuner that cannot be read is skipped, and a channel an earlier
    /// tuner of the same type listed is not listed twice.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one lineup change, every rule of the live read
    async fn channel_mapping_reads_each_tuner_live() {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let fetcher = Arc::new(SwappableFetcher(std::sync::Mutex::new(sources)));
        let mgr = manager_with_fetcher(Arc::clone(&fetcher) as Arc<dyn SourceFetcher>).await;
        let save_tuner = |url: &str| TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some(url.to_owned()),
            ..TunerHostInfo::default()
        };
        mgr.save_tuner_host(save_tuner("http://tuner/playlist.m3u"))
            .await
            .expect("tuner");
        let provider_id = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider")
            .id
            .expect("provider id");
        mgr.refresh_guide().await.expect("refresh");

        // After the refresh: a third channel joins the playlist, a second
        // tuner is added, another tuner carries the same playlist again, and
        // one more cannot be read at all.
        {
            let mut sources = fetcher.0.lock().unwrap();
            sources.insert(
                "http://tuner/playlist.m3u".to_owned(),
                format!(
                    "{M3U}#EXTINF:-1 tvg-id=\"three.tv\" tvg-chno=\"3\",Channel Three\nhttp://tuner/three\n"
                ),
            );
            sources.insert(
                "http://tuner/other.m3u".to_owned(),
                // The same entry twice: one playlist's own repeats both stay.
                "#EXTM3U\n#EXTINF:-1 tvg-chno=\"9\",Channel Nine\nhttp://tuner/nine\n\
                 #EXTINF:-1 tvg-chno=\"9\",Channel Nine\nhttp://tuner/nine\n"
                    .to_owned(),
            );
            sources.insert("http://tuner/down.m3u".to_owned(), M3U.to_owned());
        }
        for url in [
            "http://tuner/other.m3u",
            "http://tuner/playlist.m3u",
            "http://tuner/down.m3u",
        ] {
            mgr.save_tuner_host(save_tuner(url)).await.expect("tuner");
        }
        // Saving reads the playlist; it goes down afterwards.
        fetcher.0.lock().unwrap().remove("http://tuner/down.m3u");

        let opts = mgr
            .get_channel_mapping_options(&provider_id)
            .await
            .expect("options");
        // In the order the tuners were added: the first playlist, then the
        // other one; the second tuner on the first playlist adds nothing.
        let names: Vec<_> = opts
            .tuner_channels
            .iter()
            .map(|c| c.name.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            [
                "1 Channel One",
                "2 Channel Two",
                "3 Channel Three",
                "9 Channel Nine",
                "9 Channel Nine"
            ]
        );

        // `IsListingProviderEnabledForTuner` filters after the de-dup: a
        // provider taking only the later of the two tuners on the same
        // playlist gets none of its channels, which the earlier one listed.
        let hosts = mgr.get_tuner_hosts().await.expect("hosts");
        let tuner_id = |url: &str, nth: usize| {
            hosts
                .iter()
                .filter(|h| h.url.as_deref() == Some(url))
                .nth(nth)
                .and_then(|h| h.id.clone())
                .expect("tuner id")
        };
        for (enabled, expected) in [
            (tuner_id("http://tuner/other.m3u", 0), 2),
            (tuner_id("http://tuner/playlist.m3u", 1), 0),
        ] {
            let narrow = mgr
                .save_listing_provider(
                    as_xmltv(ListingsProviderInfo {
                        path: Some("http://guide/xmltv.xml".to_owned()),
                        enable_all_tuners: false,
                        enabled_tuners: vec![Some(enabled)],
                        ..ListingsProviderInfo::default()
                    }),
                    false,
                    false,
                )
                .await
                .expect("provider")
                .id
                .expect("provider id");
            let opts = mgr
                .get_channel_mapping_options(&narrow)
                .await
                .expect("options");
            assert_eq!(opts.tuner_channels.len(), expected, "{opts:?}");
        }

        let three =
            crate::mapping::m3u_channel_id("http://tuner/playlist.m3u", "http://tuner/three");
        let row = mgr
            .set_channel_mapping(&provider_id, &three, "one.tv")
            .await
            .expect("map the new channel")
            .expect("a lineup channel");
        assert_eq!(row.name.as_deref(), Some("3 Channel Three"));
        assert_eq!(row.provider_channel_id.as_deref(), Some("one.tv"));
    }

    /// An HDHomeRun channel is mapped under the id its host mints,
    /// `hdhr_{GuideNumber}` (v12.4 `HdHomerunHost.GetChannelId`), never the M3U
    /// shape: the dialog lists it so, a mapping keyed on it (as Jellyfin saves
    /// one) applies, and the guide's airing is bound and keyed under it
    /// (`ListingsManager.GetProgramsAsync`'s `program.Id += "_" + channel.Id`).
    #[tokio::test]
    async fn hdhomerun_channels_map_under_their_hdhr_id() {
        let mut sources = hdhr_device();
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(hdhr_tuner()).await.expect("tuner");
        let provider_id = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider")
            .id
            .expect("provider id");
        mgr.refresh_guide().await.expect("refresh");

        let opts = mgr
            .get_channel_mapping_options(&provider_id)
            .await
            .expect("options");
        let ids: Vec<_> = opts
            .tuner_channels
            .iter()
            .map(|c| (c.id.as_deref(), c.name.as_deref()))
            .collect();
        assert_eq!(
            ids,
            [
                (Some("hdhr_4.1"), Some("4.1 WCMH-DT")),
                (Some("hdhr_4.2"), Some("4.2 MeTV"))
            ]
        );

        let row = mgr
            .set_channel_mapping(&provider_id, "hdhr_4.2", "one.tv")
            .await
            .expect("map")
            .expect("a lineup channel");
        assert_eq!(row.id.as_deref(), Some("hdhr_4.2"));
        assert_eq!(row.provider_channel_id.as_deref(), Some("one.tv"));

        mgr.refresh_guide().await.expect("queued refresh");
        let programs = crate::guide_repository::test_support::program_rows(&mgr.db)
            .await
            .expect("programmes");
        assert_eq!(programs.len(), 1, "{programs:?}");
        assert_eq!(
            Uuid::parse_str(&programs[0].channel_id).expect("channel guid"),
            super::internal_channel_id("hdhr_4.2")
        );
        let external = programs[0].external_id.as_deref().unwrap_or_default();
        assert!(external.ends_with("_hdhr_4.2"), "{external}");
    }

    /// A [`SourceFetcher`] that counts its fetches and fails while no body is
    /// set — a remote guide host that can go down.
    #[derive(Default)]
    struct CountingFetcher {
        body: std::sync::Mutex<Option<String>>,
        fetches: std::sync::atomic::AtomicUsize,
    }

    impl CountingFetcher {
        fn fetches(&self) -> usize {
            self.fetches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl SourceFetcher for CountingFetcher {
        async fn fetch(&self, url: &str) -> Result<String, ServiceError> {
            self.fetches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.body
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| ServiceError::Backend(format!("{url} is down")))
        }
    }

    /// A manager over `fetcher` with one saved remote XMLTV provider.
    async fn cached_guide_manager(
        fetcher: &Arc<CountingFetcher>,
    ) -> (FerrofinLiveTvManager, ListingsProviderInfo) {
        let mgr = manager_with_fetcher(Arc::clone(fetcher) as Arc<dyn SourceFetcher>).await;
        let provider = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider");
        (mgr, provider)
    }

    /// `XmlTvListingsProvider.GetXml`: within `_maxCacheAge` every reader —
    /// lineups, the mapping dialog, the guide refresh — shares one download.
    #[tokio::test]
    async fn guide_readers_share_one_download_within_the_cache_age() {
        let fetcher = Arc::new(CountingFetcher::default());
        *fetcher.body.lock().unwrap() = Some(XMLTV.to_owned());
        let (mgr, provider) = cached_guide_manager(&fetcher).await;
        let id = provider.id.clone().expect("id");

        for _ in 0..3 {
            let lineups = mgr
                .get_lineups(Some(&id), Some("xmltv"), None, None)
                .await
                .expect("lineups");
            assert_eq!(lineups.len(), 1);
        }
        mgr.refresh_guide().await.expect("refresh");
        assert_eq!(fetcher.fetches(), 1);

        // `SaveListingProvider` → `InvalidateListingsProviderCache`: the next
        // read downloads again, so a changed Path never serves the old guide.
        mgr.save_listing_provider(as_xmltv(provider), false, false)
            .await
            .expect("resave");
        mgr.get_lineups(Some(&id), Some("xmltv"), None, None)
            .await
            .expect("lineups after save");
        assert_eq!(fetcher.fetches(), 2);
    }

    /// `SetChannelMapping` saves the configuration without
    /// `InvalidateListingsProviderCache`, so mapping a channel reads the cached
    /// guide: no second download, and it works while the guide host is down.
    #[tokio::test]
    async fn a_channel_mapping_keeps_the_cached_guide() {
        let fetcher = Arc::new(CountingFetcher::default());
        *fetcher.body.lock().unwrap() = Some(XMLTV.to_owned());
        let (mgr, provider) = cached_guide_manager(&fetcher).await;
        let id = provider.id.expect("id");
        mgr.get_channel_mapping_options(&id).await.expect("options");
        assert_eq!(fetcher.fetches(), 1);

        *fetcher.body.lock().unwrap() = None;
        // No tuner lists the channel, so no row answers (the handler's 404),
        // which comes only after the guide's channels are read and the pair is
        // stored.
        assert!(matches!(
            mgr.set_channel_mapping(&id, "m3u_x", "one.tv").await,
            Ok(None)
        ));
        assert_eq!(fetcher.fetches(), 1);
    }

    /// A failed download falls back to the previous document, and a remote
    /// path that failed is not retried within `_maxCacheAge`.
    #[tokio::test]
    async fn a_failed_download_falls_back_and_is_not_retried() {
        let fetcher = Arc::new(CountingFetcher::default());
        *fetcher.body.lock().unwrap() = Some(XMLTV.to_owned());
        let (mgr, provider) = cached_guide_manager(&fetcher).await;
        mgr.xmltv.get_xml(&provider).await.expect("first download");

        // Age the cached file past `_maxCacheAge`, then take the host down.
        let cache_file = mgr
            .xmltv
            .cache_file_for_test(provider.id.as_deref().expect("id"));
        let stale = std::time::SystemTime::now() - std::time::Duration::from_hours(2);
        std::fs::File::options()
            .write(true)
            .open(&cache_file)
            .expect("cache file")
            .set_modified(stale)
            .expect("age");
        *fetcher.body.lock().unwrap() = None;

        assert_eq!(
            mgr.xmltv
                .get_xml(&provider)
                .await
                .expect("fallback")
                .text_for_test(),
            XMLTV
        );
        assert_eq!(
            mgr.xmltv
                .get_xml(&provider)
                .await
                .expect("backoff")
                .text_for_test(),
            XMLTV
        );
        assert_eq!(fetcher.fetches(), 2, "the failed path is not retried");

        // With no cached copy the recent failure is an error, still unfetched.
        std::fs::remove_file(&cache_file).expect("remove");
        assert!(matches!(
            mgr.xmltv.get_xml(&provider).await,
            Err(ServiceError::Backend(_))
        ));
        assert_eq!(fetcher.fetches(), 2);

        // Saving the provider is an explicit retry (`Validate`).
        *fetcher.body.lock().unwrap() = Some(XMLTV.to_owned());
        let provider = mgr
            .save_listing_provider(as_xmltv(provider), false, false)
            .await
            .expect("resave");
        assert_eq!(
            mgr.xmltv
                .get_xml(&provider)
                .await
                .expect("retried")
                .text_for_test(),
            XMLTV
        );
        assert_eq!(fetcher.fetches(), 3);
    }

    /// `UnzipIfNeededAndCopy` throws on an empty document: it never replaces
    /// the cached copy, and it counts as a failed download.
    #[tokio::test]
    async fn an_empty_download_keeps_the_previous_document() {
        let fetcher = Arc::new(CountingFetcher::default());
        *fetcher.body.lock().unwrap() = Some(XMLTV.to_owned());
        let (mgr, provider) = cached_guide_manager(&fetcher).await;
        mgr.xmltv.get_xml(&provider).await.expect("first download");
        let cache_file = mgr
            .xmltv
            .cache_file_for_test(provider.id.as_deref().expect("id"));
        std::fs::File::options()
            .write(true)
            .open(&cache_file)
            .expect("cache file")
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(2))
            .expect("age");

        *fetcher.body.lock().unwrap() = Some(String::new());
        assert_eq!(
            mgr.xmltv
                .get_xml(&provider)
                .await
                .expect("fallback")
                .text_for_test(),
            XMLTV
        );
        assert_eq!(std::fs::read_to_string(&cache_file).expect("kept"), XMLTV);
        mgr.xmltv.get_xml(&provider).await.expect("backoff");
        assert_eq!(
            fetcher.fetches(),
            2,
            "the empty download counts as a failure"
        );
    }

    #[tokio::test]
    async fn lineups_are_the_guide_channels_and_need_a_resolvable_provider() {
        let (mgr, _tuner_id, provider_id) = mapping_manager().await;
        let lineups = mgr
            .get_lineups(Some(&provider_id), Some("xmltv"), None, None)
            .await
            .expect("lineups");
        assert_eq!(lineups.len(), 1);
        assert_eq!(lineups[0].id.as_deref(), Some("one.tv"));
        assert_eq!(lineups[0].name.as_deref(), Some("Channel One"));

        // `GetProvider(null)`/`FirstOrDefault(...) ?? throw` — 404, not 200 [].
        for args in [
            (None, None),
            (None, Some("xmltv")),
            (None, Some("bogus")),
            (Some("nope"), Some("xmltv")),
        ] {
            assert!(
                matches!(
                    mgr.get_lineups(args.0, args.1, None, None).await,
                    Err(ServiceError::NotFound(_))
                ),
                "{args:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_wedged_source_does_not_hold_the_guide_lock() {
        // `guide_lock` serializes the WRITE half only. Held across the fetches,
        // one unreachable tuner URL would park the lock forever and every later
        // refresh — scheduled or queued by a configuration write — would stall
        // behind it. Two concurrent refreshes must therefore BOTH reach their
        // fetch, even though neither can ever finish.
        let entered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mgr = manager_with_fetcher(std::sync::Arc::new(HangingFetcher(entered.clone()))).await;
        // Stored directly: `save_tuner_host` opens the playlist first
        // (`M3UTunerHost.Validate`), and this source never answers.
        let tuner = TunerHostInfo {
            id: Some("wedged".to_owned()),
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        };
        mgr.db
            .upsert_live_tv_tuner_host(
                "wedged",
                "http://tuner/playlist.m3u",
                "m3u",
                &serde_json::to_string(&tuner).expect("json"),
            )
            .await
            .expect("tuner");

        let both = async { tokio::join!(mgr.refresh_guide(), mgr.refresh_guide()) };
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), both)
                .await
                .is_err(),
            "the fetcher never answers, so neither refresh can complete"
        );
        assert_eq!(
            entered.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the second refresh must reach its fetch while the first is still in flight"
        );
    }

    #[tokio::test]
    async fn refresh_guide_drops_listings_the_pass_did_not_re_emit() {
        let (mgr, _tuner_id, provider_id) = mapping_manager().await;
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );

        // `GuideManager.CleanDatabase`: with the listings provider gone, the
        // refresh re-emits nothing and the guide drains — while the tuner's
        // channels, which belong to the tuner host, survive.
        mgr.delete_listing_provider(&provider_id)
            .await
            .expect("delete");
        mgr.refresh_guide().await.expect("refresh");
        let found = crate::guide_repository::all_program_ids(&mgr.db)
            .await
            .expect("ids");
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            crate::guide_repository::channel_rows(
                &mgr.db,
                &LiveTvChannelQuery::default(),
                None,
                false
            )
            .await
            .expect("channels")
            .len(),
            2
        );
    }

    #[tokio::test]
    async fn a_channel_dropped_from_the_playlist_is_pruned_with_its_airings() {
        // `CleanDatabase(newChannelIdList, [LiveTvChannel], …)`. The refresh
        // UPSERTS the lineup rather than deleting it first — deleting would
        // cascade every airing away for the duration of the pass, so a client
        // reading the guide mid-refresh would see it empty — and the channels
        // the pass did not re-emit are removed here instead.
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        // `dated`, not the literal fixture: the refresh ingests only
        // `[now - 1h, now - 1h + GuideDays)`, so a fixture pinned to a calendar
        // date silently empties itself once that date rolls past.
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let fetcher = Arc::new(SwappableFetcher(std::sync::Mutex::new(sources)));
        let db = ferrofin_db::test_support::test_db().await;
        let mgr = FerrofinLiveTvManager::new(
            db,
            Arc::clone(&fetcher) as Arc<dyn SourceFetcher>,
            "srv".to_owned(),
            std::env::temp_dir().join("ferrofin-livetv-manager-tests"),
        )
        .with_dto(Arc::new(FakeDto));
        mgr.save_tuner_host(TunerHostInfo {
            // `SaveTunerHost` resolves the host by `Type` first and 404s when nothing
            // claims it (v10.11.8 TunerHostManager.cs:60-69), so the fixture names the
            // M3U host this playlist belongs to.
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");
        let before = crate::guide_repository::channel_rows(
            &mgr.db,
            &LiveTvChannelQuery::default(),
            None,
            false,
        )
        .await
        .expect("channels");
        assert_eq!(before.len(), 2);
        let kept_id = before[0].id.clone();
        let found = crate::guide_repository::all_program_ids(&mgr.db)
            .await
            .expect("ids");
        assert!(!found.is_empty(), "{found:?}");

        // The playlist now carries only the first channel; the second must go.
        fetcher.0.lock().unwrap().insert(
            "http://tuner/playlist.m3u".to_owned(),
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"one.tv\" tvg-chno=\"1\",Channel One\nhttp://tuner/one\n"
                .to_owned(),
        );
        mgr.refresh_guide().await.expect("refresh2");

        let after = crate::guide_repository::channel_rows(
            &mgr.db,
            &LiveTvChannelQuery::default(),
            None,
            false,
        )
        .await
        .expect("channels2");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, kept_id, "the surviving channel keeps its id");
    }

    /// Jellyfin 12.1's `hasErrors` rule (`GuideManager.RefreshGuide`,
    /// `cleanDatabase &= !hasErrors`): a guide body that is empty or not a
    /// readable XMLTV document is a listings error, so the stored airings stay
    /// and the provider writes nothing. A well-formed guide with no programmes
    /// is not an error and still prunes. With no cached copy left, an empty
    /// body fails as a download (`UnzipIfNeededAndCopy`) before it is parsed.
    #[rstest::rstest]
    #[case::empty("", 1)]
    #[case::whitespace("  \n", 1)]
    #[case::truncated_mid_tag(
        "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel><programme start=\"2026",
        1
    )]
    #[case::truncated_after_channels(
        "<tv><channel id=\"one.tv\"><display-name>Channel One</display-name></channel>",
        1
    )]
    #[case::html_page(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>503</title></head><body>Down<br>for maintenance</body></html>",
        1
    )]
    #[case::well_formed_empty("<tv></tv>", 0)]
    // `ReadToDescendant("tv")` finds no `<tv>` in a well-formed page, so the
    // provider reads as an empty guide and drains, as upstream's does.
    #[case::well_formed_xhtml_page(
        "<!DOCTYPE html><html><head><title>503</title></head><body>Down for maintenance</body></html>",
        0
    )]
    #[tokio::test]
    async fn an_unreadable_guide_body_keeps_the_stored_guide(
        #[case] body: &str,
        #[case] programs_after: usize,
    ) {
        let mut sources = HashMap::new();
        sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
        sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
        let fetcher = Arc::new(SwappableFetcher(std::sync::Mutex::new(sources)));
        let mgr = manager_with_fetcher(Arc::clone(&fetcher) as Arc<dyn SourceFetcher>).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        let provider_id = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some("http://guide/xmltv.xml".to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider")
            .id
            .expect("provider id");
        mgr.refresh_guide().await.expect("refresh");
        let count = || async {
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len()
        };
        assert_eq!(count().await, 1);

        fetcher
            .0
            .lock()
            .unwrap()
            .insert("http://guide/xmltv.xml".to_owned(), body.to_owned());
        // The first refresh cached the document for `MAX_CACHE_AGE`; drop it, as
        // saving the provider does, so the second refresh downloads the new body.
        mgr.xmltv.invalidate(&provider_id).await;
        mgr.refresh_guide().await.expect("refresh2");
        assert_eq!(count().await, programs_after);
        assert_eq!(
            crate::guide_repository::channel_rows(
                &mgr.db,
                &LiveTvChannelQuery::default(),
                None,
                false
            )
            .await
            .expect("channels")
            .len(),
            2,
            "the tuner lineup is untouched by the guide's state"
        );
        // Upstream's `GetChannels` throws on a bad document, so the mapping
        // dialog errors instead of listing no guide channels.
        let unreadable = programs_after == 1;
        assert_eq!(
            mgr.get_channel_mapping_options(&provider_id).await.is_err(),
            unreadable
        );
    }

    /// `ListingsManager.GetEpgChannelFromTunerChannel`'s number arm: a tuner
    /// channel numbered `4.1` binds to the guide channel whose display-names
    /// carry `4.1`, though its id (`I4.1.12345.zap2it.com`) and name differ.
    #[tokio::test]
    async fn a_tuner_channel_binds_to_the_guide_by_display_name_number() {
        let mut sources = HashMap::new();
        sources.insert(
            "http://tuner/playlist.m3u".to_owned(),
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"nomatch\" tvg-chno=\"4.1\",WNBC-HD\nhttp://tuner/wnbc\n"
                .to_owned(),
        );
        sources.insert(
            "http://guide/xmltv.xml".to_owned(),
            dated(
                "<tv><channel id=\"I4.1.12345.zap2it.com\">\
                 <display-name>4.1 WNBC</display-name><display-name>4.1</display-name>\
                 <display-name>WNBC</display-name></channel>\
                 <programme start=\"20260725060000 +0000\" stop=\"20260725070000 +0000\" \
                 channel=\"I4.1.12345.zap2it.com\"><title>Today</title></programme></tv>",
            ),
        );
        let mgr = manager_with(FakeFetcher(sources)).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/xmltv.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("provider");
        mgr.refresh_guide().await.expect("refresh");
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1,
            "the airing binds to the tuner channel by number"
        );
    }

    #[tokio::test]
    async fn a_failed_fetch_never_empties_the_guide() {
        let (mgr, _tuner_id, _provider_id) = mapping_manager().await;
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );

        // A provider whose document cannot be read is the C# catch that sets
        // `cleanDatabase = false`: the pass re-emits nothing for it, and the
        // cache must NOT be taken as authoritative.
        mgr.save_listing_provider(
            as_xmltv(ListingsProviderInfo {
                path: Some("http://guide/offline.xml".to_owned()),
                ..ListingsProviderInfo::default()
            }),
            false,
            false,
        )
        .await
        .expect("second provider");
        mgr.refresh_guide().await.expect("refresh");
        assert_eq!(
            crate::guide_repository::all_program_ids(&mgr.db)
                .await
                .expect("ids")
                .len(),
            1
        );
    }

    /// Log lines written while a [`CapturedLogs::install`] guard is held.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        /// Captures this thread's events at every level until the guard drops.
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(self.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            )
        }

        /// Everything captured so far.
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }

        /// The captured lines logged at `level` (`"WARN"`, `"DEBUG"`, …) that
        /// mention `needle`.
        fn lines_at(&self, level: &str, needle: &str) -> Vec<String> {
            self.text()
                .lines()
                .filter(|line| line.contains(&format!(" {level} ")) && line.contains(needle))
                .map(str::to_owned)
                .collect()
        }

        /// No captured line shows any of [`SOURCE_ACCOUNT`].
        #[track_caller]
        fn assert_no_source_account(&self) {
            let text = self.text();
            for secret in SOURCE_ACCOUNT {
                assert!(!text.contains(secret), "{secret} logged:\n{text}");
            }
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// What [`credentialed_source`] puts in a URL. No log line shows any of it.
    const SOURCE_ACCOUNT: [&str; 4] = ["acct-user", "info-secret", "path-secret", "query-secret"];

    /// Where [`credentialed_source`] points: port 0 refuses every connection.
    const SOURCE_HOST: &str = "http://127.0.0.1:0";

    /// A source at [`SOURCE_HOST`] with the account in its userinfo, path and
    /// query.
    fn credentialed_source() -> String {
        "http://acct-user:info-secret@127.0.0.1:0/live/acct-user/path-secret/source\
         ?username=acct-user&password=query-secret"
            .to_owned()
    }

    /// Answers `body` until `down` is set, then fails as the real fetcher does.
    #[derive(Default)]
    struct SourceGoesDown {
        body: String,
        down: std::sync::atomic::AtomicBool,
        real: crate::fetch::ReqwestFetcher,
    }

    impl SourceGoesDown {
        fn answering(body: &str) -> Arc<Self> {
            Arc::new(Self {
                body: body.to_owned(),
                ..Self::default()
            })
        }

        fn go_down(&self) {
            self.down.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl SourceFetcher for SourceGoesDown {
        async fn fetch(&self, url: &str) -> Result<String, ServiceError> {
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                self.real.fetch(url).await
            } else {
                Ok(self.body.clone())
            }
        }
    }

    /// A manager over `fetcher` with `url` saved as an XMLTV provider.
    async fn manager_with_guide_source(
        fetcher: &Arc<SourceGoesDown>,
        url: &str,
    ) -> (FerrofinLiveTvManager, ListingsProviderInfo) {
        let mgr = manager_with_fetcher(Arc::clone(fetcher) as Arc<dyn SourceFetcher>).await;
        let provider = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some(url.to_owned()),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect("provider");
        (mgr, provider)
    }

    /// A failed tuner and a failed guide name themselves by id and host, and
    /// neither the fields nor the error text show the account in the URL.
    #[tokio::test]
    async fn a_failed_refresh_logs_the_sources_by_id_and_host_without_their_account() {
        let url = credentialed_source();
        let fetcher = SourceGoesDown::answering("#EXTM3U\n");
        let (mgr, provider) = manager_with_guide_source(&fetcher, &url).await;
        let tuner = mgr
            .save_tuner_host(TunerHostInfo {
                type_: Some("m3u".to_owned()),
                url: Some(url.clone()),
                ..TunerHostInfo::default()
            })
            .await
            .expect("tuner");
        fetcher.go_down();

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.refresh_guide().await.expect("refresh");
        }

        logs.assert_no_source_account();
        let failed = logs.lines_at("WARN", "tuner lineup fetch failed");
        assert_eq!(failed.len(), 1, "{}", logs.text());
        assert!(
            failed[0].contains(tuner.id.as_deref().expect("id")) && failed[0].contains(SOURCE_HOST),
            "{failed:?}"
        );
        let failed = logs.lines_at("WARN", "guide fetch failed");
        assert_eq!(failed.len(), 1, "{}", logs.text());
        assert!(
            failed[0].contains(provider.id.as_deref().expect("id"))
                && failed[0].contains(SOURCE_HOST),
            "{failed:?}"
        );
    }

    /// `GetApiUrl` adds the scheme an HDHomeRun tuner's `Url` leaves out, so
    /// the stored value is a URL however it reads. The row is stored directly:
    /// saving it would leave the device's answer cached, and this refresh
    /// starts cold, as after a restart, so it asks the device.
    #[tokio::test]
    async fn a_failed_hdhomerun_tuner_with_no_scheme_logs_only_its_host() {
        let mgr = manager_with_fetcher(Arc::new(crate::fetch::ReqwestFetcher::new())).await;
        let id = Uuid::new_v4().simple().to_string();
        let url = "acct-user:info-secret@127.0.0.1:0/path-secret";
        let tuner = TunerHostInfo {
            id: Some(id.clone()),
            type_: Some("hdhomerun".to_owned()),
            url: Some(url.to_owned()),
            ..TunerHostInfo::default()
        };
        let data = serde_json::to_string(&tuner).expect("json");
        crate::guide_repository::store_tuner_host(&mgr.db, None, &id, url, "hdhomerun", &data)
            .await
            .expect("store");

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.refresh_guide().await.expect("refresh");
        }

        logs.assert_no_source_account();
        let failed = logs.lines_at("WARN", "tuner lineup fetch failed");
        assert_eq!(failed.len(), 1, "{}", logs.text());
        assert!(
            failed[0].contains(&id) && failed[0].contains(SOURCE_HOST),
            "{failed:?}"
        );
    }

    /// A download that fails with a cached copy to fall back to warns and goes on.
    #[tokio::test]
    async fn a_guide_falling_back_to_its_cached_copy_logs_no_account() {
        let url = credentialed_source();
        let fetcher = SourceGoesDown::answering(XMLTV);
        let (mgr, provider) = manager_with_guide_source(&fetcher, &url).await;
        mgr.xmltv.get_xml(&provider).await.expect("first download");
        let cache_file = mgr
            .xmltv
            .cache_file_for_test(provider.id.as_deref().expect("id"));
        std::fs::File::options()
            .write(true)
            .open(&cache_file)
            .expect("cache file")
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(2))
            .expect("age");
        fetcher.go_down();

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.xmltv.get_xml(&provider).await.expect("fallback");
        }

        logs.assert_no_source_account();
        let warned = logs.lines_at("WARN", "using the previously downloaded file");
        assert_eq!(warned.len(), 1, "{}", logs.text());
        assert!(warned[0].contains(SOURCE_HOST), "{warned:?}");
    }

    /// An unreadable guide is a listings error in both its readers: the refresh
    /// logs it and the mapping dialog answers it.
    #[tokio::test]
    async fn an_unreadable_guide_is_reported_without_its_account() {
        let url = credentialed_source();
        let fetcher = SourceGoesDown::answering("<tv><channel id=\"one\"");
        let (mgr, provider) = manager_with_guide_source(&fetcher, &url).await;

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.refresh_guide().await.expect("refresh");
        }

        logs.assert_no_source_account();
        let warned = logs.lines_at("WARN", "guide document unreadable");
        assert_eq!(warned.len(), 1, "{}", logs.text());
        assert!(
            warned[0].contains(provider.id.as_deref().expect("id"))
                && warned[0].contains(SOURCE_HOST),
            "{warned:?}"
        );
        let error = mgr
            .provider_channels(&provider)
            .await
            .expect_err("unreadable");
        let text = error.to_string();
        assert!(text.contains(SOURCE_HOST), "{text}");
        for secret in SOURCE_ACCOUNT {
            assert!(!text.contains(secret), "{text}");
        }
    }

    /// A rejected M3U line is the playlist's own text: `/live/<user>/<pass>/1.ts`
    /// is shaped like a path and is not one, so the channel's name stands for it.
    #[tokio::test]
    async fn a_rejected_m3u_line_is_logged_by_its_channel_name() {
        let fetcher = SourceGoesDown::answering(
            "#EXTM3U\n#EXTINF:-1,Rejected\n/live/acct-user/path-secret/1.ts\n",
        );
        let mgr = manager_with_fetcher(Arc::clone(&fetcher) as Arc<dyn SourceFetcher>).await;
        mgr.save_tuner_host(TunerHostInfo {
            type_: Some("m3u".to_owned()),
            url: Some("http://tuner/playlist.m3u".to_owned()),
            ..TunerHostInfo::default()
        })
        .await
        .expect("tuner");

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.refresh_guide().await.expect("refresh");
        }

        logs.assert_no_source_account();
        assert_eq!(
            logs.lines_at("DEBUG", "\"Rejected\"").len(),
            1,
            "{}",
            logs.text()
        );
    }

    /// Discovery logs what a device said about itself, which it can say anything in.
    #[tokio::test]
    async fn a_discovered_device_is_logged_by_its_host() {
        let mgr = manager_with(FakeFetcher(HashMap::new()))
            .await
            .with_tuner_hosts(vec![Arc::new(DiscoveringHost(vec![TunerHostInfo {
                type_: Some("discovering".to_owned()),
                url: Some(credentialed_source()),
                ..TunerHostInfo::default()
            }]))]);

        let logs = CapturedLogs::default();
        {
            let _guard = logs.install();
            mgr.discover_tuners(0, false).await.expect("discover");
        }

        logs.assert_no_source_account();
        assert_eq!(
            logs.lines_at("INFO", "discovered a tuner device").len(),
            1,
            "{}",
            logs.text()
        );
    }

    /// A `404` body is surfaced to the caller, and a `Path` with a scheme
    /// `is_http` does not know is judged a missing file.
    #[tokio::test]
    async fn a_guide_path_that_is_no_file_is_refused_without_its_account() {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;

        let error = mgr
            .save_listing_provider(
                as_xmltv(ListingsProviderInfo {
                    path: Some(
                        "rtsp://acct-user:info-secret@guide.example/path-secret/guide.xml"
                            .to_owned(),
                    ),
                    ..ListingsProviderInfo::default()
                }),
                false,
                false,
            )
            .await
            .expect_err("no such file");

        assert!(matches!(error, ServiceError::NotFound(_)), "{error:?}");
        let text = error.to_string();
        assert!(text.contains("rtsp://guide.example"), "{text}");
        for secret in SOURCE_ACCOUNT {
            assert!(!text.contains(secret), "{text}");
        }
    }

    /// A stored timer for an hour-long programme an hour from now, by id.
    async fn stored_fire_test_timer(mgr: &FerrofinLiveTvManager) -> (String, TimerInfoDto) {
        let id = Uuid::new_v4().simple().to_string();
        let start = Utc::now() + chrono::Duration::hours(1);
        let timer = TimerInfoDto {
            base: BaseTimerInfoDto {
                id: Some(id.clone()),
                channel_id: Uuid::new_v4(),
                name: Some("fire test".to_owned()),
                start_date: start,
                end_date: start + chrono::Duration::hours(1),
                ..BaseTimerInfoDto::default()
            },
            ..TimerInfoDto::default()
        };
        mgr.persist_timer(&timer).await.expect("seed timer");
        (id, timer)
    }

    /// Hides (or restores) the timers table, so a timer read fails with the
    /// pool still open: what a busy or I/O error looks like to the fire path.
    async fn hide_timers_table(mgr: &FerrofinLiveTvManager, hidden: bool) {
        crate::dvr_repository::test_support::set_timers_table_hidden(&mgr.db, hidden).await;
    }

    /// The fire path's failed reads so far for `id`.
    fn read_retries_of(mgr: &FerrofinLiveTvManager, id: &str) -> Option<u32> {
        mgr.read_retry_counts_lock().get(id).copied()
    }

    /// The capture retries so far for `id`.
    fn capture_retries_of(mgr: &FerrofinLiveTvManager, id: &str) -> Option<u32> {
        mgr.retry_counts.lock().unwrap().get(id).copied()
    }

    /// A timer whose row cannot be read when it fires (the pool still open) is
    /// not dropped: it warns and is armed again after `RETRY_INTERVAL_SECONDS`.
    /// The failed reads are counted apart from the capture retries, and a good
    /// read clears them.
    #[tokio::test]
    async fn fired_timer_unreadable_row_retries() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            hide_timers_table(&mgr, true).await;
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);

            assert_eq!(
                logs.lines_at("WARN", &id).len(),
                1,
                "one warn naming the timer"
            );
            assert!(
                mgr.armed_timers_lock().contains_key(&id),
                "the fire is retried"
            );
            assert_eq!(read_retries_of(&mgr, &id), Some(1));
            assert_eq!(capture_retries_of(&mgr, &id), None, "not a capture retry");

            // The retry reads the row; its capture then fails (the channel is
            // in no lineup), which is the capture budget's business alone.
            hide_timers_table(&mgr, false).await;
            mgr.on_timer_fired(id.clone()).await;
            assert_eq!(read_retries_of(&mgr, &id), None, "a good read clears it");
            assert_eq!(capture_retries_of(&mgr, &id), Some(1));
        })
        .await
        .expect("test timed out");
    }

    /// A fire of a timer whose capture another fire is still starting (a fired
    /// timer has no arm, so a guide refresh re-arms it and it fires again)
    /// stands down before it opens anything, as upstream's "already in
    /// progress" skip does; once that fire is done, the timer captures again.
    #[tokio::test]
    async fn a_second_fire_while_the_capture_starts_stands_down() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            let starting = super::FiringClaim::take(&mgr.firing, &id).expect("first claim");
            assert!(
                super::FiringClaim::take(&mgr.firing, &id).is_none(),
                "one claim per timer"
            );
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);
            assert_eq!(
                logs.lines_at("INFO", &id)
                    .iter()
                    .filter(|line| line.contains("already in progress"))
                    .count(),
                1
            );
            assert_eq!(capture_retries_of(&mgr, &id), None, "nothing was opened");

            // The first fire is done: the next one tries the capture (which
            // fails here, the channel being in no lineup).
            drop(starting);
            mgr.on_timer_fired(id.clone()).await;
            assert_eq!(capture_retries_of(&mgr, &id), Some(1));
            assert!(
                super::FiringClaim::take(&mgr.firing, &id).is_some(),
                "a finished fire releases its claim"
            );
        })
        .await
        .expect("test timed out");
    }

    /// A timer armed again while its read was failing (an edit, a guide
    /// refresh) keeps that arm: the retry neither replaces nor cancels it.
    #[tokio::test]
    async fn fired_timer_rearmed_meanwhile_is_not_retried() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, timer) = stored_fire_test_timer(&mgr).await;
            mgr.arm_timer(&timer);
            let arm = Arc::clone(&mgr.armed_timers_lock()[&id]);
            hide_timers_table(&mgr, true).await;
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);

            assert!(logs.lines_at("WARN", &id).is_empty(), "no retry warn");
            assert!(
                Arc::ptr_eq(&mgr.armed_timers_lock()[&id], &arm),
                "the new arm stands"
            );
            assert!(
                !arm.load(std::sync::atomic::Ordering::SeqCst),
                "and is live"
            );
            assert_eq!(read_retries_of(&mgr, &id), None);
        })
        .await
        .expect("test timed out");
    }

    /// Once the read budget is spent the miss is an `error`, nothing is armed,
    /// and the row stays for the next boot to re-arm.
    #[tokio::test]
    async fn fired_timer_retry_budget_exhausted() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            mgr.read_retry_counts_lock()
                .insert(id.clone(), crate::dvr::MAX_RETRY_COUNT);
            hide_timers_table(&mgr, true).await;
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);

            let errors = logs.lines_at("ERROR", &id);
            assert_eq!(errors.len(), 1, "one error naming the timer");
            assert!(errors[0].contains("recording is missed"), "{errors:?}");
            assert!(!mgr.armed_timers_lock().contains_key(&id), "nothing armed");
            assert_eq!(read_retries_of(&mgr, &id), None, "the budget is cleared");
            hide_timers_table(&mgr, false).await;
            assert!(
                mgr.get_timer(&id).await.expect("read").is_some(),
                "the row is kept"
            );
        })
        .await
        .expect("test timed out");
    }

    /// A fired timer whose row no longer parses says so at fire time, even
    /// when a list read has already spent that row's once-only warning.
    #[tokio::test]
    async fn fired_timer_unparseable_row_warns_at_fire_time() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            crate::dvr_repository::test_support::corrupt_timer_data(&mgr.db, &id)
                .await
                .expect("corrupt");
            let all_timers = mgr.all_timers().await.expect("list");
            assert!(all_timers.is_empty(), "{all_timers:?}");
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);

            let warns = logs.lines_at("WARN", &id);
            assert_eq!(warns.len(), 1, "{warns:?}");
            assert!(warns[0].contains("recording is missed"), "{warns:?}");
            assert!(!mgr.armed_timers_lock().contains_key(&id), "nothing armed");
            assert_eq!(read_retries_of(&mgr, &id), None, "not retried");
        })
        .await
        .expect("test timed out");
    }

    /// Cancelling or deleting a timer forgets its retry counts.
    #[tokio::test]
    async fn cancelled_timer_forgets_its_retries() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            mgr.read_retry_counts_lock().insert(id.clone(), 3);
            mgr.retry_counts.lock().unwrap().insert(id.clone(), 2);

            mgr.cancel_timer(&id).await.expect("cancel");

            assert_eq!(read_retries_of(&mgr, &id), None);
            assert_eq!(capture_retries_of(&mgr, &id), None);
        })
        .await
        .expect("test timed out");
    }

    /// How many times `id` has fired on a manager whose pool is closed: each
    /// fire ends at once at its "fired after its server stopped" line, so a
    /// fire is countable without the database I/O a paused clock would race.
    fn fires_of(logs: &CapturedLogs, id: &str) -> usize {
        logs.lines_at("DEBUG", id)
            .iter()
            .filter(|line| line.contains("fired after its server stopped"))
            .count()
    }

    /// A manager whose pool is closed, for the paused-clock fire tests.
    async fn manager_with_closed_pool() -> FerrofinLiveTvManager {
        let mgr = manager_with(FakeFetcher(HashMap::new())).await;
        mgr.db.close().await;
        mgr
    }

    /// A pending fire superseded before it is due never runs and never takes
    /// out the arm that superseded it, whether that arm cancelled it (a
    /// re-arm) or not (a registration racing it); the live arm fires once.
    #[tokio::test]
    async fn a_superseded_fire_task_neither_fires_nor_disarms() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let mgr = tokio::time::timeout(Duration::from_secs(60), manager_with_closed_pool())
            .await
            .expect("setup timed out");
        // Paused only now: the database work above must not race a paused clock.
        tokio::time::pause();
        let logs = CapturedLogs::default();
        let guard = logs.install();
        tokio::time::timeout(Duration::from_secs(600), async {
            let rearmed = "rearmed".to_owned();
            mgr.schedule_fire(rearmed.clone(), Duration::from_secs(5));
            let stale = Arc::clone(&mgr.armed_timers_lock()[&rearmed]);
            mgr.schedule_fire(rearmed.clone(), Duration::from_secs(10));
            let fresh = Arc::clone(&mgr.armed_timers_lock()[&rearmed]);
            assert!(stale.load(Ordering::SeqCst), "the re-arm cancels the first");

            let raced = "raced".to_owned();
            mgr.schedule_fire(raced.clone(), Duration::from_secs(5));
            let foreign = Arc::new(AtomicBool::new(false));
            mgr.armed_timers_lock()
                .insert(raced.clone(), Arc::clone(&foreign));

            // Past both stale deadlines.
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(
                fires_of(&logs, &rearmed),
                0,
                "the cancelled task did not fire"
            );
            assert_eq!(fires_of(&logs, &raced), 0, "nor did the superseded one");
            assert!(Arc::ptr_eq(&mgr.armed_timers_lock()[&rearmed], &fresh));
            assert!(
                Arc::ptr_eq(&mgr.armed_timers_lock()[&raced], &foreign),
                "the newer arm is left in place"
            );

            // Past the live deadline.
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(fires_of(&logs, &rearmed), 1, "the live arm fires once");
            assert!(
                !mgr.armed_timers_lock().contains_key(&rearmed),
                "and takes its own arm out"
            );
        })
        .await
        .expect("test timed out");
        drop(guard);
    }

    /// A fire, and the capture it runs, log in a `dvr_recording` root span
    /// naming the timer and the trigger, even when the timer was armed inside
    /// a request (LOGGING.md, rules 3 and 4).
    #[tokio::test]
    async fn a_fire_logs_in_a_root_span_naming_its_timer() {
        use std::time::Duration;
        let mgr = tokio::time::timeout(Duration::from_secs(60), manager_with_closed_pool())
            .await
            .expect("setup timed out");
        let logs = CapturedLogs::default();
        let guard = logs.install();
        tracing::info_span!("request")
            .in_scope(|| mgr.schedule_fire("spanned".to_owned(), Duration::ZERO));
        tokio::time::timeout(Duration::from_secs(60), async {
            while fires_of(&logs, "spanned") == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the timer never fired");
        drop(guard);
        let lines = logs.lines_at("DEBUG", "fired after its server stopped");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(r#" dvr_recording{timer_id=spanned trigger="schedule"}: "#),
            "{}",
            lines[0]
        );
        assert!(
            !lines[0].contains("request"),
            "not the request's child: {}",
            lines[0]
        );
    }

    /// A scheduled read retry really fires through its task, once,
    /// `RETRY_INTERVAL_SECONDS` after the failed read.
    #[tokio::test]
    async fn a_read_retry_fires_after_the_retry_interval() {
        use std::time::Duration;
        let interval = Duration::from_secs(crate::dvr::RETRY_INTERVAL_SECONDS.unsigned_abs());
        let (mgr, id) = tokio::time::timeout(Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            hide_timers_table(&mgr, true).await;
            mgr.on_timer_fired(id.clone()).await;
            assert_eq!(read_retries_of(&mgr, &id), Some(1));
            // The retry then meets a closed pool, which ends it at once.
            mgr.db.close().await;
            (mgr, id)
        })
        .await
        .expect("setup timed out");
        tokio::time::pause();
        let logs = CapturedLogs::default();
        let guard = logs.install();
        tokio::time::timeout(Duration::from_secs(600), async {
            tokio::time::sleep(interval.saturating_sub(Duration::from_secs(1))).await;
            assert_eq!(fires_of(&logs, &id), 0, "not yet");
            assert!(mgr.armed_timers_lock().contains_key(&id));

            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(fires_of(&logs, &id), 1, "the retry fired");
            assert!(!mgr.armed_timers_lock().contains_key(&id));
        })
        .await
        .expect("test timed out");
        drop(guard);
    }

    /// A timer of a host whose database has been closed (an in-process restart
    /// tore it down; the new host re-armed its own) is ignored without noise
    /// and never retried, so it cannot record twice.
    #[tokio::test]
    async fn fired_timer_after_db_closed_is_ignored() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, _) = stored_fire_test_timer(&mgr).await;
            mgr.db.close().await;
            let logs = CapturedLogs::default();
            let guard = logs.install();

            mgr.on_timer_fired(id.clone()).await;
            drop(guard);

            assert!(logs.lines_at("WARN", "").is_empty(), "no warn");
            assert!(logs.lines_at("ERROR", "").is_empty(), "no error");
            assert_eq!(logs.lines_at("DEBUG", &id).len(), 1, "a debug line only");
            assert!(!mgr.armed_timers_lock().contains_key(&id), "nothing armed");
            assert_eq!(read_retries_of(&mgr, &id), None);
        })
        .await
        .expect("test timed out");
    }

    /// A stored row that no longer parses is skipped with a `warn` naming its
    /// table and id the first time it is read, and at `debug` while it stays
    /// broken (the readers run per request). Once it reads again, breaking it
    /// again is news.
    #[tokio::test]
    async fn stored_row_unparseable_is_logged_once() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mgr = manager_with(FakeFetcher(HashMap::new())).await;
            let (id, timer) = stored_fire_test_timer(&mgr).await;
            let corrupt = || async {
                crate::dvr_repository::test_support::corrupt_timer_data(&mgr.db, &id)
                    .await
                    .expect("corrupt");
            };
            corrupt().await;
            let logs = CapturedLogs::default();
            let guard = logs.install();

            let all_timers = mgr.all_timers().await.expect("list");
            assert!(all_timers.is_empty(), "{all_timers:?}");
            assert!(mgr.get_timer(&id).await.expect("get").is_none());
            let all_timers = mgr.all_timers().await.expect("list");
            assert!(all_timers.is_empty(), "{all_timers:?}");
            let warns = logs.lines_at("WARN", &id);
            assert_eq!(warns.len(), 1, "{warns:?}");
            assert!(warns[0].contains("FerrofinLiveTvTimers"), "{warns:?}");
            assert_eq!(logs.lines_at("DEBUG", &id).len(), 2, "repeats at debug");

            mgr.persist_timer(&timer).await.expect("repair");
            assert_eq!(mgr.all_timers().await.expect("list").len(), 1);
            corrupt().await;
            let all_timers = mgr.all_timers().await.expect("list");
            assert!(all_timers.is_empty(), "{all_timers:?}");
            drop(guard);
            assert_eq!(logs.lines_at("WARN", &id).len(), 2, "broken again is news");
        })
        .await
        .expect("test timed out");
    }

    /// A `livetv.json` that cannot be read or does not parse reads as the
    /// defaults, as upstream's `LoadConfiguration` falls back, but not
    /// silently: a `warn` naming the file once per change of it, then `debug`.
    /// A missing file is the quiet default of a server never configured.
    #[tokio::test]
    async fn a_broken_live_tv_options_file_warns_once_per_change() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("livetv.json");
        let paths = |options_file: std::path::PathBuf| LiveTvPaths {
            transcode_dir: dir.path().join("transcodes").into(),
            data_dir: dir.path().join("data"),
            options_file,
            ..LiveTvPaths::default()
        };
        let mgr = manager_with(FakeFetcher(HashMap::new()))
            .await
            .with_paths(paths(file.clone()));
        let logs = CapturedLogs::default();
        let guard = logs.install();

        assert!(mgr.live_tv_options().await.guide_days.is_none());
        assert!(
            logs.lines_at("WARN", "livetv.json").is_empty(),
            "missing is quiet"
        );

        std::fs::write(&file, "{").expect("write");
        assert!(mgr.live_tv_options().await.guide_days.is_none());
        assert!(mgr.live_tv_options().await.guide_days.is_none());
        assert_eq!(logs.lines_at("WARN", "livetv.json").len(), 1);
        assert_eq!(logs.lines_at("DEBUG", "livetv.json").len(), 1);

        // Changed and still broken: news again.
        std::fs::write(&file, "{ ").expect("rewrite");
        std::fs::File::options()
            .write(true)
            .open(&file)
            .expect("open")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("mtime");
        let _ = mgr.live_tv_options().await;
        assert_eq!(logs.lines_at("WARN", "livetv.json").len(), 2);

        // Fixed, then broken again with the very same modification time: the
        // fix reset the latch, so it is news. So is a file deleted and put
        // back broken as it was.
        let mtime = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .expect("mtime");
        let break_as_it_was = |body: &str| {
            std::fs::write(&file, body).expect("write");
            std::fs::File::options()
                .write(true)
                .open(&file)
                .expect("open")
                .set_modified(mtime)
                .expect("mtime");
        };
        let fixed = ferrofin_model::live_tv::LiveTvOptions {
            guide_days: Some(3),
            ..ferrofin_model::live_tv::LiveTvOptions::default()
        };
        break_as_it_was(&serde_json::to_string(&fixed).expect("serialize"));
        assert_eq!(mgr.live_tv_options().await.guide_days, Some(3), "fixed");
        break_as_it_was("{ ");
        let _ = mgr.live_tv_options().await;
        assert_eq!(logs.lines_at("WARN", "livetv.json").len(), 3, "after a fix");
        std::fs::remove_file(&file).expect("remove");
        let _ = mgr.live_tv_options().await;
        break_as_it_was("{ ");
        let _ = mgr.live_tv_options().await;
        assert_eq!(
            logs.lines_at("WARN", "livetv.json").len(),
            4,
            "after a removal"
        );

        // A read error other than a missing file is not quiet either.
        let unreadable = dir.path().join("dir").join("livetv.json");
        std::fs::create_dir_all(&unreadable).expect("a directory in its place");
        let mgr = mgr.with_paths(paths(unreadable));
        assert!(mgr.live_tv_options().await.guide_days.is_none());
        drop(guard);
        assert_eq!(logs.lines_at("WARN", "dir/livetv.json").len(), 1);
    }

    /// The tuner-host, listing-provider, series-timer and timer-by-programme
    /// readers skip a row that does not parse the same way: a `warn` naming
    /// its table and id the first time, `debug` while it stays broken
    /// (`ItemDataProvider.EnsureLoaded` logs "Error deserializing").
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // four stores seeded, broken and read
    async fn every_stored_row_reader_reports_a_row_that_does_not_parse() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mut sources = HashMap::new();
            sources.insert("http://tuner/playlist.m3u".to_owned(), M3U.to_owned());
            sources.insert("http://guide/xmltv.xml".to_owned(), dated(XMLTV));
            let mgr = manager_with(FakeFetcher(sources)).await;
            let tuner = mgr
                .save_tuner_host(TunerHostInfo {
                    type_: Some("m3u".to_owned()),
                    url: Some("http://tuner/playlist.m3u".to_owned()),
                    ..TunerHostInfo::default()
                })
                .await
                .expect("tuner")
                .id
                .expect("tuner id");
            let provider = mgr
                .save_listing_provider(
                    as_xmltv(ListingsProviderInfo {
                        path: Some("http://guide/xmltv.xml".to_owned()),
                        ..ListingsProviderInfo::default()
                    }),
                    false,
                    false,
                )
                .await
                .expect("provider")
                .id
                .expect("provider id");
            let series = Uuid::new_v4().simple().to_string();
            crate::dvr_repository::upsert_series_timer(
                &mgr.db,
                &SeriesTimerInfoDto {
                    base: BaseTimerInfoDto {
                        id: Some(series.clone()),
                        channel_id: Uuid::new_v4(),
                        ..BaseTimerInfoDto::default()
                    },
                    ..SeriesTimerInfoDto::default()
                },
                "external",
                None,
            )
            .await
            .expect("series timer");
            let (timer_id, mut timer) = stored_fire_test_timer(&mgr).await;
            timer.base.program_id = Some("programme-1".to_owned());
            mgr.persist_timer(&timer).await.expect("timer");
            // A second programme's timers: a broken one stored first, then a
            // good one, which the broken one must not hide.
            let (hidden_id, mut hidden) = stored_fire_test_timer(&mgr).await;
            hidden.base.program_id = Some("programme-2".to_owned());
            mgr.persist_timer(&hidden).await.expect("broken timer");
            let (good_id, mut good) = stored_fire_test_timer(&mgr).await;
            good.base.program_id = Some("programme-2".to_owned());
            mgr.persist_timer(&good).await.expect("good timer");
            crate::dvr_repository::test_support::corrupt_timer_data(&mgr.db, &hidden_id)
                .await
                .expect("corrupt the first");
            let found = mgr
                .timer_for_program(&good)
                .await
                .expect("read")
                .expect("the good timer");
            assert_eq!(found.base.id.as_deref(), Some(good_id.as_str()));

            let config = crate::guide_repository::test_support::corrupt_config_data;
            config(&mgr.db, crate::guide_repository::TUNER_HOSTS_TABLE, &tuner)
                .await
                .expect("corrupt tuner");
            config(
                &mgr.db,
                crate::guide_repository::LISTING_PROVIDERS_TABLE,
                &provider,
            )
            .await
            .expect("corrupt provider");
            crate::dvr_repository::test_support::corrupt_series_timer_data(&mgr.db, &series)
                .await
                .expect("corrupt series timer");
            crate::dvr_repository::test_support::corrupt_timer_data(&mgr.db, &timer_id)
                .await
                .expect("corrupt timer");

            let logs = CapturedLogs::default();
            let guard = logs.install();
            for _ in 0..2 {
                let tuner_hosts = mgr.get_tuner_hosts().await.expect("tuners");
                assert!(tuner_hosts.is_empty(), "{tuner_hosts:?}");
                let listing_providers = mgr.get_listing_providers().await.expect("providers");
                assert!(listing_providers.is_empty(), "{listing_providers:?}");
                assert!(
                    mgr.stored_series_timer(&series)
                        .await
                        .expect("series")
                        .is_none()
                );
                assert!(
                    mgr.timer_for_program(&timer)
                        .await
                        .expect("timer")
                        .is_none()
                );
            }
            drop(guard);
            for (table, id) in [
                ("FerrofinLiveTvTunerHosts", &tuner),
                ("FerrofinLiveTvListingProviders", &provider),
                ("FerrofinLiveTvSeriesTimers", &series),
                ("FerrofinLiveTvTimers", &timer_id),
            ] {
                let warns = logs.lines_at("WARN", id);
                assert_eq!(warns.len(), 1, "{table}: {warns:?}");
                assert!(warns[0].contains(table), "{warns:?}");
                assert_eq!(
                    logs.lines_at("DEBUG", id).len(),
                    1,
                    "{table} repeats at debug"
                );
            }
        })
        .await
        .expect("test timed out");
    }
    /// A tuner that serves a tiny chunk slowly, so a capture the test drives
    /// writes little before it is stopped.
    struct SlowTuner;

    struct SlowBody;

    #[async_trait::async_trait]
    impl crate::stream::TunerStreamBody for SlowBody {
        async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ServiceError> {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(Some(vec![0x47; 188]))
        }
    }

    #[async_trait::async_trait]
    impl crate::stream::TunerStreamSource for SlowTuner {
        async fn open(
            &self,
            _url: &str,
            _headers: &HashMap<String, String>,
        ) -> Result<Box<dyn crate::stream::TunerStreamBody>, ServiceError> {
            Ok(Box::new(SlowBody))
        }

        async fn content_type(
            &self,
            _url: &str,
            _headers: &HashMap<String, String>,
        ) -> Option<String> {
            Some("video/MP2T".to_owned())
        }
    }

    struct CapturePodGuard(Option<std::process::Child>);

    impl CapturePodGuard {
        fn kill_and_wait(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Drop for CapturePodGuard {
        fn drop(&mut self) {
            self.kill_and_wait();
        }
    }

    async fn capture_pod_db() -> Database {
        let mut settings = ferrofin_db::postgres::PostgresSettings {
            host: std::env::var("FERROFIN_HA_HOST").expect("pod host"),
            port: Some(
                std::env::var("FERROFIN_HA_PORT")
                    .expect("pod port")
                    .parse()
                    .expect("port"),
            ),
            user: std::env::var("FERROFIN_HA_USER").expect("pod user"),
            name: std::env::var("FERROFIN_HA_DB").expect("pod database"),
            password: None,
            ssl_mode: None,
            ssl_root_cert: None,
        };
        let password = std::env::var("FERROFIN_HA_PASS").unwrap_or_default();
        if !password.is_empty() {
            settings.password = Some(ferrofin_model::secret::Secret::new(password));
        }
        Database::connect_postgres(&settings, Some(2), Some(128))
            .await
            .expect("pod database")
    }

    /// `HA-07` at the manager: a real pod process owns the capture; the
    /// surviving pod's timer fires, gets refused, and keeps retrying. After
    /// SIGKILL and expiry injection the survivor takes over, appends to the
    /// existing recording file, and its settlement is fenced.
    #[allow(clippy::too_many_lines)] // child process, SIGKILL, expiry, append takeover
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_pods_capture_one_recording() {
        use std::path::PathBuf;

        use ferrofin_db::cluster_livetv;
        use ferrofin_db::cluster_sessions;
        use ferrofin_db::sql;
        use ferrofin_db::test_support::postgres::TestServer;
        use ferrofin_traits::stubs::RecordingOwnership;

        if std::env::var("FERROFIN_HA_POD").is_ok() {
            let db = capture_pod_db().await;
            let root = PathBuf::from(std::env::var("FERROFIN_HA_ROOT").expect("root"));
            let timer_id = std::env::var("FERROFIN_HA_TIMER").expect("timer");
            let mgr = manager_on(db.clone(), Arc::new(FakeFetcher(HashMap::new())))
                .with_tuner_source(Arc::new(SlowTuner))
                .with_paths(LiveTvPaths {
                    transcode_dir: root.join("transcodes").into(),
                    data_dir: root.join("data"),
                    options_file: root.join("named").join("livetv.json"),
                    ..LiveTvPaths::default()
                })
                .with_recording_ownership(Arc::new(
                    ferrofin_core::ha_claims::ClaimWorker::with_owner(db, "pod-a"),
                ) as Arc<dyn RecordingOwnership>);
            mgr.set_local_api_access(Arc::new(LoopbackApi));
            mgr.on_timer_fired(timer_id).await;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
        let Some(server) = TestServer::from_env() else {
            return;
        };
        let test = server.migrated().await;
        let db_a = test.open().await;
        let db_b = test.open().await;
        let dir = tempfile::tempdir().expect("shared data dir");
        // One guide, one tuner, one timer table, one shared data dir (RWX):
        // the two pods differ only in their in-process state and owner id.
        let _guide = manager_with_guide_on(db_a.clone(), relative_guide()).await;
        let build = |db: Database, owner: &str| {
            let mgr = manager_on(db.clone(), Arc::new(FakeFetcher(HashMap::new())))
                .with_tuner_source(Arc::new(SlowTuner))
                .with_paths(LiveTvPaths {
                    transcode_dir: dir.path().join("transcodes").into(),
                    data_dir: dir.path().join("data"),
                    options_file: dir.path().join("named").join("livetv.json"),
                    ..LiveTvPaths::default()
                })
                .with_recording_ownership(Arc::new(
                    ferrofin_core::ha_claims::ClaimWorker::with_owner(db, owner),
                ) as Arc<dyn RecordingOwnership>);
            mgr.set_local_api_access(Arc::new(LoopbackApi));
            mgr
        };
        let seed = build(db_a.clone(), "seed");
        let program = now_playing(&seed).await;
        let defaults = seed
            .get_new_timer_defaults(Some(Uuid::parse_str(&program.id).expect("guid")))
            .await
            .expect("defaults");
        let timer = timer_from_defaults(&defaults);
        let timer_id = timer.base.id.clone().expect("timer id");
        // Store the armed timer directly: creating it through a manager would
        // arm that manager's local process timer too.
        crate::dvr_repository::upsert_timer(&db_a, &timer, false)
            .await
            .expect("timer row");
        drop(seed);

        let module = module_path!();
        let test_name = format!(
            "{}::two_pods_capture_one_recording",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        );
        let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .env("FERROFIN_HA_POD", "capture")
            .env("FERROFIN_HA_ROOT", dir.path())
            .env("FERROFIN_HA_TIMER", &timer_id)
            .env("FERROFIN_HA_HOST", &test.settings.host)
            .env(
                "FERROFIN_HA_PORT",
                test.settings.port.unwrap_or(5432).to_string(),
            )
            .env("FERROFIN_HA_USER", &test.settings.user)
            .env("FERROFIN_HA_DB", &test.settings.name)
            .env(
                "FERROFIN_HA_PASS",
                test.settings
                    .password
                    .as_ref()
                    .map_or("", ferrofin_model::secret::Secret::expose),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn pod A capture");
        let mut pod = CapturePodGuard(Some(child));

        // Wait for pod A's ownership row and its partial recording file.
        let mut connection = db_a.writer().acquire().await.expect("acquire");
        let path = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            loop {
                let owner = cluster_livetv::recording_owner(&mut connection, &timer_id)
                    .await
                    .expect("owner");
                if let Some(owner) = owner
                    && owner.owner_instance_id == "pod-a"
                    && let Ok(Some((_, path))) =
                        crate::dvr_repository::in_progress_recording_for_timer(&db_a, &timer_id)
                            .await
                {
                    return PathBuf::from(path);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pod A owns and starts the recording");
        drop(connection);
        wait_for(|| async {
            tokio::fs::metadata(&path)
                .await
                .ok()
                .filter(|meta| meta.len() > 0)
                .map(|meta| meta.len())
        })
        .await
        .expect("pod A wrote bytes");

        let mgr_b = build(db_b.clone(), "pod-b");
        // Pod B's fire is refused because A owns it, and schedules a retry.
        mgr_b.on_timer_fired(timer_id.clone()).await;
        assert!(
            mgr_b
                .active_recording_paths()
                .await
                .expect("paths")
                .is_empty(),
            "pod B must not capture beside pod A"
        );

        // SIGKILL A and expire its ownership rows on the database clock.
        pod.kill_and_wait();
        {
            let mut connection = db_a.writer().acquire().await.expect("acquire");
            let now = cluster_sessions::database_now_ms(&mut connection)
                .await
                .expect("clock");
            sql::query(
                r#"UPDATE "FerrofinRecordingOwners" SET "ExpiresAtMs" = ?1 WHERE "ExpiresAtMs" > ?2"#,
            )
            .bind(now - 1)
            .bind(now)
            .execute(&mut connection)
            .await
            .expect("expire recording owners");
            sql::query(
                r#"UPDATE "FerrofinTunerLeases" SET "ExpiresAtMs" = ?1 WHERE "ExpiresAtMs" > ?2"#,
            )
            .bind(now - 1)
            .bind(now)
            .execute(&mut connection)
            .await
            .expect("expire tuner leases");
        }

        // B's retry takes over the expired recording and appends to the same
        // file, which keeps growing.
        let size_before = tokio::fs::metadata(&path).await.expect("metadata").len();
        let takeover = wait_for(|| async {
            let active = mgr_b.active_recording_paths().await.ok()?;
            if !active
                .iter()
                .any(|active| std::path::Path::new(active) == path)
            {
                return None;
            }
            let meta = tokio::fs::metadata(&path).await.ok()?;
            (meta.len() > size_before).then_some(meta.len())
        })
        .await;
        if takeover.is_none() {
            let mut connection = db_a.writer().acquire().await.expect("acquire");
            let owner = cluster_livetv::recording_owner(&mut connection, &timer_id)
                .await
                .expect("owner");
            let meta = tokio::fs::metadata(&path).await.map(|m| m.len());
            let active = mgr_b.active_recording_paths().await;
            let recording_row =
                crate::dvr_repository::in_progress_recording_for_timer(&db_a, &timer_id).await;
            panic!(
                "pod B did not take over: owner={owner:?} meta={meta:?} size_before={size_before} active={active:?} row={recording_row:?} paths={:?}",
                mgr_b.active_recordings_lock().keys().collect::<Vec<_>>()
            );
        }
        let active_paths = mgr_b.active_recording_paths().await.expect("paths");
        assert!(
            active_paths
                .iter()
                .any(|active| std::path::Path::new(active) == path),
            "the takeover capture continues the same path: active={active_paths:?} expected={}",
            path.display()
        );
        mgr_b.shutdown().await;

        // Nothing is left owned.
        let mut connection = db_a.writer().acquire().await.expect("acquire");
        assert!(
            cluster_livetv::recording_owner(&mut connection, &timer_id)
                .await
                .expect("owner")
                .is_none(),
            "a finished capture releases its ownership"
        );
    }
}

/// Tests pinning the Live TV id derivation to the values a real Jellyfin
/// 10.11.8 produces.
///
/// The oracle is the lab pair's synthetic tuner: `channels.m3u` at
/// `/media/synth/livetv/channels.m3u` with two entries streaming from
/// `http://livetv-source:8000/live.ts?ch={1,2}`, and an XMLTV guide whose
/// `parity1` programmes start on the hour. The expected GUIDs below are the
/// bytes Jellyfin returned on `GET /LiveTv/Channels` and stored in its own
/// `BaseItems` table for that fixture — not values recomputed from this code.
#[cfg(test)]
mod id_derivation_tests {
    use super::{
        LIVE_TV_INTERNAL_VERSION, LIVE_TV_SERVICE_NAME, internal_channel_id, internal_program_id,
        new_item_id,
    };
    // The channel identity itself moved to the M3U tuner host with the rest of
    // that backend; these vectors pin it wherever it lives.
    use crate::tuner_host::m3u_external_channel_id;

    const TUNER: &str = "/media/synth/livetv/channels.m3u";

    #[rstest::rstest]
    #[case(
        "http://livetv-source:8000/live.ts?ch=1",
        "m3u_5581ab8b17869acbac4cc454abc401683f2ed88fba54056b16c110c12038d26b",
        "d53240a11ffc0b1a0c165896a3bdf7f4"
    )]
    #[case(
        "http://livetv-source:8000/live.ts?ch=2",
        "m3u_5581ab8b17869acbac4cc454abc40168446c98aa7b6e4352b95b322018c4eebf",
        "dcd04dcd7fa074c3b728a1fa49acd10e"
    )]
    fn channel_ids_match_jellyfin(
        #[case] stream_url: &str,
        #[case] expected_external: &str,
        #[case] expected_guid: &str,
    ) {
        let external = m3u_external_channel_id(TUNER, stream_url);
        assert_eq!(external, expected_external);
        assert_eq!(
            internal_channel_id(&external).simple().to_string(),
            expected_guid
        );
    }

    /// `M3uParser` keys a channel on its stream URL, so two playlist entries
    /// that share a `tvg-id` stay distinct. Ferrofin used to key on the
    /// `tvg-id`, which collapsed them onto one primary key and aborted the
    /// whole lineup insert.
    #[test]
    fn same_tvg_id_different_stream_urls_stay_distinct() {
        let a = internal_channel_id(&m3u_external_channel_id(TUNER, "http://t/a.ts"));
        let b = internal_channel_id(&m3u_external_channel_id(TUNER, "http://t/b.ts"));
        assert_ne!(a, b);
    }

    /// The same stream URL served by two different tuners is two channels: the
    /// tuner URL is hashed into the prefix.
    #[test]
    fn same_stream_url_different_tuners_stay_distinct() {
        let a = m3u_external_channel_id("http://one/list.m3u", "http://t/a.ts");
        let b = m3u_external_channel_id("http://two/list.m3u", "http://t/a.ts");
        assert_ne!(a, b);
    }

    /// `{xmltvChannelId}_{StartDate:O}_{channelExternalId}`, hashed as a
    /// `LiveTvProgram`. The two expected GUIDs are the ones Jellyfin served as
    /// `CurrentProgram.Id` (03:00 airing) and stored in `BaseItems` (00:00
    /// airing) for the same fixture.
    #[rstest::rstest]
    #[case(
        "2026-08-30T03:00:00.0000000+00:00",
        "30126bace3d86b5ee0f00c270d105f86"
    )]
    #[case(
        "2026-08-30T00:00:00.0000000+00:00",
        "b68c76f67dc24315d7a00eb076ada809"
    )]
    fn program_ids_match_jellyfin(#[case] start: &str, #[case] expected_guid: &str) {
        let channel_external =
            m3u_external_channel_id(TUNER, "http://livetv-source:8000/live.ts?ch=1");
        let external = format!("parity1_{start}_{channel_external}");
        assert_eq!(
            internal_program_id(&external).simple().to_string(),
            expected_guid
        );
    }

    /// An XMLTV channel id holding `İ` (U+0130), as a real Jellyfin 12.4
    /// derived it: an M3U at `http://172.17.0.1:18555/channels.m3u` whose entry
    /// streams `…/izmir.ts` with `tvg-id="İZMİR.tr"`, and an XMLTV guide whose
    /// `İZMİR.tr` airings start at 08:00 and 09:00 UTC. The old fold (`İ` to
    /// `i`) derived 84d7ebbc418ca6a73a741b9831759184 and
    /// 4531772d4749686d95b84544ece75059.
    #[rstest::rstest]
    #[case(
        "2026-11-15T08:00:00.0000000+00:00",
        "cd91c0d9a5782448ef5d760e21590af8"
    )]
    #[case(
        "2026-11-15T09:00:00.0000000+00:00",
        "603afaf7867503a89384d2abe748e531"
    )]
    fn dotted_capital_i_program_ids_match_jellyfin(
        #[case] start: &str,
        #[case] expected_guid: &str,
    ) {
        let channel_external = m3u_external_channel_id(
            "http://172.17.0.1:18555/channels.m3u",
            "http://172.17.0.1:18555/izmir.ts",
        );
        assert_eq!(
            internal_channel_id(&channel_external).simple().to_string(),
            "73aea0de66a463690a9b2d18367cfce7"
        );
        let external = format!("\u{0130}ZM\u{0130}R.tr_{start}_{channel_external}");
        assert_eq!(
            internal_program_id(&external).simple().to_string(),
            expected_guid
        );
    }

    /// `ToLowerInvariant` is .NET's simple, per-character invariant fold, not
    /// Rust's full, context-sensitive `str::to_lowercase`; the two disagree on
    /// exactly the inputs an XMLTV `channel` attribute (part of every XMLTV
    /// programme id) can carry. The expected GUIDs are computed apart from this
    /// code: MD5 over UTF-16LE in .NET `Guid` order, folded with the .NET 10
    /// `ChangeCaseInvariant` table in `ferrofin-util`'s
    /// `tests/data/dotnet-invariant-casing.tsv`; the same calculation gives the
    /// Jellyfin-observed GUIDs pinned above.
    #[rstest::rstest]
    // `İ` (U+0130) stays `İ`: .NET special-cases it, where Unicode's simple
    // lowercase is `i` (which derived 3938ea696b917ab7b52b467e7a2438e2 here).
    #[case(
        "\u{0130}ZM\u{0130}R.tr_2026-08-30T03:00:00.0000000+00:00_m3u_abc",
        "995e221cf1d8d6eb6d9209e9dcf79eb5"
    )]
    // A final `Σ` folds to `σ`, never the `ς` of the full mapping.
    #[case(
        "\u{039F}\u{0394}\u{039F}\u{03A3}_2026-08-30T03:00:00.0000000+00:00_m3u_abc",
        "8b12b5f618918db2fbaf9dc546af2ed2"
    )]
    // The dotless `ı` (U+0131) and the long `ſ` (U+017F) are lowercase already.
    #[case("K\u{0131}z_m3u_abc", "084acbcd8a525b3ef55b8f2bbbe4de34")]
    #[case("\u{017F}port_m3u_abc", "4349d6b95810bd5bdc6498420d48b895")]
    // `ᾼ` (U+1FBC) folds to `ᾳ` (U+1FB3), one character for one.
    #[case("\u{1FBC}_m3u_abc", "8777028513e38637660e66ce33968077")]
    fn program_ids_fold_as_dotnet_to_lower_invariant(
        #[case] external: &str,
        #[case] expected_guid: &str,
    ) {
        assert_eq!(
            internal_program_id(external).simple().to_string(),
            expected_guid
        );
    }

    /// Channel ids take the same fold: `İ` survives it.
    #[test]
    fn channel_ids_fold_as_dotnet_to_lower_invariant() {
        assert_eq!(
            internal_channel_id("hdhr_\u{0130}").simple().to_string(),
            "175e795922731d45abd589f0ad4a31fa"
        );
    }

    /// The negative control: `str::to_lowercase` really does derive a
    /// different programme GUID for a Greek channel id, so the fold is
    /// load-bearing and not decoration.
    #[test]
    fn a_final_sigma_channel_id_would_have_derived_a_different_guid() {
        let external = "\u{039F}\u{0394}\u{039F}\u{03A3}_2026-08-30T03:00:00.0000000+00:00_m3u_abc";
        let key = format!("{LIVE_TV_SERVICE_NAME}{external}{LIVE_TV_INTERNAL_VERSION}");
        assert_ne!(
            internal_program_id(external),
            new_item_id(crate::projection::PROGRAM_TYPE_NAME, &key.to_lowercase()),
        );
    }

    /// The hash input is case-folded only on the `"Emby"+id+"4"` half —
    /// `LibraryManager.GetNewItemIdInternal` prepends `type.FullName` *after*
    /// the `ToLowerInvariant()`. Folding the whole key instead is the mistake
    /// that silently produces plausible-but-wrong GUIDs.
    #[test]
    fn type_name_casing_is_load_bearing() {
        let external = "m3u_5581ab8b17869acbac4cc454abc401683f2ed88fba54056b16c110c12038d26b";
        let wrong = ferrofin_common::extensions::get_md5(
            &format!("MediaBrowser.Controller.LiveTv.LiveTvChannelEmby{external}4").to_lowercase(),
        );
        assert_ne!(wrong, internal_channel_id(external));
    }
}

/// Tests for the guide window and the recommendation ranking.
#[cfg(test)]
mod guide_window_tests {
    use chrono::{Duration, TimeZone, Utc};

    use super::{FerrofinLiveTvManager, GuideProgramRow, recommendation_score, start_day};

    fn programme(start_hour: i64, dur_hours: i64) -> crate::xmltv::XmltvProgramme {
        let base = Utc.with_ymd_and_hms(2026, 8, 30, 0, 0, 0).unwrap();
        crate::xmltv::XmltvProgramme {
            start: Some((base + Duration::hours(start_hour)).fixed_offset()),
            stop: Some((base + Duration::hours(start_hour + dur_hours)).fixed_offset()),
            ..crate::xmltv::XmltvProgramme::default()
        }
    }

    /// The window is `[now - 1h, now - 1h + GuideDays)` and keeps anything
    /// *overlapping* it, so the airing already in progress survives and the one
    /// that ended exactly at the boundary does not.
    #[test]
    fn window_keeps_overlapping_airings_only() {
        let base = Utc.with_ymd_and_hms(2026, 8, 30, 0, 0, 0).unwrap();
        let start = base + Duration::minutes(30);
        let end = start + Duration::days(7);

        // 23:00-00:00 the previous day ended before the window opened.
        assert!(!FerrofinLiveTvManager::in_guide_window(
            &programme(-1, 1),
            start,
            end
        ));
        // 00:00-01:00 is in progress at 00:30.
        assert!(FerrofinLiveTvManager::in_guide_window(
            &programme(0, 1),
            start,
            end
        ));
        // The airing starting exactly `GuideDays` on is inside; the next is not.
        assert!(FerrofinLiveTvManager::in_guide_window(
            &programme(7 * 24, 1),
            start,
            end
        ));
        assert!(!FerrofinLiveTvManager::in_guide_window(
            &programme(7 * 24 + 1, 1),
            start,
            end
        ));
    }

    /// On the lab fixture that filter must retain exactly what Jellyfin
    /// retained: 169 hourly airings per channel for a 7-day window.
    #[test]
    fn seven_day_window_retains_the_jellyfin_row_count() {
        let base = Utc.with_ymd_and_hms(2026, 8, 30, 0, 0, 0).unwrap();
        let start = base + Duration::minutes(30);
        let end = start + Duration::days(7);
        let kept = (-24..24 * 400)
            .filter(|h| FerrofinLiveTvManager::in_guide_window(&programme(*h, 1), start, end))
            .count();
        assert_eq!(kept, 169);
    }

    /// `PopulateHeader` (gl-1646): a missing or unreadable time is
    /// `DateTimeOffset.MinValue`, so an airing with no stop is dropped, and one
    /// with no start whose stop falls in the window is kept.
    #[test]
    fn an_airing_needs_a_stop_in_the_window() {
        let base = Utc.with_ymd_and_hms(2026, 8, 30, 0, 0, 0).unwrap();
        let (start, end) = (base, base + Duration::days(7));
        let no_stop = crate::xmltv::XmltvProgramme {
            stop: None,
            ..programme(1, 1)
        };
        assert!(!FerrofinLiveTvManager::in_guide_window(
            &no_stop, start, end
        ));
        assert!(!FerrofinLiveTvManager::in_guide_window(
            &crate::xmltv::XmltvProgramme::default(),
            start,
            end
        ));
        let no_start = crate::xmltv::XmltvProgramme {
            start: None,
            ..programme(1, 1)
        };
        assert!(FerrofinLiveTvManager::in_guide_window(
            &no_start, start, end
        ));
        let no_start_long_ago = crate::xmltv::XmltvProgramme {
            start: None,
            ..programme(-48, 1)
        };
        assert!(!FerrofinLiveTvManager::in_guide_window(
            &no_start_long_ago,
            start,
            end
        ));
    }

    fn row(is_live: bool, is_series: bool, is_repeat: bool) -> GuideProgramRow {
        GuideProgramRow {
            is_live,
            is_series,
            is_repeat,
            start_date: "2026-08-30T03:00:00.0000000Z".to_owned(),
            ..GuideProgramRow::default()
        }
    }

    /// Port check against `LiveTvManager.GetRecommendationScore`: +1 live,
    /// +1 non-repeat series, ±2 like/dislike, +3 favourite, +PlayCount.
    #[test]
    fn recommendation_score_matches_the_c_sharp_arithmetic() {
        assert_eq!(recommendation_score(&row(false, false, false), None), 0);
        assert_eq!(recommendation_score(&row(true, false, false), None), 1);
        assert_eq!(recommendation_score(&row(true, true, false), None), 2);
        // A repeat gets no series bonus.
        assert_eq!(recommendation_score(&row(true, true, true), None), 1);
        // Channel user-data: liked, favourite, three plays.
        assert_eq!(
            recommendation_score(&row(false, false, false), Some(&(Some(true), true, 3))),
            8
        );
        // Disliked and not favourited subtracts.
        assert_eq!(
            recommendation_score(&row(false, false, false), Some(&(Some(false), false, 0))),
            -2
        );
    }

    /// `OrderBy(i => i.StartDate.Date)` groups by calendar day, not instant.
    #[test]
    fn start_day_is_the_calendar_date() {
        assert_eq!(start_day("2026-08-30T23:00:00.0000000Z"), "2026-08-30");
        assert_eq!(
            start_day("2026-08-30T01:00:00.0000000Z"),
            start_day("2026-08-30T23:00:00.0000000Z")
        );
    }
}

/// Tests for the guide category classes (`XmlTvListingsProvider.GetProgramInfo`).
#[cfg(test)]
mod category_class_tests {
    use ferrofin_model::live_tv::ListingsProviderInfo;
    use rstest::rstest;

    use super::CategoryClasses;

    /// `programCategories.Any(c => info.SportsCategories.Contains(c,
    /// StringComparison.OrdinalIgnoreCase))` (v12.4 XmlTvListingsProvider.cs:278-281):
    /// each character through .NET's invariant simple uppercase mapping, so a
    /// mapping that changes length (`ß` → `SS`) or folds dotless `ı` onto `I`
    /// does not apply, the long `ſ` stays apart from `s` (ordinal casing keeps
    /// it, where `ToUpperInvariant` maps it to `S`), and blank categories are
    /// dropped first.
    #[rstest]
    #[case(&["football"], &["FOOTBALL"], true)]
    #[case(&["football"], &["Movie", "Football"], true)]
    #[case(&["éclair"], &["ÉCLAIR"], true)]
    #[case(&["FUSSBALL"], &["Fußball"], false)]
    #[case(&["kids"], &["Kıds"], false)]
    #[case(&["sport"], &["\u{017F}port"], false)]
    #[case(&["\u{1FBC}"], &["\u{1FB3}"], true)]
    #[case(&["football"], &["foot ball"], false)]
    #[case(&["football"], &["  "], false)]
    #[case(&["  "], &["  "], false)]
    #[case(&[], &["football"], false)]
    fn a_category_matches_ordinal_ignore_case(
        #[case] list: &[&str],
        #[case] categories: &[&str],
        #[case] expected: bool,
    ) {
        let owned =
            |values: &[&str]| -> Vec<String> { values.iter().map(|&v| v.to_owned()).collect() };
        let classes = CategoryClasses::from_provider(&ListingsProviderInfo {
            sports_categories: Some(owned(list).into_iter().map(Some).collect()),
            ..ListingsProviderInfo::default()
        });
        let class = classes.classify(&crate::xmltv::XmltvProgramme {
            categories: owned(categories),
            ..crate::xmltv::XmltvProgramme::default()
        });
        assert_eq!(class.is_sports, expected);
    }

    /// A null entry in a category list (gl-1677) matches no category, and
    /// the list's other entries still do.
    #[test]
    fn a_null_category_entry_matches_nothing() {
        let classes = CategoryClasses::from_provider(&ListingsProviderInfo {
            sports_categories: Some(vec![None, Some("football".to_owned())]),
            ..ListingsProviderInfo::default()
        });
        let classify = |categories: &[&str]| {
            classes
                .classify(&crate::xmltv::XmltvProgramme {
                    categories: categories.iter().map(|&c| c.to_owned()).collect(),
                    ..crate::xmltv::XmltvProgramme::default()
                })
                .is_sports
        };
        assert!(classify(&["Football"]));
        assert!(!classify(&["news"]));
    }

    /// A provider without a list takes Jellyfin's default for it; each class
    /// reads its own list.
    #[test]
    fn missing_lists_take_the_defaults() {
        let classes = CategoryClasses::from_provider(&ListingsProviderInfo {
            news_categories: None,
            sports_categories: None,
            kids_categories: None,
            movie_categories: None,
            ..ListingsProviderInfo::default()
        });
        let class = |category: &str| {
            classes.classify(&crate::xmltv::XmltvProgramme {
                categories: vec![category.to_owned()],
                ..crate::xmltv::XmltvProgramme::default()
            })
        };
        let flags = |c: &super::ProgramClass| (c.is_movie, c.is_news, c.is_kids, c.is_sports);
        assert_eq!(flags(&class("MOVIE")), (true, false, false, false));
        assert_eq!(
            flags(&class("Current Affairs")),
            (false, true, false, false)
        );
        assert_eq!(flags(&class("Childrens")), (false, false, true, false));
        assert_eq!(flags(&class("Baseball")), (false, false, false, true));
        assert_eq!(flags(&class("Drama")), (false, false, false, false));
    }
}
