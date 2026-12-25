//! TheTVDB (thetvdb.com) remote metadata + image provider — a port of the
//! Jellyfin `Tvdb` plugin (`jellyfin-plugin-tvdb`, GUID
//! `a677c0da-fac5-4cde-941a-7134223f14c8`).
//!
//! Talks to the **TVDB v4 REST API** (`https://api4.thetvdb.com/v4`) with a
//! built-in project API key (like TMDB, so TV metadata works with zero config)
//! plus an optional subscriber PIN. It resolves and maps series, seasons,
//! episodes, and people, and lists series artwork.
//!
//! Auth: `POST /login` with `{ apikey, pin }` returns a bearer token; the token
//! is cached and fetched again once it is older than the token max age
//! ([`DEFAULT_TOKEN_MAX_AGE`]). Every other call sends
//! `Authorization: Bearer <token>`.
//!
//! Faithful port notes (the C# is the oracle):
//! - Translations: series and episodes keep their name/overview translations.
//!   The scanner selects the configured metadata language, excluding name
//!   aliases, under the plugin defaults: no fallback languages and no original
//!   language fallback. The separate plugin configuration page remains an open
//!   settings work item; it is not implemented by these library preferences.
//!   Seasons select their translated overview through `IsMatch` too.
//! - Episode ordering: TVDB has multiple orderings (`official` = aired, `dvd`,
//!   `absolute`, …). The episode lookup takes a `season_type`, defaulting to
//!   `official`; season 0 is specials.
//! - Credits: an episode's and a series' `characters` map as the plugin's two
//!   loops do, and each answer goes through `PeopleHelper.AddPerson`
//!   ([`crate::episode::tvdb_people`]). One divergence is kept: the plugin's
//!   `MapActorsToResult` types every series credit `Actor`, a series'
//!   director, writer and guest star included, which is wrong data; Ferrofin
//!   keeps TVDB's type for those three, as the TMDb series provider types its
//!   crew.

use crate::rate_limit::CountedBody as _;
use crate::rate_limit::{LimitedRequest as _, RateLimiter};
use std::sync::Mutex;

use ferrofin_model::entities::ImageType;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

use crate::tmdb::TmdbImage;

/// The TVDB v4 REST base.
const API_BASE: &str = "https://api4.thetvdb.com/v4";
/// Jellyfin's built-in TVDB project API key (`PluginConfiguration.ProjectApiKey`),
/// so TV metadata works with no user configuration.
const PROJECT_API_KEY: &str = "7f7eed88-2530-4f84-8ee7-f154471b8f87";
/// The default episode ordering — TVDB "official" (aired) order.
pub const DEFAULT_SEASON_TYPE: &str = "official";

/// TVDB's episode image provider uses supported series display orders; absolute
/// episodes use season one except specials, which retain official numbering.
#[must_use]
pub fn episode_image_order(order: &str, season: i32) -> (&str, i32) {
    match order {
        "absolute" if season == 0 => (DEFAULT_SEASON_TYPE, 0),
        "absolute" => ("absolute", 1),
        "regional" | "alternate" | "altdvd" | "dvd" | "alttwo" => (order, season),
        _ => (DEFAULT_SEASON_TYPE, season),
    }
}

/// The raw `DisplayOrder` a series row stores (`SeasonInfo`/`EpisodeInfo.
/// SeriesDisplayOrder`): empty when the row has none.
#[must_use]
pub fn display_order_of(data: Option<&str>) -> String {
    /// The one member read. Deserializing into it skips the blob's other
    /// members without building a `serde_json::Value` tree for them: a Series
    /// DTO reads this on every list page.
    #[derive(Deserialize)]
    struct DisplayOrderOnly {
        #[serde(rename = "DisplayOrder")]
        display_order: Option<String>,
    }
    data.and_then(|data| serde_json::from_str::<DisplayOrderOnly>(data).ok())
        .and_then(|data| data.display_order)
        .unwrap_or_default()
}

/// The ordering `TvdbSeasonProvider.GetMetadata` looks a season up in: the
/// series' display order, `official` when blank (`:65-74`).
#[must_use]
pub fn season_lookup_order(display_order: &str) -> &str {
    if display_order.trim().is_empty() {
        DEFAULT_SEASON_TYPE
    } else {
        display_order
    }
}

/// `ProviderIdsExtensions.GetTvdbId` over a season's or an episode's ids
/// (`Convert.ToInt32(item.GetProviderId("Tvdb"))`): its own `Tvdb` id, 0
/// when it has none. Since plugin `v24` (`228f7b3`) its season and episode
/// providers, metadata and images, look the item up by this id when it is
/// not 0, and through its series only when it is 0. A blank value, which
/// Jellyfin never stores (`SetProviderId` removes it), reads as none.
///
/// `None` when the id is one `Convert.ToInt32` cannot read (not a 32-bit
/// integer): each of those providers reads it before anything else and
/// throws, which upstream counts as the provider's failure, so this counts
/// one ([`note_request_failure`](crate::rate_limit::note_request_failure)).
#[must_use]
pub fn own_tvdb_id(ids: &[(String, String)]) -> Option<i64> {
    let Some(value) = ids
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("Tvdb"))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Some(0);
    };
    let id = value.parse::<i32>().ok().map(i64::from);
    if id.is_none() {
        crate::rate_limit::note_request_failure();
    }
    id
}

/// `TvdbClientManager.GetEpisodeTvdbId`'s season-number lookup for one
/// episode: the TVDB ordering to ask, the season and the episode number. A
/// season-less episode is in season 1; absolute order is always season 1
/// except for specials, which use official order; an order the client does
/// not know is official (the plugin's `switch` is case-sensitive).
#[must_use]
pub fn episode_lookup(
    display_order: &str,
    parent_index: Option<i32>,
    index: i32,
) -> (&str, i32, i32) {
    let (order, season) = episode_image_order(display_order, parent_index.unwrap_or(1));
    (order, season, index)
}

/// How long a resolved TVDB id is reused unless configured otherwise
/// ([`TvdbClient::with_cache_duration`], the server's
/// `FERROFIN_TVDB_CACHE_HOURS`): the plugin's `CacheDurationInHours` default
/// (`PluginConfiguration.cs:14`, `TvdbClientManager.cs:61`), for which its
/// `GetEpisodeTvdbId` caches the episode id it found (`:585-683`) and its
/// `GetSeriesExtendedByIdAsync` the series record a season's id is read
/// from (`:251-271`).
pub const DEFAULT_CACHE_DURATION: std::time::Duration = std::time::Duration::from_hours(1);

/// How old the bearer token may get before the client logs in again, unless
/// configured otherwise ([`TvdbClient::with_token_max_age`], the server's
/// `FERROFIN_TVDB_TOKEN_DAYS`): the plugin's 25 days
/// (`TvdbClientManager.LoginAsync`'s `IsTokenInvalid`), inside the month a
/// TVDB v4 token is valid for.
pub const DEFAULT_TOKEN_MAX_AGE: std::time::Duration = std::time::Duration::from_hours(25 * 24);

/// `(series id, season type, season, episode)` → the episode's TVDB id and
/// when it was resolved.
type EpisodeIdCache = std::collections::HashMap<(i64, String, i32, i32), (std::time::Instant, i64)>;

/// Series id → the seasons its extended record lists and when it was read.
type SeasonIdCache = std::collections::HashMap<i64, (std::time::Instant, Vec<TvdbSeasonRef>)>;

/// One season a series' extended record lists (`SeasonBaseRecord`): what
/// `TvdbSeasonProvider` picks a season's id by.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TvdbSeasonRef {
    /// The season's TVDB id.
    id: i64,
    /// The season number in its ordering.
    number: i64,
    /// The ordering it belongs to (`Type.Type`: `official`, `dvd`,
    /// `absolute`, …).
    season_type: String,
}

/// A credited person from TVDB (`Character`), mapped toward a Ferrofin person row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvdbPerson {
    /// The actor/crew member's name.
    pub name: String,
    /// The Jellyfin person type (`Actor`, `Director`, `Writer`, `GuestStar`,
    /// or `Unknown` for an episode credit of any other type).
    pub person_type: String,
    /// The character/role name, if any.
    pub role: Option<String>,
    /// The profile image URL, if any (a series credit's only: an episode's
    /// is `None`).
    pub image_url: Option<String>,
}

/// A TVDB search candidate (`/search`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TvdbSearchHit {
    /// The numeric TVDB id.
    pub tvdb_id: i64,
    /// The series name.
    pub name: String,
    /// The first-aired year, if parseable.
    pub year: Option<i32>,
    /// A poster/primary image URL, if any.
    pub image_url: Option<String>,
    /// The overview, if any.
    pub overview: Option<String>,
}

/// Mapped series metadata (`/series/{id}/extended`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TvdbSeriesDetails {
    /// The TVDB numeric id.
    pub tvdb_id: i64,
    /// The (base-language) name.
    pub name: Option<String>,
    /// The overview.
    pub overview: Option<String>,
    /// Name translations returned by the extended-record endpoint.
    pub name_translations: Vec<TvdbTranslation>,
    /// Overview translations returned by the extended-record endpoint.
    pub overview_translations: Vec<TvdbTranslation>,
    /// First aired date (`YYYY-MM-DD`).
    pub premiere_date: Option<String>,
    /// Production year, derived from `firstAired`.
    pub production_year: Option<i32>,
    /// End date when the series has ended (`lastAired`), else `None`.
    pub end_date: Option<String>,
    /// The content rating for the requested country (USA fallback).
    pub official_rating: Option<String>,
    /// Genres.
    pub genres: Vec<String>,
    /// Networks/studios (`latestNetwork`/`originalNetwork`).
    pub studios: Vec<String>,
    /// Average runtime in minutes.
    pub runtime_minutes: Option<i32>,
    /// The series status name (e.g. `Continuing`, `Ended`).
    pub status: Option<String>,
    /// The days the series airs (`airsDays`, the true flags in weekday order),
    /// which the TVDB plugin maps onto `Series.AirDays`.
    pub air_days: Vec<ferrofin_model::dto::DayOfWeek>,
    /// The air time (`airsTime`, e.g. `20:00`) — `Series.AirTime`.
    pub air_time: Option<String>,
    /// The URL slug (`TvdbSlug`).
    pub slug: Option<String>,
    /// Official TVDB list ids, separated by semicolons as in the plugin.
    pub collection_ids: Option<String>,
    /// Cross-provider ids resolved from `remoteIds`.
    pub imdb_id: Option<String>,
    /// The TMDB id, if TVDB carries one.
    pub tmdb_id: Option<String>,
    /// The Zap2It id, if present.
    pub zap2it_id: Option<String>,
    /// Cast + key crew.
    pub people: Vec<TvdbPerson>,
    /// The artwork the record lists; [`TvdbClient::series_images`] maps it to
    /// image types.
    pub artworks: Vec<TvdbArtwork>,
}

impl TvdbSeriesDetails {
    /// Applies the metadata language with the plugin's default empty fallback
    /// list and `FallbackToOriginalLanguage=false`. Alias names are excluded.
    pub fn localize(&mut self, language: &str, three_letter_names: &[String]) {
        self.name = translated_text(&self.name_translations, language, three_letter_names, true);
        self.overview = translated_text(
            &self.overview_translations,
            language,
            three_letter_names,
            false,
        );
    }
}

