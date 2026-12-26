//! OMDb (<https://www.omdbapi.com>) provider — port of
//! `MediaBrowser.Providers/Plugins/Omdb/{OmdbProvider,OmdbItemProvider,
//! OmdbEpisodeProvider,OmdbImageProvider}.cs`.
//!
//! OMDb supplies IMDb-sourced text (plot, genres, cast/crew, the certificate),
//! the IMDb community rating, the Rotten Tomatoes critic score TMDB has no data
//! for, and a poster. Like Jellyfin, it uses a built-in API key by default.
//! The composition root can supply an operator key to override it; per-library
//! metadata and image fetcher settings control whether the provider runs.
//!
//! Title records (`&i=`) and season listings (`&season=`) are cached on disk
//! as C# `EnsureItemInfo`/`EnsureSeasonInfo` cache them: under
//! `{cache}/omdb/{imdbId}.json` and `{imdbId}_season_{n}.json`, reused while
//! the file was written within the last day ([`OmdbClient::with_cache_dir`]).
//! A title a scan keeps asking about (a D2 backfill whose trigger OMDb cannot
//! clear) costs one request a day, as upstream.
//!
//! # Accepted divergences
//!
//! - **`imdbVotes` is not persisted** — C# parses it and then leaves the
//!   assignment commented out, so nothing observable is lost.

use ferrofin_util::directory_path::DirectoryPath;
use ferrofin_util::finite::finite_or_none;
use ferrofin_util::invariant_float;
use ferrofin_util::string_extensions::equals_ordinal_ignore_case;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;

/// The OMDb API base URL.
const API_BASE: &str = "https://www.omdbapi.com/";

/// Jellyfin's built-in key (`OmdbProvider.GetOmdbUrl`, v10.11.8).
const DEFAULT_API_KEY: &str = "2c9d9507";

/// The OMDb `Ratings` source name for the Rotten Tomatoes critic score.
const ROTTEN_TOMATOES: &str = "Rotten Tomatoes";

/// The sentinel OMDb returns for a field it has no value for.
const NOT_AVAILABLE: &str = "N/A";

/// An OMDb client. Held behind an `Arc` at the call site.
#[derive(Debug)]
pub struct OmdbClient {
    http: reqwest::Client,
    limiter: crate::rate_limit::RateLimiter,
    api_key: SecretString,
    base_url: String,
    /// Where responses are cached (`{cache}/omdb`), when the composition
    /// root wired one ([`Self::with_cache_dir`]); without it every lookup is
    /// a request.
    cache_dir: Option<DirectoryPath>,
    /// The OMDb plugin's dashboard settings (`CastAndCrew`).
    plugin: crate::plugin_config::ConfigSource,
}

impl OmdbClient {
    /// Binds the plugin manager, making the OMDb settings page's `CastAndCrew`
    /// live. Called once by the composition root.
    pub fn attach_plugin_manager(
        &self,
        plugins: std::sync::Arc<dyn ferrofin_traits::plugins::PluginManager>,
    ) {
        self.plugin.attach(plugins);
    }

    /// Whether OMDb's director/writer/actor credits are imported.
    ///
    /// `OmdbProvider.ParseAdditionalMetadata` returns before adding any person
    /// when `Plugin.Instance.Configuration.CastAndCrew` is false
    /// (v10.11.8 `OmdbProvider.cs:417`), and that `bool` has no initializer —
    /// so the shipped default is OFF and only the settings page turns it on.
    pub async fn cast_and_crew(&self) -> bool {
        let cfg: crate::plugin_config::OmdbConfig =
            self.plugin.load(crate::builtin_plugins::OMDB.id).await;
        cfg.cast_and_crew
    }

    /// Builds a client with an optional API key override. An empty or
    /// whitespace-only key uses Jellyfin's built-in key.
    #[must_use]
    pub fn new(api_key: &str) -> Self {
        let api_key = api_key.trim();
        let api_key = if api_key.is_empty() {
            DEFAULT_API_KEY
        } else {
            api_key
        };
        Self {
            http: crate::http_client::client(),
            limiter: crate::rate_limit::RateLimiter::new("omdb"),
            api_key: SecretString::from(api_key),
            base_url: API_BASE.to_owned(),
            cache_dir: None,
            plugin: crate::plugin_config::ConfigSource::new(),
        }
    }

