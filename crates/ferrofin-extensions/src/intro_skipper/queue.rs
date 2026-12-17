//! The Intro Skipper's analysis queue — port of the plugin's `QueueManager`
//! (`GetMediaItems`), `ExclusionPolicy` and `SeriesHelper` (intro-skipper
//! `db09359`).
//!
//! For every library whose `DisabledMediaSegmentProviders` does not name the
//! plugin, each Episode and Movie with a path is queued under its season (a
//! movie under its own id), unless an exclusion matches. In-season specials
//! join the season they aired in; each entry carries its fingerprint windows.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::SortOrder;
use ferrofin_model::entities_media::{VirtualFolderInfo, airs_numbers};
use ferrofin_model::live_tv::ItemSortBy;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::LibraryManager;
use ferrofin_traits::options::InternalItemsQuery;
use uuid::Uuid;

use super::IntroSkipperConfig;
use crate::ffmpeg::FfmpegService;
use crate::library_pages::{self, PAGE};

/// The plugin's name, as a library's `DisabledMediaSegmentProviders` lists it.
pub(super) const PLUGIN_NAME: &str = "Intro Skipper";
/// Below this many seconds the intro window is the whole item (`5 * 60`).
const FULL_LENGTH_BELOW: f64 = 300.0;
/// `PluginConfiguration.MinimumAnalysisPercent` / `MaximumAnalysisPercent`.
const ANALYSIS_PERCENT: (i32, i32) = (1, 50);

/// What a queued item is (`QueuedMediaCategory`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Category {
    /// A TV episode.
    Episode,
    /// An episode of a series tagged or genred "anime".
    AnimeEpisode,
    /// A movie (queued under its own id).
    Movie,
}

/// One queued item (`QueuedEpisode`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct QueuedEpisode {
    /// The series (a movie's own) name.
    pub series_name: String,
    /// The aired season number (0 for a movie).
    pub season_number: i64,
    /// The series (a movie's own) id.
    pub series_id: Uuid,
    /// The season (a movie's own) id.
    pub season_id: Uuid,
    /// The episode number.
    pub episode_number: i64,
    /// The item.
    pub episode_id: Uuid,
    /// The item's name.
    pub name: String,
    /// What it is.
    pub category: Category,
    /// Matched an exclusion (only queued when asked to include those).
    pub is_excluded: bool,
    /// The media file.
    pub path: String,
    /// Its runtime, seconds.
    pub duration: f64,
    /// When it became available (`DateCreated`, else `DateLastSaved`).
    pub date_added: Option<DateTime<Utc>>,
    /// The intro window's end (it starts at 0).
    pub intro_fingerprint_end: f64,
    /// The credits window's start.
    pub credits_fingerprint_start: f64,
    /// The credits window's end.
    pub credits_fingerprint_end: f64,
}

/// The queue: each season (or movie) id with its items, in the order the
/// libraries were walked (series sort name, seasons descending, episodes
/// ascending).
pub(super) type Queue = Vec<(Uuid, Vec<QueuedEpisode>)>;