/// Mapped episode metadata (`/episodes/{id}/extended`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvdbEpisodeDetails {
    /// The episode's own TVDB id.
    pub tvdb_id: i64,
    /// The episode's IMDb id.
    pub imdb_id: Option<String>,
    /// Special's position in aired order.
    pub airs_before_episode: Option<i64>,
    /// Season after which a special airs.
    pub airs_after_season: Option<i64>,
    /// Season before which a special airs.
    pub airs_before_season: Option<i64>,
    /// The episode name.
    pub name: Option<String>,
    /// The overview.
    pub overview: Option<String>,
    /// Name translations returned by the extended-record endpoint.
    pub name_translations: Vec<TvdbTranslation>,
    /// Overview translations returned by the extended-record endpoint.
    pub overview_translations: Vec<TvdbTranslation>,
    /// Aired date (`YYYY-MM-DD`).
    pub aired: Option<String>,
    /// Production year, derived from `aired`.
    pub production_year: Option<i32>,
    /// The still/primary image URL, if any.
    pub image_url: Option<String>,
    /// Cast + crew credited on the episode.
    pub people: Vec<TvdbPerson>,
}

impl TvdbEpisodeDetails {
    /// Applies the metadata language with the plugin's default fallback rules.
    pub fn localize(&mut self, language: &str, three_letter_names: &[String]) {
        self.name = translated_text(&self.name_translations, language, three_letter_names, true);
        self.overview = translated_text(
            &self.overview_translations,
            language,
            three_letter_names,
            false,
        );
    }
}

fn translated_text(
    translations: &[TvdbTranslation],
    language: &str,
    three_letter_names: &[String],
    exclude_aliases: bool,
) -> Option<String> {
    translations
        .iter()
        .find(|translation| {
            (!exclude_aliases || !translation.is_alias)
                && translation_matches(&translation.language, language, three_letter_names)
        })
        .and_then(|translation| translation.text.clone())
}

/// Mapped season metadata (`/seasons/{id}/extended?meta=translations`, the
/// plugin's `CustomSeasonExtendedRecord`).
///
/// A season record carries no base-language overview: its text is in its
/// `translations` only, which is where `TvdbSeasonProvider` reads it from
/// ([`translated_overview`](Self::translated_overview)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvdbSeasonDetails {
    /// The season's own TVDB id (`season.Id`), which the plugin sets as the
    /// season's `Tvdb` provider id (`SetTvdbId`, only when positive).
    pub tvdb_id: Option<i64>,
    /// The season's base-language name, if any.
    pub name: Option<String>,
    /// The poster/primary image URL, if any.
    pub image_url: Option<String>,
    /// The name translations (`translations.nameTranslations`).
    pub name_translations: Vec<TvdbTranslation>,
    /// The overview translations (`translations.overviewTranslations`).
    pub overview_translations: Vec<TvdbTranslation>,
}

/// One translation of a TVDB record's name or overview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvdbTranslation {
    /// TVDB's language code: ISO 639-2 (`eng`, `fra`), or one of its own
    /// (`zhtw`, `pt`, `por`).
    pub language: String,
    /// The translated text; `None` when the translation carries none.
    pub text: Option<String>,
    /// An alias rather than the record's name in that language (`isAlias`).
    pub is_alias: bool,
}

impl TvdbSeasonDetails {
    /// The season's overview in `language` —
    /// `TvdbSdkExtensions.GetTranslatedOverviewOrDefault` (`:89-101`): the
    /// overview of the first translation in that language
    /// ([`translation_matches`]), else of one in the plugin's
    /// `FallbackLanguages`. Ferrofin exposes no TheTVDB settings page, so
    /// those are the plugin's default — none — and a season TVDB has no
    /// translation for in `language` gets no overview, as upstream's does.
    #[must_use]
    pub fn translated_overview(
        &self,
        language: &str,
        three_letter_names: &[String],
    ) -> Option<String> {
        self.overview_translations
            .iter()
            .find(|t| translation_matches(&t.language, language, three_letter_names))
            .and_then(|t| t.text.clone())
    }
}

/// `TvdbCultureInfo.GetCultureInfo` (`TvdbCultureInfo.cs:30-44`) over the
/// server's culture table (`ILocalizationManager.GetCultures`, which the
/// plugin keeps): the ISO 639-2 codes (`ThreeLetterISOLanguageNames`) of the
/// first culture whose display name, name, ISO 639-2 codes or two-letter code
/// is `language` (any case); empty when none is.
#[must_use]
pub fn three_letter_language_names(
    cultures: &[ferrofin_model::globalization::CultureDto],
    language: &str,
) -> Vec<String> {
    cultures
        .iter()
        .find(|c| {
            language.eq_ignore_ascii_case(&c.display_name)
                || language.eq_ignore_ascii_case(&c.name)
                || c.three_letter_iso_language_names
                    .iter()
                    .any(|n| language.eq_ignore_ascii_case(n))
                || language.eq_ignore_ascii_case(&c.two_letter_iso_language_name)
        })
        .map_or_default(|c| c.three_letter_iso_language_names.clone())
}

/// `TvdbSdkExtensions.IsMatch` (`:103-127`): whether a TVDB translation's
/// `translation` language is the item's metadata `language`. TVDB's own codes
/// for Traditional Chinese, Brazilian and European Portuguese are matched by
/// name (`zh-TW` → `zhtw`, `pt-BR` → `pt`, `pt-PT` → `por`); any other
/// language matches the ISO 639-2 codes of its culture —
/// `three_letter_names`, the `ThreeLetterISOLanguageNames` the server's
/// culture table lists for `language` (`TvdbCultureInfo.GetCultureInfo`,
/// fed from `ILocalizationManager.GetCultures`). A blank `language` matches
/// nothing.
#[must_use]
pub fn translation_matches(
    translation: &str,
    language: &str,
    three_letter_names: &[String],
) -> bool {
    if language.trim().is_empty() {
        return false;
    }
    let mapped = match language.to_lowercase().as_str() {
        "zh-tw" => Some("zhtw"),
        "pt-br" => Some("pt"),
        "pt-pt" => Some("por"),
        _ => None,
    };
    match mapped {
        Some(mapped) => translation.eq_ignore_ascii_case(mapped),
        None => three_letter_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(translation)),
    }
}

/// Mapped person metadata (`/people/{id}/extended`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TvdbPersonDetails {
    /// The biography, if any (base language).
    pub biography: Option<String>,
    /// The birth date (`YYYY-MM-DD`).
    pub birth: Option<String>,
    /// The death date (`YYYY-MM-DD`).
    pub death: Option<String>,
    /// The birthplace.
    pub birthplace: Option<String>,
}

// ---------------------------------------------------------------------------
// Wire DTOs (TVDB v4 JSON). Field names are camelCase; `/search` uses a few
// snake_case aliases, handled with serde `alias`.
// ---------------------------------------------------------------------------