    /// Points the client at a different API root (a mock server in tests).
    #[must_use]
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        base_url.clone_into(&mut self.base_url);
        self
    }

    /// Caches title records and season listings under `dir` — the server's
    /// `{cache}/omdb`, where C# `GetDataFilePath`/`GetSeasonFilePath` keep
    /// them.
    #[must_use]
    pub fn with_cache_dir(mut self, dir: impl Into<DirectoryPath>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    /// Whether the client has credentials, including the built-in default.
    /// Library fetcher settings separately control whether lookups run.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        !self.api_key.expose_secret().is_empty()
    }

    /// The full title record for a title/year, found by OMDb's exact-title
    /// lookup (`&t=`) — port of `OmdbItemProvider.GetSearchResultsInternal`'s
    /// non-search branch, which is how the metadata path resolves an IMDb id
    /// for an item that has none.
    pub async fn find_by_title(
        &self,
        kind: OmdbKind,
        name: &str,
        year: Option<i32>,
    ) -> Option<OmdbItem> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let year = year.map(|y| y.to_string());
        let mut params = vec![
            ("t", name),
            ("type", kind.as_str()),
            ("plot", "short"),
            ("tomatoes", "true"),
            ("r", "json"),
        ];
        if let Some(year) = year.as_deref() {
            params.push(("y", year));
        }
        let item: OmdbItem = self.get(name, &params).await?;
        item.is_found().then_some(item)
    }

    /// The Identify-dialog candidates for a title — port of
    /// `OmdbItemProvider.GetSearchResultsInternal`.
    ///
    /// A known IMDb id short-circuits the whole search: C# sets
    /// `isSearch = false` and asks for `&i=<id>`, so an item the user already
    /// pinned resolves to exactly itself instead of a list of fuzzy title
    /// matches. `episode` narrows that lookup with `&Season=`/`&Episode=`,
    /// keyed by the SERIES' id rather than the episode's own.
    pub async fn search(
        &self,
        kind: OmdbKind,
        name: &str,
        year: Option<i32>,
        known: &OmdbSearchKey<'_>,
    ) -> Vec<OmdbSearchHit> {
        let season = known.season.map(|n| n.to_string());
        let episode = known.episode.map(|n| n.to_string());
        if let Some(imdb_id) = known.imdb_id.map(str::trim).filter(|id| !id.is_empty()) {
            let mut params = vec![("i", imdb_id), ("plot", "full"), ("r", "json")];
            if let Some(episode) = episode.as_deref() {
                params.push(("Episode", episode));
            }
            if let Some(season) = season.as_deref() {
                params.push(("Season", season));
            }
            // The id branch answers with ONE record, not a `Search` array.
            return self
                .get::<OmdbSearchHit>(imdb_id, &params)
                .await
                .filter(|hit| hit.imdb_id.is_some() || hit.title.is_some())
                .into_iter()
                .collect();
        }
        let name = name.trim();
        if name.is_empty() {
            return Vec::new();
        }
        let year = year.map(|y| y.to_string());
        let mut params = vec![
            ("plot", "full"),
            ("r", "json"),
            ("s", name),
            ("type", kind.as_str()),
        ];
        if let Some(year) = year.as_deref() {
            params.push(("y", year));
        }
        if let Some(episode) = episode.as_deref() {
            params.push(("Episode", episode));
        }
        if let Some(season) = season.as_deref() {
            params.push(("Season", season));
        }
        self.get::<OmdbSearchResults>(name, &params)
            .await
            .map_or_default(|r| r.search)
    }

    /// The full title record for an IMDb id, or `None` when the id is empty,
    /// the request fails, or OMDb has no such title.
    ///
    /// Port of `OmdbProvider.GetRootObject`: the id is normalized to the `tt`
    /// form and requested with `plot=short&tomatoes=true&r=json`, exactly as
    /// upstream does (the `tomatoes` flag is what populates `Ratings`).
    pub async fn item(&self, imdb_id: &str) -> Option<OmdbItem> {
        let imdb_id = normalize_imdb_id(imdb_id)?;
        let params = [
            ("i", imdb_id.as_str()),
            ("plot", "short"),
            ("tomatoes", "true"),
            ("r", "json"),
        ];
        let path = self.cache_path(&imdb_id, "");
        let item: OmdbItem = self.cached_get(path, &imdb_id, &params).await?;
        item.is_found().then_some(item)
    }

    /// One episode's record, resolved through the series' season listing —
    /// port of `OmdbProvider.FetchEpisodeData`.
    ///
    /// The season listing is matched by the episode's own IMDb id first (when
    /// known) and by episode number second, mirroring upstream's two passes.
    pub async fn episode(
        &self,
        series_imdb_id: &str,
        season: i32,
        episode: i32,
        episode_imdb_id: Option<&str>,
    ) -> Option<OmdbItem> {
        let series_id = normalize_imdb_id(series_imdb_id)?;
        let season_str = season.to_string();
        let params = [
            ("i", series_id.as_str()),
            ("season", season_str.as_str()),
            ("detail", "full"),
        ];
        // One listing serves every episode of the season.
        let path = self.cache_path(&series_id, &format!("_season_{season}"));
        let listing: OmdbSeason = self.cached_get(path, &series_id, &params).await?;
        let by_id = episode_imdb_id
            .and_then(normalize_imdb_id)
            .and_then(|wanted| {
                listing.episodes.iter().find(|e| {
                    e.imdb_id
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&wanted))
                })
            });
        by_id
            .or_else(|| listing.episodes.iter().find(|e| e.episode == Some(episode)))
            .cloned()
    }

    /// The cache file for `imdb_id` (`{dir}/{imdbId}{suffix}.json`), when a
    /// cache directory is wired and the id is `tt` + ASCII alphanumerics
    /// only, so a stored id can never name a path outside the directory.
    fn cache_path(&self, imdb_id: &str, suffix: &str) -> Option<PathBuf> {
        let dir = self.cache_dir.as_ref()?;
        imdb_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric())
            .then(|| dir.join(format!("{imdb_id}{suffix}.json")))
    }

    /// The response cached at `path` while it was written within
    /// [`RESPONSE_CACHE_TTL`], else a fresh GET whose body is written there
    /// — C# `EnsureItemInfo`/`EnsureSeasonInfo`, which cache every answer
    /// OMDb gives, a "not found" one included.
    async fn cached_get<T: serde::de::DeserializeOwned>(
        &self,
        path: Option<PathBuf>,
        imdb_id: &str,
        params: &[(&str, &str)],
    ) -> Option<T> {
        let cache = path.as_deref().map(|path| (path, RESPONSE_CACHE_TTL));
        self.limiter
            .get_json_cached(self.request(imdb_id, params)?, Duration::ZERO, cache)
            .await
    }

    /// Issues one OMDb GET and deserializes the body, logging (never returning)
    /// transport and status failures.
    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        imdb_id: &str,
        params: &[(&str, &str)],
    ) -> Option<T> {
        // OMDb has no configured fixed request interval. Server quota headers
        // and transient failures still apply a shared cooldown across lookups.
        self.limiter
            .get_json(self.request(imdb_id, params)?, Duration::ZERO)
            .await
    }

    /// One OMDb GET with the key and `params`; `None` without a key.
    fn request(&self, imdb_id: &str, params: &[(&str, &str)]) -> Option<reqwest::RequestBuilder> {
        if !self.is_enabled() {
            return None;
        }
        tracing::debug!(provider = "omdb", imdb_id, "omdb lookup");
        let mut request = self
            .http
            .get(&self.base_url)
            .query(&[("apikey", self.api_key.expose_secret())]);
        for (key, value) in params {
            request = request.query(&[(key, value)]);
        }
        Some(request)
    }
}