/// Builds the queue (`QueueManager.GetMediaItems(includeExcluded)`).
///
/// Each item is queued under the first enabled library one of whose
/// locations holds its file, the libraries in order and each in the query's
/// order. Upstream holds each library's list whole; here the rows are read a
/// page at a time from a snapshot of the ids ([`crate::library_pages`]), so
/// a first pass places each id in its library and a second queues them,
/// library by library, in that same order.
///
/// With `only`, the queue holds just those seasons (and movies), as the whole
/// queue filtered to them would (upstream's `AnalyzeItemsAsync` filters it):
/// only their series' items are read ([`restriction`]) and only their items
/// probed.
///
/// Also how many items could not be queued for want of a path
/// (`QueueItemResult.Failed`, PR 948): the inventory is complete only
/// without one. Items are placed in their library by their path, so one
/// without a path counts wherever it is.
///
/// # Errors
/// A library or virtual-folder read failed.
pub(super) async fn build(
    library: &dyn LibraryManager,
    ffmpeg: &dyn FfmpegService,
    folders: &[VirtualFolderInfo],
    config: &IntroSkipperConfig,
    include_excluded: bool,
    only: Option<&HashSet<Uuid>>,
) -> Result<(Queue, usize), ServiceError> {
    let policy = ExclusionPolicy::from_config(config);
    let analysis_percent = analysis_percent(config);
    let query = InternalItemsQuery {
        include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
        recursive: true,
        is_virtual_item: Some(false),
        order_by: vec![
            (ItemSortBy::SeriesSortName, SortOrder::Ascending),
            (ItemSortBy::ParentIndexNumber, SortOrder::Descending),
            (ItemSortBy::IndexNumber, SortOrder::Ascending),
        ],
        ..InternalItemsQuery::default()
    };
    // "If libraries have been selected for analysis, ensure this library
    // was selected."
    let mut enabled: Vec<&VirtualFolderInfo> = Vec::new();
    for folder in folders {
        if folder.library_options.as_ref().is_some_and(|o| {
            o.disabled_media_segment_providers
                .iter()
                .any(|p| p == PLUGIN_NAME)
        }) {
            tracing::debug!(
                library = folder.name.as_deref().unwrap_or_default(),
                "intro skipper: library disabled for analysis"
            );
        } else {
            enabled.push(folder);
        }
    }
    if enabled.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let mut ids = library.get_item_ids(&query).await?;
    if let Some(only) = only {
        // A subsequence of the whole snapshot, so the order holds.
        let keep = restriction(library, &query, only).await?;
        ids.retain(|id| keep.contains(id));
    }
    let mut placed: Vec<Vec<Uuid>> = vec![Vec::new(); enabled.len()];
    let mut seen = HashSet::new();
    let mut missing = 0;
    for page in ids.chunks(PAGE) {
        for item in library_pages::rows(library, &query, page).await? {
            if item.path.as_deref().is_none_or(str::is_empty) {
                tracing::debug!(
                    item = item.name.as_deref().unwrap_or_default(),
                    id = item.id,
                    "intro skipper: not queuing an item without a path"
                );
                missing += 1;
            } else if let Ok(id) = Uuid::parse_str(&item.id)
                && let Some(index) = enabled.iter().position(|folder| in_folder(&item, folder))
                && seen.insert(id)
            {
                placed[index].push(id);
            }
        }
    }
    let mut queue = QueueBuilder {
        queue: Vec::new(),
        positions: HashMap::new(),
        anime: HashMap::new(),
        only,
    };
    for ids in &placed {
        for page in ids.chunks(PAGE) {
            for item in library_pages::rows(library, &query, page).await? {
                match kind(&item) {
                    Some(BaseItemKind::Episode) => {
                        queue
                            .episode(
                                (library, ffmpeg),
                                &item,
                                &policy,
                                config,
                                analysis_percent,
                                include_excluded,
                            )
                            .await;
                    }
                    Some(BaseItemKind::Movie) => {
                        queue
                            .movie(ffmpeg, &item, &policy, config, include_excluded)
                            .await;
                    }
                    _ => {}
                }
            }
        }
    }
    let mut queue = queue.queue;
    if let Some(only) = only {
        queue.retain(|(season, _)| only.contains(season));
    }
    Ok((queue, missing))
}