/// The `{ status, data }` envelope every v4 response carries.
#[derive(Debug, Deserialize)]
struct Envelope<T> {
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct LoginData {
    token: String,
}

#[derive(Debug, Deserialize)]
struct SearchItem {
    #[serde(alias = "tvdb_id")]
    tvdb_id: Option<String>,
    name: Option<String>,
    first_air_time: Option<String>,
    overview: Option<String>,
    image_url: Option<String>,
    aliases: Option<Vec<String>>,
    /// Language (ISO 639-2) → name.
    translations: Option<std::collections::BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct RemoteIdWire {
    id: Option<serde_json::Value>,
    #[serde(alias = "sourceName")]
    source_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NamedWire {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ContentRatingWire {
    name: Option<String>,
    country: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CharacterWire {
    #[serde(alias = "personName")]
    person_name: Option<String>,
    name: Option<String>,
    #[serde(alias = "personImgURL")]
    person_img_url: Option<String>,
    #[serde(alias = "peopleType")]
    people_type: Option<String>,
}

/// One artwork of a series' or a season's record (`ArtworkBaseRecord`), its
/// type still the id TheTVDB numbers it by.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TvdbArtwork {
    image: Option<String>,
    /// The preview `CreateRemoteImageInfo` returns as `ThumbnailUrl`.
    thumbnail: Option<String>,
    #[serde(rename = "type")]
    type_: Option<i64>,
    language: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    score: Option<f64>,
}

impl TvdbArtwork {
    /// A series' artwork as v1.5.1 built it: [`Self::into_image`], but with
    /// TheTVDB's score as `CommunityRating` (so the "choose image" list puts a
    /// language's best-scored artwork first) and a missing dimension left
    /// unknown, which passes a minimum width, as Jellyfin core's
    /// `ItemImageProvider` treats a null width as unknown. Accepted divergence (owner
    /// decision, 2026-11-19) from the plugin's `CreateRemoteImageInfo`, which
    /// sets no rating and reads a missing dimension as 0. Seasons keep the
    /// plugin's conversion.
    fn into_series_image(self, image_type: ImageType) -> Option<TmdbImage> {
        let (score, width, height) = (self.score, self.width, self.height);
        self.into_image(image_type).map(|image| TmdbImage {
            community_rating: score,
            width,
            height,
            ..image
        })
    }

    /// `TvdbSdkExtensions.CreateRemoteImageInfo` (jellyfin-plugin-tvdb
    /// `5c4592f`, `:225-243`): no `CommunityRating` (TheTVDB's score is ignored
    /// here; series artwork takes it, see [`Self::into_series_image`]), and
    /// `Convert.ToInt32` reads a missing dimension as 0. An empty or
    /// `"null"` language is none, as the plugin's language lookup leaves it.
    /// `None` when the artwork has no image.
    fn into_image(self, image_type: ImageType) -> Option<TmdbImage> {
        Some(TmdbImage {
            image_type,
            url: self.image?,
            thumbnail_url: self.thumbnail,
            width: Some(self.width.unwrap_or(0)),
            height: Some(self.height.unwrap_or(0)),
            language: self.language.filter(|l| !l.is_empty() && l != "null"),
            community_rating: None,
            vote_count: None,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtworkTypeWire {
    id: Option<i64>,
    name: Option<String>,
    record_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SeriesExtendedWire {
    translations: Option<TranslationsWire>,
    lists: Option<Vec<ListWire>>,
    seasons: Option<Vec<SeasonRefWire>>,
    name: Option<String>,
    slug: Option<String>,
    overview: Option<String>,
    #[serde(alias = "firstAired")]
    first_aired: Option<String>,
    #[serde(alias = "lastAired")]
    last_aired: Option<String>,
    #[serde(alias = "averageRuntime")]
    average_runtime: Option<i32>,
    #[serde(alias = "airsDays")]
    airs_days: Option<AirsDaysWire>,
    #[serde(alias = "airsTime")]
    airs_time: Option<String>,
    status: Option<NamedWire>,
    genres: Option<Vec<NamedWire>>,
    #[serde(alias = "contentRatings")]
    content_ratings: Option<Vec<ContentRatingWire>>,
    #[serde(alias = "remoteIds")]
    remote_ids: Option<Vec<RemoteIdWire>>,
    #[serde(alias = "latestNetwork")]
    latest_network: Option<NamedWire>,
    #[serde(alias = "originalNetwork")]
    original_network: Option<NamedWire>,
    characters: Option<Vec<CharacterWire>>,
    artworks: Option<Vec<TvdbArtwork>>,
}

/// TVDB v4's `airsDays` object: one flag per weekday — the wire shape is
/// seven booleans, so the bool-heavy-struct lint does not apply.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Default, Deserialize)]
struct AirsDaysWire {
    #[serde(default)]
    sunday: bool,
    #[serde(default)]
    monday: bool,
    #[serde(default)]
    tuesday: bool,
    #[serde(default)]
    wednesday: bool,
    #[serde(default)]
    thursday: bool,
    #[serde(default)]
    friday: bool,
    #[serde(default)]
    saturday: bool,
}

impl AirsDaysWire {
    /// The flagged days in weekday order (Sunday first, as `DayOfWeek`).
    fn days(&self) -> Vec<ferrofin_model::dto::DayOfWeek> {
        use ferrofin_model::dto::DayOfWeek;
        [
            (self.sunday, DayOfWeek::Sunday),
            (self.monday, DayOfWeek::Monday),
            (self.tuesday, DayOfWeek::Tuesday),
            (self.wednesday, DayOfWeek::Wednesday),
            (self.thursday, DayOfWeek::Thursday),
            (self.friday, DayOfWeek::Friday),
            (self.saturday, DayOfWeek::Saturday),
        ]
        .into_iter()
        .filter_map(|(airs, day)| airs.then_some(day))
        .collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListWire {
    id: Option<i64>,
    #[serde(default)]
    is_official: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeExtendedWire {
    translations: Option<TranslationsWire>,
    remote_ids: Option<Vec<RemoteIdWire>>,
    airs_before_episode: Option<i64>,
    airs_after_season: Option<i64>,
    airs_before_season: Option<i64>,
    name: Option<String>,
    overview: Option<String>,
    aired: Option<String>,
    image: Option<String>,
    characters: Option<Vec<CharacterWire>>,
}

/// A series record's `seasons` entry (`SeasonBaseRecord`).
#[derive(Debug, Deserialize)]
struct SeasonRefWire {
    id: Option<i64>,
    number: Option<i64>,
    #[serde(rename = "type")]
    season_type: Option<SeasonTypeWire>,
}

/// `SeasonType`: the ordering a season belongs to.
#[derive(Debug, Deserialize)]
struct SeasonTypeWire {
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl SeasonRefWire {
    /// The season as the cache keeps it; `None` without an id, a number or
    /// an ordering.
    fn into_ref(self) -> Option<TvdbSeasonRef> {
        Some(TvdbSeasonRef {
            id: self.id.filter(|id| *id > 0)?,
            number: self.number?,
            season_type: self.season_type?.kind?,
        })
    }
}

/// The part of a series' extended record that lists its seasons — all the
/// short record (`?short=true`) the season provider asks for is read for.
#[derive(Debug, Deserialize)]
struct SeriesSeasonsWire {
    seasons: Option<Vec<SeasonRefWire>>,
}

#[derive(Debug, Deserialize)]
struct SeasonExtendedWire {
    id: Option<i64>,
    name: Option<String>,
    image: Option<String>,
    translations: Option<TranslationsWire>,
}

/// `TranslationExtended`, the `meta=translations` block.
#[derive(Debug, Deserialize)]
struct TranslationsWire {
    #[serde(alias = "nameTranslations")]
    name_translations: Option<Vec<TranslationWire>>,
    #[serde(alias = "overviewTranslations")]
    overview_translations: Option<Vec<TranslationWire>>,
}

/// One `Translation`.
#[derive(Debug, Deserialize)]
struct TranslationWire {
    language: Option<String>,
    name: Option<String>,
    overview: Option<String>,
    #[serde(alias = "isAlias")]
    is_alias: Option<bool>,
}

/// A translation list as [`TvdbTranslation`]s of the field `text` reads; an
/// entry with no language is dropped (nothing can match it).
fn translations_of(
    list: Option<Vec<TranslationWire>>,
    text: fn(TranslationWire) -> Option<String>,
) -> Vec<TvdbTranslation> {
    list.unwrap_or_default()
        .into_iter()
        .filter_map(|t| {
            let language = t.language.clone().filter(|l| !l.is_empty())?;
            let is_alias = t.is_alias.unwrap_or(false);
            Some(TvdbTranslation {
                language,
                text: text(t),
                is_alias,
            })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct PersonExtendedWire {
    biography: Option<String>,
    #[serde(alias = "birthDate")]
    birth: Option<String>,
    #[serde(alias = "deathDate")]
    death: Option<String>,
    #[serde(alias = "birthPlace")]
    birthplace: Option<String>,
}

/// A TVDB v4 client. Cheap to clone (wraps a [`reqwest::Client`]); caches the
/// bearer token.
pub struct TvdbClient {
    http: reqwest::Client,
    limiter: RateLimiter,
    api_key: SecretString,
    pin: Option<String>,
    /// The bearer token and when it was obtained, by the wall clock as the
    /// plugin's `DateTime.UtcNow` (TheTVDB expires it by wall time, which a
    /// monotonic clock stops counting while the host is suspended). A tokio
    /// mutex, held across the `/login` request, so concurrent callers share
    /// one login.
    token: tokio::sync::Mutex<Option<(std::time::SystemTime, String)>>,
    /// How old [`token`](Self::token) may get before a new login.
    token_max_age: std::time::Duration,
    base_url: String,
    /// The episode ids [`episode_by_number`](Self::episode_by_number)
    /// resolved, kept for `cache_duration` as the
    /// plugin keeps them, so a refresh repeated within that time asks for
    /// the episode record only.
    episode_ids: Mutex<EpisodeIdCache>,
    /// The seasons each series' extended record listed, kept for
    /// `cache_duration` as the plugin keeps the
    /// record ([`season_id`](Self::season_id)).
    season_ids: Mutex<SeasonIdCache>,
    /// TheTVDB's `/artwork/types` list and when it was read
    /// ([`image_types`](Self::image_types)). A tokio mutex, held across the
    /// request, so concurrent callers share one.
    artwork_types: tokio::sync::Mutex<Option<(std::time::Instant, Vec<ArtworkTypeWire>)>>,
    /// The list's own limiter: every series and season without it asks for
    /// it, and while it fails those requests must not open the circuit the
    /// metadata requests go through.
    artwork_types_limiter: RateLimiter,
    /// How long both caches keep an entry: the plugin's
    /// `CacheDurationInHours` ([`DEFAULT_CACHE_DURATION`] unless set).
    cache_duration: std::time::Duration,
}

impl std::fmt::Debug for TvdbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TvdbClient")
            .field("has_pin", &self.pin.is_some())
            .field(
                "has_token",
                &self.token.try_lock().is_ok_and(|t| t.is_some()),
            )
            .finish_non_exhaustive()
    }
}

impl Default for TvdbClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TvdbClient {
    /// A client using the built-in project API key and no subscriber PIN.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config("", "")
    }

    /// A client with an optional user API key (empty → built-in project key) and
    /// an optional subscriber PIN (empty → none).
    #[must_use]
    pub fn with_config(api_key: &str, pin: &str) -> Self {
        let key = if api_key.is_empty() {
            PROJECT_API_KEY
        } else {
            api_key
        };
        Self {
            http: crate::http_client::client(),
            limiter: RateLimiter::new("tvdb"),
            api_key: SecretString::from(key.to_owned()),
            pin: (!pin.is_empty()).then(|| pin.to_owned()),
            token: tokio::sync::Mutex::new(None),
            token_max_age: DEFAULT_TOKEN_MAX_AGE,
            base_url: API_BASE.to_owned(),
            episode_ids: Mutex::new(EpisodeIdCache::new()),
            season_ids: Mutex::new(SeasonIdCache::new()),
            artwork_types: tokio::sync::Mutex::new(None),
            artwork_types_limiter: RateLimiter::new("tvdb"),
            cache_duration: DEFAULT_CACHE_DURATION,
        }
    }

    /// Sets how long resolved ids are reused — the plugin's
    /// `CacheDurationInHours` setting, which covers the episode ids and each
    /// series' season list.
    #[must_use]
    pub fn with_cache_duration(mut self, duration: std::time::Duration) -> Self {
        self.cache_duration = duration;
        self
    }

    /// How long this client reuses what it resolved: the plugin's
    /// `CacheDurationInHours`, the one duration its `TvdbClientManager`
    /// keeps every response for.
    #[must_use]
    pub fn cache_duration(&self) -> std::time::Duration {
        self.cache_duration
    }

    /// Sets how old the bearer token may get before the client logs in again
    /// ([`DEFAULT_TOKEN_MAX_AGE`] unless set).
    #[must_use]
    pub fn with_token_max_age(mut self, max_age: std::time::Duration) -> Self {
        self.token_max_age = max_age;
        self
    }

    /// Points the client at a different API root (a mock server in tests).
    ///
    /// `pub`, matching `TmdbClient::with_base_url`: while this was
    /// crate-private, every TVDB **hit** path in the library scan was
    /// structurally unreachable from `ferrofin-core`'s tests, so those branches
    /// could be deleted with the whole suite still green.
    #[must_use]
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        base_url
            .trim_end_matches('/')
            .clone_into(&mut self.base_url);
        self
    }

    /// The cached bearer token, logging in on first use and again once it is
    /// older than the token max age (the plugin's `LoginAsync`). The lock is
    /// held across the login, so concurrent callers send one `/login`.
    /// Returns `None` if login fails (the caller then yields no data —
    /// best-effort, like the plugin).
    async fn token(&self) -> Option<String> {
        let mut guard = self.token.lock().await;
        // A clock set back since the login (`elapsed` fails) renews too.
        if let Some((obtained, token)) = guard.as_ref()
            && obtained.elapsed().is_ok_and(|age| age < self.token_max_age)
        {
            return Some(token.clone());
        }
        let mut body = serde_json::Map::new();
        body.insert(
            "apikey".to_owned(),
            self.api_key.expose_secret().to_owned().into(),
        );
        if let Some(pin) = &self.pin {
            body.insert("pin".to_owned(), pin.clone().into());
        }
        let resp = self
            .http
            .post(format!("{}/login", self.base_url))
            .json(&body)
            .send_limited(&self.limiter)
            .await
            .ok()?;
        let env: Envelope<LoginData> = resp.counted_json().await.ok()?;
        let token = env.data?.token;
        *guard = Some((std::time::SystemTime::now(), token.clone()));
        Some(token)
    }

    /// GETs `path` (with optional query pairs) as an authenticated v4 call and
    /// returns the parsed `data` payload, or `None` on any failure.
    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Option<T> {
        self.get_through(&self.limiter, path, query).await
    }

    /// [`get`](Self::get) through `limiter`.
    async fn get_through<T: for<'de> Deserialize<'de>>(
        &self,
        limiter: &RateLimiter,
        path: &str,
        query: &[(&str, String)],
    ) -> Option<T> {
        let token = self.token().await?;
        let resp = self
            .http
            .get(format!("{}{path}", self.base_url))
            .bearer_auth(token)
            .query(query)
            .send_limited(limiter)
            .await
            .ok()?;
        let env: Envelope<T> = resp.counted_json().await.ok()?;
        env.data
    }

    /// Searches TVDB for a series by name. Port of the query, ranking and
    /// filter of `TvdbSeriesProvider.FindSeries` and `FindSeriesInternal`;
    /// each hit carries its Tvdb id only (upstream also reads every hit's
    /// extended record for its IMDb, Zap2It and TMDb ids, which this does not):
    ///
    /// - the query is `name` parsed (`ParseName`: no trailing year, no release
    ///   clutter) in its comparable form ([`comparable_name`]), five results,
    ///   no year in the request — a `Show.2026` folder searches `show`;
    /// - each hit's titles are its name in `language` (else its name) and its
    ///   aliases, and its year is its first air date's;
    /// - the hits are ranked: a title equal to `name`, then a title containing
    ///   the parsed name, then the year parsed from `name`, then a title
    ///   containing the comparable name, then TVDB's order;
    /// - a known `year` drops every hit dated more than a year from it (a hit
    ///   without a date is kept).
    ///
    /// `three_letter_names` are `language`'s ISO 639-2 codes
    /// ([`three_letter_language_names`]), which the translations are keyed by.
    pub async fn search(
        &self,
        name: &str,
        year: Option<i32>,
        language: &str,
        three_letter_names: &[String],
    ) -> Vec<TvdbSearchHit> {
        let parsed = ferrofin_naming::video::video_resolver::parse_name(
            name,
            crate::provider_manager::naming_options(),
        );
        let (parsed_name, parsed_year) = (parsed.name, parsed.year);
        let comparable = comparable_name(&parsed_name);
        let query = vec![
            ("query", comparable.clone()),
            ("type", "series".to_owned()),
            ("limit", "5".to_owned()),
        ];
        let items: Vec<SearchItem> = self.get("/search", &query).await.unwrap_or_default();
        let mut ranked: Vec<(Vec<String>, TvdbSearchHit)> = items
            .into_iter()
            .filter_map(|it| {
                let tvdb_id = it.tvdb_id.as_deref()?.parse::<i64>().ok()?;
                let title = it
                    .translations
                    .as_ref()
                    .and_then(|translations| {
                        translations.iter().find_map(|(lang, title)| {
                            translation_matches(lang, language, three_letter_names)
                                .then(|| title.clone())
                        })
                    })
                    .or(it.name)?;
                let mut titles = vec![title.clone()];
                titles.extend(it.aliases.unwrap_or_default());
                // `DateTime.TryParse(First_air_time)`; never the `year` field.
                let year = it.first_air_time.as_deref().and_then(year_of);
                Some((
                    titles,
                    TvdbSearchHit {
                        tvdb_id,
                        name: title,
                        year,
                        image_url: it.image_url,
                        overview: it.overview,
                    },
                ))
            })
            .collect();
        let contains = |titles: &[String], needle: &str| {
            let needle = needle.to_lowercase();
            titles
                .iter()
                .any(|title| title.to_lowercase().contains(&needle))
        };
        // `OrderBy` … `ThenBy(list.IndexOf)`: a stable sort keeps TVDB's order.
        ranked.sort_by_key(|(titles, hit)| {
            (
                !titles
                    .iter()
                    .any(|title| title.to_lowercase() == name.to_lowercase()),
                !contains(titles, &parsed_name),
                !(hit.year.is_some() && hit.year == parsed_year),
                !contains(titles, &comparable),
            )
        });
        ranked
            .into_iter()
            .map(|(_, hit)| hit)
            .filter(|hit| match (year, hit.year) {
                // "Allow one year tolerance".
                (Some(year), Some(hit_year)) => (year - hit_year).abs() <= 1,
                _ => true,
            })
            .collect()
    }

    /// Resolves an IMDb, Zap2It or TMDB id through TVDB's remote-id search.
    /// Only series results are eligible; unrelated movie/person hits are ignored.
    pub async fn series_by_remote_id(&self, remote_id: &str) -> Option<i64> {
        #[derive(Deserialize)]
        struct SeriesRef {
            id: Option<i64>,
        }
        #[derive(Deserialize)]
        struct Hit {
            series: Option<SeriesRef>,
        }
        let remote_id = remote_id.trim();
        if remote_id.is_empty() {
            return None;
        }
        // Provider ids are alphanumeric (Zap2It also uses punctuation).
        // Do not let malformed stored ids alter the URL path or query.
        if !remote_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return None;
        }
        let encoded = remote_id;
        let hits: Vec<Hit> = self
            .get(&format!("/search/remoteid/{encoded}"), &[])
            .await?;
        hits.into_iter()
            .find_map(|hit| hit.series.and_then(|s| s.id).filter(|id| *id > 0))
    }

    /// Fetches and maps full series metadata for `country_code` (three-letter
    /// ISO, for the content-rating pick), with the artwork the record lists
    /// ([`series_images`](Self::series_images) maps it). Port of
    /// `FetchSeriesMetadata`.
    pub async fn series_details(
        &self,
        tvdb_id: i64,
        country_code: &str,
    ) -> Option<TvdbSeriesDetails> {
        let mut wire: SeriesExtendedWire = self
            .get(
                &format!("/series/{tvdb_id}/extended"),
                &[("meta", "translations".to_owned())],
            )
            .await?;
        // The full record lists the same seasons as the short one the
        // season provider reads them from, so a season refreshed after its
        // series resolves its id with no request of its own.
        self.remember_seasons(tvdb_id, wire.seasons.take());
        Some(map_series(tvdb_id, wire, country_code))
    }

    /// A series' artwork as images: `TvdbSeriesImageProvider.GetImages`
    /// (plugin `v24`) over the artwork its record lists. Empty when
    /// `/artwork/types` could not be read, where the plugin throws; that
    /// failure is counted by the request and not kept, so the next call reads
    /// the list again.
    pub async fn series_images(&self, details: &TvdbSeriesDetails) -> Vec<TmdbImage> {
        let Some(types) = self.image_types().await else {
            return Vec::new();
        };
        details
            .artworks
            .iter()
            .filter_map(|art| {
                let image_type = artwork_image_type(&types, "series", art.type_)?;
                art.clone().into_series_image(image_type)
            })
            .collect()
    }

    /// Fetches and maps a single episode's metadata. Port of the episode arm of
    /// `TvdbEpisodeProvider`.
    pub async fn episode_details(&self, episode_id: i64) -> Option<TvdbEpisodeDetails> {
        let wire: EpisodeExtendedWire = self
            .get(
                &format!("/episodes/{episode_id}/extended"),
                &[("meta", "translations".to_owned())],
            )
            .await?;
        let production_year = wire.aired.as_deref().and_then(year_of);
        let (names, overviews) = wire.translations.map_or((None, None), |t| {
            (t.name_translations, t.overview_translations)
        });
        Some(TvdbEpisodeDetails {
            tvdb_id: episode_id,
            imdb_id: wire
                .remote_ids
                .unwrap_or_default()
                .into_iter()
                .find(|id| {
                    id.source_name
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case("IMDB"))
                })
                .and_then(|id| id.id)
                .map(|id| remote_id_to_string(&id)),
            airs_before_episode: wire.airs_before_episode,
            airs_after_season: wire.airs_after_season,
            airs_before_season: wire.airs_before_season,
            name: wire.name,
            overview: wire.overview,
            name_translations: translations_of(names, |t| t.name),
            overview_translations: translations_of(overviews, |t| t.overview),
            aired: wire.aired,
            production_year,
            image_url: wire.image,
            people: map_characters(wire.characters, true),
        })
    }

    /// Resolves the TVDB episode id for a series' `season`/`number` in the given
    /// ordering (`season_type`, default `official`), then fetches its metadata.
    /// Port of `GetEpisodeTvdbId` (the SxE arm).
    pub async fn episode_by_number(
        &self,
        series_id: i64,
        season_type: &str,
        season: i32,
        number: i32,
    ) -> Option<TvdbEpisodeDetails> {
        #[derive(Deserialize)]
        struct EpisodeRef {
            id: Option<i64>,
            #[serde(alias = "seasonNumber")]
            season_number: Option<i32>,
            number: Option<i32>,
        }
        #[derive(Deserialize)]
        struct EpisodesPayload {
            episodes: Option<Vec<EpisodeRef>>,
        }
        let key = (series_id, season_type.to_owned(), season, number);
        let cached = self.episode_ids.lock().ok().and_then(|ids| {
            ids.get(&key)
                .filter(|(at, _)| at.elapsed() < self.cache_duration)
                .map(|(_, id)| *id)
        });
        let id = if let Some(id) = cached {
            id
        } else {
            let payload: EpisodesPayload = self
                .get(
                    &format!("/series/{series_id}/episodes/{season_type}"),
                    &[
                        ("season", season.to_string()),
                        ("episodeNumber", number.to_string()),
                    ],
                )
                .await?;
            let id = payload
                .episodes?
                .into_iter()
                .find(|e| e.season_number == Some(season) && e.number == Some(number))
                .and_then(|e| e.id)?;
            // Only a found id is kept, as the plugin keeps it; the expired
            // entries go on every write, so the map holds at most one TTL's
            // worth of lookups.
            if let Ok(mut ids) = self.episode_ids.lock() {
                ids.retain(|_, (at, _)| at.elapsed() < self.cache_duration);
                ids.insert(key, (std::time::Instant::now(), id));
            }
            id
        };
        self.episode_details(id).await
    }

    /// The TVDB id of season `number` of series `series_id` in the
    /// `season_type` ordering — the identity step of `TvdbSeasonProvider.
    /// GetMetadata` (`:76-90`): the first season the series' extended record
    /// lists with that number and an ordering of that name (any case).
    ///
    /// The plugin reads the short record (`GetSeriesExtendedByIdAsync(…,
    /// small: true)`) and caches it for `CacheDurationInHours`
    /// (`TvdbClientManager.cs:251-271`); this keeps the record's season list
    /// for `cache_duration`, also when [`series_details`](Self::series_details)
    /// read the full record, which lists the same seasons. `None` when the
    /// series lists no such season, or the record could not be read (a
    /// failure, counted by the request).
    pub async fn season_id(&self, series_id: i64, season_type: &str, number: i32) -> Option<i64> {
        let pick = |seasons: &[TvdbSeasonRef]| {
            seasons
                .iter()
                .find(|s| {
                    s.number == i64::from(number) && s.season_type.eq_ignore_ascii_case(season_type)
                })
                .map(|s| s.id)
        };
        let cached = self.season_ids.lock().ok().and_then(|cache| {
            cache
                .get(&series_id)
                .filter(|(at, _)| at.elapsed() < self.cache_duration)
                .map(|(_, seasons)| pick(seasons))
        });
        if let Some(found) = cached {
            return found;
        }
        let wire: SeriesSeasonsWire = self
            .get(
                &format!("/series/{series_id}/extended"),
                &[("short", "true".to_owned())],
            )
            .await?;
        let seasons = self.remember_seasons(series_id, wire.seasons);
        pick(&seasons)
    }

    /// Keeps the seasons a series' extended record listed for
    /// `cache_duration` and returns them. The expired entries go on every
    /// write, so the map holds at most one cache duration's worth of series.
    fn remember_seasons(
        &self,
        series_id: i64,
        seasons: Option<Vec<SeasonRefWire>>,
    ) -> Vec<TvdbSeasonRef> {
        let seasons: Vec<TvdbSeasonRef> = seasons
            .unwrap_or_default()
            .into_iter()
            .filter_map(SeasonRefWire::into_ref)
            .collect();
        if let Ok(mut cache) = self.season_ids.lock() {
            cache.retain(|_, (at, _)| at.elapsed() < self.cache_duration);
            cache.insert(series_id, (std::time::Instant::now(), seasons.clone()));
        }
        seasons
    }

    /// `TvdbSeasonImageProvider.GetSeasonArtworks` (plugin `v24`,
    /// `228f7b3`): the artwork of the season's own `Tvdb` id (`own_id`, 0 for
    /// none), else of season `number` of series `series_id` in the selected
    /// ordering; when that season has no art, the official season's, whose
    /// id is read from the series only then, and not asked twice.
    pub async fn season_images(
        &self,
        own_id: i64,
        series_id: Option<i64>,
        season_type: &str,
        number: i32,
    ) -> Vec<TmdbImage> {
        let Some(types) = self.image_types().await else {
            return Vec::new();
        };
        let first = match (own_id, series_id) {
            (0, Some(series)) => self.season_id(series, season_type, number).await,
            (0, None) => None,
            (own, _) => Some(own),
        };
        if let Some(images) = match first {
            Some(id) => self.season_artwork(id, &types).await,
            None => None,
        } {
            return images;
        }
        let official = match series_id {
            Some(series)
                if own_id != 0 || !season_type.eq_ignore_ascii_case(DEFAULT_SEASON_TYPE) =>
            {
                self.season_id(series, DEFAULT_SEASON_TYPE, number).await
            }
            _ => None,
        };
        match official.filter(|id| Some(*id) != first) {
            Some(id) => self.season_artwork(id, &types).await.unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// Season `id`'s artwork of the season types TheTVDB's `/artwork/types`
    /// lists; `None` when the request failed or the season has no artwork,
    /// which [`season_images`](Self::season_images) falls back from.
    async fn season_artwork(&self, id: i64, types: &[ArtworkTypeWire]) -> Option<Vec<TmdbImage>> {
        #[derive(Deserialize)]
        struct SeasonArtwork {
            artwork: Option<Vec<TvdbArtwork>>,
        }
        let artwork = self
            .get::<SeasonArtwork>(&format!("/seasons/{id}/extended"), &[])
            .await?
            .artwork
            .filter(|artwork| !artwork.is_empty())?;
        Some(
            artwork
                .into_iter()
                .filter_map(|art| {
                    let image_type = artwork_image_type(types, "season", art.type_)?;
                    art.into_image(image_type)
                })
                .collect(),
        )
    }

    /// TheTVDB's `/artwork/types` list (`GetArtworkTypeAsync`); `None` when it
    /// could not be read.
    async fn image_types(&self) -> Option<Vec<ArtworkTypeWire>> {
        let mut cache = self.artwork_types.lock().await;
        // TvdbClientManager caches reference lists for seven days by default.
        if let Some((_, types)) = cache
            .as_ref()
            .filter(|(at, _)| at.elapsed() < std::time::Duration::from_hours(168))
        {
            return Some(types.clone());
        }
        let types: Vec<ArtworkTypeWire> = self
            .get_through(&self.artwork_types_limiter, "/artwork/types", &[])
            .await?;
        *cache = Some((std::time::Instant::now(), types.clone()));
        Some(types)
    }

    /// Fetches and maps a season's record with its translations
    /// (`GetSeasonByIdAsync`, `/seasons/{id}/extended?meta=translations`,
    /// `TvdbClientManager.cs:309-327`).
    pub async fn season_details(&self, season_id: i64) -> Option<TvdbSeasonDetails> {
        let wire: SeasonExtendedWire = self
            .get(
                &format!("/seasons/{season_id}/extended"),
                &[("meta", "translations".to_owned())],
            )
            .await?;
        let (names, overviews) = wire.translations.map_or((None, None), |t| {
            (t.name_translations, t.overview_translations)
        });
        Some(TvdbSeasonDetails {
            tvdb_id: wire.id.filter(|id| *id > 0),
            name: wire.name,
            image_url: wire.image,
            name_translations: translations_of(names, |t| t.name),
            overview_translations: translations_of(overviews, |t| t.overview),
        })
    }

    /// Fetches and maps a person's biography. Port of `TvdbPersonProvider`.
    pub async fn person_details(&self, person_id: i64) -> Option<TvdbPersonDetails> {
        let wire: PersonExtendedWire = self
            .get(
                &format!("/people/{person_id}/extended"),
                &[("meta", "translations".to_owned())],
            )
            .await?;
        Some(TvdbPersonDetails {
            biography: wire.biography,
            birth: wire.birth,
            death: wire.death,
            birthplace: wire.birthplace,
        })
    }
}

/// `TvdbUtils.GetComparableName`: lower-cased (NFC), `", the"` and `"the "`
/// removed, `&` spelled "and", modifier letters and non-spacing marks
/// removed, and every run of non-word characters (and `_`) one space.
///
/// ACCEPTED DIVERGENCE (don't-port-bugs): upstream removes `"the "` inside a
/// word too, so "Breathe Easy" searches as "brea easy"; here it must start a
/// word.
#[must_use]
pub fn comparable_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    static THE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\bthe ").expect("valid regex"));
    static MARKS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Lm}\p{Mn}]").expect("valid regex"));
    static SEPARATORS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[\W\p{Pc}]+").expect("valid regex"));
    let name = name
        .to_lowercase()
        .nfc()
        .collect::<String>()
        .replace(", the", "");
    let name = THE.replace_all(&name, " ").replace('&', " and ");
    let name = MARKS.replace_all(&name, "");
    SEPARATORS.replace_all(&name, " ").trim().to_owned()
}

/// The four-digit year in a `YYYY-MM-DD` (or `YYYY…`) date string.
fn year_of(date: &str) -> Option<i32> {
    date.get(0..4).and_then(|y| y.parse::<i32>().ok())
}

/// The image type of an artwork of type `id` on a `record` (`series` or
/// `season`): the type `/artwork/types` lists under that id for that record,
/// mapped by its name (`TvdbSdkExtensions.GetImageType`).
fn artwork_image_type(
    types: &[ArtworkTypeWire],
    record: &str,
    id: Option<i64>,
) -> Option<ImageType> {
    let kind = types.iter().find(|kind| {
        kind.id.is_some()
            && kind.id == id
            && kind
                .record_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case(record))
    })?;
    match kind.name.as_deref()?.to_ascii_lowercase().as_str() {
        "poster" => Some(ImageType::Primary),
        "banner" => Some(ImageType::Banner),
        "background" => Some(ImageType::Backdrop),
        "clearlogo" => Some(ImageType::Logo),
        "clearart" => Some(ImageType::Art),
        _ => None,
    }
}

/// Maps the `characters` array to [`TvdbPerson`]s (empty name skipped), the
/// `peopleType` matched case-insensitively against the four the plugin names.
///
/// An episode's (`TvdbEpisodeProvider.MapEpisodeToResult`): any other type is
/// `Unknown`, only an actor or a guest star keeps the character as its role,
/// and no person image is kept. A series' keeps every role and image, and any
/// other type is `Actor`, as `TvdbSeriesProvider.MapActorsToResult` types
/// every series credit; Ferrofin keeps a director, writer or guest star as
/// such (see the module's port notes).
fn map_characters(characters: Option<Vec<CharacterWire>>, episode: bool) -> Vec<TvdbPerson> {
    characters
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let name = c.person_name.filter(|n| !n.trim().is_empty())?;
            let named = c.people_type.as_deref().and_then(|tvdb| {
                [
                    ("Actor", "Actor"),
                    ("Director", "Director"),
                    ("Writer", "Writer"),
                    ("Guest Star", "GuestStar"),
                ]
                .into_iter()
                .find_map(|(wire, kind)| wire.eq_ignore_ascii_case(tvdb).then_some(kind))
            });
            let role = c.name.filter(|r| !r.is_empty());
            let (person_type, role, image_url) = if episode {
                let kind = named.unwrap_or("Unknown");
                let plays = matches!(kind, "Actor" | "GuestStar");
                (kind, role.filter(|_| plays), None)
            } else {
                let image = c.person_img_url.filter(|u| !u.is_empty());
                (named.unwrap_or("Actor"), role, image)
            };
            Some(TvdbPerson {
                name,
                person_type: person_type.to_owned(),
                role,
                image_url,
            })
        })
        .collect()
}

/// Maps the raw series wire record to [`TvdbSeriesDetails`], resolving the
/// content rating (country match then USA fallback), networks and remote ids.
/// Pure — the oracle for the mapping tests.
fn map_series(tvdb_id: i64, wire: SeriesExtendedWire, country_code: &str) -> TvdbSeriesDetails {
    let (names, overviews) = wire.translations.map_or((None, None), |t| {
        (t.name_translations, t.overview_translations)
    });
    let production_year = wire.first_aired.as_deref().and_then(year_of);
    // `lastAired` is the end date only for series that have ended.
    let end_date = wire
        .status
        .as_ref()
        .and_then(|s| s.name.as_deref())
        .is_some_and(|s| s.eq_ignore_ascii_case("Ended"))
        .then(|| wire.last_aired.clone())
        .flatten();

    let ratings = wire.content_ratings.unwrap_or_default();
    let official_rating = ratings
        .iter()
        .find(|r| {
            r.country
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(country_code))
        })
        .or_else(|| {
            ratings.iter().find(|r| {
                r.country
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case("usa"))
            })
        })
        .and_then(|r| r.name.clone());

    let studios = wire
        .latest_network
        .and_then(|n| n.name)
        .or_else(|| wire.original_network.and_then(|n| n.name))
        .into_iter()
        .collect();

    let remote_ids = wire.remote_ids.unwrap_or_default();
    let find_remote = |source: &str| -> Option<String> {
        remote_ids
            .iter()
            .find(|r| {
                r.source_name
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(source))
            })
            .and_then(|r| r.id.as_ref())
            .map(remote_id_to_string)
    };

    TvdbSeriesDetails {
        tvdb_id,
        name: wire.name,
        overview: wire.overview,
        name_translations: translations_of(names, |t| t.name),
        overview_translations: translations_of(overviews, |t| t.overview),
        premiere_date: wire.first_aired,
        production_year,
        end_date,
        official_rating,
        genres: wire
            .genres
            .unwrap_or_default()
            .into_iter()
            .filter_map(|g| g.name)
            .collect(),
        studios,
        runtime_minutes: wire.average_runtime,
        status: wire.status.and_then(|s| s.name),
        air_days: wire.airs_days.as_ref().map_or_default(AirsDaysWire::days),
        air_time: wire.airs_time.filter(|t| !t.is_empty()),
        slug: wire.slug,
        collection_ids: official_collection_ids(wire.lists),
        imdb_id: find_remote("IMDB"),
        tmdb_id: find_remote("TheMovieDB.com")
            .map(|id| id.split('-').next().unwrap_or_default().to_owned()),
        zap2it_id: find_remote("Zap2It"),
        people: map_characters(wire.characters, false),
        artworks: wire.artworks.unwrap_or_default(),
    }
}

/// TVDB's official list ids use the plugin's trailing-semicolon format.
fn official_collection_ids(lists: Option<Vec<ListWire>>) -> Option<String> {
    use std::fmt::Write as _;
    let mut ids = String::new();
    for id in lists
        .unwrap_or_default()
        .into_iter()
        .filter(|list| list.is_official)
        .filter_map(|list| list.id.filter(|id| *id > 0))
    {
        let _ = write!(ids, "{id};");
    }
    (!ids.is_empty()).then_some(ids)
}

/// A `remoteIds` id is sometimes a JSON string, sometimes a number.
fn remote_id_to_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[rstest::rstest]
    #[case("", Some(2), 5, "official", 2, 5)]
    #[case("", None, 5, "official", 1, 5)]
    #[case("official", Some(0), 3, "official", 0, 3)]
    #[case("dvd", Some(2), 5, "dvd", 2, 5)]
    #[case("alttwo", None, 5, "alttwo", 1, 5)]
    #[case("regional", Some(3), 1, "regional", 3, 1)]
    #[case("absolute", Some(4), 61, "absolute", 1, 61)]
    #[case("absolute", None, 61, "absolute", 1, 61)]
    #[case("absolute", Some(0), 2, "official", 0, 2)]
    // The plugin's switch is case-sensitive: anything else is aired order.
    #[case("Absolute", Some(4), 61, "official", 4, 61)]
    #[case("PremiereDate", Some(2), 5, "official", 2, 5)]
    fn episode_lookup_follows_the_plugin_switch(
        #[case] order: &str,
        #[case] parent: Option<i32>,
        #[case] index: i32,
        #[case] expected_order: &str,
        #[case] expected_season: i32,
        #[case] expected_index: i32,
    ) {
        assert_eq!(
            super::episode_lookup(order, parent, index),
            (expected_order, expected_season, expected_index)
        );
    }

    #[test]
    fn display_order_is_read_raw_and_season_lookups_default_to_official() {
        assert_eq!(
            super::display_order_of(Some(r#"{"DisplayOrder":"dvd"}"#)),
            "dvd"
        );
        assert_eq!(
            super::display_order_of(Some(r#"{"DisplayOrder":null}"#)),
            ""
        );
        assert_eq!(super::display_order_of(Some("not json")), "");
        assert_eq!(super::display_order_of(None), "");
        // The blob's other members are skipped, whatever their shape.
        assert_eq!(
            super::display_order_of(Some(
                r#"{"AirDays":["Monday"],"Status":"Ended","Nested":{"A":[1,2,{"B":null}]},"DisplayOrder":"absolute","AirTime":"20:00"}"#
            )),
            "absolute"
        );
        assert_eq!(super::display_order_of(Some("{}")), "");
        assert_eq!(super::display_order_of(Some("")), "");
        // An escaped string reads as its text; a value that is not a string
        // reads as none, as `Value::as_str` did.
        assert_eq!(
            super::display_order_of(Some(r#"{"DisplayOrder":"dvd"}"#)),
            "dvd"
        );
        assert_eq!(super::display_order_of(Some(r#"{"DisplayOrder":3}"#)), "");
        assert_eq!(super::season_lookup_order(""), "official");
        assert_eq!(super::season_lookup_order("  "), "official");
        assert_eq!(super::season_lookup_order("dvd"), "dvd");
        assert_eq!(super::season_lookup_order("Absolute"), "Absolute");
    }

    use super::*;

    #[test]
    fn series_and_episode_localization_exclude_aliases_and_do_not_fall_back_to_base_text() {
        let names = vec![
            TvdbTranslation {
                language: "deu".into(),
                text: Some("Alias".into()),
                is_alias: true,
            },
            TvdbTranslation {
                language: "deu".into(),
                text: Some("Deutsch".into()),
                is_alias: false,
            },
            TvdbTranslation {
                language: "eng".into(),
                text: Some("English".into()),
                is_alias: false,
            },
        ];
        let overviews = vec![TvdbTranslation {
            language: "deu".into(),
            text: Some("Beschreibung".into()),
            is_alias: false,
        }];
        let mut series = TvdbSeriesDetails {
            name: Some("Base name".into()),
            overview: Some("Base overview".into()),
            name_translations: names.clone(),
            overview_translations: overviews.clone(),
            ..Default::default()
        };
        let mut episode = TvdbEpisodeDetails {
            name: Some("Base episode".into()),
            overview: Some("Base synopsis".into()),
            name_translations: names,
            overview_translations: overviews,
            ..Default::default()
        };
        let codes = ["deu".to_owned(), "ger".to_owned()];
        series.localize("de", &codes);
        episode.localize("de", &codes);
        assert_eq!(series.name.as_deref(), Some("Deutsch"));
        assert_eq!(episode.name, series.name);
        assert_eq!(series.overview.as_deref(), Some("Beschreibung"));
        assert_eq!(episode.overview, series.overview);
        series.localize("fr", &["fra".into()]);
        episode.localize("fr", &["fra".into()]);
        assert_eq!((series.name, series.overview), (None, None));
        assert_eq!((episode.name, episode.overview), (None, None));
    }

    /// TheTVDB's `/artwork/types` answer, as read on 2026-12-24.
    const ARTWORK_TYPES: &str = r#"{"data":[
        {"id":1,"name":"Banner","recordType":"series"},
        {"id":2,"name":"Poster","recordType":"series"},
        {"id":3,"name":"Background","recordType":"series"},
        {"id":5,"name":"Icon","recordType":"series"},
        {"id":6,"name":"Banner","recordType":"season"},
        {"id":7,"name":"Poster","recordType":"season"},
        {"id":8,"name":"Background","recordType":"season"},
        {"id":10,"name":"Icon","recordType":"season"},
        {"id":11,"name":"16:9 Screencap","recordType":"episode"},
        {"id":12,"name":"4:3 Screencap","recordType":"episode"},
        {"id":13,"name":"Photo","recordType":"actor"},
        {"id":14,"name":"Poster","recordType":"movie"},
        {"id":15,"name":"Background","recordType":"movie"},
        {"id":16,"name":"Banner","recordType":"movie"},
        {"id":18,"name":"Icon","recordType":"movie"},
        {"id":19,"name":"Icon","recordType":"company"},
        {"id":20,"name":"Cinemagraph","recordType":"series"},
        {"id":21,"name":"Cinemagraph","recordType":"movie"},
        {"id":22,"name":"ClearArt","recordType":"series"},
        {"id":23,"name":"ClearLogo","recordType":"series"},
        {"id":24,"name":"ClearArt","recordType":"movie"},
        {"id":25,"name":"ClearLogo","recordType":"movie"},
        {"id":26,"name":"Icon","recordType":"award"},
        {"id":27,"name":"Poster","recordType":"list"}]}"#;

    /// A TheTVDB that answers `/artwork/types` with `types`.
    async fn types_server(types: &str) -> crate::mock_http::MockServer {
        crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            ("/artwork/types", types.to_owned()),
        ])
        .await
    }

    fn series_fixture() -> SeriesExtendedWire {
        serde_json::from_str(
            r#"{
              "id": 121361,
              "name": "Game of Thrones",
              "slug": "game-of-thrones",
              "overview": "Seven noble families fight for control.",
              "firstAired": "2011-04-17",
              "lastAired": "2019-05-19",
              "averageRuntime": 60,
              "status": { "name": "Ended" },
              "airsDays": { "sunday": true, "monday": false, "friday": true },
              "airsTime": "21:00",
              "genres": [ { "name": "Drama" }, { "name": "Fantasy" } ],
              "contentRatings": [
                { "name": "TV-MA", "country": "usa" },
                { "name": "18", "country": "gbr" }
              ],
              "remoteIds": [
                { "id": "tt0944947", "sourceName": "IMDB" },
                { "id": 1399, "sourceName": "TheMovieDB.com" }
              ],
              "latestNetwork": { "name": "HBO" },
              "characters": [
                { "personName": "Emilia Clarke", "name": "Daenerys", "personImgURL": "/e.jpg", "peopleType": "Actor" },
                { "personName": "", "name": "ignored" },
                { "personName": "David Benioff", "peopleType": "Writer" }
              ],
              "artworks": [
                { "image": "/poster.jpg", "thumbnail": "/poster_t.jpg", "type": 2, "language": "eng", "score": 9.0, "width": 680, "height": 1000 },
                { "image": "/bg.jpg", "type": 3, "language": "null", "score": 5.0 },
                { "image": "/banner.jpg", "type": 1, "language": "eng", "width": 758 },
                { "image": "/unknown.jpg", "type": 999 }
              ]
            }"#,
        )
        .expect("valid series fixture")
    }

    #[tokio::test]
    async fn remote_ids_resolve_only_series_and_episode_fields_survive() {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"test"}}"#.into()),
            ("/search/remoteid/tt123", r#"{"data":[{"movie":{"id":1}},{"series":{"id":0}},{"series":{"id":42}}]}"#.into()),
            ("/search/remoteid/99", r#"{"data":[]}"#.into()),
            ("/episodes/8/extended", r#"{"data":{"name":"Special","airsBeforeEpisode":2,"airsBeforeSeason":1,"airsAfterSeason":0,"remoteIds":[{"sourceName":"IMDB","id":"tt456"}]}}"#.into()),
        ]).await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        assert_eq!(client.series_by_remote_id("tt123").await, Some(42));
        assert_eq!(client.series_by_remote_id("99").await, None);
        assert_eq!(client.series_by_remote_id("bad?query").await, None);
        assert_eq!(client.series_by_remote_id(" ").await, None);
        let ep = client.episode_details(8).await.unwrap();
        assert_eq!(ep.tvdb_id, 8);
        assert_eq!(ep.imdb_id.as_deref(), Some("tt456"));
        assert_eq!(ep.airs_before_episode, Some(2));
        assert_eq!(ep.airs_before_season, Some(1));
        assert_eq!(ep.airs_after_season, Some(0));
    }

    #[test]
    fn series_maps_official_lists_and_normalizes_tmdb_urls() {
        let wire = serde_json::from_str(r#"{"lists":[{"id":1,"isOfficial":true},{"id":2,"isOfficial":false},{"id":3,"isOfficial":true}],"remoteIds":[{"sourceName":"TheMovieDB.com","id":"1399-game-of-thrones"}]}"#).unwrap();
        let details = map_series(42, wire, "usa");
        assert_eq!(details.collection_ids.as_deref(), Some("1;3;"));
        assert_eq!(details.tmdb_id.as_deref(), Some("1399"));
    }

    #[tokio::test]
    async fn map_series_resolves_ratings_ids_networks_and_artwork() {
        let d = map_series(121_361, series_fixture(), "usa");
        assert_eq!(d.name.as_deref(), Some("Game of Thrones"));
        assert_eq!(d.production_year, Some(2011));
        // Ended → end date is populated from lastAired.
        assert_eq!(d.end_date.as_deref(), Some("2019-05-19"));
        assert_eq!(d.official_rating.as_deref(), Some("TV-MA"));
        assert_eq!(d.genres, vec!["Drama".to_owned(), "Fantasy".to_owned()]);
        assert_eq!(d.studios, vec!["HBO".to_owned()]);
        assert_eq!(d.runtime_minutes, Some(60));
        assert_eq!(d.status.as_deref(), Some("Ended"));
        assert_eq!(
            d.air_days,
            [
                ferrofin_model::dto::DayOfWeek::Sunday,
                ferrofin_model::dto::DayOfWeek::Friday
            ]
        );
        assert_eq!(d.air_time.as_deref(), Some("21:00"));
        assert_eq!(d.imdb_id.as_deref(), Some("tt0944947"));
        assert_eq!(d.tmdb_id.as_deref(), Some("1399"));
        // Blank-name character dropped; writer kept with the right kind.
        assert_eq!(d.people.len(), 2);
        assert_eq!(d.people[0].name, "Emilia Clarke");
        assert_eq!(d.people[0].person_type, "Actor");
        assert_eq!(d.people[0].role.as_deref(), Some("Daenerys"));
        assert_eq!(d.people[1].person_type, "Writer");
        let server = types_server(ARTWORK_TYPES).await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        let images = client.series_images(&d).await;
        // Poster→Primary, background→Backdrop, banner→Banner; the unknown
        // type is dropped; the "null" language becomes None.
        assert_eq!(images.len(), 3);
        assert_eq!(images[2].image_type, ImageType::Banner);
        assert_eq!(images[0].image_type, ImageType::Primary);
        assert_eq!(images[0].language.as_deref(), Some("eng"));
        assert_eq!(images[1].image_type, ImageType::Backdrop);
        assert_eq!(images[1].language, None);
        // The artwork's thumbnail is its preview (`CreateRemoteImageInfo`).
        assert_eq!(images[0].thumbnail_url.as_deref(), Some("/poster_t.jpg"));
        assert_eq!(images[1].thumbnail_url, None);
        // Series artwork keeps TheTVDB's score as its rating and a missing
        // dimension unknown (accepted divergence from `CreateRemoteImageInfo`).
        assert_eq!(images[0].community_rating, Some(9.0));
        assert_eq!(images[1].community_rating, Some(5.0));
        assert_eq!((images[0].width, images[0].height), (Some(680), Some(1000)));
        assert_eq!((images[1].width, images[1].height), (None, None));
        // No score is no rating; each dimension is kept or left unknown alone.
        assert_eq!(images[2].community_rating, None);
        assert_eq!((images[2].width, images[2].height), (Some(758), None));
    }

    /// An episode's credits as `MapEpisodeToResult` maps them
    /// (`TvdbEpisodeProvider.cs:272-306`): the four types it names matched
    /// case-insensitively, a role only for an actor or a guest star, any other
    /// type unknown, and no person image. A series' credits keep TVDB's type
    /// (`Actor` for any other), their role and their image.
    #[test]
    fn characters_map_per_record_as_the_plugin_does() {
        let characters = || -> Option<Vec<CharacterWire>> {
            serde_json::from_str(
                r#"[
                  {"personName":"Ann","name":"Hero","personImgURL":"/a.jpg","peopleType":"actor"},
                  {"personName":"Bo","name":"Bo","peopleType":"DIRECTOR"},
                  {"personName":"Cy","name":"Cy","peopleType":"Writer"},
                  {"personName":"Di","name":"Villain","peopleType":"guest star"},
                  {"personName":"Ed","name":"Himself","peopleType":"Host"},
                  {"personName":"Fay","name":"Fay","peopleType":"Guest"},
                  {"personName":"Gus","name":"Extra"}
                ]"#,
            )
            .ok()
        };
        let rows =
            |people: Vec<TvdbPerson>| -> Vec<(String, String, Option<String>, Option<String>)> {
                people
                    .into_iter()
                    .map(|p| (p.name, p.person_type, p.role, p.image_url))
                    .collect()
            };
        let row = |name: &str, kind: &str, role: Option<&str>, image: Option<&str>| {
            (
                name.to_owned(),
                kind.to_owned(),
                role.map(str::to_owned),
                image.map(str::to_owned),
            )
        };
        assert_eq!(
            rows(map_characters(characters(), true)),
            [
                row("Ann", "Actor", Some("Hero"), None),
                row("Bo", "Director", None, None),
                row("Cy", "Writer", None, None),
                row("Di", "GuestStar", Some("Villain"), None),
                row("Ed", "Unknown", None, None),
                row("Fay", "Unknown", None, None),
                row("Gus", "Unknown", None, None),
            ]
        );
        assert_eq!(
            rows(map_characters(characters(), false)),
            [
                row("Ann", "Actor", Some("Hero"), Some("/a.jpg")),
                row("Bo", "Director", Some("Bo"), None),
                row("Cy", "Writer", Some("Cy"), None),
                row("Di", "GuestStar", Some("Villain"), None),
                row("Ed", "Actor", Some("Himself"), None),
                row("Fay", "Actor", Some("Fay"), None),
                row("Gus", "Actor", Some("Extra"), None),
            ]
        );
    }

    #[test]
    fn map_series_prefers_country_rating_then_usa_fallback() {
        // gbr requested → gets the UK rating.
        let d = map_series(1, series_fixture(), "gbr");
        assert_eq!(d.official_rating.as_deref(), Some("18"));
        // A country with no entry → USA fallback.
        let d = map_series(1, series_fixture(), "fra");
        assert_eq!(d.official_rating.as_deref(), Some("TV-MA"));
    }

    #[test]
    fn continuing_series_has_no_end_date() {
        let mut wire = series_fixture();
        wire.status = Some(NamedWire {
            name: Some("Continuing".to_owned()),
        });
        let d = map_series(1, wire, "usa");
        assert_eq!(d.end_date, None);
    }

    /// `GetImageType` over TheTVDB's own list, looked up as each image
    /// provider does: by id among the types of its own record.
    #[rstest::rstest]
    #[case::banner("series", Some(1), Some(ImageType::Banner))]
    #[case::poster("series", Some(2), Some(ImageType::Primary))]
    #[case::background("series", Some(3), Some(ImageType::Backdrop))]
    #[case::clear_art("series", Some(22), Some(ImageType::Art))]
    #[case::clear_logo("series", Some(23), Some(ImageType::Logo))]
    #[case::icon("series", Some(5), None)]
    #[case::a_movies_logo("series", Some(25), None)]
    #[case::unlisted("series", Some(999), None)]
    #[case::no_type("series", None, None)]
    #[case::season_banner("season", Some(6), Some(ImageType::Banner))]
    #[case::season_poster("season", Some(7), Some(ImageType::Primary))]
    #[case::season_background("season", Some(8), Some(ImageType::Backdrop))]
    #[case::a_series_poster_on_a_season("season", Some(2), None)]
    fn artwork_types_map_by_name_as_the_plugin_maps_them(
        #[case] record: &str,
        #[case] id: Option<i64>,
        #[case] expected: Option<ImageType>,
    ) {
        let types: Envelope<Vec<ArtworkTypeWire>> = serde_json::from_str(ARTWORK_TYPES).unwrap();
        let types = types.data.unwrap();
        assert_eq!(artwork_image_type(&types, record, id), expected);
    }

    /// Series and seasons that ask together on a cold cache read the list of
    /// artwork types once, and so does everything after them.
    #[tokio::test]
    async fn concurrent_image_lookups_read_the_artwork_types_once() {
        let server = types_server(ARTWORK_TYPES).await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        let details = map_series(1, series_fixture(), "usa");
        let (a, b, _) = tokio::join!(
            client.series_images(&details),
            client.series_images(&details),
            client.season_images(51, None, DEFAULT_SEASON_TYPE, 1),
        );
        assert_eq!((a.len(), b.len()), (3, 3));
        assert_eq!(client.series_images(&details).await.len(), 3);
        let targets = server.targets();
        let asked = targets.iter().filter(|t| *t == "/artwork/types").count();
        assert_eq!(asked, 1, "{targets:?}");
    }

    /// A list of types that could not be read is a failed request, not a
    /// series without artwork, and is not kept.
    #[tokio::test]
    async fn an_unreadable_type_list_is_a_failure_and_is_not_kept() {
        let broken = types_server("<html>").await;
        let client = TvdbClient::new().with_base_url(&broken.base_url);
        let details = map_series(1, series_fixture(), "usa");
        let (images, failures) =
            crate::rate_limit::count_request_failures(client.series_images(&details)).await;
        assert!(images.is_empty(), "{images:?}");
        assert_eq!(failures, 1);
        let server = types_server(ARTWORK_TYPES).await;
        let client = client.with_base_url(&server.base_url);
        assert_eq!(client.series_images(&details).await.len(), 3);
    }

    /// An outage of the type list alone (its answer asks for an hour's wait)
    /// stops no other TheTVDB request: the next series keeps its metadata.
    #[tokio::test]
    async fn a_type_list_outage_does_not_block_the_next_series() {
        use crate::mock_http::MockServer;
        let server = MockServer::start_raw(vec![
            MockServer::raw_ok("", br#"{"data":{"token":"tok"}}"#),
            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
            MockServer::raw_ok("", br#"{"data":{"name":"The next series"}}"#),
        ])
        .await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        let details = map_series(1, series_fixture(), "usa");
        let images = client.series_images(&details).await;
        assert!(images.is_empty(), "{images:?}");
        let next = client.series_details(2, "usa").await.expect("its metadata");
        assert_eq!(next.name.as_deref(), Some("The next series"));
    }

    #[test]
    fn year_of_parses_leading_year() {
        assert_eq!(year_of("2011-04-17"), Some(2011));
        assert_eq!(year_of("bad"), None);
        assert_eq!(year_of(""), None);
    }

    #[test]
    fn search_items_parse_and_filter() {
        // Reuse the mapping via the wire type: a search item missing a tvdb_id or
        // name is dropped.
        let items: Vec<SearchItem> = serde_json::from_str(
            r#"[
              { "tvdb_id": "121361", "name": "Game of Thrones", "first_air_time": "2011-04-17", "image_url": "/p.jpg" },
              { "name": "No Id" },
              { "tvdb_id": "abc", "name": "Bad Id" }
            ]"#,
        )
        .expect("items");
        let hits: Vec<TvdbSearchHit> = items
            .into_iter()
            .filter_map(|it| {
                let tvdb_id = it.tvdb_id.as_deref()?.parse::<i64>().ok()?;
                Some(TvdbSearchHit {
                    tvdb_id,
                    name: it.name?,
                    year: it.first_air_time.as_deref().and_then(year_of),
                    image_url: it.image_url,
                    overview: it.overview,
                })
            })
            .collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].tvdb_id, 121_361);
        assert_eq!(hits[0].year, Some(2011));
    }

    #[rstest::rstest]
    #[case::lower_cased("Show", "show")]
    #[case::trailing_article(", The Show", "show")]
    #[case::leading_article("The Show", "show")]
    #[case::inner_article("Back to the Future", "back to future")]
    #[case::article_inside_a_word_kept("Breathe Easy", "breathe easy")]
    #[case::article_before_punctuation_kept("The-Show", "the show")]
    #[case::trailing_article_kept("Kill the", "kill the")]
    #[case::lone_article_kept("The", "the")]
    #[case::ampersand("Law & Order", "law and order")]
    #[case::punctuation_runs("Star Trek: The Next Generation", "star trek next generation")]
    #[case::underscore("Mr_Robot", "mr robot")]
    #[case::combining_mark("Cafe\u{301}", "café")]
    fn comparable_name_follows_get_comparable_name(#[case] name: &str, #[case] expected: &str) {
        assert_eq!(comparable_name(name), expected);
    }

    #[tokio::test]
    async fn search_queries_the_bare_name_ranks_like_find_series_and_keeps_hits_within_a_year() {
        use crate::mock_http::MockServer;
        // Only the request FindSeriesInternal sends is answered: the year and
        // the release clutter are parsed off the name and never sent.
        let server = MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            (
                "/search?query=show&type=series&limit=5",
                r#"{"data":[
                  {"tvdb_id":"1","name":"Unrelated","first_air_time":"2020-01-01"},
                  {"tvdb_id":"2","name":"Show","first_air_time":"2025-12-31"},
                  {"tvdb_id":"3","name":"Show Again"},
                  {"tvdb_id":"4","name":"Show Later","year":"2028"},
                  {"tvdb_id":"5","name":"Serie","translations":{"deu":"Serie","eng":"Show"}}
                ]}"#
                .to_owned(),
            ),
        ])
        .await;
        let c = TvdbClient::new().with_base_url(&server.base_url);
        let english = vec!["eng".to_owned()];
        let ids = |hits: Vec<TvdbSearchHit>| hits.iter().map(|h| h.tvdb_id).collect::<Vec<_>>();