/// How long a cached OMDb response is reused: C# `EnsureItemInfo`/
/// `EnsureSeasonInfo` keep a file while `(UtcNow - LastWriteTimeUtc).
/// TotalDays <= 1` (`OmdbProvider.cs:319,361`).
const RESPONSE_CACHE_TTL: Duration = Duration::from_hours(24);

/// The OMDb `type=` values Jellyfin queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmdbKind {
    /// `type=movie`.
    Movie,
    /// `type=series`.
    Series,
    /// `type=episode`.
    Episode,
}

impl OmdbKind {
    /// The wire value for the `type` query parameter.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Series => "series",
            Self::Episode => "episode",
        }
    }
}

/// The `&s=` search response.
#[derive(Debug, Default, Deserialize)]
struct OmdbSearchResults {
    #[serde(rename = "Search", default)]
    search: Vec<OmdbSearchHit>,
}

/// One `&s=` search result — the Identify dialog's row.
#[derive(Debug, Clone, Deserialize)]
pub struct OmdbSearchHit {
    /// `Title`.
    #[serde(rename = "Title", default, deserialize_with = "na_option")]
    pub title: Option<String>,
    /// `Year` — a bare year or a range.
    #[serde(rename = "Year", default, deserialize_with = "na_option")]
    pub year: Option<String>,
    /// `imdbID`.
    #[serde(rename = "imdbID", default, deserialize_with = "na_option")]
    pub imdb_id: Option<String>,
    /// `Poster` — an absolute image URL.
    #[serde(rename = "Poster", default, deserialize_with = "na_option")]
    pub poster: Option<String>,
    /// `Released` — a full release date, e.g. `"16 Jul 2010"`.
    #[serde(rename = "Released", default, deserialize_with = "na_option")]
    pub released: Option<String>,
}

impl OmdbSearchHit {
    /// The production year, reading the leading four characters of `Year`.
    #[must_use]
    pub fn production_year(&self) -> Option<i32> {
        self.year.as_deref()?.trim().get(..4)?.parse().ok()
    }

    /// `Released` parsed as a date — the search hit's `PremiereDate`.
    #[must_use]
    pub fn premiere_date(&self) -> Option<DateTime<Utc>> {
        parse_release_date(self.released.as_deref()?)
    }
}

/// Parses OMDb's `Released` field — `"16 Jul 2010"`, the one form the API
/// emits, with ISO accepted too since `DateTime.TryParse` takes it.
fn parse_release_date(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    let date = NaiveDate::parse_from_str(value, "%d %b %Y")
        .or_else(|_| NaiveDate::parse_from_str(value, "%Y-%m-%d"))
        .ok()?;
    Some(Utc.from_utc_datetime(&date.into()))
}

/// What an Identify request already knows about the item being searched for —
/// C#'s `ItemLookupInfo` reduced to the three fields OMDb's query uses.
#[derive(Debug, Clone, Copy, Default)]
pub struct OmdbSearchKey<'a> {
    /// The IMDb id already recorded for the item — for an episode, its SERIES'
    /// id, as `GetSearchResultsInternal` reads `SeriesProviderIds`.
    pub imdb_id: Option<&'a str>,
    /// `ParentIndexNumber`, for an episode.
    pub season: Option<i32>,
    /// `IndexNumber`, for an episode.
    pub episode: Option<i32>,
}

/// One season listing (`&season=N`) — port of `OmdbProvider.SeasonRootObject`.
#[derive(Debug, Default, Deserialize)]
struct OmdbSeason {
    #[serde(rename = "Episodes", default)]
    episodes: Vec<OmdbItem>,
}

/// An OMDb title record — port of `OmdbProvider.RootObject`, restricted to the
/// fields Jellyfin actually maps onto an item.
///
/// Every string field goes through `na_option`, so OMDb's `"N/A"` sentinel
/// arrives as `None` (C# does this with `JsonOmdbNotAvailableStringConverter`).
#[derive(Debug, Default, Clone, Deserialize)]
pub struct OmdbItem {
    /// `Title`.
    #[serde(rename = "Title", default, deserialize_with = "na_option")]
    pub title: Option<String>,
    /// `Year` — a bare year, or a range like `"2008–2013"`.
    #[serde(rename = "Year", default, deserialize_with = "na_option")]
    pub year: Option<String>,
    /// `Rated` — the certificate (`PG-13`, `TV-MA`, …).
    #[serde(rename = "Rated", default, deserialize_with = "na_option")]
    pub rated: Option<String>,
    /// `Genre` — comma-separated.
    #[serde(rename = "Genre", default, deserialize_with = "na_option")]
    pub genre: Option<String>,
    /// `Director` — comma-separated.
    #[serde(rename = "Director", default, deserialize_with = "na_option")]
    pub director: Option<String>,
    /// `Writer` — comma-separated.
    #[serde(rename = "Writer", default, deserialize_with = "na_option")]
    pub writer: Option<String>,
    /// `Actors` — comma-separated.
    #[serde(rename = "Actors", default, deserialize_with = "na_option")]
    pub actors: Option<String>,
    /// `Plot` — the item's overview.
    #[serde(rename = "Plot", default, deserialize_with = "na_option")]
    pub plot: Option<String>,
    /// `Language` — comma-separated; the first entry is the original language.
    #[serde(rename = "Language", default, deserialize_with = "na_option")]
    pub language: Option<String>,
    /// `Poster` — an absolute image URL.
    #[serde(rename = "Poster", default, deserialize_with = "na_option")]
    pub poster: Option<String>,
    /// `imdbRating` — the community rating.
    #[serde(rename = "imdbRating", default, deserialize_with = "na_option")]
    pub imdb_rating: Option<String>,
    /// `imdbID`.
    #[serde(rename = "imdbID", default, deserialize_with = "na_option")]
    pub imdb_id: Option<String>,
    /// `Website` — the item's home page.
    #[serde(rename = "Website", default, deserialize_with = "na_option")]
    pub website: Option<String>,
    /// `Episode` — the episode number, present only in a season listing.
    #[serde(rename = "Episode", default, deserialize_with = "na_number")]
    pub episode: Option<i32>,
    /// `Ratings` — the per-source score list the RT score comes from.
    #[serde(rename = "Ratings", default)]
    ratings: Vec<OmdbRating>,
    /// `Response` — `"False"` when OMDb has no such title.
    #[serde(rename = "Response", default)]
    response: Option<String>,
}