/// The items a build for the `only` seasons reads: those of every series one
/// of them belongs to, and the `only` ids themselves (a movie is queued under
/// its own id). A season's entries depend on nothing outside its series (an
/// in-season special joins a season of its own series, and a season's first
/// entry or its series decides the category), so they come out as the whole
/// build makes them. A series' items are found by ancestry: an episode's
/// `AncestorIds` hold its `SeriesId` (the scanner's `EpisodeHome::parent`;
/// Jellyfin's `GetAncestorIds` walks up to the series). The seasons are
/// ancestors too, for one whose series is unknown.
async fn restriction(
    library: &dyn LibraryManager,
    query: &InternalItemsQuery,
    only: &HashSet<Uuid>,
) -> Result<HashSet<Uuid>, ServiceError> {
    let only: Vec<Uuid> = only.iter().copied().collect();
    let mut ancestors: HashSet<Uuid> = only.iter().copied().collect();
    for chunk in only.chunks(PAGE) {
        let rows = library
            .get_item_list(&InternalItemsQuery {
                item_ids: chunk.to_vec(),
                ..InternalItemsQuery::default()
            })
            .await?;
        ancestors.extend(rows.iter().filter_map(|row| {
            row.series_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
        }));
    }
    let ancestors: Vec<Uuid> = ancestors.into_iter().collect();
    let mut keep: HashSet<Uuid> = only.into_iter().collect();
    for chunk in ancestors.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        keep.extend(
            library
                .get_item_ids(&InternalItemsQuery {
                    ancestor_ids: chunk.to_vec(),
                    order_by: Vec::new(),
                    ..query.clone()
                })
                .await?,
        );
    }
    Ok(keep)
}

/// Whether `item`'s file lives under one of the folder's locations
/// (`GetLibraryOptions(item)`'s resolution, as the library tasks use).
fn in_folder(item: &BaseItemEntity, folder: &VirtualFolderInfo) -> bool {
    item.path.as_deref().is_some_and(|path| {
        folder
            .locations
            .iter()
            .any(|location| Path::new(path).starts_with(location))
    })
}

/// The stored type's kind (the last dotted segment of the CLR name).
pub(super) fn kind(item: &BaseItemEntity) -> Option<BaseItemKind> {
    match item.type_.rsplit('.').next() {
        Some("Episode") => Some(BaseItemKind::Episode),
        Some("Movie") => Some(BaseItemKind::Movie),
        _ => None,
    }
}

/// A stored GUID column.
fn guid(value: Option<&str>) -> Uuid {
    value
        .and_then(|v| Uuid::parse_str(v).ok())
        .unwrap_or_default()
}

/// The item's runtime, seconds.
#[allow(clippy::cast_precision_loss)]
fn duration(item: &BaseItemEntity) -> f64 {
    item.run_time_ticks.unwrap_or(0) as f64 / 10_000_000.0
}

/// `Episode.AiredSeasonNumber`: `AirsAfterSeasonNumber ?? AirsBeforeSeasonNumber
/// ?? ParentIndexNumber` (the airs-numbers live in the item's `Data` blob).
fn aired_season_number(item: &BaseItemEntity) -> Option<i64> {
    let [before_season, after_season, _] = airs_numbers(item.data.as_deref());
    after_season.or(before_season).or(item.parent_index_number)
}

/// The queue under construction, with the anime lookups it caches per series.
struct QueueBuilder<'a> {
    queue: Queue,
    /// Each season's index in `queue`, so a large library's queue builds in
    /// linear time (the queue keeps upstream's insertion order).
    positions: HashMap<Uuid, usize>,
    anime: HashMap<Uuid, bool>,
    /// The seasons kept, when not all ([`build`]'s `only`).
    only: Option<&'a HashSet<Uuid>>,
}