        // OrderBy: a title equal to the name (5's English name too), then a
        // title containing it, then TVDB's order.
        assert_eq!(
            ids(c.search("Show", None, "en", &english).await),
            [2, 5, 3, 4, 1]
        );
        // Without the language, 5 ranks by its own name.
        assert_eq!(ids(c.search("Show", None, "", &[]).await), [2, 3, 4, 1, 5]);
        // A year in the name is parsed off the query. No title equals the
        // raw name, so the titles containing "Show" keep TVDB's order; the
        // known year keeps the hits first aired within a year of it, and
        // those with no first air date (4 has only TVDB's `year`).
        assert_eq!(
            ids(c
                .search("Show.2026.1080p", Some(2026), "en", &english)
                .await),
            [2, 3, 4, 5]
        );
        let first = c.search("Show", None, "en", &english).await;
        assert_eq!(first[1].name, "Show", "the hit carries its translated name");
        assert_eq!(
            first[0].year,
            Some(2025),
            "the year is the first air date's"
        );
    }

    #[tokio::test]
    async fn client_methods_over_mock_server() {
        use crate::mock_http::MockServer;

        let series = r#"{"data":{"name":"Game of Thrones","slug":"got",
          "firstAired":"2011-04-17","lastAired":"2019-05-19","averageRuntime":60,
          "status":{"name":"Ended"},"genres":[{"name":"Drama"}],
          "contentRatings":[{"name":"TV-MA","country":"usa"}],
          "remoteIds":[{"id":"tt0944947","sourceName":"IMDB"},{"id":1399,"sourceName":"TheMovieDB.com"}],
          "latestNetwork":{"name":"HBO"},
          "characters":[{"personName":"Emilia Clarke","name":"Daenerys","peopleType":"Actor"}],
          "artworks":[{"image":"/p.jpg","type":2,"language":"eng"}]}}"#;
        let server = MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            (
                "/search",
                r#"{"data":[{"tvdb_id":"121361","name":"Game of Thrones","year":"2011","image_url":"/g.jpg"}]}"#.to_owned(),
            ),
            (
                "/episodes/official",
                r#"{"data":{"episodes":[{"id":9,"seasonNumber":1,"number":1}]}}"#.to_owned(),
            ),
            (
                "/episodes/",
                r#"{"data":{"name":"Winter Is Coming","overview":"Ned is summoned.","aired":"2011-04-17","image":"/s.jpg","characters":[{"personName":"Sean Bean","peopleType":"Actor"}]}}"#.to_owned(),
            ),
            ("/series/", series.to_owned()),
            (
                "/seasons/",
                r#"{"data":{"name":"Season 1","overview":"first","image":"/se.jpg"}}"#.to_owned(),
            ),
            (
                "/people/",
                r#"{"data":{"biography":"An actress.","birthDate":"1986-10-23","birthPlace":"London"}}"#.to_owned(),
            ),
        ])
        .await;
        let c = TvdbClient::new().with_base_url(&server.base_url);

        let hits = c.search("Game of Thrones", Some(2011), "en", &[]).await;
        assert_eq!(hits.first().map(|h| h.tvdb_id), Some(121_361));

        let d = c.series_details(121_361, "usa").await.expect("series");
        assert_eq!(d.name.as_deref(), Some("Game of Thrones"));
        assert_eq!(d.imdb_id.as_deref(), Some("tt0944947"));
        assert_eq!(d.tmdb_id.as_deref(), Some("1399"));
        assert_eq!(d.artworks.len(), 1);
        assert_eq!(d.people.len(), 1);

        let ep = c
            .episode_by_number(121_361, DEFAULT_SEASON_TYPE, 1, 1)
            .await
            .expect("episode");
        assert_eq!(ep.name.as_deref(), Some("Winter Is Coming"));
        assert_eq!(ep.image_url.as_deref(), Some("/s.jpg"));

        let season = c.season_details(1).await.expect("season");
        assert_eq!(season.name.as_deref(), Some("Season 1"));

        let person = c.person_details(1).await.expect("person");
        assert_eq!(person.biography.as_deref(), Some("An actress."));
        assert_eq!(person.birthplace.as_deref(), Some("London"));
    }

    #[tokio::test]
    async fn login_failure_yields_no_data() {
        use crate::mock_http::MockServer;
        // No /login route → token() fails → every call returns None/empty.
        let server = MockServer::start(vec![("/search", "{}".to_owned())]).await;
        let c = TvdbClient::new().with_base_url(&server.base_url);
        let results = c.search("x", None, "en", &[]).await;
        assert!(results.is_empty(), "{results:?}");
        assert!(c.series_details(1, "usa").await.is_none());
    }

    /// The bearer token is reused until it is older than the token max age
    /// (the plugin's 25 days, `FERROFIN_TVDB_TOKEN_DAYS`), then the client
    /// logs in again; concurrent callers share one login.
    #[tokio::test]
    async fn the_token_is_renewed_once_older_than_its_max_age() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let logins = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&logins);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let payload = if req.contains("/login") {
                    counter.fetch_add(1, Ordering::SeqCst);
                    r#"{"data":{"token":"tok"}}"#
                } else {
                    r#"{"data":{"name":"An episode"}}"#
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });
        let base = format!("http://{addr}");
        let c = TvdbClient::new().with_base_url(&base);
        let (a, b) = tokio::join!(c.episode_details(8), c.episode_details(9));
        assert!(a.is_some() && b.is_some());
        assert!(c.episode_details(8).await.is_some());
        assert_eq!(logins.load(Ordering::SeqCst), 1, "one login, shared");
        let c = TvdbClient::new()
            .with_base_url(&base)
            .with_token_max_age(std::time::Duration::ZERO);
        for _ in 0..2 {
            assert!(c.episode_details(8).await.is_some());
        }
        assert_eq!(logins.load(Ordering::SeqCst), 3, "an old token is renewed");
    }

    #[tokio::test]
    #[ignore = "hits the live TVDB API; run with --ignored"]
    async fn live_search_and_details_smoke() {
        let c = TvdbClient::new();
        let hits = c.search("Game of Thrones", None, "en", &[]).await;
        assert!(
            hits.iter().any(|h| h.tvdb_id == 121_361),
            "expected GoT (121361) in {hits:?}"
        );
        let d = c.series_details(121_361, "usa").await.expect("details");
        assert_eq!(d.name.as_deref(), Some("Game of Thrones"));
        assert!(!c.series_images(&d).await.is_empty(), "expected artwork");
    }

    #[test]
    fn default_and_debug() {
        let c = TvdbClient::default();
        assert!(c.pin.is_none());
        assert!(format!("{c:?}").contains("TvdbClient"));
        let c = TvdbClient::with_config("userkey", "1234");
        assert_eq!(c.pin.as_deref(), Some("1234"));
    }

    /// An episode's resolved id is reused within the plugin's cache
    /// duration: a second lookup of the same episode asks only for its
    /// record; another episode is looked up again.
    #[tokio::test]
    async fn an_episode_id_is_resolved_once_per_cache_duration() {
        use std::io::{Read as _, Write as _};
        let lookups = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&lookups);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let payload = if req.contains("/login") {
                    r#"{"data":{"token":"tok"}}"#
                } else if req.contains("/episodes/official") {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    r#"{"data":{"episodes":[{"id":9,"seasonNumber":1,"number":1},
                        {"id":10,"seasonNumber":1,"number":2}]}}"#
                } else {
                    r#"{"data":{"name":"An episode"}}"#
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });
        let c = TvdbClient::new().with_base_url(&format!("http://{addr}"));
        for _ in 0..2 {
            assert!(
                c.episode_by_number(121_361, DEFAULT_SEASON_TYPE, 1, 1)
                    .await
                    .is_some()
            );
        }
        assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            c.episode_by_number(121_361, DEFAULT_SEASON_TYPE, 1, 2)
                .await
                .is_some()
        );
        assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// The configured cache duration (`FERROFIN_TVDB_CACHE_HOURS`, the
    /// plugin's `CacheDurationInHours`) bounds both caches: once it has
    /// passed, the episode id and the series' season list are read again.
    #[tokio::test]
    async fn the_cache_duration_bounds_both_caches() {
        use std::io::{Read as _, Write as _};
        let episode_lists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let season_lists = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (episodes, seasons) = (
            std::sync::Arc::clone(&episode_lists),
            std::sync::Arc::clone(&season_lists),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let payload = if req.contains("/login") {
                    r#"{"data":{"token":"tok"}}"#
                } else if req.contains("/episodes/official") {
                    episodes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    r#"{"data":{"episodes":[{"id":9,"seasonNumber":1,"number":1}]}}"#
                } else if req.contains("/series/5/extended") {
                    seasons.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    r#"{"data":{"seasons":[{"id":51,"number":1,"type":{"type":"official"}}]}}"#
                } else {
                    r#"{"data":{"name":"An episode"}}"#
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });
        let c = TvdbClient::new()
            .with_base_url(&format!("http://{addr}"))
            .with_cache_duration(std::time::Duration::from_nanos(1));
        for _ in 0..2 {
            assert_eq!(c.season_id(5, DEFAULT_SEASON_TYPE, 1).await, Some(51));
            assert!(
                c.episode_by_number(121_361, DEFAULT_SEASON_TYPE, 1, 1)
                    .await
                    .is_some()
            );
        }
        assert_eq!(season_lists.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(episode_lists.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
    #[rstest::rstest]
    #[case("absolute", 0, "official", 0)]
    #[case("absolute", 2, "absolute", 1)]
    #[case("dvd", 2, "dvd", 2)]
    #[case("invalid", 2, "official", 2)]
    #[test]
    fn episode_artwork_order(
        #[case] input: &str,
        #[case] season: i32,
        #[case] expected: &str,
        #[case] expected_season: i32,
    ) {
        assert_eq!(
            super::episode_image_order(input, season),
            (expected, expected_season)
        );
    }

    /// A season's own id that is also the official season's: when it has no
    /// art, the official fallback is the same season and is not asked again.
    #[tokio::test]
    async fn an_own_season_without_art_is_not_asked_again_as_the_official_one() {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            (
                "/artwork/types",
                r#"{"data":[{"id":71,"name":"Poster","recordType":"season"}]}"#.to_owned(),
            ),
            (
                "/series/5/extended",
                r#"{"data":{"seasons":[{"id":52,"number":1,"type":{"type":"official"}}]}}"#
                    .to_owned(),
            ),
            (
                "/seasons/52/extended",
                r#"{"data":{"artwork":[]}}"#.to_owned(),
            ),
        ])
        .await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        let images = client.season_images(52, Some(5), "official", 1).await;
        assert!(images.is_empty(), "{images:?}");
        let targets = server.targets();
        let asked = |path: &str| targets.iter().filter(|t| t.starts_with(path)).count();
        assert_eq!(asked("/seasons/52/extended"), 1, "{targets:?}");
        assert_eq!(asked("/series/5/extended"), 1, "{targets:?}");
    }

    #[rstest::rstest]
    #[case::missing_order("missing", "[]", 1)]
    #[case::empty_order("dvd", "[]", 1)]
    #[case::unmapped_art_does_not_fall_back("dvd", r#"[{"type":99,"image":"unknown"}]"#, 0)]
    #[tokio::test]
    async fn season_artwork_uses_reference_types_and_official_fallback(
        #[case] order: &str,
        #[case] alternate: &str,
        #[case] count: usize,
    ) {
        let server = crate::mock_http::MockServer::start(vec![
            ("/login", r#"{"data":{"token":"tok"}}"#.to_owned()),
            ("/artwork/types", r#"{"data":[{"id":71,"name":"Poster","recordType":"season"},{"id":72,"name":"Poster","recordType":"series"}]}"#.to_owned()),
            ("/series/5/extended", r#"{"data":{"seasons":[{"id":51,"number":1,"type":{"type":"dvd"}},{"id":52,"number":1,"type":{"type":"official"}}]}}"#.to_owned()),
            ("/seasons/51/extended", format!(r#"{{"data":{{"artwork":{alternate}}}}}"#)),
            ("/seasons/52/extended", r#"{"data":{"artwork":[{"type":71,"image":"poster.jpg","thumbnail":"poster_t.jpg","language":"fre","width":800,"score":7},{"type":72,"image":"wrong.jpg"}]}}"#.to_owned()),
        ]).await;
        let client = TvdbClient::new().with_base_url(&server.base_url);
        let images = client.season_images(0, Some(5), order, 1).await;
        assert_eq!(images.len(), count);
        if count > 0 {
            assert_eq!(images[0].image_type, ImageType::Primary);
            assert_eq!(images[0].url, "poster.jpg");
            // Seasons keep the plugin's `CreateRemoteImageInfo`: no rating, a
            // missing dimension 0 (series artwork differs, see `map_series`).
            assert_eq!((images[0].width, images[0].height), (Some(800), Some(0)));
            assert_eq!(images[0].community_rating, None);
            assert_eq!(images[0].thumbnail_url.as_deref(), Some("poster_t.jpg"));
        }
        assert!(client.artwork_types.lock().await.is_some());
        let season_images = client.season_images(0, Some(5), "official", 99).await;
        assert!(season_images.is_empty(), "{season_images:?}");
    }
}