impl OmdbItem {
    /// Whether OMDb actually found the title (`"Response": "True"`). A season
    /// listing's episodes carry no `Response`, which also counts as found.
    fn is_found(&self) -> bool {
        self.response
            .as_deref()
            .is_none_or(|r| !r.eq_ignore_ascii_case("False"))
    }

    /// The Rotten Tomatoes critic percentage (C# `GetRottenTomatoScore`).
    #[must_use]
    pub fn rotten_tomatoes(&self) -> Option<f32> {
        self.ratings
            .iter()
            .find(|r| {
                r.source
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(ROTTEN_TOMATOES))
            })
            .and_then(|r| r.value.as_deref().and_then(parse_percent))
    }

    /// The IMDb community rating (C# `item.CommunityRating`), when not negative.
    #[must_use]
    pub fn community_rating(&self) -> Option<f32> {
        let rating = invariant_float::parse::<f32>(self.imdb_rating.as_deref()?);
        finite_or_none(rating.filter(|v| *v >= 0.0))
    }

    /// The production year — port of `OmdbProvider.TryParseYear`, which reads
    /// the first four characters so a `"2008–2013"` range yields `2008`.
    #[must_use]
    pub fn production_year(&self) -> Option<i32> {
        let year = self.year.as_deref()?.trim();
        year.get(..4)?.parse::<i32>().ok()
    }

    /// The genre list, split and trimmed (C# `AddGenre` per entry).
    #[must_use]
    pub fn genres(&self) -> Vec<String> {
        split_list(self.genre.as_deref())
    }

    /// The original language — the first entry of the comma-separated
    /// `Language` field.
    #[must_use]
    pub fn original_language(&self) -> Option<String> {
        split_list(self.language.as_deref()).into_iter().next()
    }

    /// The credited people in C# order: each director, each writer, then each
    /// actor (`ParseAdditionalMetadata`'s three `AddPeople` calls).
    #[must_use]
    pub fn people(&self) -> Vec<(String, OmdbPersonKind)> {
        let mut out = Vec::new();
        add_people(&mut out, self.director.as_deref(), OmdbPersonKind::Director);
        add_people(&mut out, self.writer.as_deref(), OmdbPersonKind::Writer);
        add_people(&mut out, self.actors.as_deref(), OmdbPersonKind::Actor);
        out
    }
}

/// Generational suffixes OMDb separates from the name with a comma
/// (C# `OmdbProvider.NameSuffixes`).
const NAME_SUFFIXES: [&str; 8] = ["Jr", "Jnr", "Sr", "Snr", "II", "III", "IV", "V"];

/// Adds the people of one comma-separated OMDb credit list — port of
/// `OmdbProvider.AddPeople`. Each credit is cut at its role note (`"Mari Okada
/// (screenplay)"`), a generational suffix rejoins the name before it
/// (`"Jack Salvatore, Jr."`), and a name `out` already credits as `kind` is
/// skipped, as `PeopleHelper.AddPerson` de-duplicates (`OrdinalIgnoreCase`
/// name, same type).
fn add_people(
    out: &mut Vec<(String, OmdbPersonKind)>,
    credits: Option<&str>,
    kind: OmdbPersonKind,
) {
    let mut names: Vec<String> = Vec::new();
    for credit in split_credits(credits.unwrap_or_default()) {
        let name = credit
            .split_once('(')
            .map_or(credit, |(name, _)| name)
            .trim();
        if name.is_empty() {
            continue;
        }
        if is_name_suffix(name)
            && let Some(previous) = names.last_mut()
        {
            previous.push_str(", ");
            previous.push_str(name);
            continue;
        }
        names.push(name.to_owned());
    }
    for name in names {
        if !out
            .iter()
            .any(|(n, k)| *k == kind && equals_ordinal_ignore_case(n, &name))
        {
            out.push((name, kind));
        }
    }
}

/// Splits a credit list on the commas outside parentheses — port of
/// `OmdbProvider.SplitCredits`, so `"Jerry Siegel (created by: Superman,
/// Superboy)"` stays one credit. A stray `)` never takes the depth below zero.
fn split_credits(credits: &str) -> Vec<&str> {
    let mut depth = 0_usize;
    let mut start = 0;
    let mut out = Vec::new();
    for (i, c) in credits.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&credits[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&credits[start..]);
    out
}

/// Whether a credit is only a generational suffix (`Jr`, `III.`, …) — port
/// of `OmdbProvider.IsNameSuffix`.
fn is_name_suffix(value: &str) -> bool {
    let suffix = value.trim_suffix('.');
    NAME_SUFFIXES
        .iter()
        .any(|s| equals_ordinal_ignore_case(s, suffix))
}

/// The three credit kinds OMDb supplies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OmdbPersonKind {
    /// `Director`.
    Director,
    /// `Writer`.
    Writer,
    /// One entry of `Actors`.
    Actor,
}

/// One `Ratings` entry (`{"Source": "...", "Value": "..."}`).
#[derive(Debug, Clone, Deserialize)]
struct OmdbRating {
    #[serde(rename = "Source", default, deserialize_with = "na_option")]
    source: Option<String>,
    #[serde(rename = "Value", default, deserialize_with = "na_option")]
    value: Option<String>,
}

/// Deserializes a string field, mapping OMDb's `"N/A"` sentinel and the empty
/// string to `None` and decoding HTML entities in every other value
/// (C# `JsonOmdbNotAvailableStringConverter`).
fn na_option<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|v| trimmed(Some(v.as_str())))
        .map(decode_html_entities))
}