impl QueueBuilder<'_> {
    /// Whether entries queued under `season` are kept: only those are probed.
    fn keeps(&self, season: Uuid) -> bool {
        self.only.is_none_or(|only| only.contains(&season))
    }

    fn season(&mut self, id: Uuid) -> &mut Vec<QueuedEpisode> {
        let queue = &mut self.queue;
        let index = *self.positions.entry(id).or_insert_with(|| {
            queue.push((id, Vec::new()));
            queue.len() - 1
        });
        &mut self.queue[index].1
    }

    /// `QueueManager.QueueEpisode`.
    async fn episode(
        &mut self,
        (library, ffmpeg): (&dyn LibraryManager, &dyn FfmpegService),
        item: &BaseItemEntity,
        policy: &ExclusionPolicy,
        config: &IntroSkipperConfig,
        analysis_percent: f64,
        include_excluded: bool,
    ) {
        let Some(path) = item.path.clone().filter(|p| !p.is_empty()) else {
            return;
        };
        let Ok(episode_id) = Uuid::parse_str(&item.id) else {
            return;
        };
        let series_name = item.series_name.clone().unwrap_or_default();
        let series_id = guid(item.series_id.as_deref());
        let excluded = policy.series(&series_name, &path);
        if excluded && !include_excluded {
            tracing::debug!(
                item = item.name.as_deref().unwrap_or_default(),
                "intro skipper: excluded"
            );
            return;
        }
        let Some((season_id, season_number)) = self.place(item, series_id) else {
            tracing::debug!(
                item = item.name.as_deref().unwrap_or_default(),
                id = item.id,
                "intro skipper: not analysing an episode yet: it has no season"
            );
            return;
        };
        let duration = duration(item);
        let credits_duration = if excluded || !self.keeps(season_id) {
            duration
        } else {
            credits_end(ffmpeg, &path, duration, config).await
        };
        let (intro_end, credits_start, credits_end) =
            episode_windows(duration, credits_duration, analysis_percent, config);
        let category = self.category(library, series_id, season_id).await;
        self.season(season_id).push(QueuedEpisode {
            series_name,
            season_number,
            series_id,
            season_id,
            episode_number: item.index_number.unwrap_or(0),
            episode_id,
            name: item.name.clone().unwrap_or_default(),
            category,
            is_excluded: excluded,
            path,
            duration,
            date_added: item.date_created.or(item.date_last_saved),
            intro_fingerprint_end: intro_end,
            credits_fingerprint_start: credits_start,
            credits_fingerprint_end: credits_end,
        });
    }

    /// `SeasonResolver.Place` (PR 978): the season an episode is analysed
    /// in, with that season's number. An in-season special (season 0 that
    /// aired within a season) joins the series' season of that number when
    /// one with an episode not excluded is already queued; otherwise an
    /// episode stays in its own season, numbered by its own season number
    /// (so the Specials opt-out applies to an unhosted special). One with no
    /// season yet joins its numbered siblings' season, or waits (`None`) for
    /// the save that attaches it.
    fn place(&self, item: &BaseItemEntity, series_id: Uuid) -> Option<(Uuid, i64)> {
        let host = |number: i64| {
            self.queue.iter().find_map(|(key, episodes)| {
                let first = episodes.first()?;
                (first.category != Category::Movie
                    && first.series_id == series_id
                    && first.season_number == number
                    && episodes.iter().any(|e| !e.is_excluded))
                .then_some(*key)
            })
        };
        let aired = aired_season_number(item).unwrap_or(0);
        if item.parent_index_number == Some(0)
            && aired != 0
            && let Some(key) = host(aired)
        {
            return Some((key, aired));
        }
        let number = item.parent_index_number.unwrap_or(0);
        let season = guid(item.season_id.as_deref());
        if season.is_nil() {
            item.parent_index_number
                .and_then(host)
                .map(|key| (key, number))
        } else {
            Some((season, number))
        }
    }

    /// `ResolveEpisodeCategory`: the season's first entry decides, else the
    /// series' tags and genres (`SeriesHelper.IsAnime`).
    async fn category(
        &mut self,
        library: &dyn LibraryManager,
        series_id: Uuid,
        season_id: Uuid,
    ) -> Category {
        if let Some(&index) = self.positions.get(&season_id)
            && let Some(first) = self.queue[index].1.first()
            && first.category != Category::Movie
        {
            return first.category;
        }
        let anime = if let Some(anime) = self.anime.get(&series_id) {
            *anime
        } else {
            let anime = matches!(
                library.get_item_by_id(series_id).await,
                Ok(Some(series)) if is_anime(&series)
            );
            self.anime.insert(series_id, anime);
            anime
        };
        if anime {
            Category::AnimeEpisode
        } else {
            Category::Episode
        }
    }

    /// `QueueManager.QueueMovieAsync`: queued under its own id, credits only.
    async fn movie(
        &mut self,
        ffmpeg: &dyn FfmpegService,
        item: &BaseItemEntity,
        policy: &ExclusionPolicy,
        config: &IntroSkipperConfig,
        include_excluded: bool,
    ) {
        let Some(path) = item.path.clone().filter(|p| !p.is_empty()) else {
            return;
        };
        let Ok(movie_id) = Uuid::parse_str(&item.id) else {
            return;
        };
        let name = item.name.clone().unwrap_or_default();
        let excluded = policy.movie(&name, &path);
        if excluded && !include_excluded {
            tracing::debug!(item = name, "intro skipper: excluded");
            return;
        }
        let duration = duration(item);
        let credits_duration = if excluded || !self.keeps(movie_id) {
            duration
        } else {
            credits_end(ffmpeg, &path, duration, config).await
        };
        self.season(movie_id).push(QueuedEpisode {
            series_name: name.clone(),
            season_number: 0,
            series_id: movie_id,
            season_id: movie_id,
            episode_number: 0,
            episode_id: movie_id,
            name,
            category: Category::Movie,
            is_excluded: excluded,
            path,
            duration,
            date_added: None,
            intro_fingerprint_end: 0.0,
            credits_fingerprint_start: movie_credits_start(credits_duration, config),
            credits_fingerprint_end: credits_duration,
        });
    }
}

/// `AnalysisPercent` as a fraction, within its bounds.
fn analysis_percent(config: &IntroSkipperConfig) -> f64 {
    f64::from(
        config
            .analysis_percent
            .clamp(ANALYSIS_PERCENT.0, ANALYSIS_PERCENT.1),
    ) / 100.0
}

/// A movie's credits window start: its last `MaximumMovieCreditsDuration`
/// seconds before `credits_duration`.
fn movie_credits_start(credits_duration: f64, config: &IntroSkipperConfig) -> f64 {
    (credits_duration - f64::from(config.maximum_movie_credits_duration)).max(0.0)
}

/// `VerifyQueueAsync`'s refresh (PR 978, PR 1162): `entry`'s path and
/// runtime from its `row`, read again as its season starts; a changed
/// runtime moves its windows. `false` when the row has no path, or no
/// runtime yet (Jellyfin has not probed it, PR 1028): the item waits for the
/// save that probes it.
pub(super) fn refresh(
    entry: &mut QueuedEpisode,
    row: &BaseItemEntity,
    config: &IntroSkipperConfig,
) -> bool {
    let Some(path) = row.path.clone().filter(|p| !p.is_empty()) else {
        return false;
    };
    let runtime = duration(row);
    if runtime <= 0.0 {
        return false;
    }
    entry.path = path;
    if runtime.to_bits() != entry.duration.to_bits() {
        // shortcut: a probed shorter audio end is dropped for the new
        // runtime; probe it here if ProbeAudioDuration users report it.
        entry.duration = runtime;
        (
            entry.intro_fingerprint_end,
            entry.credits_fingerprint_start,
            entry.credits_fingerprint_end,
        ) = if entry.category == Category::Movie {
            (0.0, movie_credits_start(runtime, config), runtime)
        } else {
            episode_windows(runtime, runtime, analysis_percent(config), config)
        };
    }
    true
}

/// `ResolveCreditsFingerprintEndAsync`: with `ProbeAudioDuration`, the audio
/// stream's end when it is shorter than the runtime (a file whose video
/// outlasts its audio), else the runtime.
async fn credits_end(
    ffmpeg: &dyn FfmpegService,
    path: &str,
    duration: f64,
    config: &IntroSkipperConfig,
) -> f64 {
    if !config.probe_audio_duration {
        return duration;
    }
    let options = config.process_options();
    ffmpeg
        .probe_audio_duration(path, options)
        .await
        .filter(|audio| *audio > 0.0 && *audio < duration)
        .unwrap_or(duration)
}