/// Decodes the HTML/XML entities OMDb responses contain (named five + numeric).
fn decode_html_entities(input: String) -> String {
    if !input.contains('&') {
        return input;
    }
    let mut out = String::with_capacity(input.len());
    let mut rest: &str = &input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        if let Some(semi) = rest.find(';') {
            let entity = &rest[1..semi];
            let decoded = match entity {
                "amp" => Some('&'),
                "apos" => Some('\''),
                "quot" => Some('"'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                _ if entity.starts_with('#') => parse_numeric_ref(&entity[1..]),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
    out
}

/// Parses `&#NNN;` (decimal) or `&#xHHH;` (hex) character references.
fn parse_numeric_ref(s: &str) -> Option<char> {
    let code = if let Some(hex) = s.strip_prefix(['x', 'X']) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        s.parse::<u32>().ok()?
    };
    char::from_u32(code)
}

/// Deserializes a numeric field that may arrive as a number, a numeric string,
/// or `"N/A"` (C# `JsonOmdbNotAvailableInt32Converter`).
fn na_number<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        match Option::<serde_json::Value>::deserialize(deserializer)? {
            Some(serde_json::Value::Number(n)) => n.as_i64().and_then(|n| i32::try_from(n).ok()),
            Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        },
    )
}

/// A trimmed, non-empty, non-`N/A` string.
fn trimmed(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    (!value.is_empty() && !value.eq_ignore_ascii_case(NOT_AVAILABLE)).then(|| value.to_owned())
}

/// Splits one of OMDb's comma-separated lists, dropping empty entries.
fn split_list(value: Option<&str>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|v| v.split(','))
        .filter_map(|entry| trimmed(Some(entry)))
        .collect()
}

/// Normalizes an IMDb id to the `tt…` form C# requires, or `None` when empty.
fn normalize_imdb_id(imdb_id: &str) -> Option<String> {
    let id = imdb_id.trim();
    if id.is_empty() {
        return None;
    }
    // `get` rather than a slice: a non-ASCII first character would make
    // `id[..2]` panic mid-codepoint.
    Some(
        if id.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("tt")) {
            id.to_owned()
        } else {
            format!("tt{id}")
        },
    )
}