/// An episode's fingerprint windows, `(intro end, credits start, credits end)`,
/// as `QueueEpisode` computes them: the intro window is an item's
/// `AnalysisPercent` from 5 minutes on (a shorter one whole), capped at
/// `AnalysisLengthLimit` minutes; the credits window is the last
/// `MaximumCreditsDuration` seconds (PR 885: no percent, which could cut the
/// credits' start off). `credits_duration` is where the credits window ends
/// (the runtime, or a probed shorter audio duration).
fn episode_windows(
    duration: f64,
    credits_duration: f64,
    analysis_percent: f64,
    config: &IntroSkipperConfig,
) -> (f64, f64, f64) {
    let intro_end = intro_end(duration, analysis_percent, config.analysis_length_limit);
    let max_credits = credits_duration.min(f64::from(config.maximum_credits_duration));
    (
        intro_end,
        (credits_duration - max_credits).max(0.0),
        credits_duration,
    )
}

/// The intro window's end (`IntroFingerprintEnd`): `percent` of an item of
/// 5 minutes or more, a shorter one whole, capped at `limit` minutes.
fn intro_end(duration: f64, percent: f64, limit: i32) -> f64 {
    let share = if duration >= FULL_LENGTH_BELOW {
        duration * percent
    } else {
        duration
    };
    share.min(60.0 * f64::from(limit))
}

/// `AnalyzeSeasonAsync`'s window (PR 994): an episode's intro window under
/// its season's `AnalysisPercent` and `AnalysisLengthLimit`, each the
/// setting when the season does not override it. A movie has none.
pub(super) fn season_intro_window(
    entry: &mut QueuedEpisode,
    season: &super::config_hash::SeasonInputs,
    config: &IntroSkipperConfig,
) {
    if entry.category == Category::Movie {
        return;
    }
    let percent = season
        .analysis_percent
        .map_or_else(|| analysis_percent(config), |p| f64::from(p) / 100.0);
    let limit = season
        .analysis_length_limit
        .unwrap_or(config.analysis_length_limit);
    entry.intro_fingerprint_end = intro_end(entry.duration, percent, limit);
}

/// `SeriesHelper.IsAnime`: a tag or genre equal to "anime", in any case.
pub(super) fn is_anime(series: &BaseItemEntity) -> bool {
    [series.tags.as_deref(), series.genres.as_deref()]
        .into_iter()
        .flatten()
        .flat_map(|list| list.split('|'))
        .any(|value| value.trim().eq_ignore_ascii_case("anime"))
}

/// `ExclusionPolicy`: series and movie names (exact, any case) and path roots.
#[derive(Debug, Default)]
pub(super) struct ExclusionPolicy {
    series: HashSet<String>,
    movies: HashSet<String>,
    roots: Vec<String>,
}

impl ExclusionPolicy {
    /// `ExclusionPolicy.FromConfiguration`.
    pub(super) fn from_config(config: &IntroSkipperConfig) -> Self {
        let names = |entries: &mut dyn Iterator<Item = &str>| -> HashSet<String> {
            entries
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(str::to_lowercase)
                .collect()
        };
        let mut roots: Vec<String> = Vec::new();
        for root in config.path_exclusions.iter().map(|p| normalize(p)) {
            if !root.is_empty() && !roots.iter().any(|r| r.eq_ignore_ascii_case(&root)) {
                roots.push(root);
            }
        }
        let broad = roots.iter().filter(|r| is_broad_root(r)).count();
        if broad > 0 {
            tracing::warn!(
                broad,
                "intro skipper: path exclusions include whole drives or shares"
            );
        }
        Self {
            series: names(&mut config.series_exclusions.iter().map(String::as_str)),
            movies: names(&mut config.movie_exclusions.iter().map(String::as_str)),
            roots,
        }
    }

    /// `EvaluateSeries`: the path first, then the series name.
    pub(super) fn series(&self, series_name: &str, path: &str) -> bool {
        self.path(path) || self.series.contains(&series_name.trim().to_lowercase())
    }

    /// `EvaluateMovie`: the path first, then the movie name.
    pub(super) fn movie(&self, movie_name: &str, path: &str) -> bool {
        self.path(path) || self.movies.contains(&movie_name.trim().to_lowercase())
    }