/// Parses an OMDb percentage string (e.g. `"85%"`).
fn parse_percent(value: &str) -> Option<f32> {
    finite_or_none(invariant_float::parse(value.trim_end_matches('%')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_http::MockServer;

    /// A full OMDb movie body, shaped exactly as the API returns one.
    fn movie_body() -> String {
        r#"{
            "Title":"Inception","Year":"2010","Rated":"PG-13","Runtime":"148 min",
            "Genre":"Action, Adventure, Sci-Fi","Director":"Christopher Nolan",
            "Writer":"Christopher Nolan","Actors":"Leonardo DiCaprio, Joseph Gordon-Levitt, Elliot Page",
            "Plot":"A thief who steals corporate secrets.","Language":"English, Japanese, French",
            "Poster":"https://example.test/poster.jpg",
            "Ratings":[{"Source":"Internet Movie Database","Value":"8.8/10"},
                       {"Source":"Rotten Tomatoes","Value":"87%"}],
            "imdbRating":"8.8","imdbID":"tt1375666","Website":"N/A","Response":"True"
        }"#
        .to_owned()
    }

    #[test]
    fn parses_rotten_tomatoes_from_ratings() {
        let item: OmdbItem = serde_json::from_str(&movie_body()).expect("parse");
        assert_eq!(item.rotten_tomatoes(), Some(87.0));
    }

    #[test]
    fn no_rotten_tomatoes_entry_is_none() {
        let item: OmdbItem =
            serde_json::from_str(r#"{"Ratings":[{"Source":"Metacritic","Value":"73/100"}]}"#)
                .expect("parse");
        assert_eq!(item.rotten_tomatoes(), None);
    }

    /// `GetRottenTomatoScore`: the `%` signs at the end dropped, then
    /// `float.TryParse` in its default styles, with no range; `CriticRating`'s
    /// setter keeps only a finite one.
    #[rstest::rstest]
    #[case("0%", Some(0.0))]
    #[case("100%", Some(100.0))]
    #[case("87", Some(87.0))]
    #[case(" 85 %", Some(85.0))]
    #[case("85%%", Some(85.0))]
    #[case("101%", Some(101.0))]
    #[case("-5%", Some(-5.0))]
    #[case("1,000%", Some(1000.0))]
    #[case("4 2%", None)]
    #[case("inf%", None)]
    #[case("Infinity%", None)]
    #[case("NaN%", None)]
    #[case("N/A", None)]
    fn a_rotten_tomatoes_score_reads_as_upstream(
        #[case] value: &str,
        #[case] expected: Option<f32>,
    ) {
        assert_eq!(parse_percent(value), expected);
    }

    /// `float.TryParse(result.imdbRating, …) && imdbRating >= 0`, and
    /// `CommunityRating`'s setter keeps only a finite one.
    #[rstest::rstest]
    #[case("8.8", Some(8.8))]
    #[case("0", Some(0.0))]
    #[case("1,000", Some(1000.0))]
    #[case("-1", None)]
    #[case("1e39", None)]
    #[case("Infinity", None)]
    #[case("inf", None)]
    #[case("NaN", None)]
    fn an_imdb_rating_reads_as_upstream(#[case] value: &str, #[case] expected: Option<f32>) {
        let item: OmdbItem =
            serde_json::from_value(serde_json::json!({ "imdbRating": value })).expect("parse");
        assert_eq!(item.community_rating(), expected);
    }

    #[test]
    fn default_key_and_override() {
        for input in ["", "  ", "\t\n"] {
            let client = OmdbClient::new(input);
            assert!(client.is_enabled());
            assert_eq!(client.api_key.expose_secret(), DEFAULT_API_KEY);
        }
        assert_eq!(
            OmdbClient::new(" abc123 ").api_key.expose_secret(),
            "abc123"
        );
    }

    #[test]
    fn maps_every_field_jellyfin_reads() {
        let item: OmdbItem = serde_json::from_str(&movie_body()).expect("parse");
        assert_eq!(item.title.as_deref(), Some("Inception"));
        assert_eq!(item.production_year(), Some(2010));
        assert_eq!(item.rated.as_deref(), Some("PG-13"));
        assert_eq!(item.genres(), ["Action", "Adventure", "Sci-Fi"]);
        assert_eq!(item.community_rating(), Some(8.8));
        assert_eq!(item.original_language().as_deref(), Some("English"));
        assert_eq!(
            item.plot.as_deref(),
            Some("A thief who steals corporate secrets.")
        );
        assert_eq!(
            item.poster.as_deref(),
            Some("https://example.test/poster.jpg")
        );
        assert_eq!(item.imdb_id.as_deref(), Some("tt1375666"));
    }

    #[test]
    fn na_fields_become_none() {
        // OMDb answers "N/A" rather than omitting a field it has no value for.
        let item: OmdbItem = serde_json::from_str(
            r#"{"Plot":"N/A","Runtime":"N/A","Genre":"N/A","imdbRating":"N/A",
                "Website":"N/A","Poster":"N/A","Year":"N/A","Episode":"N/A"}"#,
        )
        .expect("parse");
        assert_eq!(item.plot, None);
        let genres = item.genres();
        assert!(genres.is_empty(), "{genres:?}");
        assert_eq!(item.community_rating(), None);
        assert_eq!(item.website, None);
        assert_eq!(item.poster, None);
        assert_eq!(item.production_year(), None);
        assert_eq!(item.episode, None);
    }

    #[test]
    fn a_year_range_yields_its_first_year() {
        // A series' Year is a range; C# reads the leading four characters.
        let item: OmdbItem = serde_json::from_str(r#"{"Year":"2008-2013"}"#).expect("parse");
        assert_eq!(item.production_year(), Some(2008));
    }

    #[test]
    fn people_are_director_then_writer_then_actors() {
        let item: OmdbItem = serde_json::from_str(&movie_body()).expect("parse");
        let people = item.people();
        assert_eq!(
            people[0],
            ("Christopher Nolan".to_owned(), OmdbPersonKind::Director)
        );
        assert_eq!(
            people[1],
            ("Christopher Nolan".to_owned(), OmdbPersonKind::Writer)
        );
        assert_eq!(people.len(), 5, "three actors follow the two crew credits");
        assert!(people[2..].iter().all(|(_, k)| *k == OmdbPersonKind::Actor));
        assert_eq!(people[4].0, "Elliot Page");
    }

    // `ParseAdditionalMetadata` sends all three lists through `AddPeople`:
    // the director and writer are split per person like the actors.
    #[test]
    fn every_credit_list_is_split_per_person() {
        let item: OmdbItem = serde_json::from_str(
            r#"{"Director":"Joel Coen, Ethan Coen",
                "Writer":"Mario Puzo (story), David Newman (screenplay), Mario Puzo (screenplay)",
                "Actors":"Tom Hanks, Sammy Davis, Jr, Mario Puzo"}"#,
        )
        .expect("parse");
        let people = item.people();
        let expected = [
            ("Joel Coen", OmdbPersonKind::Director),
            ("Ethan Coen", OmdbPersonKind::Director),
            ("Mario Puzo", OmdbPersonKind::Writer),
            ("David Newman", OmdbPersonKind::Writer),
            ("Tom Hanks", OmdbPersonKind::Actor),
            ("Sammy Davis, Jr", OmdbPersonKind::Actor),
            ("Mario Puzo", OmdbPersonKind::Actor),
        ]
        .map(|(name, kind)| (name.to_owned(), kind));
        assert_eq!(people, expected);
    }

    /// The names [`add_people`] adds for `credits`, each checked to be `kind`.
    fn added_names(credits: Option<&str>, kind: OmdbPersonKind) -> Vec<String> {
        let mut out = Vec::new();
        add_people(&mut out, credits, kind);
        assert!(out.iter().all(|(_, k)| *k == kind), "{out:?}");
        out.into_iter().map(|(name, _)| name).collect()
    }

    // Transliterated from upstream v12.4
    // `tests/Jellyfin.Providers.Tests/Omdb/OmdbProviderTests.cs`.
    #[test]
    fn add_people_comma_separated_list_splits_into_individual_people() {
        assert_eq!(
            added_names(
                Some("Philip G. Epstein, Julius J. Epstein, Howard Koch"),
                OmdbPersonKind::Writer
            ),
            ["Philip G. Epstein", "Julius J. Epstein", "Howard Koch"]
        );
    }

    #[test]
    fn add_people_role_annotations_are_stripped_and_deduplicated() {
        assert_eq!(
            added_names(
                Some(
                    "Mari Okada (screenplay), Mari Okada (story), Jun'ichi Satô (screenplay), Jun'ichi Satô (story)"
                ),
                OmdbPersonKind::Writer
            ),
            ["Mari Okada", "Jun'ichi Satô"]
        );
    }

    #[rstest::rstest]
    #[case(
        "Jerry Siegel (created by: Superman, Superboy), Bob Kane (created by: Batman)",
        "Jerry Siegel|Bob Kane"
    )]
    #[case("Alan Moore (created by: John Constantine)", "Alan Moore")]
    fn add_people_comma_inside_an_annotation_stays_one_credit(
        #[case] credits: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            added_names(Some(credits), OmdbPersonKind::Writer),
            expected.split('|').collect::<Vec<_>>()
        );
    }

    #[rstest::rstest]
    #[case("Jack Salvatore, Jr.", "Jack Salvatore, Jr.")]
    #[case("Efrem Zimbalist, Jr., Tom Hanks", "Efrem Zimbalist, Jr.|Tom Hanks")]
    #[case("Tom Hanks, Sammy Davis, Jr", "Tom Hanks|Sammy Davis, Jr")]
    #[case(
        "Harold Ramis, Ken Griffey, III (voice)",
        "Harold Ramis|Ken Griffey, III"
    )]
    #[case(
        "Robert Downey Jr., Gwyneth Paltrow",
        "Robert Downey Jr.|Gwyneth Paltrow"
    )]
    #[case("Jr., Tom Hanks", "Jr.|Tom Hanks")]
    fn add_people_generational_suffix_stays_with_its_name(
        #[case] credits: &str,
        #[case] expected: &str,
    ) {
        assert_eq!(
            added_names(Some(credits), OmdbPersonKind::Actor),
            expected.split('|').collect::<Vec<_>>()
        );
    }

    #[rstest::rstest]
    #[case(None)]
    #[case(Some(""))]
    #[case(Some("   "))]
    #[case(Some("(uncredited)"))]
    fn add_people_no_usable_name_adds_nothing(#[case] credits: Option<&str>) {
        let names = added_names(credits, OmdbPersonKind::Actor);
        assert!(names.is_empty(), "{names:?}");
    }

    // Beyond upstream's cases: a stray `)` cannot take the depth below zero,
    // and the de-duplication folds case as `OrdinalIgnoreCase` does.
    #[rstest::rstest]
    #[case("A), B", "A)|B")]
    #[case("Jun'ichi Satô (screenplay), JUN'ICHI SATÔ (story)", "Jun'ichi Satô")]
    fn add_people_edge_cases(#[case] credits: &str, #[case] expected: &str) {
        assert_eq!(
            added_names(Some(credits), OmdbPersonKind::Writer),
            expected.split('|').collect::<Vec<_>>()
        );
    }

    #[test]
    fn imdb_ids_are_normalized_to_the_tt_form() {
        assert_eq!(normalize_imdb_id("1375666").as_deref(), Some("tt1375666"));
        assert_eq!(normalize_imdb_id("tt1375666").as_deref(), Some("tt1375666"));
        assert_eq!(normalize_imdb_id("TT1375666").as_deref(), Some("TT1375666"));
        assert_eq!(normalize_imdb_id("  "), None);
    }

    #[tokio::test]
    async fn item_fetches_and_parses_over_a_mock_server() {
        let server = MockServer::start(vec![("/", movie_body())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let item = client.item("tt1375666").await.expect("a title");
        assert_eq!(item.title.as_deref(), Some("Inception"));
        assert_eq!(item.rotten_tomatoes(), Some(87.0));
    }

    #[tokio::test]
    async fn a_not_found_response_is_none() {
        let server = MockServer::start(vec![(
            "/",
            r#"{"Response":"False","Error":"Incorrect IMDb ID."}"#.to_owned(),
        )])
        .await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        assert!(client.item("tt0000000").await.is_none());
    }

    #[tokio::test]
    async fn default_and_override_keys_are_sent_to_omdb() {
        let server = MockServer::start(vec![
            ("apikey=2c9d9507&", movie_body()),
            ("apikey=custom-key&", movie_body()),
            ("/", r#"{"Response":"False"}"#.to_owned()),
        ])
        .await;
        for key in ["", "  ", " custom-key "] {
            let client = OmdbClient::new(key).with_base_url(&server.base_url);
            assert_eq!(
                client
                    .item("tt1375666")
                    .await
                    .expect("authenticated title")
                    .title
                    .as_deref(),
                Some("Inception")
            );
        }
    }

    /// A season listing with two episodes.
    fn season_body() -> String {
        r#"{"Title":"Breaking Bad","Season":"1","Episodes":[
            {"Title":"Pilot","Episode":1,"imdbID":"tt0959621","Plot":"A chemistry teacher."},
            {"Title":"Cat's in the Bag...","Episode":2,"imdbID":"tt1054724","Plot":"Cleanup."}
        ]}"#
        .to_owned()
    }

    #[tokio::test]
    async fn an_episode_resolves_by_number_from_the_season_listing() {
        let server = MockServer::start(vec![("/", season_body())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let ep = client.episode("tt0903747", 1, 2, None).await.expect("ep");
        assert_eq!(ep.title.as_deref(), Some("Cat's in the Bag..."));
    }

    #[tokio::test]
    async fn a_season_listing_is_fetched_once_for_the_whole_season() {
        // C# `EnsureSeasonInfo` caches the listing for a day. Without a cache
        // a scan issues one full season request PER EPISODE.
        let cache = tempfile::tempdir().unwrap();
        let client = {
            let server = MockServer::start(vec![("/", season_body())]).await;
            let client = OmdbClient::new("key")
                .with_base_url(&server.base_url)
                .with_cache_dir(cache.path().to_path_buf());
            let first = client.episode("tt0903747", 1, 1, None).await.expect("ep");
            assert_eq!(first.title.as_deref(), Some("Pilot"));
            client
            // …and the server goes away here.
        };
        assert!(cache.path().join("tt0903747_season_1.json").exists());
        // A second episode of the same season must resolve without a request.
        let second = client.episode("tt0903747", 1, 2, None).await.expect("ep");
        assert_eq!(second.title.as_deref(), Some("Cat's in the Bag..."));
        // A DIFFERENT season is a different key, so it has nothing to serve.
        assert!(client.episode("tt0903747", 2, 1, None).await.is_none());
    }

    /// A title record is reused while its file was written within a day
    /// (`OmdbProvider.cs:319`), asked again once it is older, and never
    /// cached under an id that is not `tt` + alphanumerics.
    #[tokio::test]
    async fn a_title_record_is_cached_on_disk_for_a_day() {
        let cache = tempfile::tempdir().unwrap();
        let current = std::sync::Arc::new(std::sync::RwLock::new(cache.path().to_path_buf()));
        let source = std::sync::Arc::clone(&current);
        let server = MockServer::start(vec![("/", movie_body())]).await;
        let client = OmdbClient::new("key")
            .with_base_url(&server.base_url)
            .with_cache_dir(DirectoryPath::live(move || {
                source.read().expect("path").clone()
            }));
        let file = cache.path().join("tt1375666.json");
        assert!(client.item("1375666").await.is_some());
        assert!(file.exists(), "cached under the `tt` id");
        let replacement = tempfile::tempdir().expect("cache");
        *current.write().expect("path") = replacement.path().to_path_buf();
        assert!(client.item("1375666").await.is_some());
        assert!(replacement.path().join("tt1375666.json").is_file());
        *current.write().expect("path") = cache.path().to_path_buf();
        drop(server);

        assert!(
            client.item("tt1375666").await.is_some(),
            "served from the cache"
        );
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_hours(25))
            .unwrap();
        assert!(
            client.item("tt1375666").await.is_none(),
            "a day-old file is asked again, and the server is gone"
        );

        assert_eq!(client.cache_path("tt../../x", ""), None);
        assert_eq!(
            OmdbClient::new("key").cache_path("tt1375666", ""),
            None,
            "no directory wired"
        );
    }

    /// `GetFromJsonAsync` throws on a body that is not JSON, which fails the
    /// provider: the answer counts as a failure (so the refresh is not
    /// recorded as complete) and is not kept.
    #[tokio::test]
    async fn an_answer_that_is_not_json_is_a_failure_and_is_not_kept() {
        let cache = tempfile::tempdir().unwrap();
        let server = MockServer::always("<html>").await;
        let client = OmdbClient::new("key")
            .with_base_url(&server.base_url)
            .with_cache_dir(cache.path().to_path_buf());
        let (item, failures) =
            crate::rate_limit::count_request_failures(client.item("tt1375666")).await;
        assert!(item.is_none());
        assert_eq!(failures, 1);
        assert!(!cache.path().join("tt1375666.json").exists());
    }

    #[tokio::test]
    async fn an_episodes_own_imdb_id_wins_over_its_number() {
        // C# matches by id first: a mis-numbered row still resolves correctly.
        let server = MockServer::start(vec![("/", season_body())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let ep = client
            .episode("tt0903747", 1, 99, Some("tt0959621"))
            .await
            .expect("ep");
        assert_eq!(ep.title.as_deref(), Some("Pilot"));
    }

    #[tokio::test]
    async fn find_by_title_returns_the_full_record() {
        let server = MockServer::start(vec![("/", movie_body())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let item = client
            .find_by_title(OmdbKind::Movie, "Inception", Some(2010))
            .await
            .expect("a title");
        assert_eq!(item.imdb_id.as_deref(), Some("tt1375666"));
    }

    #[tokio::test]
    async fn an_empty_name_is_never_looked_up() {
        let client = OmdbClient::new("key").with_base_url("http://127.0.0.1:1");
        assert!(
            client
                .find_by_title(OmdbKind::Movie, "  ", None)
                .await
                .is_none()
        );
        assert!(
            client
                .search(OmdbKind::Movie, "", None, &OmdbSearchKey::default())
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_known_id_resolves_to_itself_instead_of_a_title_search() {
        // C# `GetSearchResultsInternal` sets `isSearch = false` and queries
        // `&i=<id>` whenever the item already carries an IMDb id, so Identify
        // on a pinned item offers exactly that title — not fuzzy matches.
        let body = r#"{"Title":"Inception","Year":"2010","imdbID":"tt1375666",
            "Released":"16 Jul 2010","Response":"True"}"#;
        let server = MockServer::start(vec![("/", body.to_owned())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let hits = client
            .search(
                OmdbKind::Movie,
                // A deliberately wrong name: the id must win over it.
                "Not The Title",
                None,
                &OmdbSearchKey {
                    imdb_id: Some("tt1375666"),
                    ..OmdbSearchKey::default()
                },
            )
            .await;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].imdb_id.as_deref(), Some("tt1375666"));
        assert_eq!(hits[0].title.as_deref(), Some("Inception"));

        // With no id and no name there is nothing to ask for.
        let empty = client
            .search(OmdbKind::Movie, "  ", None, &OmdbSearchKey::default())
            .await;
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn search_lists_identify_candidates() {
        let body = r#"{"Search":[
            {"Title":"Inception","Year":"2010","imdbID":"tt1375666","Poster":"https://example.test/p.jpg","Released":"16 Jul 2010"},
            {"Title":"Inception: The Cobol Job","Year":"2010","imdbID":"tt5295894","Poster":"N/A"}
        ],"totalResults":"2","Response":"True"}"#;
        let server = MockServer::start(vec![("/", body.to_owned())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        let hits = client
            .search(
                OmdbKind::Movie,
                "Inception",
                None,
                &OmdbSearchKey::default(),
            )
            .await;
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].imdb_id.as_deref(), Some("tt1375666"));
        assert_eq!(hits[0].production_year(), Some(2010));
        assert_eq!(hits[1].poster, None, "N/A posters do not become a URL");
        // `Released` becomes the candidate's PremiereDate, as C#
        // `ResultToMetadataResult` sets it.
        assert_eq!(
            hits[0].premiere_date(),
            chrono::NaiveDate::from_ymd_opt(2010, 7, 16)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        );
        assert_eq!(hits[1].premiere_date(), None, "an absent Released is None");
    }

    #[tokio::test]
    async fn an_absent_episode_is_none() {
        let server = MockServer::start(vec![("/", season_body())]).await;
        let client = OmdbClient::new("key").with_base_url(&server.base_url);
        assert!(client.episode("tt0903747", 1, 42, None).await.is_none());
    }

    #[test]
    fn html_entities_in_strings_are_decoded() {
        // Transliterated from C# JsonOmdbConverterTests.
        let cases: &[(&str, &str)] = &[
            (r#""Vincent D&apos;Onofrio""#, "Vincent D'Onofrio"),
            (
                r#""Alan Moore &#39;Swamp Thing&#39;""#,
                "Alan Moore 'Swamp Thing'",
            ),
            (r#""Tom &amp; Jerry""#, "Tom & Jerry"),
            (
                r#""Mail &lt;a@b.com&gt; for a translation""#,
                "Mail <a@b.com> for a translation",
            ),
            (r#""Elisa Montés""#, "Elisa Montés"),
            (r#""R&D and 100% & more""#, "R&D and 100% & more"),
        ];
        for (input, expected) in cases {
            let item: OmdbItem =
                serde_json::from_str(&format!(r#"{{"Title":{input}}}"#)).expect("parse");
            let result = item.title;
            assert_eq!(result.as_deref(), Some(*expected), "input: {input}");
        }
    }

    #[test]
    fn html_encoded_credits_are_decoded() {
        let input = r#"{"Actors":"Matthew Modine, R. Lee Ermey, Vincent D&apos;Onofrio"}"#;
        let item: OmdbItem = serde_json::from_str(input).expect("parse");
        let names: Vec<_> = item.people().into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            ["Matthew Modine", "R. Lee Ermey", "Vincent D'Onofrio"]
        );
    }
}