    /// `IsPathExcluded`: the path equals a root or lies under it, in any case.
    pub(super) fn path(&self, path: &str) -> bool {
        let path = normalize(path);
        !path.is_empty()
            && self.roots.iter().any(|root| {
                path.eq_ignore_ascii_case(root)
                    || (root == "/" && path.starts_with('/'))
                    || path
                        .to_lowercase()
                        .starts_with(&format!("{}/", root.to_lowercase()))
            })
    }
}

/// `NormalizePath`: trimmed, `\` → `/`, no trailing `/` (a drive root `C:/`
/// becomes `C:`).
fn normalize(path: &str) -> String {
    let mut path = path.trim().replace('\\', "/");
    if path.is_empty() {
        return path;
    }
    while path.len() > 1 && path.ends_with('/') && !is_drive_root_with_separator(&path) {
        path.pop();
    }
    if is_drive_root_with_separator(&path) {
        path.truncate(2);
    }
    path
}

fn is_drive_root_with_separator(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

/// `IsBroadPathRoot`: `/`, a drive (`C:`), or a bare `//server/share`.
fn is_broad_root(path: &str) -> bool {
    let bytes = path.as_bytes();
    path == "/"
        || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (path.starts_with("//") && path.split('/').filter(|s| !s.is_empty()).count() == 2)
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // exact window arithmetic
mod tests {
    use super::*;

    fn config(json: &str) -> IntroSkipperConfig {
        serde_json::from_str(json).expect("config")
    }

    #[test]
    fn exclusions_follow_the_exclusion_policy() {
        let policy = ExclusionPolicy::from_config(&config(
            r#"{"SeriesExclusions":[" The Show "],"MovieExclusions":["Film"],
                "PathExclusions":["/media/kids/","C:\\Rips\\"]}"#,
        ));
        assert!(policy.series("the show", "/media/tv/a.mkv"));
        assert!(!policy.series("The Show 2", "/media/tv/a.mkv"));
        assert!(policy.series("Other", "/media/kids/b.mkv"));
        assert!(policy.series("Other", "/MEDIA/KIDS"));
        assert!(!policy.series("Other", "/media/kidsclub/b.mkv"));
        assert!(policy.movie("FILM", "/media/movies/f.mkv"));
        assert!(policy.movie("Other", "c:/rips/x.mkv"));
        assert!(!policy.movie("Other", ""));
    }

    /// PR 967: the legacy `ExcludeSeries` string is gone; a saved one is
    /// ignored. The lists take arrays only (nulls skipped): the legacy
    /// comma-separated string is refused.
    #[test]
    fn the_legacy_exclude_series_string_no_longer_excludes() {
        let policy = ExclusionPolicy::from_config(&config(r#"{"ExcludeSeries":"A, B ,"}"#));
        assert!(!policy.series("a", "/x") && !policy.series("B", "/x"));
        let lists = config(r#"{"SeriesExclusions":["C",null]}"#);
        assert_eq!(lists.series_exclusions, ["C"]);
        assert!(
            serde_json::from_str::<IntroSkipperConfig>(r#"{"SeriesExclusions":"A,B"}"#).is_err()
        );
    }

    #[test]
    fn paths_normalize_like_normalize_path() {
        assert_eq!(normalize(" /media/tv/ "), "/media/tv");
        assert_eq!(normalize("C:\\"), "C:");
        assert_eq!(normalize("/"), "/");
        assert!(is_broad_root("/") && is_broad_root("D:") && is_broad_root("//nas/share"));
        assert!(!is_broad_root("//nas/share/tv") && !is_broad_root("/media"));
        let all = ExclusionPolicy::from_config(&config(r#"{"PathExclusions":["/"]}"#));
        assert!(all.path("/anything"));
    }

    #[test]
    fn windows_follow_queue_episode() {
        let cfg = IntroSkipperConfig::default();
        // 25 % of 2000 s = 500 s, under the 10-minute cap.
        assert_eq!(episode_windows(2000.0, 2000.0, 0.25, &cfg).0, 500.0);
        // 25 % of 4000 s = 1000 s, capped at 600 s.
        assert_eq!(episode_windows(4000.0, 4000.0, 0.25, &cfg).0, 600.0);
        // The credits window is the last `MaximumCreditsDuration` seconds
        // (PR 885), not the last 25 %: a 40-minute episode's last 450 s.
        assert_eq!(
            episode_windows(2400.0, 2400.0, 0.25, &cfg),
            (600.0, 1950.0, 2400.0)
        );
        // It ends where the credits end (a shorter audio stream).
        assert_eq!(
            episode_windows(2400.0, 2300.0, 0.25, &cfg),
            (600.0, 1850.0, 2300.0)
        );
        // Under 5 minutes an item is fingerprinted whole.
        assert_eq!(
            episode_windows(200.0, 200.0, 0.25, &cfg),
            (200.0, 0.0, 200.0)
        );
        // From 5 minutes on, the credits window is no longer cut to 25 %.
        assert_eq!(
            episode_windows(400.0, 400.0, 0.25, &cfg),
            (100.0, 0.0, 400.0)
        );
    }

    /// PR 994: a season's percentage and length limit replace the settings
    /// in its episodes' intro window, each on its own; a movie has none.
    #[test]
    fn a_seasons_overrides_move_only_the_intro_window() {
        use super::super::config_hash::SeasonInputs;
        let cfg = IntroSkipperConfig::default();
        let episode = |category: Category| {
            let (intro, credits_start, credits_end) = episode_windows(4000.0, 4000.0, 0.25, &cfg);
            QueuedEpisode {
                series_name: String::new(),
                season_number: 1,
                series_id: Uuid::nil(),
                season_id: Uuid::nil(),
                episode_number: 1,
                episode_id: Uuid::nil(),
                name: String::new(),
                category,
                is_excluded: false,
                path: String::new(),
                duration: 4000.0,
                date_added: None,
                intro_fingerprint_end: if category == Category::Movie {
                    0.0
                } else {
                    intro
                },
                credits_fingerprint_start: credits_start,
                credits_fingerprint_end: credits_end,
            }
        };
        let window = |season: SeasonInputs, category| {
            let mut entry = episode(category);
            season_intro_window(&mut entry, &season, &cfg);
            (entry.intro_fingerprint_end, entry.credits_fingerprint_start)
        };
        assert_eq!(
            window(SeasonInputs::default(), Category::Episode),
            (600.0, 3550.0)
        );
        let percent = SeasonInputs {
            analysis_percent: Some(10),
            ..SeasonInputs::default()
        };
        assert_eq!(window(percent, Category::Episode), (400.0, 3550.0));
        let limit = SeasonInputs {
            analysis_length_limit: Some(20),
            ..SeasonInputs::default()
        };
        assert_eq!(window(limit, Category::Episode), (1000.0, 3550.0));
        assert_eq!(window(percent, Category::Movie), (0.0, 3550.0));
    }

    #[test]
    fn anime_is_a_tag_or_genre() {
        let series = BaseItemEntity {
            genres: Some("Action|Anime".to_owned()),
            ..BaseItemEntity::default()
        };
        assert!(is_anime(&series));
        assert!(!is_anime(&BaseItemEntity {
            tags: Some("animation".to_owned()),
            ..BaseItemEntity::default()
        }));
    }

    #[test]
    fn aired_season_reads_the_airs_numbers_first() {
        let special = BaseItemEntity {
            parent_index_number: Some(0),
            data: Some(r#"{"AirsBeforeSeasonNumber":2}"#.to_owned()),
            ..BaseItemEntity::default()
        };
        assert_eq!(aired_season_number(&special), Some(2));
        let after = BaseItemEntity {
            parent_index_number: Some(0),
            data: Some(r#"{"AirsBeforeSeasonNumber":2,"AirsAfterSeasonNumber":3}"#.to_owned()),
            ..BaseItemEntity::default()
        };
        assert_eq!(aired_season_number(&after), Some(3));
        assert_eq!(
            aired_season_number(&BaseItemEntity {
                parent_index_number: Some(4),
                ..BaseItemEntity::default()
            }),
            Some(4)
        );
    }
}
