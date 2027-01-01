//! The Library-category scheduled tasks.
//!
//! Faithful ports of the upstream library `IScheduledTask`s (keys, default
//! triggers and the localization keys of their names, categories and
//! descriptions match the upstream classes; the TMDb task keeps upstream's
//! literals):
//!
//! - [`KeyframeExtractionTask`] — `KeyframeExtractionScheduledTask`
//!   (`KeyframeExtraction`)
//! - [`AudioNormalizationTask`] — `AudioNormalizationTask` (`AudioNormalization`)
//! - [`ChapterImagesTask`] — `ChapterImagesTask` (`RefreshChapterImages`)
//! - [`PeopleValidationTask`] — `PeopleValidationTask` (`RefreshPeople`)
//! - [`SubtitleDownloadTask`] — `SubtitleScheduledTask` (`DownloadSubtitles`)
//! - [`LyricDownloadTask`] — `LyricScheduledTask` (`DownloadLyrics`)
//! - [`TrickplayImagesTask`] — `TrickplayImagesTask` (`RefreshTrickplayImages`)
//! - [`MediaSegmentExtractionTask`] — `MediaSegmentExtractionTask`
//!   (`TaskExtractMediaSegments`)
//!
//! The media-segment task runs the registered providers; season fingerprinting
//! and guest analysis retain their own producer passes and persistent output.
//!
//! The C# `IProgress<double>` and `CancellationToken` both map to
//! [`TaskProgress`]. Every task here checks [`TaskProgress::stop_requested`]
//! where upstream checks its token, between its items (gl-1709). The chapter
//! extractor, the subtitle downloader and audio normalization's ffmpeg run
//! also take the token itself; the keyframe extractor and the five tasks
//! gl-2006 lists do not yet, so an item still running when the stop wait ends
//! is dropped mid-item there.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::datetime_to_db;
#[cfg(test)]
use ferrofin_model::configuration::LibraryOptions;
use ferrofin_model::data::{BaseItemKind, MediaType};
#[cfg(test)]
use ferrofin_model::dto::MediaSourceInfo;
#[cfg(test)]
use ferrofin_model::entities_media::MediaStream;
#[cfg(test)]
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::tasks::{TaskTriggerInfo, TaskTriggerInfoType};
use ferrofin_traits::chapters::ChapterManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{LibraryManager, VirtualFolderManager};
use ferrofin_traits::media_encoding::{KeyframeExtractor, MediaEncoder};
use ferrofin_traits::media_segments::MediaSegmentManager;
use ferrofin_traits::options::{InternalItemsQuery, SourceType};
use ferrofin_traits::persistence::KeyframeRepository;
#[cfg(test)]
use ferrofin_traits::persistence::MediaStreamQuery;
use ferrofin_traits::persistence::MediaStreamRepository;
use ferrofin_traits::providers::{MetadataRefreshOptions, ProviderManager};
use ferrofin_traits::stubs::LyricManager;
#[cfg(test)]
use ferrofin_traits::subtitles::{SubtitleManager, SubtitleSearchRequest};
#[cfg(test)]
use ferrofin_traits::system::PathManager;
use ferrofin_traits::system::ServerApplicationPaths;
use ferrofin_traits::trickplay::TrickplayManager;
use ferrofin_util::ticks::TICKS_PER_SECOND;
use uuid::Uuid;

use crate::db_error::db_err;

use super::{ScheduledTask, TaskProgress, interval_hours};

/// The upstream Library category's localization key.
pub(super) const LIBRARY: &str = "TasksLibraryCategory";

pub use ferrofin_traits::tasks::PAGE_SIZE;

/// A query's items read [`PAGE_SIZE`] at a time, counting those done:
/// upstream's `GetCount`, then `StartIndex += Pagesize` until the count is
/// walked, `numComplete++` before each progress report.
struct Pages<'a> {
    library: &'a Arc<dyn LibraryManager>,
    query: &'a InternalItemsQuery,
    total: i32,
    start_index: i32,
    done: i32,
}

impl<'a> Pages<'a> {
    /// Counts the query's items; no page is read yet.
    async fn new(
        library: &'a Arc<dyn LibraryManager>,
        query: &'a InternalItemsQuery,
    ) -> Result<Self, ServiceError> {
        Ok(Self {
            library,
            query,
            total: library.get_count(query).await?.max(0),
            start_index: 0,
            done: 0,
        })
    }

    /// The next page, or `None` once the count is walked. A page can come back
    /// short or empty (items removed since the count, or rows of an unknown
    /// stored `Type`, which the read skips) with more after it.
    async fn next(&mut self) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
        if self.start_index >= self.total {
            return Ok(None);
        }
        let items = self
            .library
            .get_item_list(&InternalItemsQuery {
                start_index: Some(self.start_index),
                limit: Some(PAGE_SIZE),
                ..self.query.clone()
            })
            .await?;
        self.start_index += PAGE_SIZE;
        Ok(Some(items))
    }

    /// Counts one item done and returns the fraction of the count now done.
    fn complete_one(&mut self) -> f64 {
        self.done += 1;
        f64::from(self.done) / f64::from(self.total.max(1))
    }
}

// ---------------------------------------------------------------------------
// Keyframe Extractor
// ---------------------------------------------------------------------------

/// "Keyframe Extractor" — extracts keyframes from video files to create more
/// precise HLS playlists. Port of `KeyframeExtractionScheduledTask`: each video
/// goes through the keyframe extractors, metadata-based ones first
/// (`OrderByDescending(IsMetadataBased)`), until one yields keyframes. The
/// extractors' repository cache skips videos already extracted and stores the
/// rest.
pub struct KeyframeExtractionTask {
    library: Arc<dyn LibraryManager>,
    extractors: Vec<Arc<dyn KeyframeExtractor>>,
}

impl KeyframeExtractionTask {
    /// Builds the task over the library and the registered keyframe
    /// extractors ([`crate::keyframe_extractors::keyframe_extractors`]): the
    /// ffprobe and Matroska extractors behind the keyframe-repository cache.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        keyframes: Arc<dyn KeyframeRepository>,
        encoder: Arc<dyn MediaEncoder>,
    ) -> Self {
        Self::with_extractors(
            library,
            crate::keyframe_extractors::keyframe_extractors(keyframes, encoder),
        )
    }

    /// Builds the task over the library and the given keyframe extractors,
    /// which it orders metadata-based first.
    #[must_use]
    pub fn with_extractors(
        library: Arc<dyn LibraryManager>,
        mut extractors: Vec<Arc<dyn KeyframeExtractor>>,
    ) -> Self {
        // A stable sort, as `OrderByDescending` is.
        extractors.sort_by_key(|e| !e.is_metadata_based());
        Self {
            library,
            extractors,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for KeyframeExtractionTask {
    fn key(&self) -> &str {
        "KeyframeExtraction"
    }
    fn name(&self) -> &str {
        "TaskKeyframeExtractor"
    }
    fn description(&self) -> &str {
        "TaskKeyframeExtractorDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // `KeyframeExtractionScheduledTask.cs:55-65`: every library video,
        // a movie's alternate versions included (`IncludeOwnedItems`).
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
            media_types: vec![MediaType::Video],
            is_virtual_item: Some(false),
            source_types: vec![SourceType::Library],
            recursive: true,
            include_owned_items: true,
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        while let Some(items) = pages.next().await? {
            for item in &items {
                if progress.stop_requested() {
                    return Ok(());
                }
                progress.report(100.0 * pages.complete_one());
                let Ok(item_id) = Uuid::parse_str(&item.id) else {
                    continue;
                };
                // Only local files supported: `File.Exists`, false for a disc
                // rip's folder. `tokio::fs`, as the media-segment task stats.
                let Some(path) = item.path.as_deref() else {
                    continue;
                };
                if !tokio::fs::metadata(path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
                {
                    continue;
                }
                for extractor in &self.extractors {
                    // The cache stores what an extractor extracts.
                    if extractor
                        .try_extract_keyframes(item_id, path)
                        .await
                        .is_some()
                    {
                        break;
                    }
                }
            }
        }
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Audio Normalization
// ---------------------------------------------------------------------------

/// Runs an ffmpeg process and returns its stderr text.
///
/// The seam that keeps the real process spawn out of unit tests (the pattern
/// `ferrofin-mediaencoding` uses for its `Transcoder`); [`TokioFfmpegRunner`] is
/// the real impl.
#[async_trait]
pub trait FfmpegRunner: Send + Sync {
    /// Runs `program` with `args`, returning captured stderr on exit.
    async fn run_stderr(&self, program: &str, args: &[String]) -> Result<String, ServiceError>;
}

/// The real [`FfmpegRunner`] over `tokio::process`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioFfmpegRunner;

#[async_trait]
impl FfmpegRunner for TokioFfmpegRunner {
    async fn run_stderr(&self, program: &str, args: &[String]) -> Result<String, ServiceError> {
        let child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            // Task cancel = future drop; the child must not outlive it.
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ServiceError::backend(format!("failed to start {program}: {e}")))?;
        lower_normalization_priority(&child, program);
        let output = child
            .wait_with_output()
            .await
            .map_err(|e| ServiceError::backend(format!("failed to run {program}: {e}")))?;
        // ffmpeg's log is UTF-8 unless a tag in it is not, so normally this keeps
        // the buffer rather than copying it: a long file's `framelog` is megabytes.
        Ok(String::from_utf8(output.stderr)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
    }
}

/// `AudioNormalizationTask` runs its ffmpeg at `BelowNormal`. Upstream warns
/// on every failure; here the first failure warns and the rest go to debug,
/// so the log volume does not grow with the library (LOGGING.md).
fn lower_normalization_priority(child: &tokio::process::Child, program: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Err(error) = ferrofin_util::process_priority::set_process_priority(
        child,
        ferrofin_util::process_priority::ProcessPriority::BelowNormal,
    ) else {
        return;
    };
    if WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::debug!(path = program, %error, "error setting ffmpeg process priority");
    } else {
        tracing::warn!(path = program, %error, "error setting ffmpeg process priority");
    }
}

/// Parses the integrated-loudness value from ffmpeg `ebur128` stderr output.
///
/// Port of the C# `^\s+I:\s+(.*?)\s+LUFS` regex: the first summary line of the
/// form `I: -23.1 LUFS` wins. The value is a float, as upstream's `float.Parse`
/// and `float?` column make it, widened for the `REAL` column: `-23.1` is
/// stored as `-23.100000381469727`, as Jellyfin stores it.
#[must_use]
pub fn parse_lufs(stderr: &str) -> Option<f64> {
    for line in stderr.lines() {
        if !line.starts_with(char::is_whitespace) {
            continue;
        }
        let mut parts = line.split_whitespace();
        if parts.next() == Some("I:")
            && let Some(value) = parts.next()
            && parts.next() == Some("LUFS")
            && let Ok(lufs) = value.parse::<f32>()
        {
            return Some(f64::from(lufs));
        }
    }
    None
}

/// "Audio Normalization" — scans files for audio normalization data. Port of
/// `AudioNormalizationTask`: for every library with `EnableLUFSScan`, measures
/// integrated loudness (ffmpeg `ebur128`) for multi-track albums (via a concat
/// list) and tracks that don't have one yet, storing it on the item's `LUFS`
/// column.
pub struct AudioNormalizationTask {
    db: Database,
    library: Arc<dyn LibraryManager>,
    folders: Arc<dyn VirtualFolderManager>,
    encoder: Arc<dyn MediaEncoder>,
    runner: Arc<dyn FfmpegRunner>,
    paths: Arc<dyn ServerApplicationPaths>,
}

impl AudioNormalizationTask {
    /// Builds the task over the database, library, encoder-path,
    /// process-runner and paths seams.
    #[must_use]
    pub fn new(
        db: Database,
        library: Arc<dyn LibraryManager>,
        folders: Arc<dyn VirtualFolderManager>,
        encoder: Arc<dyn MediaEncoder>,
        runner: Arc<dyn FfmpegRunner>,
        paths: Arc<dyn ServerApplicationPaths>,
    ) -> Self {
        Self {
            db,
            library,
            folders,
            encoder,
            runner,
            paths,
        }
    }

    /// Measures integrated LUFS for the given ffmpeg input arguments; `None`
    /// also when the run is asked to stop, which ends ffmpeg.
    async fn measure(
        &self,
        input_args: Vec<String>,
        progress: &TaskProgress,
    ) -> Result<Option<f64>, ServiceError> {
        let mut args = vec!["-hide_banner".to_owned()];
        args.extend(input_args);
        args.extend(
            ["-af", "ebur128=framelog=verbose", "-f", "null", "-"]
                .iter()
                .map(|s| (*s).to_owned()),
        );
        let program = self.encoder.encoder_path();
        let Some(run) = progress
            .cancel_token()
            .unless_cancelled(self.runner.run_stderr(&program, &args))
            .await
        else {
            // Upstream's `CalculateLUFSAsync` throws here: the run is cancelled.
            progress.stopped();
            return Ok(None);
        };
        let stderr = match run {
            Ok(stderr) => stderr,
            Err(error) => {
                tracing::warn!(%error, "failed to start audio normalization analysis");
                return Ok(None);
            }
        };
        let lufs = parse_lufs(&stderr);
        if lufs.is_none() {
            tracing::warn!("failed to find LUFS value in ffmpeg output");
        }
        // The reading is assigned to `BaseItem.LUFS`, whose setter runs
        // `FiniteOrNull`: a `nan` or infinite one is no measurement.
        Ok(ferrofin_util::finite::finite_or_none(lufs))
    }

    /// Stores a measured LUFS value on an item.
    async fn save_lufs(&self, item_id: &str, lufs: f64) -> Result<(), ServiceError> {
        sql::query(r#"UPDATE "BaseItems" SET "LUFS" = ?1 WHERE "Id" = ?2"#)
            .bind(lufs)
            .bind(item_id)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Album pass: concat every track of a multi-track album and measure once.
    /// Returns how many albums it measured.
    async fn scan_albums(
        &self,
        folder_ids: &[Uuid],
        progress: &TaskProgress,
        base: f64,
        span: f64,
    ) -> Result<usize, ServiceError> {
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::MusicAlbum],
            recursive: true,
            ancestor_ids: folder_ids.to_vec(),
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        let mut measured = 0;
        while let Some(albums) = pages.next().await? {
            for album in &albums {
                if progress.stop_requested() {
                    return Ok(measured);
                }
                let fraction = pages.complete_one();
                measured += usize::from(self.normalize_album(album, progress).await?);
                progress.report(base + span * fraction);
            }
        }
        Ok(measured)
    }

    /// Measures one album's LUFS over its tracks, unless it already has one;
    /// whether it saved a reading.
    async fn normalize_album(
        &self,
        album: &BaseItemEntity,
        progress: &TaskProgress,
    ) -> Result<bool, ServiceError> {
        if album.lufs.is_none()
            && album.normalization_gain.is_none()
            && let Ok(album_id) = Uuid::parse_str(&album.id)
        {
            let tracks = self
                .library
                .get_item_list(&InternalItemsQuery {
                    include_item_types: vec![BaseItemKind::Audio],
                    recursive: true,
                    ancestor_ids: vec![album_id],
                    drive_from_parent_subtree: true,
                    ..InternalItemsQuery::default()
                })
                .await?;
            let track_paths: Vec<String> = tracks
                .iter()
                .filter_map(|track| track.path.as_deref())
                .filter(|path| crate::media_info_resolver::is_file_protocol(path))
                .map(str::to_owned)
                .collect();
            // Album gain is useless for single-track albums (upstream skip).
            if track_paths.len() > 1 {
                // Information upstream; debug here, one per album: the run's
                // summary is the info line (LOGGING.md rule 1).
                tracing::debug!(
                    album = album.name.as_deref().unwrap_or_default(),
                    item_id = %album_id,
                    "calculating album LUFS"
                );
                if let Some(lufs) = self
                    .measure_album(&album.id, &track_paths, progress)
                    .await?
                {
                    self.save_lufs(&album.id, lufs).await?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Measures an album's LUFS over an ffmpeg concat list of its tracks.
    async fn measure_album(
        &self,
        album_id: &str,
        track_paths: &[String],
        progress: &TaskProgress,
    ) -> Result<Option<f64>, ServiceError> {
        // Same scratch directory the frame extractor uses, named once on the
        // paths trait so the two cannot drift apart.
        let temp_dir = std::path::PathBuf::from(self.paths.temp_path());
        ferrofin_util::file_helper::ensure_writable_dir(&temp_dir).map_err(|e| {
            ServiceError::backend(format!("temp directory `{}`: {e}", temp_dir.display()))
        })?;
        let concat = temp_dir.join(format!("{album_id}.concat"));
        // ffmpeg concat-list quoting: single quotes with '\'' escapes.
        let lines: Vec<String> = track_paths
            .iter()
            .map(|p| format!("file '{}'", p.replace('\'', "'\\''")))
            .collect();
        std::fs::write(&concat, lines.join("\n"))
            .map_err(|e| ServiceError::backend(e.to_string()))?;
        let measured = self
            .measure(
                vec![
                    "-f".to_owned(),
                    "concat".to_owned(),
                    "-safe".to_owned(),
                    "0".to_owned(),
                    "-i".to_owned(),
                    concat.to_string_lossy().into_owned(),
                ],
                progress,
            )
            .await;
        if let Err(e) = std::fs::remove_file(&concat) {
            tracing::warn!(path = %concat.display(), error = %e, "failed to delete concat file");
        }
        measured
    }

    /// Track pass: measure each track that has no LUFS yet. Returns how many
    /// tracks it measured.
    async fn scan_tracks(
        &self,
        folder_ids: &[Uuid],
        progress: &TaskProgress,
        base: f64,
        span: f64,
    ) -> Result<usize, ServiceError> {
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            recursive: true,
            ancestor_ids: folder_ids.to_vec(),
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        let mut measured = 0;
        while let Some(tracks) = pages.next().await? {
            for track in &tracks {
                if progress.stop_requested() {
                    return Ok(measured);
                }
                let fraction = pages.complete_one();
                if track.lufs.is_none()
                    && track.normalization_gain.is_none()
                    && let Some(path) = track.path.clone()
                    && crate::media_info_resolver::is_file_protocol(&path)
                    && let Some(lufs) = self.measure(vec!["-i".to_owned(), path], progress).await?
                {
                    self.save_lufs(&track.id, lufs).await?;
                    measured += 1;
                }
                progress.report(base + span * fraction);
            }
        }
        Ok(measured)
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for AudioNormalizationTask {
    fn key(&self) -> &str {
        "AudioNormalization"
    }
    fn name(&self) -> &str {
        "TaskAudioNormalization"
    }
    fn description(&self) -> &str {
        "TaskAudioNormalizationDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // Libraries opted into the LUFS scan (per-library `EnableLUFSScan`).
        let folder_ids: Vec<Uuid> = self
            .folders
            .get_virtual_folders()
            .await?
            .into_iter()
            .filter(|f| {
                f.library_options
                    .as_ref()
                    .is_some_and(|o| o.enable_lufs_scan)
            })
            .filter_map(|f| f.item_id.as_deref().and_then(|id| Uuid::parse_str(id).ok()))
            .collect();
        if folder_ids.is_empty() {
            progress.report(100.0);
            return Ok(());
        }
        let albums = self.scan_albums(&folder_ids, progress, 0.0, 50.0).await?;
        let stopped = progress.stop_requested();
        let tracks = if stopped {
            0
        } else {
            self.scan_tracks(&folder_ids, progress, 50.0, 50.0).await?
        };
        tracing::info!(albums, tracks, "audio normalization: measured LUFS");
        if !stopped {
            progress.report(100.0);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Extract Chapter Images
// ---------------------------------------------------------------------------

/// "Extract Chapter Images" — reconciles every video's saved chapter images.
/// Missing images are extracted only for eligible videos in enabled libraries;
/// disabled and previously failed videos still reconcile paths and prune files.
pub struct ChapterImagesTask {
    library: Arc<dyn LibraryManager>,
    folders: Arc<dyn VirtualFolderManager>,
    chapters: Arc<dyn ChapterManager>,
    extractor: Arc<crate::chapter_image_extractor::ChapterImageExtractor>,
    paths: Arc<dyn ServerApplicationPaths>,
}

impl ChapterImagesTask {
    /// Builds the task over the shared chapter-image extractor and row manager.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        folders: Arc<dyn VirtualFolderManager>,
        chapters: Arc<dyn ChapterManager>,
        extractor: Arc<crate::chapter_image_extractor::ChapterImageExtractor>,
        paths: Arc<dyn ServerApplicationPaths>,
    ) -> Self {
        Self {
            library,
            folders,
            chapters,
            extractor,
            paths,
        }
    }

    /// Reconciles one video's chapters and images, with its stored `streams`
    /// as read for its page.
    async fn refresh_video(
        &self,
        video: &BaseItemEntity,
        item_id: Uuid,
        streams: &[ferrofin_db::entities::base_items::MediaStreamInfoEntity],
        extract: bool,
        cancel: &crate::ScanCancel,
    ) -> Result<bool, ServiceError> {
        // Read just before the refresh, as upstream does: a scan may rewrite
        // a video's chapters while the run works through the page, and the
        // save and the prune below must not undo that. Watched from before
        // the read: a changed file's prune while this refreshes drops the
        // save, which would put the old file's chapters back over the new
        // file's, where upstream saves them (gl-1694).
        let watch = self.chapters.watch_chapter_data(item_id).await;
        let mut chapters = self.chapters.get_chapters(item_id).await?;
        let outcome = self
            .extractor
            .refresh(video, &mut chapters, Some(streams), extract, cancel)
            .await?;
        if outcome.cancelled {
            // Upstream's `ThrowIfCancellationRequested` before an extraction:
            // nothing saved. The run's loop stops without recording a failure.
            return Ok(false);
        }
        if outcome.changed {
            // ChapterManager.SaveChapters retains only markers inside runtime.
            let saved = chapters
                .iter()
                .filter(|chapter| chapter.start_position_ticks < video.run_time_ticks.unwrap_or(0))
                .cloned()
                .collect::<Vec<_>>();
            if !self.chapters.save_refreshed_chapters(watch, &saved).await? {
                // The prune took the images this refresh would prune.
                tracing::debug!(%item_id, "the file changed while its chapter images were refreshed; nothing saved");
                return Ok(outcome.success);
            }
        }
        outcome.prune_unused_images(&chapters);
        Ok(outcome.success)
    }
}

impl ChapterImagesTask {
    /// Proves the run can write everywhere it needs to before touching a single
    /// video.
    ///
    /// An unwritable directory fails EVERY extraction, and without this the run
    /// records the whole library as permanently failed — which is exactly what
    /// happened: a server whose cache volume had a root-owned `temp/`
    /// blocklisted ~3000 videos, then could not even rewrite the blocklist. A
    /// misconfigured server must fail the task, loudly and once, and leave the
    /// history untouched.
    fn preflight_writable_dirs(&self, fail_history_path: &Path) -> Result<(), ServiceError> {
        for dir in [
            // ffmpeg writes the frame here ...
            std::path::PathBuf::from(self.paths.temp_path()),
            // ... and it is then moved under the internal metadata tree. Both
            // live on the cache/metadata volume, and the outage this guards
            // against - root-owned directories left by a container that once
            // ran as root - hits whichever of them it happens to have created.
            // Probing only the first leaves the same failure one directory
            // over: extraction succeeds, every move fails, the library is
            // blocklisted again.
            std::path::PathBuf::from(self.paths.internal_metadata_path()),
            fail_history_path
                .parent()
                .map_or_else(|| std::path::PathBuf::from("."), Path::to_path_buf),
        ] {
            // Returned, not logged: the task runner logs a failed task once, at
            // the outermost layer, and the message names the directory.
            ferrofin_util::file_helper::ensure_writable_dir(&dir).map_err(|e| {
                ServiceError::backend(format!(
                    "chapter image extraction needs a writable `{}`, so no images can be \
                     produced until this is fixed: {e}",
                    dir.display()
                ))
            })?;
        }
        Ok(())
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for ChapterImagesTask {
    fn key(&self) -> &str {
        "RefreshChapterImages"
    }
    fn name(&self) -> &str {
        "TaskRefreshChapterImages"
    }
    fn description(&self) -> &str {
        "TaskRefreshChapterImagesDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::DailyTrigger,
            time_of_day_ticks: Some(2 * 3600 * TICKS_PER_SECOND),
            max_runtime_ticks: Some(4 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        }]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let folders = self.folders.get_virtual_folders().await?;

        // Failure history: videos whose extraction failed before are skipped
        // until their file changes (the key embeds the mtime).
        let fail_history_path = Path::new(&self.paths.cache_path()).join("chapter-failures.txt");

        if folders.iter().any(|folder| {
            folder
                .library_options
                .as_ref()
                .is_some_and(|options| options.enable_chapter_image_extraction)
        }) {
            self.preflight_writable_dirs(&fail_history_path)?;
        }

        // A set, and lowercased once: the lookup is per video, and a history
        // that has grown to thousands of entries turns a linear scan per video
        // into O(videos × history).
        // Lossy: the file is only ever appended to, so a key torn mid-write by
        // a crash must cost that one key, not the whole history.
        let mut failed: std::collections::BTreeSet<String> = std::fs::read(&fail_history_path)
            .map_or_default(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .split('|')
                    .filter(|s| !s.is_empty())
                    .map(str::to_lowercase)
                    .collect()
            });

        // A blocklist this large is almost always the fingerprint of a past
        // systemic failure (an unwritable temp directory failing every
        // extraction), not that many unreadable files. Nothing here can tell
        // the two apart — the history records only path+mtime — so say how many
        // videos are being skipped and let the operator judge. Silence is what
        // let ~2950 wrongly-blocklisted videos look like a working task.
        if !failed.is_empty() {
            tracing::info!(
                skipped = failed.len(),
                path = %fail_history_path.display(),
                "skipping videos recorded as previously failed; delete this file to retry them"
            );
        }

        // Every video, enabled library or not: a disabled one still has its
        // image paths reconciled and its unused images pruned.
        let query = InternalItemsQuery {
            media_types: vec![MediaType::Video],
            is_folder: Some(false),
            is_virtual_item: Some(false),
            include_owned_items: true,
            recursive: true,
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        while let Some(videos) = pages.next().await? {
            // The page's streams in one read rather than one per video
            // (gl-1279); like the page's rows, they are not written back.
            // The filter is the loop's skips below.
            let ids: Vec<Uuid> = videos
                .iter()
                .filter(|video| video.path.as_deref().is_some_and(|path| !path.is_empty()))
                .filter_map(|video| Uuid::parse_str(&video.id).ok())
                .collect();
            let streams = self.extractor.streams_batch(&ids).await?;
            // One video at a time, and one chapter at a time within it, as
            // upstream's `foreach` loops: the task is background work, and
            // keeps its load low rather than finish sooner.
            // `FERROFIN_FFMPEG_IMG_EXTRACT_PERF_TRADEOFF` speeds it up by
            // extracting from keyframes only, so an image may be less typical
            // of its scene. Chapter extraction has no hardware decoding, and
            // `FERROFIN_TRICKPLAY_CONCURRENCY` does not bound it: a library
            // scan extracts in each video's own refresh, in turn.
            for video in &videos {
                if progress.stop_requested() {
                    return Ok(());
                }
                progress.report(100.0 * pages.complete_one());
                let Some(path) = video.path.as_deref().filter(|path| !path.is_empty()) else {
                    continue;
                };
                // Neither Jellyfin nor Ferrofin writes a non-GUID id, so only a
                // damaged row reaches this: skip it, or it fails every run.
                let Ok(item_id) = Uuid::parse_str(&video.id) else {
                    tracing::warn!(item_id = %video.id, path, "skipping a video whose id is not a GUID");
                    continue;
                };
                let modified =
                    crate::chapter_image_extractor::date_modified_ticks(video.date_modified);
                let history_key = format!("{path}{modified}").to_lowercase();
                // Source records extraction failures, not repository/service
                // errors: those fail the run and blocklist nothing. Only an
                // attempted extraction can fail, so a key is never appended twice.
                let success = self
                    .refresh_video(
                        video,
                        item_id,
                        streams.get(&item_id).map_or(&[], Vec::as_slice),
                        !failed.contains(&history_key),
                        progress.cancel_token(),
                    )
                    .await?;
                if !success {
                    // Stopped before or during an extraction: no failure. Upstream's
                    // history write takes the cancelled token and throws first.
                    if progress.stop_requested() {
                        return Ok(());
                    }
                    append_failure_history(&fail_history_path, &history_key)?;
                    failed.insert(history_key);
                }
            }
        }
        progress.report(100.0);
        Ok(())
    }
}

/// Records one extraction failure in the chapter-image failure history as soon
/// as it happens, as upstream does, so a run whose future the scheduler drops
/// (shutdown, or a stop it did not answer in time) keeps every failure it
/// found. An append (`|key`, the `|`-separated format upstream reads) instead
/// of upstream's whole-file rewrite: rewriting per failure made a systemic
/// failure quadratic in the history's own size.
fn append_failure_history(path: &Path, key: &str) -> Result<(), ServiceError> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ServiceError::backend(format!(
                "cannot create chapter failure history directory `{}`: {error}",
                parent.display()
            ))
        })?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| write!(file, "|{key}"))
        .map_err(|error| {
            ServiceError::backend(format!(
                "cannot write chapter failure history `{}`: {error}",
                path.display()
            ))
        })
}

// ---------------------------------------------------------------------------
// Refresh People
// ---------------------------------------------------------------------------

/// How long since the last refresh before a person is re-examined (upstream's
/// 30-day window in `RefreshPeopleImagesAsync`).
const PEOPLE_REFRESH_DAYS: i64 = 30;

/// The stored `Type` name of a `Person` item row.
const PERSON_TYPE: &str = "MediaBrowser.Controller.Entities.Person";

/// "Refresh People" — updates metadata for actors and directors in the media
/// library. Port of `PeopleValidationTask`:
///
/// 1. deduplicates `Peoples` rows sharing (name, type), re-pointing their item
///    links to one survivor, and removes people with no item links;
/// 2. `PeopleValidator`: removes the unlocked `Person` items no credit calls
///    for, creates one for each credit with none
///    (`partition_credits_by_person_id` has the liveness rule), and refreshes
///    the new and never-refreshed ones (`isNew || neverRefreshed`) with the
///    default options. Upstream deletes last; here the deletion follows its
///    read directly, so a scan starting during the refreshes cannot have
///    credited a person the deletion still takes for dead, and the refresh
///    walks every never-refreshed row, which would include the dead ones;
/// 3. `RefreshPeopleImagesAsync`: refreshes the `Person` items missing a
///    primary image or overview that were not refreshed in the last 30 days,
///    fetching only what each lacks (a `FullRefresh` of the missing half,
///    `ValidationOnly` of the other).
pub struct PeopleValidationTask {
    db: Database,
    providers: Arc<dyn ProviderManager>,
    library: Arc<dyn LibraryManager>,
    people: crate::people_repository::FerrofinPeopleRepository,
}

impl PeopleValidationTask {
    /// Builds the task over the database and provider-manager seams, the
    /// library manager (the run is skipped, as upstream, while a library scan
    /// runs) and the people repository, whose identity seam says which item
    /// each credit calls for.
    #[must_use]
    pub fn new(
        db: Database,
        providers: Arc<dyn ProviderManager>,
        library: Arc<dyn LibraryManager>,
        people: crate::people_repository::FerrofinPeopleRepository,
    ) -> Self {
        Self {
            db,
            providers,
            library,
            people,
        }
    }

    /// Phase 1: merge duplicate people and drop orphans.
    async fn dedupe_and_orphans(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let dup_groups: Vec<String> = sql::query_scalar(
            r#"SELECT GROUP_CONCAT("Id")
               FROM "Peoples"
               GROUP BY "Name", "PersonType"
               HAVING COUNT(*) > 1"#,
        )
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        for group in dup_groups {
            // Each of upstream's merge writes takes the run's token, so a stop
            // ends the run at the next group's (gl-1709).
            if progress.stop_requested() {
                return Ok(());
            }
            // The lowest id is kept: the group is in no fixed order.
            let mut ids: Vec<&str> = group.split(',').collect();
            ids.sort_unstable();
            let Some((keep, dups)) = ids.split_first() else {
                continue;
            };
            for dup in dups {
                // Re-point links to the survivor; a link that would collide
                // with an existing (item, person, role) row is dropped.
                sql::query(
                    r#"UPDATE OR IGNORE "PeopleBaseItemMap" SET "PeopleId" = ?1
                       WHERE "PeopleId" = ?2"#,
                )
                .bind(keep)
                .bind(dup)
                .execute(self.db.writer())
                .await
                .map_err(db_err)?;
                sql::query(r#"DELETE FROM "PeopleBaseItemMap" WHERE "PeopleId" = ?1"#)
                    .bind(dup)
                    .execute(self.db.writer())
                    .await
                    .map_err(db_err)?;
                sql::query(r#"DELETE FROM "Peoples" WHERE "Id" = ?1"#)
                    .bind(dup)
                    .execute(self.db.writer())
                    .await
                    .map_err(db_err)?;
            }
        }
        // The orphan delete takes the token upstream too.
        if progress.stop_requested() {
            return Ok(());
        }
        let orphans = sql::query(
            r#"DELETE FROM "Peoples"
               WHERE "Id" NOT IN (SELECT DISTINCT "PeopleId" FROM "PeopleBaseItemMap")"#,
        )
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        tracing::info!(removed = orphans.rows_affected(), "removed orphaned people");
        Ok(())
    }

    /// Phase 2: drop the unlocked `Person` items no credit calls for and
    /// create the ones credits lack, which the refresh below then picks up as
    /// never refreshed.
    async fn validate_person_items(&self) -> Result<(), ServiceError> {
        let partition = self.people.partition_person_items().await?;
        for person in &partition.dead {
            tracing::debug!(
                item_id = %person.id,
                name = person.name.as_deref().unwrap_or_default(),
                "deleting dead person"
            );
        }
        let dead: Vec<Uuid> = partition.dead.iter().map(|person| person.id).collect();
        let removed = crate::item_persistence_service::remove_person_items(&self.db, &dead).await?;
        let created = self
            .people
            .create_person_items(&partition.new_names)
            .await?;
        tracing::info!(
            removed,
            created,
            locked = partition.locked,
            "validated person items"
        );
        Ok(())
    }

    /// The rest of phase 2 (`PeopleValidator.Run`): every person item that is
    /// new or was never refreshed (`DateLastRefreshed` unset — a person item
    /// is created unrefreshed) refreshes with the default options, whose
    /// first refresh runs its providers. A person already refreshed is left
    /// alone here.
    async fn refresh_new_person_items(
        &self,
        progress: &TaskProgress,
        base: f64,
        span: f64,
    ) -> Result<(), ServiceError> {
        let ids =
            crate::item_persistence_service::never_refreshed_items(&self.db, PERSON_TYPE).await?;
        let refreshed = self
            .refresh_people(&ids, progress, base, span, |_| {
                MetadataRefreshOptions::default()
            })
            .await;
        tracing::info!(refreshed, total = ids.len(), "refreshed new people");
        Ok(())
    }

    /// Refreshes the person items `ids` with the options `options_for`
    /// builds for each, reporting progress over `base..base + span`; returns
    /// how many were refreshed. A person whose refresh fails is logged and
    /// skipped, as upstream's per-person `catch` does. A refresh fails only
    /// on a store or file step (a provider or network failure just leaves
    /// the person unstamped), and such a failure can be one person's row;
    /// both lists are in `Id` order, so stopping there would block everyone
    /// after that person on every run. Upstream logs each failure as an
    /// error; here the first of a pass is one and the rest go to debug, so
    /// the log does not grow with the library (LOGGING.md).
    async fn refresh_people(
        &self,
        ids: &[String],
        progress: &TaskProgress,
        base: f64,
        span: f64,
        options_for: impl Fn(&str) -> MetadataRefreshOptions,
    ) -> usize {
        let total = ids.len().max(1);
        let mut refreshed = 0usize;
        let mut failed = false;
        for (index, id) in ids.iter().enumerate() {
            // `ThrowIfCancellationRequested()` before each person, in
            // `PeopleValidator.Run` and `RefreshPeopleImagesAsync` (gl-1709).
            if progress.stop_requested() {
                break;
            }
            if let Ok(item_id) = Uuid::parse_str(id) {
                match self
                    .providers
                    .refresh_single_item(item_id, &options_for(id))
                    .await
                {
                    Ok(_) => refreshed += 1,
                    Err(e) if failed => {
                        tracing::debug!(%item_id, error = %e, "error refreshing person");
                    }
                    Err(e) => {
                        failed = true;
                        tracing::error!(%item_id, error = %e, "error refreshing person");
                    }
                }
            }
            #[allow(clippy::cast_precision_loss)]
            progress.report(base + span * ((index + 1) as f64 / total as f64));
        }
        refreshed
    }

    /// Phase 3 (`RefreshPeopleImagesAsync`): refresh the person items missing
    /// a primary image or an overview that were not refreshed in the last 30
    /// days, each with `ImageRefreshMode`/`MetadataRefreshMode` a
    /// `FullRefresh` for the half it lacks and `ValidationOnly` for the half
    /// it has.
    async fn refresh_person_items(
        &self,
        progress: &TaskProgress,
        base: f64,
        span: f64,
    ) -> Result<(), ServiceError> {
        use ferrofin_traits::providers::MetadataRefreshMode;
        let cutoff = datetime_to_db(Utc::now() - chrono::Duration::days(PEOPLE_REFRESH_DAYS));
        let rows = crate::item_persistence_service::items_lacking_overview_or_primary(
            &self.db,
            PERSON_TYPE,
            &cutoff,
        )
        .await?;
        tracing::info!(count = rows.len(), "people needing image/overview refresh");
        let has: std::collections::HashMap<String, (bool, bool)> = rows
            .iter()
            .map(|(id, overview, image)| (id.clone(), (*overview, *image)))
            .collect();
        let ids: Vec<String> = rows.into_iter().map(|(id, _, _)| id).collect();
        let mode = |present: bool| {
            if present {
                MetadataRefreshMode::ValidationOnly
            } else {
                MetadataRefreshMode::FullRefresh
            }
        };
        let refreshed = self
            .refresh_people(&ids, progress, base, span, |id| {
                let (overview, image) = has.get(id).copied().unwrap_or_default();
                MetadataRefreshOptions {
                    metadata_refresh_mode: mode(overview),
                    image_refresh_mode: mode(image),
                    ..MetadataRefreshOptions::default()
                }
            })
            .await;
        tracing::info!(refreshed, "refreshed people missing images or overview");
        Ok(())
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for PeopleValidationTask {
    fn key(&self) -> &str {
        "RefreshPeople"
    }
    /// C# `PeopleValidationTask` implements `IConfigurableScheduledTask`, so the
    /// `GET /ScheduledTasks` `isHidden`/`isEnabled` filters apply to it.
    fn is_configurable(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "TaskRefreshPeople"
    }
    fn description(&self) -> &str {
        "TaskRefreshPeopleDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(7 * 24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // `PeopleValidationTask.ExecuteAsync`: its heavy writes contend with a
        // library scan's, so the run waits for the next trigger.
        if self.library.is_scan_running() {
            tracing::info!("skipping people validation: a library scan is running");
            return Ok(());
        }
        // A stop ends the run between the phases too: each one upstream
        // takes the run's token (gl-1709).
        self.dedupe_and_orphans(progress).await?;
        if progress.stop_requested() {
            return Ok(());
        }
        progress.report(33.0);
        self.validate_person_items().await?;
        self.refresh_new_person_items(progress, 50.0, 16.0).await?;
        if progress.stop_requested() {
            return Ok(());
        }
        progress.report(66.0);
        self.refresh_person_items(progress, 66.0, 34.0).await?;
        if progress.stop_requested() {
            return Ok(());
        }
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Download missing subtitles
// ---------------------------------------------------------------------------

/// "Download missing subtitles" — searches the internet for missing subtitles
/// based on metadata configuration. Port of `SubtitleScheduledTask` +
/// `SubtitleDownloader`: for every library with configured
/// `SubtitleDownloadLanguages`, finds movies/episodes lacking each language
/// (honoring the skip-if-embedded / skip-if-audio-matches options) and
/// downloads the best match through the subtitle-manager provider fan-out.
pub struct SubtitleDownloadTask {
    library: Arc<dyn LibraryManager>,
    folders: Arc<dyn VirtualFolderManager>,
    downloader: Arc<crate::subtitle_downloader::SubtitleDownloader>,
}

impl SubtitleDownloadTask {
    /// Builds the task with the same downloader used by library scans.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        folders: Arc<dyn VirtualFolderManager>,
        downloader: Arc<crate::subtitle_downloader::SubtitleDownloader>,
    ) -> Self {
        Self {
            library,
            folders,
            downloader,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for SubtitleDownloadTask {
    fn key(&self) -> &str {
        "DownloadSubtitles"
    }
    fn name(&self) -> &str {
        "TaskDownloadMissingSubtitles"
    }
    fn description(&self) -> &str {
        "TaskDownloadMissingSubtitlesDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let folders = self.folders.get_virtual_folders().await?;
        if !folders.iter().any(|folder| {
            folder
                .library_options
                .as_ref()
                .and_then(|options| options.subtitle_download_languages.as_ref())
                .is_some_and(|languages| !languages.is_empty())
        }) {
            progress.report(100.0);
            return Ok(());
        }
        // `SubtitleScheduledTask.cs:97-107`: a movie's alternate versions are
        // candidates too (`IncludeOwnedItems`).
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Episode, BaseItemKind::Movie],
            media_types: vec![MediaType::Video],
            is_virtual_item: Some(false),
            source_types: vec![SourceType::Library],
            recursive: true,
            include_owned_items: true,
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        while let Some(videos) = pages.next().await? {
            for video in &videos {
                if progress.stop_requested() {
                    return Ok(());
                }
                progress.report(100.0 * pages.complete_one());
                let Some(options) = ferrofin_model::entities_media::owning_library(
                    &folders,
                    video.top_parent_id.as_deref(),
                    video.path.as_deref(),
                )
                .and_then(|folder| folder.library_options.as_ref()) else {
                    continue;
                };
                if !self.downloader.is_task_candidate(video, options).await? {
                    continue;
                }
                // `SubtitleScheduledTask.DownloadSubtitles`' rescan: a saved
                // subtitle has no stream until the video's refresh probes it.
                if self
                    .downloader
                    .download_missing(video, options, progress.cancel_token())
                    .await
                    && let Err(error) = self
                        .library
                        .refresh_item_metadata(video, &MetadataRefreshOptions::default())
                        .await
                {
                    tracing::error!(item_id = %video.id, path = video.path.as_deref().unwrap_or_default(), %error, "error refreshing a video after its subtitle download");
                }
            }
        }
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Download missing lyrics
// ---------------------------------------------------------------------------

/// "Download missing lyrics" — downloads lyrics for songs. Port of
/// `LyricScheduledTask`: every audio item without a `Lyric` stream is searched
/// through the lyric-manager provider fan-out and the first result is
/// downloaded.
pub struct LyricDownloadTask {
    library: Arc<dyn LibraryManager>,
    lyrics: Arc<dyn LyricManager>,
    streams: Arc<dyn MediaStreamRepository>,
}

impl LyricDownloadTask {
    /// Builds the task over the library, lyric-manager and media-stream
    /// seams.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        lyrics: Arc<dyn LyricManager>,
        streams: Arc<dyn MediaStreamRepository>,
    ) -> Self {
        Self {
            library,
            lyrics,
            streams,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for LyricDownloadTask {
    fn key(&self) -> &str {
        "DownloadLyrics"
    }
    fn name(&self) -> &str {
        "TaskDownloadMissingLyrics"
    }
    fn description(&self) -> &str {
        "TaskDownloadMissingLyricsDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        use ferrofin_providers::rate_limit::for_item;
        let query = InternalItemsQuery {
            include_item_types: vec![BaseItemKind::Audio],
            is_virtual_item: Some(false),
            recursive: true,
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        while let Some(items) = pages.next().await? {
            let ids: Vec<Uuid> = items
                .iter()
                .filter_map(|item| Uuid::parse_str(&item.id).ok())
                .collect();
            // `GetMediaStreams().All(s => s.Type != MediaStreamType.Lyric)`.
            let with_lyrics: std::collections::HashSet<Uuid> = self
                .streams
                .get_item_ids_with_lyrics(&ids)
                .await?
                .into_iter()
                .collect();
            for item in &items {
                // `cancellationToken.ThrowIfCancellationRequested()` before each
                // item: a stop ends the run here, as stopped (gl-1709).
                if progress.stop_requested() {
                    return Ok(());
                }
                progress.report(100.0 * pages.complete_one());
                let Ok(item_id) = Uuid::parse_str(&item.id) else {
                    continue;
                };
                if with_lyrics.contains(&item_id) {
                    continue;
                }
                // The lyric providers' failures name the item.
                let search = self.lyrics.search_lyrics_automatically(item_id);
                match for_item(item_id, search).await {
                    Ok(results) => {
                        if let Some(first) = results.first()
                            && let Err(e) =
                                for_item(item_id, self.lyrics.download_lyrics(item_id, &first.id))
                                    .await
                        {
                            tracing::warn!(%item_id, error = %e, "lyric download failed");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(%item_id, error = %e, "lyric search failed");
                    }
                }
            }
        }
        progress.report(100.0);
        Ok(())
    }
}

/// `TmdbUpcomingEpisodesTask.DefaultIntervalDays`: the task's interval when
/// the TMDb settings page's `MissingEpisodeRefreshIntervalDays` is not a
/// positive number of days.
const TMDB_UPCOMING_DEFAULT_INTERVAL_DAYS: i32 = 7;

/// The "Refresh upcoming and missing episodes (TheMovieDb)" task — port of
/// `TmdbUpcomingEpisodesTask` (v12.2,
/// `MediaBrowser.Providers/Plugins/Tmdb/TV/TmdbUpcomingEpisodesTask.cs`).
///
/// Re-runs the TMDb missing/unaired episode provider on the interval the TMDb
/// settings page sets, so a series whose files never change still gains the
/// episodes TMDb announces: each series with a TMDb id that has not ended,
/// and each in a library not opted in (whatever its status, so the provider
/// prunes what it created there), gets the refresh `ValidateChildren` gives
/// it — a path-scoped refresh scan, whose closing pass runs the provider.
/// With both options off or no library opted in, it removes every virtual
/// episode the provider created, and every virtual season of its left empty.
pub struct TmdbUpcomingEpisodesTask {
    tmdb: Arc<ferrofin_providers::TmdbClient>,
    library: Arc<dyn LibraryManager>,
    interval_days: std::sync::atomic::AtomicI32,
}

impl TmdbUpcomingEpisodesTask {
    /// Builds the task over the TMDb client (its settings) and the library
    /// manager (the series, their refresh and the deletes).
    #[must_use]
    pub fn new(
        tmdb: Arc<ferrofin_providers::TmdbClient>,
        library: Arc<dyn LibraryManager>,
    ) -> Self {
        Self {
            tmdb,
            library,
            interval_days: std::sync::atomic::AtomicI32::new(TMDB_UPCOMING_DEFAULT_INTERVAL_DAYS),
        }
    }

    /// Takes the TMDb settings page's `MissingEpisodeRefreshIntervalDays`
    /// for the default trigger (`GetDefaultTriggers`): a value that is not a
    /// positive number of days keeps the default.
    pub fn set_interval_days(&self, days: i32) {
        let days = if days > 0 {
            days
        } else {
            TMDB_UPCOMING_DEFAULT_INTERVAL_DAYS
        };
        self.interval_days
            .store(days, std::sync::atomic::Ordering::Relaxed);
    }

    /// `RemoveAllVirtualItems`: every virtual episode with a TMDb id, then
    /// every virtual season with a TMDb id that is left with no episode.
    async fn remove_all_virtual_items(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let options = ferrofin_traits::options::DeleteOptions {
            delete_file_location: false,
            ..ferrofin_traits::options::DeleteOptions::default()
        };
        let virtual_of = |kind| InternalItemsQuery {
            include_item_types: vec![kind],
            is_virtual_item: Some(true),
            has_tmdb_id: Some(true),
            recursive: true,
            ..InternalItemsQuery::default()
        };
        let episodes = self
            .library
            .get_item_ids(&virtual_of(BaseItemKind::Episode))
            .await?;
        let mut removed = 0;
        // `ThrowIfCancellationRequested()` before each virtual episode and
        // each virtual season (gl-1709); the count is logged all the same.
        let mut stopped = false;
        for (i, id) in episodes.iter().enumerate() {
            if progress.stop_requested() {
                stopped = true;
                break;
            }
            // Information upstream; debug here, one per episode: the count
            // below is the info line (LOGGING.md rule 1), as the scan's own
            // removals are.
            tracing::debug!(
                item_id = %id,
                "removing a virtual episode: the TMDb missing episode provider is disabled"
            );
            match self.library.delete_item(*id, &options).await {
                Ok(()) => removed += 1,
                Err(err) => {
                    tracing::warn!(item_id = %id, %err, "could not remove the virtual episode");
                }
            }
            #[allow(clippy::cast_precision_loss)] // a progress ratio
            progress.report(95.0 * (i + 1) as f64 / episodes.len() as f64);
        }
        let seasons = if stopped {
            Vec::new()
        } else {
            self.library
                .get_item_ids(&virtual_of(BaseItemKind::Season))
                .await?
        };
        for season in seasons {
            if progress.stop_requested() {
                stopped = true;
                break;
            }
            let episodes = self
                .library
                .get_item_ids(&InternalItemsQuery {
                    include_item_types: vec![BaseItemKind::Episode],
                    ancestor_ids: vec![season],
                    recursive: true,
                    drive_from_parent_subtree: true,
                    limit: Some(1),
                    ..InternalItemsQuery::default()
                })
                .await?;
            if episodes.is_empty()
                && let Err(err) = self.library.delete_item(season, &options).await
            {
                tracing::warn!(item_id = %season, %err, "could not remove the virtual season");
            }
        }
        if removed > 0 {
            tracing::info!(
                removed,
                "removed the virtual episodes: the TMDb missing episode provider is disabled"
            );
        }
        if !stopped {
            progress.report(100.0);
        }
        Ok(())
    }

    /// `IsEnabledForLibrary`: one of `series`' collection folders is opted in.
    async fn library_enabled(
        &self,
        series: Uuid,
        settings: &ferrofin_providers::tmdb::MissingEpisodeSettings,
    ) -> Result<bool, ServiceError> {
        Ok(self
            .library
            .get_ancestors(series)
            .await?
            .unwrap_or_default()
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .any(|id| settings.library_enabled(id)))
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for TmdbUpcomingEpisodesTask {
    fn key(&self) -> &str {
        "TmdbRefreshUpcomingEpisodes"
    }
    fn name(&self) -> &str {
        "Refresh upcoming and missing episodes (TheMovieDb)"
    }
    fn description(&self) -> &str {
        "Checks TheMovieDb for newly announced episodes and creates virtual entries for unaired and missing episodes, according to the TMDb plugin settings. When both options are disabled, removes any virtual entries previously created."
    }
    // Upstream's literal, not `TasksLibraryCategory`: this task is not localized.
    fn category(&self) -> &str {
        "Library"
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        let days = self
            .interval_days
            .load(std::sync::atomic::Ordering::Relaxed);
        vec![interval_hours(i64::from(days) * 24)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let settings = self.tmdb.missing_episode_settings().await;
        self.set_interval_days(settings.refresh_interval_days);
        if !settings.imports() || settings.enabled_libraries.is_empty() {
            return self.remove_all_virtual_items(progress).await;
        }
        let candidates = self
            .library
            .get_item_list(&InternalItemsQuery {
                include_item_types: vec![BaseItemKind::Series],
                has_tmdb_id: Some(true),
                recursive: true,
                ..InternalItemsQuery::default()
            })
            .await?;
        // Only the id (for the log) and the path (the refresh's target) are
        // kept, not the rows: the refresh loop below runs for hours. The list
        // itself stays one query, as upstream's: its `SortName` order is not
        // total, so `OFFSET` pages could skip or repeat a tied series.
        let mut series = Vec::new();
        for row in candidates {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            // An ended series in an opted-in library cannot change.
            let ended = crate::item_data::read_series_status(row.data.as_deref())
                .is_some_and(|status| status.eq_ignore_ascii_case("Ended"));
            if !ended || !self.library_enabled(id, &settings).await? {
                series.push((row.id, row.path));
            }
        }
        if series.is_empty() {
            progress.report(100.0);
            return Ok(());
        }
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: ferrofin_traits::providers::MetadataRefreshMode::Default,
            image_refresh_mode: ferrofin_traits::providers::MetadataRefreshMode::ValidationOnly,
            ..MetadataRefreshOptions::default()
        };
        for (i, (id, path)) in series.iter().enumerate() {
            // `ThrowIfCancellationRequested()` before each series (gl-1709).
            if progress.stop_requested() {
                return Ok(());
            }
            if let Some(path) = path.clone().filter(|p| !p.is_empty()) {
                match self
                    .library
                    .run_refresh_scan(
                        ferrofin_traits::library::ScanTarget::Paths(vec![path]),
                        &options,
                    )
                    .await
                {
                    Ok(true) => {}
                    // Stopped (the host shutting down): cancelled, not completed.
                    Ok(false) => {
                        progress.stopped();
                        return Ok(());
                    }
                    Err(err) => tracing::warn!(
                        item_id = %id,
                        %err,
                        "could not refresh the series' upcoming episodes"
                    ),
                }
            }
            #[allow(clippy::cast_precision_loss)] // a progress ratio
            progress.report(100.0 * (i + 1) as f64 / series.len() as f64);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Generate Trickplay Images
// ---------------------------------------------------------------------------

/// "Generate Trickplay Images" — creates trickplay previews for videos in
/// enabled libraries. Port of `TrickplayImagesTask`: every non-virtual library
/// video is refreshed through the trickplay manager (which owns the per-width
/// generation and the already-generated skip).
pub struct TrickplayImagesTask {
    library: Arc<dyn LibraryManager>,
    folders: Arc<dyn VirtualFolderManager>,
    trickplay: Arc<dyn TrickplayManager>,
    streams: Arc<dyn MediaStreamRepository>,
}

impl TrickplayImagesTask {
    /// Builds the task over the library, virtual-folder (per-library options),
    /// trickplay-manager and stored-stream seams.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        folders: Arc<dyn VirtualFolderManager>,
        trickplay: Arc<dyn TrickplayManager>,
        streams: Arc<dyn MediaStreamRepository>,
    ) -> Self {
        Self {
            library,
            folders,
            trickplay,
            streams,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for TrickplayImagesTask {
    fn key(&self) -> &str {
        "RefreshTrickplayImages"
    }
    fn name(&self) -> &str {
        "TaskRefreshTrickplayImages"
    }
    fn description(&self) -> &str {
        "TaskRefreshTrickplayImagesDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![TaskTriggerInfo {
            type_: TaskTriggerInfoType::DailyTrigger,
            time_of_day_ticks: Some(3 * 3600 * TICKS_PER_SECOND),
            ..TaskTriggerInfo::default()
        }]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        let query = InternalItemsQuery {
            media_types: vec![MediaType::Video],
            source_types: vec![SourceType::Library],
            include_owned_items: true,
            is_virtual_item: Some(false),
            is_folder: Some(false),
            recursive: true,
            ..InternalItemsQuery::default()
        };
        // After a settings change this run checks every video's images (a
        // Ferrofin addition); it is recorded as done only when every item
        // came through, so an interrupted or failing pass checks again.
        let check = self
            .trickplay
            .begin_trickplay_pass()
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "cannot read the trickplay settings of the last pass; generating without checking");
                None
            });
        if check.is_some() {
            tracing::info!(
                "trickplay settings changed: replacing every video's images that no longer match"
            );
        }
        let mut complete = true;
        let mut pages = Pages::new(&self.library, &query).await?;
        while let Some(items) = pages.next().await? {
            // Each video gets its page row, as upstream hands over the page's
            // `Video`, and the page's streams, read once (gl-1375). The filter
            // is the loop's skips below.
            let ids: Vec<Uuid> = items
                .iter()
                .filter(|item| crate::trickplay_manager::is_library_video(item))
                .filter_map(|item| Uuid::parse_str(&item.id).ok())
                .collect();
            let page_streams = self.streams.get_media_streams_batch(&ids).await?;
            // One video at a time, as upstream's `foreach`: the task is
            // background work, and keeps its load low rather than finish
            // sooner. The settings that trade its load for speed are the
            // Trickplay page's FFmpeg Threads (`ProcessThreads`) and Enable
            // hardware decoding (`EnableHwAcceleration`); extraction during
            // the library scan, at the default Non Blocking Scan Behavior,
            // runs up to `FERROFIN_TRICKPLAY_CONCURRENCY` videos at once.
            for item in &items {
                // `cancellationToken.ThrowIfCancellationRequested()` before each
                // item: a stop ends the run here, as stopped (gl-1709).
                if progress.stop_requested() {
                    return Ok(());
                }
                let fraction = pages.complete_one();
                // The pin declares SourceTypes but never consumes it in query
                // translation. Retain physical Video kinds, including channel
                // VOD rows; the manager checks live-stream completion.
                if !crate::trickplay_manager::is_library_video(item) {
                    continue;
                }
                let folders = self.folders.library_folders().await?;
                let options = ferrofin_model::entities_media::owning_library(
                    &folders,
                    item.top_parent_id.as_deref(),
                    item.path.as_deref(),
                )
                .and_then(|folder| folder.library_options.clone())
                .unwrap_or_default();
                if let Ok(item_id) = Uuid::parse_str(&item.id) {
                    let streams = page_streams.get(&item_id).map_or(&[][..], Vec::as_slice);
                    let refreshed = match &check {
                        Some(check) => self
                            .trickplay
                            .check_trickplay_for_media(item_id, item, streams, check, &options)
                            .await
                            .map(|matched| complete &= matched),
                        None => {
                            self.trickplay
                                .refresh_trickplay_for_media(
                                    item_id,
                                    item,
                                    Some(streams),
                                    false,
                                    &options,
                                )
                                .await
                        }
                    };
                    if let Err(e) = refreshed {
                        complete = false;
                        tracing::warn!(item_id = %item.id, error = %e, "trickplay generation failed");
                    }
                }
                progress.report(100.0 * fraction);
            }
        }
        if let Some(check) = check {
            if complete {
                self.trickplay.finish_trickplay_pass(&check).await?;
            } else {
                tracing::info!(
                    "some trickplay images could not be replaced; the next run checks again"
                );
            }
        }
        progress.report(100.0);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Media Segment Scan
// ---------------------------------------------------------------------------

/// "Media Segment Scan" — runs the media-segment providers over every eligible
/// library item. Port of `MediaSegmentExtractionTask`.
///
/// The item gating is upstream's, verbatim: video/audio media types, the
/// `Episode`/`Movie`/`Audio`/`AudioBook` kinds, non-virtual, library-sourced,
/// recursive, walked a page at a time, and only items whose file actually
/// exists on disk ("only local files supported"). Each such item is handed to
/// [`MediaSegmentManager::run_segment_providers`] — the port of upstream's
/// `RunSegmentPluginProviders`. (`source_types` is set for parity and is inert
/// on both sides: upstream's repository never filters on it either.)
///
/// Provider extraction failures are contained by the manager. A backend failure
/// for one item is logged by this task so the remaining library can be processed.
pub struct MediaSegmentExtractionTask {
    library: Arc<dyn LibraryManager>,
    media_segments: Arc<dyn MediaSegmentManager>,
}

impl MediaSegmentExtractionTask {
    /// Builds the task over the library and media-segment seams.
    #[must_use]
    pub fn new(
        library: Arc<dyn LibraryManager>,
        media_segments: Arc<dyn MediaSegmentManager>,
    ) -> Self {
        Self {
            library,
            media_segments,
        }
    }
}

#[allow(clippy::unnecessary_literal_bound)]
#[async_trait]
impl ScheduledTask for MediaSegmentExtractionTask {
    fn key(&self) -> &str {
        "TaskExtractMediaSegments"
    }
    fn name(&self) -> &str {
        "TaskExtractMediaSegments"
    }
    fn description(&self) -> &str {
        "TaskExtractMediaSegmentsDescription"
    }
    fn category(&self) -> &str {
        LIBRARY
    }
    fn is_localized(&self) -> bool {
        true
    }
    fn default_triggers(&self) -> Vec<TaskTriggerInfo> {
        vec![interval_hours(12)]
    }
    async fn execute(&self, progress: &TaskProgress) -> Result<(), ServiceError> {
        // `ExecuteAsync` opens with `ThrowIfCancellationRequested()`.
        if progress.stop_requested() {
            return Ok(());
        }
        progress.report(0.0);
        let query = InternalItemsQuery {
            media_types: vec![MediaType::Video, MediaType::Audio],
            include_item_types: vec![
                BaseItemKind::Episode,
                BaseItemKind::Movie,
                BaseItemKind::Audio,
                BaseItemKind::AudioBook,
            ],
            is_virtual_item: Some(false),
            source_types: vec![SourceType::Library],
            recursive: true,
            // `IncludeOwnedItems = true`: an alternate version too.
            include_owned_items: true,
            ..InternalItemsQuery::default()
        };
        let mut pages = Pages::new(&self.library, &query).await?;
        let mut providers_run = 0usize;
        while let Some(items) = pages.next().await? {
            for item in &items {
                // `cancellationToken.ThrowIfCancellationRequested()` before each
                // item: a stop ends the run here, as stopped (gl-1709).
                if progress.stop_requested() {
                    return Ok(());
                }
                let fraction = pages.complete_one();
                // Only local files are supported (upstream's `IsFileProtocol
                // && File.Exists`); a missing file — or a directory, a disc
                // rip's, which `File.Exists` is false for — is skipped, not an
                // error. `tokio::fs` because this stats every movie/episode/
                // track in the library — on a network mount a blocking stat
                // per item would stall a runtime worker for the whole pass.
                if let Some(path) = item.path.as_deref()
                    && tokio::fs::metadata(path)
                        .await
                        .is_ok_and(|meta| meta.is_file())
                {
                    match Uuid::parse_str(&item.id) {
                        Ok(item_id) => match self
                            .media_segments
                            .run_segment_providers(item_id, false)
                            .await
                        {
                            Ok(ran) => providers_run += ran,
                            Err(e) => {
                                tracing::warn!(item_id = %item.id, path, error = %e, "media segment providers failed");
                            }
                        },
                        // A row whose id is not a GUID cannot be addressed by
                        // any provider; saying so keeps "4000 items, 0
                        // providers ran" answerable.
                        Err(e) => {
                            tracing::debug!(item_id = %item.id, error = %e, "skipping item with an unparseable id");
                        }
                    }
                }
                progress.report(100.0 * fraction);
            }
        }
        tracing::info!(
            items = pages.done,
            providers_run,
            "media segment scan finished"
        );
        progress.report(100.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use ferrofin_db::entities::base_items::{KeyframeDataEntity, MediaStreamInfoEntity};
    use ferrofin_db::store::guid_to_db;
    use ferrofin_db::test_support::rows::sorted_rows;
    use ferrofin_model::configuration::MediaPathInfo;
    use ferrofin_model::entities::CollectionTypeOptions;
    use ferrofin_model::entities::MediaStreamType as StreamTypeEnum;
    use ferrofin_model::entities_media::ChapterInfo;
    use ferrofin_model::lyrics::{LyricDto, RemoteLyricInfoDto};
    use ferrofin_model::providers::LyricProviderInfo;
    use ferrofin_model::providers::RemoteSubtitleInfo;
    use ferrofin_model::providers::SubtitleProviderInfo;
    use ferrofin_traits::subtitles::SubtitleResponse;

    use super::*;
    use crate::db_error::media_stream_type_disc;
    use crate::test_support::{library_manager_over, seed_item, seed_named_item, test_db};

    /// Audio normalization's ffmpeg runs below normal priority, as upstream's
    /// `AudioNormalizationTask` sets it — unless this host refuses it (raising
    /// a priority past `RLIMIT_NICE`), when it keeps the one it started with.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_normalization_ffmpeg_runs_below_normal_priority() {
        use super::FfmpegRunner as _;
        let own: i32 = String::from_utf8_lossy(
            &std::process::Command::new("nice")
                .output()
                .expect("run nice")
                .stdout,
        )
        .trim()
        .parse()
        .expect("a number");
        let probe = tokio::process::Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");
        let below_normal = ferrofin_util::process_priority::ProcessPriority::BelowNormal;
        let expected =
            match ferrofin_util::process_priority::set_process_priority(&probe, below_normal) {
                Ok(()) => below_normal.nice(),
                Err(_) => own,
            };
        let stderr = super::TokioFfmpegRunner
            .run_stderr("sh", &["-c".to_owned(), "sleep 0.3; nice >&2".to_owned()])
            .await
            .expect("sh runs");
        assert_eq!(stderr.trim().parse::<i32>().expect("a number"), expected);
    }

    /// ffmpeg's log is text, and a stray byte in it (a tag in a legacy encoding)
    /// must not cost the summary after it.
    #[tokio::test]
    async fn stderr_with_a_stray_byte_is_still_read() {
        let script = r"printf 'title: caf\351\n    I: -23.1 LUFS\n' >&2";
        let stderr = super::TokioFfmpegRunner
            .run_stderr("sh", &["-c".to_owned(), script.to_owned()])
            .await
            .expect("sh runs");
        assert_eq!(stderr, "title: caf\u{fffd}\n    I: -23.1 LUFS\n");
        assert_eq!(parse_lufs(&stderr), Some(f64::from(-23.1_f32)));

        let clean = super::TokioFfmpegRunner
            .run_stderr("sh", &["-c".to_owned(), "printf 'ok' >&2".to_owned()])
            .await
            .expect("sh runs");
        assert_eq!(clean, "ok");
    }

    // -- pure helpers -------------------------------------------------------

    #[test]
    fn parse_lufs_finds_the_integrated_summary_line() {
        let stderr = concat!(
            "[Parsed_ebur128_0 @ 0x1] Summary:\n",
            "\n",
            "  Integrated loudness:\n",
            "    I:         -23.1 LUFS\n",
            "    Threshold: -33.6 LUFS\n",
        );
        // Parsed as a float, as upstream's `float.Parse`, and stored widened,
        // as its `float?` column is: not -23.1.
        assert_eq!(parse_lufs(stderr), Some(-23.100_000_381_469_727));
        assert_eq!(parse_lufs("no summary here"), None);
        assert_eq!(parse_lufs("    I: not-a-number LUFS"), None);
        assert_eq!(parse_lufs("I: -21.0 LUFS"), None);
    }

    // -- fakes --------------------------------------------------------------

    /// A [`VirtualFolderManager`] fake serving a canned folder list.
    struct FakeFolders(Vec<VirtualFolderInfo>);

    #[async_trait]
    impl VirtualFolderManager for FakeFolders {
        async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
            Ok(self.0.clone())
        }
        async fn add_virtual_folder(
            &self,
            _name: &str,
            _collection_type: Option<CollectionTypeOptions>,
            _options: &LibraryOptions,
        ) -> Result<Option<uuid::Uuid>, ServiceError> {
            unimplemented!("fake")
        }
        async fn remove_virtual_folder(&self, _name: &str) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn rename_virtual_folder(
            &self,
            _name: &str,
            _new_name: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn add_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn update_media_path(
            &self,
            _virtual_folder_name: &str,
            _path_info: &MediaPathInfo,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn remove_media_path(
            &self,
            _virtual_folder_name: &str,
            _path: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn update_library_options(
            &self,
            _virtual_folder_name: &str,
            _options: &LibraryOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
    }

    /// An [`FfmpegRunner`] fake returning canned stderr, recording each call.
    struct FakeRunner {
        stderr: String,
        calls: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl FfmpegRunner for FakeRunner {
        async fn run_stderr(
            &self,
            _program: &str,
            args: &[String],
        ) -> Result<String, ServiceError> {
            self.calls.lock().expect("lock").push(args.to_vec());
            Ok(self.stderr.clone())
        }
    }

    /// A [`MediaEncoder`] fake: fixed tool paths; `extract_video_image` writes
    /// a marker file next to the input (or fails when `fail` is set).
    struct FakeEncoder {
        fail_extract: bool,
    }

    #[async_trait]
    impl MediaEncoder for FakeEncoder {
        fn encoder_path(&self) -> String {
            "ffmpeg".to_owned()
        }
        fn probe_path(&self) -> String {
            "/bin/false".to_owned()
        }
        async fn set_ffmpeg_path(&self) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn get_media_info(
            &self,
            _request: &ferrofin_traits::media_encoding::MediaInfoRequest,
        ) -> Result<MediaSourceInfo, ServiceError> {
            unimplemented!("fake")
        }
        async fn extract_audio_image(
            &self,
            _path: &str,
            _image_stream_index: Option<i32>,
        ) -> Result<String, ServiceError> {
            unimplemented!("fake")
        }
        async fn extract_video_image(
            &self,
            input_file: &str,
            _container: &str,
            _media_source: &MediaSourceInfo,
            _video_stream: &MediaStream,
            _threed_format: Option<ferrofin_model::entities::Video3DFormat>,
            _offset_ticks: Option<i64>,
        ) -> Result<String, ServiceError> {
            if self.fail_extract {
                return Err(ServiceError::backend("extract failed"));
            }
            let out = format!("{input_file}.image.jpg");
            std::fs::write(&out, b"jpg").map_err(|e| ServiceError::backend(e.to_string()))?;
            Ok(out)
        }
        fn get_input_argument(&self, input_file: &str, _media_source: &MediaSourceInfo) -> String {
            input_file.to_owned()
        }
        fn get_time_parameter(&self, ticks: i64) -> String {
            ticks.to_string()
        }
        async fn convert_image(
            &self,
            _input_path: &str,
            _output_path: &str,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`MediaStreamRepository`] fake serving canned stream rows, recording
    /// how they are read.
    struct FakeStreams {
        rows: Vec<MediaStreamInfoEntity>,
        /// How many single-item reads were made.
        single_reads: std::sync::atomic::AtomicUsize,
        /// The ids of each batch read.
        batches: Mutex<Vec<Vec<Uuid>>>,
    }

    impl FakeStreams {
        fn new(rows: Vec<MediaStreamInfoEntity>) -> Self {
            Self {
                rows,
                single_reads: std::sync::atomic::AtomicUsize::new(0),
                batches: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl MediaStreamRepository for FakeStreams {
        async fn get_media_streams(
            &self,
            filter: &MediaStreamQuery,
        ) -> Result<Vec<MediaStreamInfoEntity>, ServiceError> {
            self.single_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .rows
                .iter()
                .filter(|s| {
                    filter
                        .stream_type
                        .is_none_or(|t| s.stream_type == media_stream_type_disc(t))
                })
                .cloned()
                .collect())
        }
        /// Every canned row for each id.
        async fn get_media_streams_batch(
            &self,
            item_ids: &[Uuid],
        ) -> Result<std::collections::HashMap<Uuid, Vec<MediaStreamInfoEntity>>, ServiceError>
        {
            self.batches.lock().expect("lock").push(item_ids.to_vec());
            Ok(item_ids.iter().map(|id| (*id, self.rows.clone())).collect())
        }
        async fn get_media_stream_languages(
            &self,
            _stream_type: StreamTypeEnum,
        ) -> Result<Vec<String>, ServiceError> {
            unimplemented!("fake")
        }
        async fn save_media_streams(
            &self,
            _item_id: Uuid,
            _streams: &[MediaStreamInfoEntity],
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`SubtitleManager`] fake recording searches/downloads, and the
    /// run's progress as each search starts.
    #[derive(Default)]
    struct FakeSubtitles {
        searches: Mutex<Vec<SubtitleSearchRequest>>,
        downloads: Mutex<Vec<(Uuid, String)>>,
        progress: TaskProgress,
        progress_at_search: Mutex<Vec<f64>>,
    }

    #[async_trait]
    impl SubtitleManager for FakeSubtitles {
        async fn search_subtitles(
            &self,
            request: &SubtitleSearchRequest,
        ) -> Result<Vec<RemoteSubtitleInfo>, ServiceError> {
            self.searches.lock().expect("lock").push(request.clone());
            self.progress_at_search
                .lock()
                .expect("lock")
                .push(self.progress.current());
            Ok(vec![RemoteSubtitleInfo {
                id: Some("sub-1".to_owned()),
                is_hash_match: Some(true),
                ..RemoteSubtitleInfo::default()
            }])
        }
        async fn download_subtitles(
            &self,
            item_id: Uuid,
            subtitle_id: &str,
        ) -> Result<(), ServiceError> {
            self.downloads
                .lock()
                .expect("lock")
                .push((item_id, subtitle_id.to_owned()));
            Ok(())
        }
        async fn upload_subtitle(
            &self,
            item_id: Uuid,
            response: &SubtitleResponse,
        ) -> Result<(), ServiceError> {
            self.downloads.lock().expect("lock").push((
                item_id,
                String::from_utf8(response.content.clone()).unwrap(),
            ));
            Ok(())
        }
        async fn get_remote_subtitles(&self, id: &str) -> Result<SubtitleResponse, ServiceError> {
            Ok(SubtitleResponse {
                content: id.as_bytes().to_vec(),
                ..Default::default()
            })
        }
        async fn delete_subtitles(&self, _item_id: Uuid, _index: i32) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn drop_missing_subtitle_rows(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_supported_providers(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<SubtitleProviderInfo>, ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`LyricManager`] fake: `existing` items already have lyrics.
    #[derive(Default)]
    struct FakeLyrics {
        existing: Vec<Uuid>,
        downloads: Mutex<Vec<(Uuid, String)>>,
        automated_searches: Mutex<Vec<Uuid>>,
    }

    #[async_trait]
    impl LyricManager for FakeLyrics {
        async fn get_lyrics(&self, item_id: Uuid) -> Result<Option<LyricDto>, ServiceError> {
            Ok(self.existing.contains(&item_id).then(LyricDto::default))
        }
        async fn search_lyrics(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
            Ok(vec![RemoteLyricInfoDto {
                id: "lrclib_42".to_owned(),
                provider_name: "LrcLib".to_owned(),
                lyrics: LyricDto::default(),
            }])
        }
        async fn search_lyrics_automatically(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<RemoteLyricInfoDto>, ServiceError> {
            self.automated_searches.lock().unwrap().push(item_id);
            self.search_lyrics(item_id).await
        }
        async fn download_lyrics(
            &self,
            item_id: Uuid,
            lyric_id: &str,
        ) -> Result<Option<LyricDto>, ServiceError> {
            self.downloads
                .lock()
                .expect("lock")
                .push((item_id, lyric_id.to_owned()));
            Ok(Some(LyricDto::default()))
        }
        async fn get_remote_lyrics(
            &self,
            _lyric_id: &str,
        ) -> Result<Option<LyricDto>, ServiceError> {
            unimplemented!("fake")
        }
        async fn save_lyric(
            &self,
            _item_id: Uuid,
            _format: &str,
            _lyrics: &[u8],
        ) -> Result<Option<LyricDto>, ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_lyrics(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_supported_providers(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<LyricProviderInfo>, ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`TrickplayManager`] fake recording refreshes.
    #[derive(Default)]
    struct FakeTrickplay {
        /// `(item, library option "extraction enabled")` per refresh call.
        refreshed: Mutex<Vec<(Uuid, bool)>>,
        after_refresh: Option<(Arc<dyn VirtualFolderManager>, String, LibraryOptions)>,
        /// What `begin_trickplay_pass` returns, unless it fails.
        check: Option<ferrofin_traits::trickplay::TrickplayCheck>,
        begin_fails: bool,
        /// The item a checking pass cannot bring to match, and whether its
        /// check fails outright instead.
        unmatched: Option<(Uuid, bool)>,
        /// Items checked, then passes finished.
        checked: Mutex<Vec<Uuid>>,
        finished: Mutex<Vec<ferrofin_traits::trickplay::TrickplayCheck>>,
    }

    #[async_trait]
    impl TrickplayManager for FakeTrickplay {
        async fn refresh_trickplay_data(
            &self,
            item_id: Uuid,
            _replace: bool,
            library_options: &LibraryOptions,
        ) -> Result<(), ServiceError> {
            self.refreshed
                .lock()
                .expect("lock")
                .push((item_id, library_options.enable_trickplay_image_extraction));
            if let Some((folders, name, options)) = &self.after_refresh {
                folders.update_library_options(name, options).await?;
            }
            Ok(())
        }
        async fn begin_trickplay_pass(
            &self,
        ) -> Result<Option<ferrofin_traits::trickplay::TrickplayCheck>, ServiceError> {
            if self.begin_fails {
                return Err(ServiceError::backend("FerrofinMeta is locked"));
            }
            Ok(self.check.clone())
        }
        async fn check_trickplay_data(
            &self,
            item_id: Uuid,
            _check: &ferrofin_traits::trickplay::TrickplayCheck,
            _library_options: &LibraryOptions,
        ) -> Result<bool, ServiceError> {
            self.checked.lock().expect("lock").push(item_id);
            match self.unmatched {
                Some((unmatched, true)) if unmatched == item_id => {
                    Err(ServiceError::backend("check failed"))
                }
                Some((unmatched, false)) => Ok(unmatched != item_id),
                _ => Ok(true),
            }
        }
        async fn finish_trickplay_pass(
            &self,
            check: &ferrofin_traits::trickplay::TrickplayCheck,
        ) -> Result<(), ServiceError> {
            self.finished.lock().expect("lock").push(check.clone());
            Ok(())
        }
        async fn get_trickplay_resolutions(
            &self,
            _item_id: Uuid,
        ) -> Result<
            std::collections::HashMap<i32, ferrofin_db::entities::playback::TrickplayInfoEntity>,
            ServiceError,
        > {
            unimplemented!("fake")
        }
        async fn get_trickplay_items(
            &self,
            _limit: i32,
            _offset: i32,
        ) -> Result<Vec<ferrofin_db::entities::playback::TrickplayInfoEntity>, ServiceError>
        {
            unimplemented!("fake")
        }
        async fn save_trickplay_info(
            &self,
            _info: &ferrofin_db::entities::playback::TrickplayInfoEntity,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_trickplay_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_hls_playlist(
            &self,
            _item_id: Uuid,
            _width: i32,
            _api_key: Option<&str>,
        ) -> Result<Option<String>, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_trickplay_tile_path(
            &self,
            _item_id: Uuid,
            _width: i32,
            _index: i32,
        ) -> Result<Option<String>, ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`ChapterManager`] fake holding one item's chapters in memory.
    struct FakeChapters {
        chapters: Mutex<Vec<ChapterInfo>>,
        fail_read: std::sync::atomic::AtomicBool,
        fail_save: std::sync::atomic::AtomicBool,
        /// Reads past this many never return (a hung extraction), after
        /// notifying `stalled`.
        stall_after_reads: std::sync::atomic::AtomicUsize,
        reads: std::sync::atomic::AtomicUsize,
        stalled: tokio::sync::Notify,
        /// Cancelled by every read: a stop landing while a video refreshes.
        stop_on_read: Mutex<Option<crate::ScanCancel>>,
    }

    #[async_trait]
    impl ChapterManager for FakeChapters {
        async fn supports(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn save_chapters(
            &self,
            _item_id: Uuid,
            chapters: &[ChapterInfo],
        ) -> Result<(), ServiceError> {
            if self.fail_save.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ServiceError::backend("temporary chapter save failure"));
            }
            *self.chapters.lock().expect("lock") = chapters.to_vec();
            Ok(())
        }
        async fn get_chapter(
            &self,
            _item_id: Uuid,
            _index: i32,
        ) -> Result<Option<ChapterInfo>, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_chapters(&self, _item_id: Uuid) -> Result<Vec<ChapterInfo>, ServiceError> {
            if self.fail_read.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ServiceError::backend("temporary chapter read failure"));
            }
            if let Some(stop) = self.stop_on_read.lock().expect("lock").as_ref() {
                stop.cancel();
            }
            let reads = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if reads
                >= self
                    .stall_after_reads
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                self.stalled.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(self.chapters.lock().expect("lock").clone())
        }
        async fn delete_chapter_data(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
    }

    /// A [`LibraryManager`] over the real one that refuses to return more than
    /// one page of items from a single list query. The long-running tasks run
    /// ffmpeg or network work per item, so a task that loads the whole library
    /// at once holds every row for hours; over this fake it fails instead.
    ///
    /// Every other method, defaulted ones included, forwards to the real
    /// manager, so a task test runs the real body, never a trait default;
    /// `missing_trait_methods` fails clippy when a method is left out.
    struct OnePageAtATime(Arc<dyn LibraryManager>);

    impl OnePageAtATime {
        fn one_page(items: Vec<BaseItemEntity>) -> Result<Vec<BaseItemEntity>, ServiceError> {
            if items.len() > usize::try_from(PAGE_SIZE).expect("page size") {
                return Err(ServiceError::backend(format!(
                    "{} items in one list: page the query",
                    items.len()
                )));
            }
            Ok(items)
        }
    }

    #[async_trait]
    #[deny(clippy::missing_trait_methods)]
    impl LibraryManager for OnePageAtATime {
        async fn get_item_by_id(&self, id: Uuid) -> Result<Option<BaseItemEntity>, ServiceError> {
            self.0.get_item_by_id(id).await
        }
        async fn query_items(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            self.0.query_items(query).await
        }
        async fn apply_user_view_builder(
            &self,
            query: &mut InternalItemsQuery,
            view: &BaseItemEntity,
        ) -> Result<(Option<BaseItemKind>, bool), ServiceError> {
            self.0.apply_user_view_builder(query, view).await
        }
        async fn get_item_ids(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<Vec<Uuid>, ServiceError> {
            self.0.get_item_ids(query).await
        }
        async fn get_item_list(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Self::one_page(self.0.get_item_list(query).await?)
        }
        async fn get_latest_item_list(
            &self,
            query: &InternalItemsQuery,
            collection_type: ferrofin_model::data::CollectionType,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            self.0.get_latest_item_list(query, collection_type).await
        }
        async fn update_items(
            &self,
            items: &[BaseItemEntity],
            parent_id: Option<Uuid>,
        ) -> Result<(), ServiceError> {
            self.0.update_items(items, parent_id).await
        }
        async fn delete_item(
            &self,
            id: Uuid,
            options: &ferrofin_traits::options::DeleteOptions,
        ) -> Result<(), ServiceError> {
            self.0.delete_item(id, options).await
        }
        async fn get_people(
            &self,
            query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<ferrofin_db::entities::base_items::PeopleEntity>, ServiceError> {
            self.0.get_people(query).await
        }
        async fn get_people_names(
            &self,
            query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<Vec<String>, ServiceError> {
            self.0.get_people_names(query).await
        }
        async fn get_count(&self, query: &InternalItemsQuery) -> Result<i32, ServiceError> {
            self.0.get_count(query).await
        }
        async fn get_item_counts(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::dto::ItemCounts, ServiceError> {
            self.0.get_item_counts(query).await
        }
        async fn get_genres(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            self.0.get_genres(query).await
        }
        async fn get_studios(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            self.0.get_studios(query).await
        }
        async fn get_artists(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            self.0.get_artists(query).await
        }
        async fn get_music_genres(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            self.0.get_music_genres(query).await
        }
        async fn get_album_artists(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_traits::persistence::ItemWithCounts>,
            ServiceError,
        > {
            self.0.get_album_artists(query).await
        }
        async fn get_query_filters_legacy(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryFiltersLegacy, ServiceError> {
            self.0.get_query_filters_legacy(query).await
        }
        async fn get_media_stream_languages(
            &self,
            stream_type: ferrofin_model::entities::MediaStreamType,
            query: &InternalItemsQuery,
        ) -> Result<Vec<String>, ServiceError> {
            self.0.get_media_stream_languages(stream_type, query).await
        }
        async fn queue_library_scan(&self) -> Result<(), ServiceError> {
            self.0.queue_library_scan().await
        }
        async fn get_item_by_id_for_user(
            &self,
            id: Uuid,
            user: Option<&ferrofin_db::entities::users::UserEntity>,
        ) -> Result<Option<BaseItemEntity>, ServiceError> {
            self.0.get_item_by_id_for_user(id, user).await
        }
        async fn get_item_by_id_for_user_with_chain(
            &self,
            id: Uuid,
            user: Option<&ferrofin_db::entities::users::UserEntity>,
        ) -> Result<Option<(BaseItemEntity, Vec<BaseItemEntity>)>, ServiceError> {
            self.0.get_item_by_id_for_user_with_chain(id, user).await
        }
        async fn containing_folder_path(&self, item: &BaseItemEntity) -> Option<String> {
            self.0.containing_folder_path(item).await
        }
        async fn get_inherited_content_type(
            &self,
            item: &BaseItemEntity,
        ) -> Result<Option<ferrofin_model::data::CollectionType>, ServiceError> {
            self.0.get_inherited_content_type(item).await
        }
        async fn get_configured_content_type(
            &self,
            item: &BaseItemEntity,
        ) -> Result<Option<ferrofin_model::data::CollectionType>, ServiceError> {
            self.0.get_configured_content_type(item).await
        }
        async fn build_access_filter(
            &self,
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Option<InternalItemsQuery>, ServiceError> {
            self.0.build_access_filter(user).await
        }
        async fn is_item_visible(
            &self,
            item: &BaseItemEntity,
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<bool, ServiceError> {
            self.0.is_item_visible(item, user).await
        }
        async fn filter_visible_items(
            &self,
            items: Vec<BaseItemEntity>,
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            self.0.filter_visible_items(items, user).await
        }
        async fn is_item_visible_standalone(
            &self,
            item: &BaseItemEntity,
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<bool, ServiceError> {
            self.0.is_item_visible_standalone(item, user).await
        }
        async fn get_visible_item_ids(
            &self,
            ids: &[Uuid],
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<Uuid>, ServiceError> {
            self.0.get_visible_item_ids(ids, user).await
        }
        async fn filter_visible_items_standalone(
            &self,
            items: Vec<BaseItemEntity>,
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            self.0.filter_visible_items_standalone(items, user).await
        }
        async fn get_parentally_allowed_item_ids(
            &self,
            ids: &[Uuid],
            user: &ferrofin_db::entities::users::UserEntity,
        ) -> Result<Vec<Uuid>, ServiceError> {
            self.0.get_parentally_allowed_item_ids(ids, user).await
        }
        async fn get_extra_owner_ids_batch(
            &self,
            items: &[BaseItemEntity],
        ) -> Result<std::collections::HashMap<Uuid, Vec<Uuid>>, ServiceError> {
            self.0.get_extra_owner_ids_batch(items).await
        }
        async fn get_item_images(
            &self,
            item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            self.0.get_item_images(item_id).await
        }
        async fn get_item_images_to_serve(
            &self,
            item_id: Uuid,
        ) -> Result<ferrofin_traits::options::ItemImagesToServe, ServiceError> {
            self.0.get_item_images_to_serve(item_id).await
        }
        async fn get_chapter_image(
            &self,
            item_id: Uuid,
            index: i32,
        ) -> Result<Option<ferrofin_traits::options::ItemImageInfo>, ServiceError> {
            self.0.get_chapter_image(item_id, index).await
        }
        async fn swap_images(
            &self,
            item_id: Uuid,
            image_type: ferrofin_model::entities::ImageType,
            index1: i32,
            index2: i32,
        ) -> Result<bool, ServiceError> {
            self.0
                .swap_images(item_id, image_type, index1, index2)
                .await
        }
        async fn get_ancestors(
            &self,
            item_id: Uuid,
        ) -> Result<Option<Vec<BaseItemEntity>>, ServiceError> {
            self.0.get_ancestors(item_id).await
        }
        async fn get_user_root_folder(&self) -> Result<Option<BaseItemEntity>, ServiceError> {
            self.0.get_user_root_folder().await
        }
        async fn get_episode_order_rows(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            Self::one_page(self.0.get_episode_order_rows(query).await?)
        }
        async fn provider_ids_for_items(
            &self,
            item_ids: &[Uuid],
        ) -> Result<std::collections::HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
            self.0.provider_ids_for_items(item_ids).await
        }
        async fn update_item_provider_ids(
            &self,
            item_id: Uuid,
            provider_ids: &[(String, String)],
        ) -> Result<(), ServiceError> {
            self.0.update_item_provider_ids(item_id, provider_ids).await
        }
        async fn update_item_rating(&self, item: BaseItemEntity) -> Result<(), ServiceError> {
            self.0.update_item_rating(item).await
        }
        fn item_edited(&self, item_id: Uuid) {
            self.0.item_edited(item_id);
        }
        fn texts_too_long(
            &self,
            item: &BaseItemEntity,
            people: &[ferrofin_db::entities::base_items::PeopleEntity],
            provider_ids: &[(String, String)],
        ) -> Vec<&'static str> {
            self.0.texts_too_long(item, people, provider_ids)
        }
        async fn get_locked_fields_batch(
            &self,
            item_ids: &[Uuid],
        ) -> Result<
            std::collections::HashMap<Uuid, Vec<ferrofin_model::entities::MetadataField>>,
            ServiceError,
        > {
            self.0.get_locked_fields_batch(item_ids).await
        }
        async fn update_item_locked_fields(
            &self,
            item_id: Uuid,
            field_ids: &[i32],
        ) -> Result<(), ServiceError> {
            self.0.update_item_locked_fields(item_id, field_ids).await
        }
        async fn merge_versions(&self, ids: &[Uuid]) -> Result<(), ServiceError> {
            self.0.merge_versions(ids).await
        }
        async fn remove_alternate_sources(&self, item_id: Uuid) -> Result<(), ServiceError> {
            self.0.remove_alternate_sources(item_id).await
        }
        async fn get_additional_parts(
            &self,
            video: &BaseItemEntity,
            user: Option<&ferrofin_db::entities::users::UserEntity>,
        ) -> Result<Vec<BaseItemEntity>, ServiceError> {
            self.0.get_additional_parts(video, user).await
        }
        async fn update_people(
            &self,
            item: &BaseItemEntity,
            people: &[ferrofin_db::entities::base_items::PeopleEntity],
        ) -> Result<(), ServiceError> {
            self.0.update_people(item, people).await
        }
        async fn get_people_page(
            &self,
            query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<
            ferrofin_model::querying::QueryResult<ferrofin_db::entities::base_items::PeopleEntity>,
            ServiceError,
        > {
            self.0.get_people_page(query).await
        }
        async fn get_people_batch(
            &self,
            item_ids: &[Uuid],
        ) -> Result<
            std::collections::HashMap<Uuid, Vec<ferrofin_db::entities::base_items::PeopleEntity>>,
            ServiceError,
        > {
            self.0.get_people_batch(item_ids).await
        }
        fn empty_by_name_item(&self, kind: BaseItemKind) -> BaseItemEntity {
            self.0.empty_by_name_item(kind)
        }
        async fn find_named_item(
            &self,
            kind: BaseItemKind,
            name: &str,
        ) -> Result<Option<BaseItemEntity>, ServiceError> {
            self.0.find_named_item(kind, name).await
        }
        async fn get_named_item(
            &self,
            kind: BaseItemKind,
            name: &str,
        ) -> Result<Option<BaseItemEntity>, ServiceError> {
            self.0.get_named_item(kind, name).await
        }
        async fn get_people_items(
            &self,
            query: &ferrofin_traits::options::InternalPeopleQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            self.0.get_people_items(query).await
        }
        async fn get_named_items(
            &self,
            kind: BaseItemKind,
            names: &[String],
        ) -> Result<Vec<Option<BaseItemEntity>>, ServiceError> {
            self.0.get_named_items(kind, names).await
        }
        async fn get_named_item_ids(
            &self,
            kind: BaseItemKind,
            names: &[String],
        ) -> Result<Vec<Option<Uuid>>, ServiceError> {
            self.0.get_named_item_ids(kind, names).await
        }
        async fn get_years(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<ferrofin_model::querying::QueryResult<BaseItemEntity>, ServiceError> {
            self.0.get_years(query).await
        }
        async fn get_distinct_years(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<Vec<i32>, ServiceError> {
            self.0.get_distinct_years(query).await
        }
        async fn get_tag_names(
            &self,
            query: &InternalItemsQuery,
        ) -> Result<Vec<String>, ServiceError> {
            self.0.get_tag_names(query).await
        }
        async fn get_media_stream_languages_by_type(
            &self,
            stream_types: &[ferrofin_model::entities::MediaStreamType],
            query: &InternalItemsQuery,
        ) -> Result<
            std::collections::HashMap<ferrofin_model::entities::MediaStreamType, Vec<String>>,
            ServiceError,
        > {
            self.0
                .get_media_stream_languages_by_type(stream_types, query)
                .await
        }
        async fn queue_library_scan_scoped(&self, library_id: Uuid) -> Result<(), ServiceError> {
            self.0.queue_library_scan_scoped(library_id).await
        }
        async fn queue_refresh_scan(
            &self,
            target: ferrofin_traits::library::ScanTarget,
            options: &MetadataRefreshOptions,
        ) -> Result<(), ServiceError> {
            self.0.queue_refresh_scan(target, options).await
        }
        async fn run_refresh_scan(
            &self,
            target: ferrofin_traits::library::ScanTarget,
            options: &MetadataRefreshOptions,
        ) -> Result<bool, ServiceError> {
            self.0.run_refresh_scan(target, options).await
        }
        async fn queue_item_refresh(
            &self,
            item: &BaseItemEntity,
            options: &MetadataRefreshOptions,
        ) -> Result<(), ServiceError> {
            self.0.queue_item_refresh(item, options).await
        }
        async fn refresh_item_metadata(
            &self,
            item: &BaseItemEntity,
            options: &MetadataRefreshOptions,
        ) -> Result<bool, ServiceError> {
            self.0.refresh_item_metadata(item, options).await
        }
        async fn refresh_full_item(
            &self,
            item: &BaseItemEntity,
            options: &MetadataRefreshOptions,
        ) -> Result<bool, ServiceError> {
            self.0.refresh_full_item(item, options).await
        }
        async fn run_library_scan(
            &self,
            trigger: ferrofin_traits::library::ScanTrigger,
            progress: Option<ferrofin_traits::library::ScanProgressSink>,
        ) -> Result<bool, ServiceError> {
            self.0.run_library_scan(trigger, progress).await
        }
        async fn run_requested_library_scans(
            &self,
            progress: Option<ferrofin_traits::library::ScanProgressSink>,
        ) -> Result<bool, ServiceError> {
            self.0.run_requested_library_scans(progress).await
        }
        async fn stopped_scan_ended(&self) {
            self.0.stopped_scan_ended().await;
        }
        fn is_scan_running(&self) -> bool {
            self.0.is_scan_running()
        }
        async fn shutdown_scans(&self) {
            self.0.shutdown_scans().await;
        }
    }

    /// More items than one page holds, so a task walks past the first page.
    fn past_one_page() -> usize {
        usize::try_from(PAGE_SIZE).expect("page size") + 37
    }

    // -- db seed helpers ----------------------------------------------------

    async fn set_path(db: &ferrofin_db::Database, id: Uuid, path: &str) {
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?1 WHERE "Id" = ?2"#)
            .bind(path)
            .bind(guid_to_db(id))
            .execute(db.writer())
            .await
            .expect("set path");
    }

    async fn set_media_type(db: &ferrofin_db::Database, id: Uuid, media_type: &str) {
        sql::query(r#"UPDATE "BaseItems" SET "MediaType" = ?1 WHERE "Id" = ?2"#)
            .bind(media_type)
            .bind(guid_to_db(id))
            .execute(db.writer())
            .await
            .expect("set media type");
    }

    async fn add_ancestor(db: &ferrofin_db::Database, item: Uuid, ancestor: Uuid) {
        sql::query(r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#)
            .bind(guid_to_db(item))
            .bind(guid_to_db(ancestor))
            .execute(db.writer())
            .await
            .expect("ancestor");
    }

    fn folder_with(options: LibraryOptions, item_id: Option<Uuid>, location: &str) -> FakeFolders {
        FakeFolders(vec![VirtualFolderInfo {
            name: Some("Lib".into()),
            locations: vec![location.to_owned()],
            library_options: Some(options),
            item_id: item_id.map(|i| i.to_string()),
            ..VirtualFolderInfo::default()
        }])
    }

    // -- Audio Normalization ------------------------------------------------

    #[tokio::test]
    async fn audio_normalization_measures_albums_and_tracks() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library = library_manager_over(db.clone());

        let folder = Uuid::from_u128(0xF0);
        let album = Uuid::from_u128(0xA0);
        let (t1, t2) = (Uuid::from_u128(0xA1), Uuid::from_u128(0xA2));
        seed_item(&db, folder, BaseItemKind::Folder).await;
        seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Album").await;
        seed_item(&db, t1, BaseItemKind::Audio).await;
        seed_item(&db, t2, BaseItemKind::Audio).await;
        for (track, name) in [(t1, "t1.flac"), (t2, "t2.flac")] {
            let path = media.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, track, &path.to_string_lossy()).await;
            add_ancestor(&db, track, album).await;
            add_ancestor(&db, track, folder).await;
        }
        add_ancestor(&db, album, folder).await;

        let runner = Arc::new(FakeRunner {
            stderr: "    I:         -21.5 LUFS\n".to_owned(),
            calls: Mutex::new(Vec::new()),
        });
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            media.path().join("data"),
            media.path().join("logs"),
            media.path().join("config"),
            media.path().join("cache"),
            media.path().join("web"),
        ));
        let task = AudioNormalizationTask::new(
            db.clone(),
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    enable_lufs_scan: true,
                    ..LibraryOptions::default()
                },
                Some(folder),
                &media.path().to_string_lossy(),
            )),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            runner.clone(),
            paths,
        );
        assert_eq!(task.key(), "AudioNormalization");
        // gl-275: one info line for the run, the album's own line at debug.
        let logs = crate::test_support::CapturedLogs::default();
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::INFO)
                    .finish(),
            );
            task.execute(&TaskProgress::default()).await.expect("run");
        }
        let text = logs.text();
        assert!(!text.contains("calculating album LUFS"), "{text}");
        let summaries: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("audio normalization: measured LUFS"))
            .collect();
        assert_eq!(summaries.len(), 1, "{text}");
        assert!(summaries[0].contains("albums=1 tracks=2"), "{text}");

        let lufs: Vec<(String, Option<f64>)> =
            sql::query_as(r#"SELECT "Id", "LUFS" FROM "BaseItems" WHERE "LUFS" IS NOT NULL"#)
                .fetch_all(db.pool())
                .await
                .expect("query");
        let with_lufs: Vec<&str> = lufs.iter().map(|(id, _)| id.as_str()).collect();
        assert!(
            with_lufs.contains(&guid_to_db(album).as_str()),
            "album measured"
        );
        assert!(
            with_lufs.contains(&guid_to_db(t1).as_str()),
            "track 1 measured"
        );
        assert!(
            with_lufs.contains(&guid_to_db(t2).as_str()),
            "track 2 measured"
        );
        assert!(lufs.iter().all(|(_, v)| *v == Some(-21.5)));

        // One concat (album) + two per-track runs.
        let calls = runner.calls.lock().expect("lock");
        assert_eq!(calls.len(), 3);
        assert!(calls[0].iter().any(|a| a == "concat"));
    }

    /// A stop cuts an album measurement's ffmpeg off: no reading, the concat
    /// list removed, the run stopped (upstream's `CalculateLUFSAsync` throws,
    /// and its `finally` deletes the list).
    #[tokio::test]
    async fn a_stop_ends_an_album_measurement_and_removes_its_concat_list() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            media.path().join("data"),
            media.path().join("logs"),
            media.path().join("config"),
            media.path().join("cache"),
            media.path().join("web"),
        ));
        let concat = Path::new(&paths.temp_path()).join("album.concat");
        let task = AudioNormalizationTask::new(
            db.clone(),
            library_manager_over(db.clone()),
            Arc::new(FakeFolders(Vec::new())),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            Arc::new(EndlessRunner),
            paths,
        );
        let progress = TaskProgress::default();
        let stop = progress.cancel_token().clone();
        let tracks = ["a.flac".to_owned(), "b.flac".to_owned()];
        let stopped = async {
            tokio::join!(task.measure_album("album", &tracks, &progress), async {
                while !concat.exists() {
                    tokio::task::yield_now().await;
                }
                stop.cancel();
            })
        };
        let (measured, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), stopped)
            .await
            .expect("the stop ends the measurement");
        assert_eq!(measured.expect("measure"), None);
        assert!(progress.was_stopped(), "the run is recorded Cancelled");
        assert!(!concat.exists(), "the concat list is removed");
    }

    /// An ffmpeg that never exits.
    struct EndlessRunner;

    #[async_trait]
    impl FfmpegRunner for EndlessRunner {
        async fn run_stderr(
            &self,
            _program: &str,
            _args: &[String],
        ) -> Result<String, ServiceError> {
            std::future::pending().await
        }
    }

    /// The measured value is assigned to `BaseItem.LUFS`, whose setter runs
    /// `FiniteOrNull`: a `nan` or infinite reading is no measurement, so
    /// nothing is stored and the next run measures again.
    #[tokio::test]
    async fn a_non_finite_lufs_reading_is_no_measurement() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        for (reading, expected) in [
            ("nan", None),
            ("-inf", None),
            ("inf", None),
            // Past a float's range: parsed as infinity, so no measurement.
            ("1e39", None),
            ("-21.5", Some(-21.5)),
        ] {
            let task = AudioNormalizationTask::new(
                db.clone(),
                library_manager_over(db.clone()),
                Arc::new(FakeFolders(Vec::new())),
                Arc::new(FakeEncoder {
                    fail_extract: false,
                }),
                Arc::new(FakeRunner {
                    stderr: format!("    I:         {reading} LUFS\n"),
                    calls: Mutex::new(Vec::new()),
                }),
                Arc::new(crate::FerrofinServerApplicationPaths::new(
                    media.path().join("data"),
                    media.path().join("logs"),
                    media.path().join("config"),
                    media.path().join("cache"),
                    media.path().join("web"),
                )),
            );
            let measured = task
                .measure(
                    vec!["-i".to_owned(), "t.flac".to_owned()],
                    &TaskProgress::default(),
                )
                .await
                .expect("measure");
            assert_eq!(measured, expected, "{reading}");
        }
    }

    #[tokio::test]
    async fn audio_normalization_pages_albums_and_tracks() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library: Arc<dyn LibraryManager> =
            Arc::new(OnePageAtATime(library_manager_over(db.clone())));

        let folder = Uuid::from_u128(0xF0);
        seed_item(&db, folder, BaseItemKind::Folder).await;
        let count = past_one_page();
        let mut concat_lists = std::collections::BTreeSet::new();
        for n in 0..count {
            let album = Uuid::from_u128(0x1000 + n as u128);
            concat_lists.insert(format!("{}.concat", guid_to_db(album)));
            seed_named_item(&db, album, BaseItemKind::MusicAlbum, "Album").await;
            add_ancestor(&db, album, folder).await;
            // Two tracks each, so every album gets its own concat run.
            for side in 0..2u128 {
                let track = Uuid::from_u128(0x10_0000 + 2 * n as u128 + side);
                seed_item(&db, track, BaseItemKind::Audio).await;
                let path = media.path().join(format!("{n}-{side}.flac"));
                std::fs::write(&path, b"x").expect("write");
                set_path(&db, track, &path.to_string_lossy()).await;
                add_ancestor(&db, track, album).await;
                add_ancestor(&db, track, folder).await;
            }
        }

        let runner = Arc::new(FakeRunner {
            stderr: "    I:         -21.5 LUFS\n".to_owned(),
            calls: Mutex::new(Vec::new()),
        });
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            media.path().join("data"),
            media.path().join("logs"),
            media.path().join("config"),
            media.path().join("cache"),
            media.path().join("web"),
        ));
        let task = AudioNormalizationTask::new(
            db.clone(),
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    enable_lufs_scan: true,
                    ..LibraryOptions::default()
                },
                Some(folder),
                &media.path().to_string_lossy(),
            )),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            runner.clone(),
            paths,
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        // Every album past the first page measured over its own concat list, then every track.
        let calls = runner.calls.lock().expect("lock");
        let measured: std::collections::BTreeSet<String> = calls
            .iter()
            .flatten()
            .filter_map(|arg| Path::new(arg).file_name()?.to_str().map(str::to_owned))
            .filter(|name| name.ends_with(".concat"))
            .collect();
        assert_eq!(measured, concat_lists, "every album measured");
        assert_eq!(calls.len(), 3 * count);
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn normalization_analysis_follows_saved_flags_and_preserves_embedded_gain() {
        use ferrofin_model::configuration::MediaPathInfo;
        use ferrofin_traits::persistence::ItemPersistenceService;
        struct LocalConcatRunner(Arc<FakeRunner>);
        #[async_trait]
        impl FfmpegRunner for LocalConcatRunner {
            async fn run_stderr(
                &self,
                program: &str,
                args: &[String],
            ) -> Result<String, ServiceError> {
                if args.iter().any(|argument| argument == "concat") {
                    let input = args.iter().position(|argument| argument == "-i").unwrap() + 1;
                    let list = std::fs::read_to_string(&args[input]).unwrap();
                    assert_eq!(list.lines().count(), 2);
                    assert!(
                        !list.contains("https://"),
                        "remote tracks must not enter album analysis"
                    );
                }
                self.0.run_stderr(program, args).await
            }
        }
        let db = test_db().await;
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        let folders = Arc::new(
            crate::FerrofinVirtualFolderManager::new(temp.path().join("libraries"))
                .with_item_store(Arc::new(crate::FerrofinItemPersistenceService::new(
                    db.clone(),
                ))),
        );
        let mut options = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: media.to_string_lossy().into_owned(),
            }],
            enable_lufs_scan: false,
            ..Default::default()
        };
        folders
            .add_virtual_folder("Music", Some(CollectionTypeOptions::music), &options)
            .await
            .unwrap();
        let folder = Uuid::parse_str(
            folders.get_virtual_folders().await.unwrap()[0]
                .item_id
                .as_deref()
                .unwrap(),
        )
        .unwrap();
        let album_id = Uuid::new_v4();
        let gain_track = Uuid::new_v4();
        let fresh_track = Uuid::new_v4();
        let remote_track = Uuid::new_v4();
        let persistence = crate::FerrofinItemPersistenceService::new(db.clone());
        let mut album = BaseItemEntity {
            id: guid_to_db(album_id),
            type_: crate::item_type_lookup::stored_type_name(BaseItemKind::MusicAlbum)
                .unwrap()
                .to_owned(),
            name: Some("Album".to_owned()),
            normalization_gain: Some(-3.0),
            ..Default::default()
        };
        persistence.save_items(&[album.clone()]).await.unwrap();
        add_ancestor(&db, album_id, folder).await;
        for (id, file, gain) in [
            (gain_track, "gain.flac", Some(-2.0)),
            (fresh_track, "fresh.flac", None),
            (remote_track, "remote.flac", None),
        ] {
            let path = if id == remote_track {
                "https://example.invalid/remote.flac".to_owned()
            } else {
                let path = media.join(file);
                std::fs::write(&path, b"audio").unwrap();
                path.to_string_lossy().into_owned()
            };
            persistence
                .save_items(&[BaseItemEntity {
                    id: guid_to_db(id),
                    type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Audio)
                        .unwrap()
                        .to_owned(),
                    path: Some(path),
                    normalization_gain: gain,
                    ..Default::default()
                }])
                .await
                .unwrap();
            add_ancestor(&db, id, album_id).await;
            add_ancestor(&db, id, folder).await;
        }
        let runner = Arc::new(FakeRunner {
            stderr: "    I: -21.5 LUFS\n".to_owned(),
            calls: Mutex::new(Vec::new()),
        });
        let task = AudioNormalizationTask::new(
            db.clone(),
            library_manager_over(db.clone()),
            folders.clone(),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            Arc::new(LocalConcatRunner(runner.clone())),
            Arc::new(crate::FerrofinServerApplicationPaths::new(
                temp.path().join("data"),
                temp.path().join("logs"),
                temp.path().join("config"),
                temp.path().join("cache"),
                temp.path().join("web"),
            )),
        );
        task.execute(&TaskProgress::default()).await.unwrap();
        assert!(runner.calls.lock().unwrap().is_empty());
        options.enable_lufs_scan = true;
        folders
            .update_library_options("Music", &options)
            .await
            .unwrap();
        task.execute(&TaskProgress::default()).await.unwrap();
        let rows = library_manager_over(db.clone());
        assert_eq!(
            rows.get_item_by_id(album_id)
                .await
                .unwrap()
                .unwrap()
                .normalization_gain,
            Some(-3.0)
        );
        assert_eq!(
            rows.get_item_by_id(album_id).await.unwrap().unwrap().lufs,
            None
        );
        assert_eq!(
            rows.get_item_by_id(gain_track).await.unwrap().unwrap().lufs,
            None
        );
        assert_eq!(
            rows.get_item_by_id(fresh_track)
                .await
                .unwrap()
                .unwrap()
                .lufs,
            Some(-21.5)
        );
        assert_eq!(
            rows.get_item_by_id(remote_track)
                .await
                .unwrap()
                .unwrap()
                .lufs,
            None
        );
        assert_eq!(
            runner.calls.lock().unwrap().len(),
            1,
            "only the unmeasured local track is eligible"
        );
        // Remove the embedded album gain: two local tracks now make album gain
        // useful, while the remote URL must never enter its concat list.
        album.normalization_gain = None;
        persistence.save_items(&[album]).await.unwrap();
        options.enable_lufs_scan = false;
        folders
            .update_library_options("Music", &options)
            .await
            .unwrap();
        task.execute(&TaskProgress::default()).await.unwrap();
        assert_eq!(
            runner.calls.lock().unwrap().len(),
            1,
            "saved disable prevents later album work"
        );
        options.enable_lufs_scan = true;
        folders
            .update_library_options("Music", &options)
            .await
            .unwrap();
        task.execute(&TaskProgress::default()).await.unwrap();
        assert_eq!(
            rows.get_item_by_id(album_id).await.unwrap().unwrap().lufs,
            Some(-21.5)
        );
        assert_eq!(runner.calls.lock().unwrap().len(), 2);
        let concat = runner.calls.lock().unwrap()[1].clone();
        assert!(concat.iter().any(|arg| arg == "concat"));
        task.execute(&TaskProgress::default()).await.unwrap();
        assert_eq!(
            runner.calls.lock().unwrap().len(),
            2,
            "stored LUFS prevents repeat measurement"
        );
    }

    #[tokio::test]
    async fn normalization_spawn_failure_does_not_abort_later_tracks() {
        struct FailOnce(std::sync::atomic::AtomicUsize);
        #[async_trait]
        impl FfmpegRunner for FailOnce {
            async fn run_stderr(&self, _: &str, _: &[String]) -> Result<String, ServiceError> {
                if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Err(ServiceError::backend("fixture failed to start ffmpeg"))
                } else {
                    Ok("    I: -24.0 LUFS\n".to_owned())
                }
            }
        }
        let db = test_db().await;
        let temp = tempfile::tempdir().unwrap();
        let folder = Uuid::new_v4();
        seed_item(&db, folder, BaseItemKind::Folder).await;
        let tracks = [Uuid::new_v4(), Uuid::new_v4()];
        for track in tracks {
            seed_item(&db, track, BaseItemKind::Audio).await;
            let path = temp.path().join(format!("{track}.flac"));
            std::fs::write(&path, b"audio").unwrap();
            set_path(&db, track, &path.to_string_lossy()).await;
            add_ancestor(&db, track, folder).await;
        }
        let runner = Arc::new(FailOnce(std::sync::atomic::AtomicUsize::new(0)));
        let library = library_manager_over(db.clone());
        let task = AudioNormalizationTask::new(
            db,
            library.clone(),
            Arc::new(folder_with(
                LibraryOptions {
                    enable_lufs_scan: true,
                    ..Default::default()
                },
                Some(folder),
                &temp.path().to_string_lossy(),
            )),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            runner.clone(),
            Arc::new(crate::FerrofinServerApplicationPaths::new(
                temp.path().join("data"),
                temp.path().join("logs"),
                temp.path().join("config"),
                temp.path().join("cache"),
                temp.path().join("web"),
            )),
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.unwrap();
        assert_eq!(runner.0.load(std::sync::atomic::Ordering::SeqCst), 2);
        let mut measured = 0;
        for track in tracks {
            measured += usize::from(
                library.get_item_by_id(track).await.unwrap().unwrap().lufs == Some(-24.0),
            );
        }
        assert_eq!(
            measured, 1,
            "the later track is measured after the failed spawn"
        );
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn audio_normalization_without_enabled_libraries_is_a_noop() {
        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let runner = Arc::new(FakeRunner {
            stderr: String::new(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            dir.path().join("data"),
            dir.path().join("logs"),
            dir.path().join("config"),
            dir.path().join("cache"),
            dir.path().join("web"),
        ));
        let task = AudioNormalizationTask::new(
            db,
            library,
            Arc::new(FakeFolders(Vec::new())),
            Arc::new(FakeEncoder {
                fail_extract: false,
            }),
            runner.clone(),
            paths,
        );
        task.execute(&TaskProgress::default()).await.expect("run");
        assert!(runner.calls.lock().expect("lock").is_empty());
    }

    // -- Download missing subtitles ------------------------------------------

    #[tokio::test]
    async fn subtitle_download_skips_satisfied_languages() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library = library_manager_over(db.clone());

        let movie = Uuid::from_u128(0x51);
        seed_named_item(&db, movie, BaseItemKind::Movie, "Film").await;
        let path = media.path().join("film.mkv");
        std::fs::write(&path, b"x").expect("write");
        set_path(&db, movie, &path.to_string_lossy()).await;
        set_media_type(&db, movie, "Video").await;

        // A German audio track satisfies "ger" via skip-if-audio-matches;
        // "eng" has nothing and must be searched + downloaded.
        let streams = FakeStreams::new(vec![MediaStreamInfoEntity {
            item_id: movie.to_string(),
            stream_index: 0,
            stream_type: media_stream_type_disc(StreamTypeEnum::Audio),
            language: Some("ger".to_owned()),
            ..MediaStreamInfoEntity::default()
        }]);
        let subtitles = Arc::new(FakeSubtitles::default());
        let task = SubtitleDownloadTask::new(
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    subtitle_download_languages: Some(vec!["eng".to_owned(), "ger".to_owned()]),
                    skip_subtitles_if_audio_track_matches: true,
                    ..LibraryOptions::default()
                },
                None,
                &media.path().to_string_lossy(),
            )),
            Arc::new(crate::subtitle_downloader::SubtitleDownloader::new(
                &(subtitles.clone() as Arc<dyn SubtitleManager>),
                Arc::new(streams),
            )),
        );
        assert_eq!(task.key(), "DownloadSubtitles");
        task.execute(&TaskProgress::default()).await.expect("run");

        let searches = subtitles.searches.lock().expect("lock");
        assert_eq!(searches.len(), 1);
        assert_eq!(searches[0].language, "eng");
        assert!(searches[0].is_automated);
        let downloads = subtitles.downloads.lock().expect("lock");
        assert_eq!(downloads.as_slice(), &[(movie, "sub-1".to_owned())]);
    }

    /// The scans a library manager was asked to run, by scope.
    #[derive(Default)]
    struct RecordingScans(Mutex<Vec<ferrofin_traits::library::ScanTarget>>);

    #[async_trait]
    impl crate::library_manager::ScanRunner for RecordingScans {
        async fn run(
            &self,
            scope: &ferrofin_traits::library::ScanTarget,
            _run: crate::library_scan::ScanRun<'_>,
        ) -> Result<crate::library_scan::ScanOutcome, ServiceError> {
            self.0.lock().expect("lock").push(scope.clone());
            Ok(crate::library_scan::ScanOutcome::default())
        }
    }

    /// `SubtitleScheduledTask.DownloadSubtitles`: a video a subtitle was
    /// saved for is refreshed, whose probe records the new stream (gl-1641).
    #[tokio::test]
    async fn subtitle_download_refreshes_the_video_it_saved_for() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let scans = Arc::new(RecordingScans::default());
        let library: Arc<dyn LibraryManager> = Arc::new(
            crate::test_support::concrete_library_manager_over(db.clone())
                .with_scan_runner(scans.clone()),
        );
        let (folder, movie) = (Uuid::from_u128(0x5F), Uuid::from_u128(0x52));
        // A video in a library refreshes through the scan of its path.
        crate::test_support::seed_top_parented_item(
            &db,
            movie,
            BaseItemKind::Movie,
            "Film",
            folder,
        )
        .await;
        let path = media.path().join("film.mkv");
        std::fs::write(&path, b"x").expect("write");
        set_path(&db, movie, &path.to_string_lossy()).await;
        set_media_type(&db, movie, "Video").await;
        let subtitles = Arc::new(FakeSubtitles::default());
        let task = SubtitleDownloadTask::new(
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    subtitle_download_languages: Some(vec!["eng".to_owned()]),
                    ..LibraryOptions::default()
                },
                Some(folder),
                &media.path().to_string_lossy(),
            )),
            Arc::new(crate::subtitle_downloader::SubtitleDownloader::new(
                &(subtitles.clone() as Arc<dyn SubtitleManager>),
                Arc::new(FakeStreams::new(Vec::new())),
            )),
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        assert_eq!(subtitles.downloads.lock().expect("lock").len(), 1);
        assert_eq!(
            *scans.0.lock().expect("lock"),
            [ferrofin_traits::library::ScanTarget::Items(vec![
                path.to_string_lossy().into_owned()
            ])]
        );
    }

    #[tokio::test]
    async fn subtitle_download_pages_past_the_first_page() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library: Arc<dyn LibraryManager> =
            Arc::new(OnePageAtATime(library_manager_over(db.clone())));

        let count = past_one_page();
        for n in 0..count {
            let movie = Uuid::from_u128(0x1000 + n as u128);
            seed_named_item(&db, movie, BaseItemKind::Movie, "Film").await;
            let path = media.path().join(format!("{n}.mkv"));
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, movie, &path.to_string_lossy()).await;
            set_media_type(&db, movie, "Video").await;
        }

        let subtitles = Arc::new(FakeSubtitles::default());
        let task = SubtitleDownloadTask::new(
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    subtitle_download_languages: Some(vec!["eng".to_owned()]),
                    ..LibraryOptions::default()
                },
                None,
                &media.path().to_string_lossy(),
            )),
            Arc::new(crate::subtitle_downloader::SubtitleDownloader::new(
                &(subtitles.clone() as Arc<dyn SubtitleManager>),
                Arc::new(FakeStreams::new(Vec::new())),
            )),
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        assert_eq!(subtitles.searches.lock().expect("lock").len(), count);
    }

    /// `SubtitleScheduledTask.cs:156-160` counts a video before it reports
    /// it, so the last video reads n/n, not (n-1)/n.
    #[tokio::test]
    async fn subtitle_download_counts_a_video_before_reporting_it() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        for n in 0..2u128 {
            let movie = Uuid::from_u128(0x2000 + n);
            seed_named_item(&db, movie, BaseItemKind::Movie, "Film").await;
            let path = media.path().join(format!("{n}.mkv"));
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, movie, &path.to_string_lossy()).await;
            set_media_type(&db, movie, "Video").await;
        }
        let progress = TaskProgress::default();
        let subtitles = Arc::new(FakeSubtitles {
            progress: progress.clone(),
            ..FakeSubtitles::default()
        });
        let task = SubtitleDownloadTask::new(
            library_manager_over(db.clone()),
            Arc::new(folder_with(
                LibraryOptions {
                    subtitle_download_languages: Some(vec!["eng".to_owned()]),
                    ..LibraryOptions::default()
                },
                None,
                &media.path().to_string_lossy(),
            )),
            Arc::new(crate::subtitle_downloader::SubtitleDownloader::new(
                &(subtitles.clone() as Arc<dyn SubtitleManager>),
                Arc::new(FakeStreams::new(Vec::new())),
            )),
        );
        task.execute(&progress).await.expect("run");

        assert_eq!(
            *subtitles.progress_at_search.lock().expect("lock"),
            [50.0, 100.0]
        );
    }

    // -- Download missing lyrics ---------------------------------------------

    #[tokio::test]
    async fn lyric_download_targets_only_items_without_lyrics() {
        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let (has, missing) = (Uuid::from_u128(0x61), Uuid::from_u128(0x62));
        seed_item(&db, has, BaseItemKind::Audio).await;
        seed_item(&db, missing, BaseItemKind::Audio).await;

        // `has` carries a Lyric stream; `missing` has a lyric the manager
        // can read but no stream row, and is searched all the same: the
        // task decides on the streams alone (`LyricScheduledTask.cs:111`).
        let streams =
            crate::media_stream_repository::FerrofinMediaStreamRepository::new(db.clone());
        streams
            .save_media_streams(
                has,
                &[MediaStreamInfoEntity {
                    item_id: has.to_string(),
                    stream_index: 1,
                    stream_type: media_stream_type_disc(StreamTypeEnum::Lyric),
                    path: Some("/music/has.lrc".to_owned()),
                    ..MediaStreamInfoEntity::default()
                }],
            )
            .await
            .expect("save lyric stream");
        let lyrics = Arc::new(FakeLyrics {
            existing: vec![missing],
            downloads: Mutex::new(Vec::new()),
            automated_searches: Mutex::new(Vec::new()),
        });
        let task = LyricDownloadTask::new(library, lyrics.clone(), Arc::new(streams));
        assert_eq!(task.key(), "DownloadLyrics");
        task.execute(&TaskProgress::default()).await.expect("run");

        let downloads = lyrics.downloads.lock().expect("lock");
        assert_eq!(downloads.as_slice(), &[(missing, "lrclib_42".to_owned())]);
        assert_eq!(
            lyrics.automated_searches.lock().unwrap().as_slice(),
            &[missing]
        );
    }

    /// gl-1709: `ThrowIfCancellationRequested()` before each audio item, so a
    /// stop requested before the run searches nothing and is stopped.
    #[tokio::test]
    async fn lyric_download_stops_before_its_first_item_once_asked() {
        let db = test_db().await;
        let missing = Uuid::from_u128(0x63);
        seed_item(&db, missing, BaseItemKind::Audio).await;
        let lyrics = Arc::new(FakeLyrics {
            existing: Vec::new(),
            downloads: Mutex::new(Vec::new()),
            automated_searches: Mutex::new(Vec::new()),
        });
        let streams =
            crate::media_stream_repository::FerrofinMediaStreamRepository::new(db.clone());
        let task = LyricDownloadTask::new(
            library_manager_over(db.clone()),
            lyrics.clone(),
            Arc::new(streams),
        );
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(lyrics.automated_searches.lock().expect("lock").is_empty());
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    // -- Generate Trickplay Images -------------------------------------------

    /// gl-1709: `ThrowIfCancellationRequested()` before each video, so a stop
    /// requested before the run refreshes none, and the pass is not finished.
    #[tokio::test]
    async fn trickplay_task_stops_before_its_first_video_once_asked() {
        let db = test_db().await;
        let video = Uuid::from_u128(0x73);
        seed_item(&db, video, BaseItemKind::Movie).await;
        set_media_type(&db, video, "Video").await;
        set_path(&db, video, "/media/movies/c.mkv").await;
        let trickplay = Arc::new(FakeTrickplay {
            check: Some(ferrofin_traits::trickplay::TrickplayCheck {
                previous_widths: vec![320],
                settings: "new".to_owned(),
            }),
            ..FakeTrickplay::default()
        });
        let task = TrickplayImagesTask::new(
            library_manager_over(db.clone()),
            Arc::new(folder_with(
                LibraryOptions {
                    enable_trickplay_image_extraction: true,
                    ..LibraryOptions::default()
                },
                None,
                "/media/movies",
            )),
            trickplay.clone(),
            Arc::new(FakeStreams::new(Vec::new())),
        );
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(trickplay.refreshed.lock().expect("lock").is_empty());
        assert!(trickplay.checked.lock().expect("lock").is_empty());
        assert!(
            trickplay.finished.lock().expect("lock").is_empty(),
            "the checking pass is not finished"
        );
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    #[rstest::rstest]
    #[tokio::test]
    async fn trickplay_task_refreshes_every_video(#[values(false, true)] begin_fails: bool) {
        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let (v1, v2) = (Uuid::from_u128(0x71), Uuid::from_u128(0x72));
        for v in [v1, v2] {
            seed_item(&db, v, BaseItemKind::Movie).await;
            set_media_type(&db, v, "Video").await;
        }

        // v1 lives in a library with extraction on; v2 outside any library
        // (C# `GetLibraryOptions` → default options, extraction off).
        set_path(&db, v1, "/media/movies/a.mkv").await;
        set_path(&db, v2, "/elsewhere/b.mkv").await;

        // A pass whose settings cannot be read still generates, unchecked.
        let trickplay = Arc::new(FakeTrickplay {
            begin_fails,
            ..FakeTrickplay::default()
        });
        let task = TrickplayImagesTask::new(
            library,
            Arc::new(folder_with(
                LibraryOptions {
                    enable_trickplay_image_extraction: true,
                    ..LibraryOptions::default()
                },
                None,
                "/media/movies",
            )),
            trickplay.clone(),
            Arc::new(FakeStreams::new(Vec::new())),
        );
        assert_eq!(task.key(), "RefreshTrickplayImages");
        assert_eq!(
            task.default_triggers()[0].type_,
            TaskTriggerInfoType::DailyTrigger
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        let mut refreshed = trickplay.refreshed.lock().expect("lock").clone();
        refreshed.sort();
        assert_eq!(refreshed, vec![(v1, true), (v2, false)]);
        assert!(trickplay.checked.lock().expect("lock").is_empty());
        assert!(trickplay.finished.lock().expect("lock").is_empty());
    }

    /// After a settings change every video is checked, and the pass is
    /// recorded only when every one of them came through.
    #[rstest::rstest]
    #[case::all_match(None, 1)]
    #[case::one_unfinished(Some((Uuid::from_u128(0x72), false)), 0)]
    #[case::one_failing(Some((Uuid::from_u128(0x71), true)), 0)]
    #[tokio::test]
    async fn a_checking_pass_is_recorded_only_when_every_video_matches(
        #[case] unmatched: Option<(Uuid, bool)>,
        #[case] recorded: usize,
    ) {
        let db = test_db().await;
        let (v1, v2) = (Uuid::from_u128(0x71), Uuid::from_u128(0x72));
        for (v, path) in [(v1, "/media/movies/a.mkv"), (v2, "/media/movies/b.mkv")] {
            seed_item(&db, v, BaseItemKind::Movie).await;
            set_media_type(&db, v, "Video").await;
            set_path(&db, v, path).await;
        }
        let trickplay = Arc::new(FakeTrickplay {
            check: Some(ferrofin_traits::trickplay::TrickplayCheck {
                previous_widths: vec![320],
                settings: "new".to_owned(),
            }),
            unmatched,
            ..FakeTrickplay::default()
        });
        let task = TrickplayImagesTask::new(
            library_manager_over(db.clone()),
            Arc::new(folder_with(
                LibraryOptions {
                    enable_trickplay_image_extraction: true,
                    ..LibraryOptions::default()
                },
                None,
                "/media/movies",
            )),
            trickplay.clone(),
            Arc::new(FakeStreams::new(Vec::new())),
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        let mut checked = trickplay.checked.lock().expect("lock").clone();
        checked.sort();
        assert_eq!(checked, vec![v1, v2]);
        assert!(trickplay.refreshed.lock().expect("lock").is_empty());
        assert_eq!(trickplay.finished.lock().expect("lock").len(), recorded);
    }

    async fn trickplay_nested_libraries(
        db: &Database,
        directory: &Path,
    ) -> (
        Arc<crate::FerrofinVirtualFolderManager>,
        LibraryOptions,
        Uuid,
        Uuid,
    ) {
        use ferrofin_model::configuration::MediaPathInfo;
        let folders = Arc::new(
            crate::FerrofinVirtualFolderManager::new(directory.join("libraries")).with_item_store(
                Arc::new(crate::FerrofinItemPersistenceService::new(db.clone())),
            ),
        );
        let broad = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: directory.join("media").to_string_lossy().into_owned(),
            }],
            ..Default::default()
        };
        let deep = LibraryOptions {
            path_infos: vec![MediaPathInfo {
                path: directory.join("media/deep").to_string_lossy().into_owned(),
            }],
            enable_trickplay_image_extraction: true,
            ..Default::default()
        };
        std::fs::create_dir_all(directory.join("media/deep")).unwrap();
        folders
            .add_virtual_folder("Broad", Some(CollectionTypeOptions::movies), &broad)
            .await
            .unwrap();
        folders
            .add_virtual_folder("Deep", Some(CollectionTypeOptions::movies), &deep)
            .await
            .unwrap();
        let configured = folders.get_virtual_folders().await.unwrap();
        let id = |name| {
            configured
                .iter()
                .find(|folder| folder.name.as_deref() == Some(name))
                .and_then(|folder| folder.item_id.as_deref())
                .and_then(|id| Uuid::parse_str(id).ok())
                .unwrap()
        };
        (folders, deep, id("Broad"), id("Deep"))
    }

    #[tokio::test]
    async fn trickplay_task_uses_physical_owner_and_deepest_path_and_includes_owned_videos() {
        let db = test_db().await;
        let temp = tempfile::tempdir().unwrap();
        let (folders, _, broad, _) = trickplay_nested_libraries(&db, temp.path()).await;
        let parent_video = Uuid::from_u128(0xC300);
        let extra_video = Uuid::from_u128(0xC301);
        let physical = Uuid::from_u128(0xC302);
        let channel = Uuid::from_u128(0xC303);
        for (id, name) in [
            (parent_video, "Owner"),
            (extra_video, "Owned"),
            (physical, "Physical"),
            (channel, "Channel"),
        ] {
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
            let mut entity = crate::test_support::fetch_item(&db, id).await;
            entity.media_type = Some("Video".to_owned());
            entity.path = Some(
                temp.path()
                    .join(format!("media/deep/{name}.mkv"))
                    .to_string_lossy()
                    .into_owned(),
            );
            if id == extra_video {
                entity.owner_id = Some(guid_to_db(parent_video));
            }
            if id == physical {
                entity.top_parent_id = Some(guid_to_db(broad));
            }
            if id == channel {
                entity.channel_id = Some(Uuid::new_v4().to_string());
            }
            crate::test_support::save_item(&db, &entity).await;
        }
        let manager = Arc::new(FakeTrickplay::default());
        let task = TrickplayImagesTask::new(
            library_manager_over(db),
            folders,
            manager.clone(),
            Arc::new(FakeStreams::new(Vec::new())),
        );
        task.execute(&TaskProgress::default()).await.unwrap();
        let mut calls = manager.refreshed.lock().unwrap().clone();
        calls.sort();
        let mut expected = vec![
            (parent_video, true),
            (extra_video, true),
            (physical, false),
            (channel, true),
        ];
        expected.sort();
        assert_eq!(
            calls, expected,
            "source library videos use physical ownership before deepest paths and include extra_video extras"
        );
    }

    #[tokio::test]
    async fn trickplay_task_rereads_saved_options_between_items() {
        let db = test_db().await;
        let temp = tempfile::tempdir().unwrap();
        let (folders, mut options, _, deep) = trickplay_nested_libraries(&db, temp.path()).await;
        for (id, name) in [
            (Uuid::from_u128(0xC310), "A"),
            (Uuid::from_u128(0xC311), "B"),
        ] {
            seed_named_item(&db, id, BaseItemKind::Movie, name).await;
            let mut entity = crate::test_support::fetch_item(&db, id).await;
            entity.media_type = Some("Video".to_owned());
            entity.top_parent_id = Some(guid_to_db(deep));
            entity.path = Some(
                temp.path()
                    .join(format!("media/deep/{name}.mkv"))
                    .to_string_lossy()
                    .into_owned(),
            );
            crate::test_support::save_item(&db, &entity).await;
        }
        options.enable_trickplay_image_extraction = false;
        let manager = Arc::new(FakeTrickplay {
            after_refresh: Some((folders.clone(), "Deep".to_owned(), options)),
            ..Default::default()
        });
        let task = TrickplayImagesTask::new(
            library_manager_over(db),
            folders,
            manager.clone(),
            Arc::new(FakeStreams::new(Vec::new())),
        );
        task.execute(&TaskProgress::default()).await.unwrap();
        let calls = manager.refreshed.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].1);
        assert!(
            !calls[1].1,
            "a saved disable reaches the next item in the same task"
        );
    }

    // -- Media Segment Scan --------------------------------------------------

    /// A media-segment manager recording which items the providers were run
    /// over. Everything else is unreachable from this task.
    #[derive(Default)]
    struct FakeSegments {
        ran: Mutex<Vec<Uuid>>,
    }

    #[async_trait]
    impl MediaSegmentManager for FakeSegments {
        async fn is_type_supported(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            Ok(true)
        }
        async fn create_segment(
            &self,
            _segment: &ferrofin_model::media_segments::MediaSegmentDto,
            _segment_provider_id: &str,
        ) -> Result<ferrofin_model::media_segments::MediaSegmentDto, ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_segment(&self, _segment_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_segments(&self, _item_id: Uuid) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn delete_provider_segments(
            &self,
            _item_id: Uuid,
            _provider_id: &str,
            _type_filter: Option<ferrofin_model::media_segments::MediaSegmentType>,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_segments(
            &self,
            _item_id: Uuid,
            _type_filter: Option<&[ferrofin_model::media_segments::MediaSegmentType]>,
            _filter_by_provider: bool,
        ) -> Result<Vec<ferrofin_model::media_segments::MediaSegmentDto>, ServiceError> {
            unimplemented!("fake")
        }
        async fn has_segments(&self, _item_id: Uuid) -> Result<bool, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_supported_providers(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_traits::media_segments::MediaSegmentProviderInfo>, ServiceError>
        {
            Ok(Vec::new())
        }
        async fn run_segment_providers(
            &self,
            item_id: Uuid,
            overwrite: bool,
        ) -> Result<usize, ServiceError> {
            assert!(!overwrite, "upstream passes overwrite: false");
            self.ran.lock().expect("lock").push(item_id);
            Ok(1)
        }
    }

    #[tokio::test]
    async fn media_segment_scan_runs_providers_over_local_files_only() {
        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");

        // Two eligible items with a real file, one whose file is missing, and
        // one of an ineligible kind.
        let (present_a, present_b) = (Uuid::from_u128(0xA1), Uuid::from_u128(0xA2));
        for (id, kind, name) in [
            (present_a, BaseItemKind::Movie, "a.mkv"),
            (present_b, BaseItemKind::Episode, "b.mkv"),
        ] {
            seed_item(&db, id, kind).await;
            set_media_type(&db, id, "Video").await;
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, id, &path.to_string_lossy()).await;
        }
        let missing = Uuid::from_u128(0xA3);
        seed_item(&db, missing, BaseItemKind::Movie).await;
        set_media_type(&db, missing, "Video").await;
        set_path(&db, missing, &dir.path().join("gone.mkv").to_string_lossy()).await;
        let series = Uuid::from_u128(0xA4);
        seed_item(&db, series, BaseItemKind::Series).await;
        // An alternate version is handed over (`IncludeOwnedItems = true`);
        // a directory — a disc rip — is not (`File.Exists` is false for it).
        let alternate = Uuid::from_u128(0xA5);
        seed_item(&db, alternate, BaseItemKind::Movie).await;
        set_media_type(&db, alternate, "Video").await;
        let alternate_path = dir.path().join("a - 1080p.mkv");
        std::fs::write(&alternate_path, b"x").expect("write");
        let mut row = crate::test_support::fetch_item(&db, alternate).await;
        row.path = Some(alternate_path.to_string_lossy().into_owned());
        row.owner_id = Some(guid_to_db(present_a));
        row.primary_version_id = Some(guid_to_db(present_a));
        crate::test_support::save_item(&db, &row).await;
        let rip = Uuid::from_u128(0xA6);
        seed_item(&db, rip, BaseItemKind::Movie).await;
        set_media_type(&db, rip, "Video").await;
        let rip_path = dir.path().join("Rip (2001)");
        std::fs::create_dir_all(rip_path.join("VIDEO_TS")).expect("rip");
        set_path(&db, rip, &rip_path.to_string_lossy()).await;

        let segments = Arc::new(FakeSegments::default());
        let task = MediaSegmentExtractionTask::new(library, segments.clone());

        assert_eq!(task.key(), "TaskExtractMediaSegments");
        assert_eq!(task.name(), "TaskExtractMediaSegments");
        assert_eq!(task.category(), "TasksLibraryCategory");
        assert_eq!(task.description(), "TaskExtractMediaSegmentsDescription");
        let triggers = task.default_triggers();
        assert_eq!(triggers.len(), 1);
        assert_eq!(triggers[0].type_, TaskTriggerInfoType::IntervalTrigger);
        // 12 hours, matching the oracle's `IntervalTicks`.
        assert_eq!(triggers[0].interval_ticks, Some(432_000_000_000));

        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("run");

        let mut ran = segments.ran.lock().expect("lock").clone();
        ran.sort();
        let mut expected = vec![present_a, present_b, alternate];
        expected.sort();
        assert_eq!(
            ran, expected,
            "only items with a local file are handed over"
        );
        assert!((progress.current() - 100.0).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn media_segment_scan_pages_past_the_first_page() {
        // The page size is 100; a fixture smaller than that never exercises the
        // `start_index` walk, which is exactly where an off-by-one hides.
        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shared.mkv");
        std::fs::write(&path, b"x").expect("write");

        let count = usize::try_from(PAGE_SIZE).expect("page size") + 37;
        for n in 0..count {
            let id = Uuid::from_u128(0x1000 + n as u128);
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_media_type(&db, id, "Video").await;
            set_path(&db, id, &path.to_string_lossy()).await;
        }
        // A virtual item (an episode the series has but the disk does not) must
        // not be handed over even though it matches on kind and media type.
        let virtual_id = Uuid::from_u128(0x2000);
        crate::test_support::seed_episode(&db, virtual_id, "series-key", 1, 1, true, None).await;
        set_media_type(&db, virtual_id, "Video").await;
        set_path(&db, virtual_id, &path.to_string_lossy()).await;

        let segments = Arc::new(FakeSegments::default());
        let task = MediaSegmentExtractionTask::new(library, segments.clone());
        task.execute(&TaskProgress::default()).await.expect("run");

        let ran = segments.ran.lock().expect("lock").clone();
        assert_eq!(ran.len(), count, "every page was walked");
        assert!(!ran.contains(&virtual_id), "virtual items are skipped");
    }

    // -- Refresh People ------------------------------------------------------

    #[tokio::test]
    async fn people_validation_dedupes_and_removes_orphans() {
        use ferrofin_traits::providers::MetadataRefreshMode::FullRefresh;
        let db = test_db().await;
        let item = Uuid::from_u128(0x81);
        seed_item(&db, item, BaseItemKind::Movie).await;

        let insert_person = |id: Uuid, name: &str| {
            let db = db.clone();
            let name = name.to_owned();
            async move {
                sql::query(
                    r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType") VALUES (?1, ?2, 'Actor')"#,
                )
                .bind(guid_to_db(id))
                .bind(name)
                .execute(db.writer())
                .await
                .expect("person");
            }
        };
        let (keep, dup, orphan) = (
            Uuid::from_u128(0x91),
            Uuid::from_u128(0x92),
            Uuid::from_u128(0x93),
        );
        insert_person(keep, "John Smith").await;
        insert_person(dup, "John Smith").await;
        insert_person(orphan, "Ghost").await;
        // The duplicate person carries the only item link.
        sql::query(
            r#"INSERT INTO "PeopleBaseItemMap" ("ItemId", "PeopleId", "Role") VALUES (?1, ?2, 'Hero')"#,
        )
        .bind(guid_to_db(item))
        .bind(guid_to_db(dup))
        .execute(db.writer())
        .await
        .expect("map");

        // A person item backing "John Smith" (kept + refreshed, no overview)
        // and one for a name with no people row (deleted).
        let (person_item, dead_item) = (Uuid::from_u128(0xA1), Uuid::from_u128(0xA2));
        seed_named_item(&db, person_item, BaseItemKind::Person, "John Smith").await;
        seed_named_item(&db, dead_item, BaseItemKind::Person, "Gone").await;

        // A person already refreshed with everything it needs: left alone.
        let complete = Uuid::from_u128(0xA3);
        seed_named_item(&db, complete, BaseItemKind::Person, "John Smith").await;
        crate::item_persistence_service::seed_refreshed_overview(
            &db,
            complete,
            "2026-09-01 00:00:00.0000000",
            "Bio.",
        )
        .await;
        crate::item_persistence_service::seed_primary_image(
            &db,
            Uuid::from_u128(0xA4),
            complete,
            "/p.jpg",
        )
        .await;

        let providers = Arc::new(RecordingProviders::default());
        let task = unwired_people_task(&db, providers.clone());
        assert_eq!(task.key(), "RefreshPeople");
        task.execute(&TaskProgress::default()).await.expect("run");

        let people: Vec<(String, String)> = sql::query_as(r#"SELECT "Id", "Name" FROM "Peoples""#)
            .fetch_all(db.pool())
            .await
            .expect("people");
        assert_eq!(people.len(), 1, "dup merged, orphan removed");
        assert_eq!(people[0].0, guid_to_db(keep), "lowest id survives");

        let mapped: Vec<String> =
            sql::query_scalar(r#"SELECT "PeopleId" FROM "PeopleBaseItemMap""#)
                .fetch_all(db.pool())
                .await
                .expect("map");
        assert_eq!(mapped, vec![guid_to_db(keep)], "link re-pointed");

        let person_items: Vec<String> = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Type" = 'MediaBrowser.Controller.Entities.Person'"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("items");
        assert_eq!(
            person_items,
            vec![guid_to_db(person_item), guid_to_db(complete)],
            "dead item removed"
        );

        // `PeopleValidator` refreshes the never-refreshed person with the
        // default options (its first refresh runs the providers); the
        // image/overview pass then asks a full refresh of both halves it
        // still lacks (the fake stamps nothing). The complete, recently
        // refreshed person is refreshed by neither.
        let refreshed = providers.refreshed.lock().expect("lock").clone();
        let modes: Vec<(Uuid, _, _)> = refreshed
            .iter()
            .map(|(id, o)| (*id, o.metadata_refresh_mode, o.image_refresh_mode))
            .collect();
        assert_eq!(
            modes,
            vec![
                (
                    person_item,
                    ferrofin_traits::providers::MetadataRefreshMode::Default,
                    ferrofin_traits::providers::MetadataRefreshMode::Default
                ),
                (person_item, FullRefresh, FullRefresh),
            ],
        );
    }

    /// Three rows of one person become the one with the lowest id, whichever was
    /// stored first, and it has the credits of all three.
    #[tokio::test]
    async fn duplicate_people_merge_into_the_lowest_id() {
        let db = test_db().await;
        let (film, show) = (Uuid::from_u128(0x81), Uuid::from_u128(0x82));
        seed_item(&db, film, BaseItemKind::Movie).await;
        seed_item(&db, show, BaseItemKind::Series).await;
        let [first, second, third] = [0x91, 0x92, 0x93].map(Uuid::from_u128);
        for (item, person) in [(film, third), (film, first), (show, second)] {
            crate::people_repository::seed_credit(&db, item, person, "John Roe").await;
        }
        unwired_people_task(&db, Arc::new(RecordingProviders::default()))
            .dedupe_and_orphans(&TaskProgress::default())
            .await
            .expect("merge");
        let credits = sorted_rows(
            &db,
            r#"SELECT "ItemId", "PeopleId" FROM "PeopleBaseItemMap""#,
        )
        .await;
        let credit = |item| {
            let ids = [("ItemId", item), ("PeopleId", first)];
            BTreeMap::from(
                ids.map(|(column, id)| (column.to_owned(), format!("{:?}", guid_to_db(id)))),
            )
        };
        assert_eq!(credits, [credit(film), credit(show)]);
        assert_eq!(crate::people_repository::people_row_count(&db).await, 1);
    }

    /// gl-1709: `ExecuteAsync` opens with `ThrowIfCancellationRequested()`, so
    /// a stop requested before the run hands no item over and is stopped.
    #[tokio::test]
    async fn media_segment_extraction_stops_before_it_starts_once_asked() {
        let db = test_db().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let item = Uuid::from_u128(0xA7);
        seed_item(&db, item, BaseItemKind::Movie).await;
        set_media_type(&db, item, "Video").await;
        let path = dir.path().join("a.mkv");
        std::fs::write(&path, b"x").expect("write");
        set_path(&db, item, &path.to_string_lossy()).await;
        let segments = Arc::new(FakeSegments::default());
        let task =
            MediaSegmentExtractionTask::new(library_manager_over(db.clone()), segments.clone());
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(segments.ran.lock().expect("lock").is_empty());
        assert!(
            progress.reported().is_none(),
            "stopped before its 0 % report"
        );
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    /// gl-1709: each of upstream's merge writes takes the run's token, and
    /// each person's refresh is preceded by `ThrowIfCancellationRequested()`,
    /// so a stop requested before the run merges no duplicate, refreshes no
    /// person, and is stopped.
    #[tokio::test]
    async fn people_validation_stops_before_its_first_duplicate_once_asked() {
        let db = test_db().await;
        let person = Uuid::from_u128(0xC4);
        seed_named_item(&db, person, BaseItemKind::Person, "John Roe").await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xC5), "John Roe", "Actor")
            .await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xC6), "John Roe", "Actor")
            .await;
        let providers = Arc::new(RecordingProviders::default());
        let task = PeopleValidationTask::new(
            db.clone(),
            providers.clone(),
            library_manager_over(db.clone()),
            crate::people_repository::FerrofinPeopleRepository::new(db.clone()),
        );
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert_eq!(
            crate::people_repository::people_row_count(&db).await,
            2,
            "no duplicate is merged"
        );
        assert!(providers.refreshed.lock().expect("lock").is_empty());
        assert!(progress.reported().is_none(), "no phase after it reports");
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    /// gl-1709: the orphan sweep's delete takes the token upstream, so a run
    /// stopped with no duplicate to merge leaves an orphaned `Peoples` row.
    #[tokio::test]
    async fn people_validation_stops_before_its_orphan_sweep_once_asked() {
        let db = test_db().await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xCA), "Orphan", "Actor")
            .await;
        let providers = Arc::new(RecordingProviders::default());
        let task = unwired_people_task(&db, providers);
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert_eq!(
            crate::people_repository::people_row_count(&db).await,
            1,
            "the orphan is not swept"
        );
        assert!(progress.was_stopped(), "recorded Cancelled");
    }

    /// gl-1709: a stop arriving during the run ends it before the next
    /// person, and the phases after it do not run: the new people are
    /// refreshed one at a time, the image pass never starts, and the run is
    /// stopped short of 66 %.
    #[tokio::test]
    async fn people_validation_stops_between_people_and_skips_the_later_phases() {
        let db = test_db().await;
        let movie = Uuid::from_u128(0xC9);
        seed_item(&db, movie, BaseItemKind::Movie).await;
        for (id, name) in [(0xC7, "Ann Lee"), (0xC8, "Bob Ray")] {
            seed_named_item(&db, Uuid::from_u128(id), BaseItemKind::Person, name).await;
            // A credit on an item keeps the person through validation.
            crate::people_repository::seed_credit(&db, movie, Uuid::from_u128(id + 0x10), name)
                .await;
        }
        let progress = TaskProgress::default();
        let providers = Arc::new(RecordingProviders {
            stop: Some(progress.cancel_token().clone()),
            ..RecordingProviders::default()
        });
        let task = unwired_people_task(&db, providers.clone());
        task.execute(&progress).await.expect("run");
        assert_eq!(
            providers.refreshed.lock().expect("lock").len(),
            1,
            "the second person is never reached"
        );
        assert!(progress.was_stopped(), "recorded Cancelled");
        assert!(progress.current() < 66.0, "{}", progress.current());
    }

    /// `PeopleValidationTask.ExecuteAsync` returns at once while a library
    /// scan runs (`IsScanRunning`): its de-duplication and person refreshes
    /// are heavy writes that would contend with the scan's. The skipped run
    /// still succeeds, so the task records `Completed`.
    #[tokio::test]
    async fn people_validation_skips_while_a_library_scan_runs() {
        let db = test_db().await;
        let person = Uuid::from_u128(0xC1);
        seed_named_item(&db, person, BaseItemKind::Person, "Jane Doe").await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xC2), "Jane Doe", "Actor")
            .await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xC3), "Jane Doe", "Actor")
            .await;
        let providers = Arc::new(RecordingProviders::default());
        let task = PeopleValidationTask::new(
            db.clone(),
            providers.clone(),
            crate::test_support::library_manager_mid_scan(db.clone()).await,
            crate::people_repository::FerrofinPeopleRepository::new(db.clone()),
        );
        let progress = TaskProgress::default();
        task.execute(&progress).await.expect("skip is Ok");

        assert_eq!(
            crate::people_repository::people_row_count(&db).await,
            2,
            "the duplicate is not merged during a scan"
        );
        assert!(
            providers.refreshed.lock().expect("lock").is_empty(),
            "no person is refreshed during a scan"
        );
        assert!(progress.current().abs() < f64::EPSILON, "nothing ran");
    }

    /// The image/overview pass fetches only the half a person lacks: a
    /// person with an overview but no image asks a `FullRefresh` of its
    /// images and `ValidationOnly` of its metadata.
    #[tokio::test]
    async fn the_people_image_pass_fetches_only_the_missing_half() {
        use ferrofin_traits::providers::MetadataRefreshMode::{FullRefresh, ValidationOnly};
        let db = test_db().await;
        let person = Uuid::from_u128(0xB1);
        seed_named_item(&db, person, BaseItemKind::Person, "Jane Doe").await;
        crate::people_repository::seed_people_row(&db, Uuid::from_u128(0xB2), "Jane Doe", "Actor")
            .await;
        crate::item_persistence_service::seed_refreshed_overview(
            &db,
            person,
            "2020-01-01 00:00:00.0000000",
            "Bio.",
        )
        .await;
        let providers = Arc::new(RecordingProviders::default());
        let task = unwired_people_task(&db, providers.clone());
        task.refresh_new_person_items(&TaskProgress::default(), 0.0, 1.0)
            .await
            .expect("new people");
        assert!(
            providers.refreshed.lock().expect("lock").is_empty(),
            "an already-refreshed person is not new"
        );
        task.refresh_person_items(&TaskProgress::default(), 0.0, 1.0)
            .await
            .expect("image pass");
        let refreshed = providers.refreshed.lock().expect("lock").clone();
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].0, person);
        assert_eq!(refreshed[0].1.metadata_refresh_mode, ValidationOnly);
        assert_eq!(refreshed[0].1.image_refresh_mode, FullRefresh);
    }

    /// `PeopleValidator.Run` and `RefreshPersonAsync` log a person's failed
    /// refresh and go on to the next, so the people sorted after a failing
    /// one (here the two lowest ids, first in both passes) still refresh.
    /// Only a pass's first failure is an error, so the log does not grow
    /// with the library.
    #[tokio::test]
    async fn a_failing_person_does_not_stop_the_people_after_it() {
        let db = test_db().await;
        let people = [0xE1, 0xE2, 0xE3].map(Uuid::from_u128);
        for (id, name) in people.iter().zip(["Ann", "Bob", "Cy"]) {
            seed_named_item(&db, *id, BaseItemKind::Person, name).await;
        }
        let providers = Arc::new(RecordingProviders {
            failing: people[..2].to_vec(),
            ..RecordingProviders::default()
        });
        let task = unwired_people_task(&db, providers.clone());
        let logs = crate::test_support::CapturedLogs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .finish(),
        );

        task.refresh_new_person_items(&TaskProgress::default(), 0.0, 1.0)
            .await
            .expect("new people");
        task.refresh_person_items(&TaskProgress::default(), 0.0, 1.0)
            .await
            .expect("image pass");

        let refreshed: Vec<Uuid> = providers
            .refreshed
            .lock()
            .expect("lock")
            .iter()
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(
            refreshed,
            [people, people].concat(),
            "both passes reach every person"
        );
        let text = logs.text();
        let failures = |level: &str| {
            text.lines()
                .filter(|line| line.contains(level) && line.contains("error refreshing person"))
                .count()
        };
        assert_eq!((failures(" ERROR "), failures(" DEBUG ")), (2, 2), "{text}");
    }

    /// The task over a people repository with no identity seam: a credit
    /// derives no id, so only names say which items it calls for.
    fn unwired_people_task(
        db: &Database,
        providers: Arc<RecordingProviders>,
    ) -> PeopleValidationTask {
        PeopleValidationTask::new(
            db.clone(),
            providers,
            crate::test_support::library_manager_over(db.clone()),
            crate::people_repository::FerrofinPeopleRepository::new(db.clone()),
        )
    }

    /// A Refresh People run over a wired identity seam, the production shape.
    struct PeopleRun {
        db: Database,
        providers: Arc<RecordingProviders>,
        task: PeopleValidationTask,
        people_root: tempfile::TempDir,
    }

    impl PeopleRun {
        async fn new() -> Self {
            let db = test_db().await;
            let people_root = tempfile::tempdir().expect("people root");
            let people = crate::people_repository::FerrofinPeopleRepository::new(db.clone())
                .with_identity(Self::mode(), Self::root(&people_root));
            let providers = Arc::new(RecordingProviders::default());
            let task = PeopleValidationTask::new(
                db.clone(),
                providers.clone(),
                crate::test_support::library_manager_over(db.clone()),
                people,
            );
            Self {
                db,
                providers,
                task,
                people_root,
            }
        }

        fn mode() -> crate::item_type_lookup::IdDerivation {
            crate::item_type_lookup::IdDerivation::Jellyfin {
                program_data_path: None,
            }
        }

        fn root(people_root: &tempfile::TempDir) -> String {
            people_root.path().to_string_lossy().into_owned()
        }

        /// The id `name`'s credit calls for.
        fn id_of(&self, name: &str) -> Uuid {
            crate::item_type_lookup::person_item_id(
                &Self::mode(),
                &Self::root(&self.people_root),
                name,
            )
            .expect("person id")
        }

        /// A movie crediting `names`, none of them with an item.
        async fn credit(&self, movie: u128, names: &[&str]) {
            let item = Uuid::from_u128(movie);
            seed_item(&self.db, item, BaseItemKind::Movie).await;
            for (offset, name) in (1u128..).zip(names) {
                let credit = Uuid::from_u128(movie + offset);
                crate::people_repository::seed_credit(&self.db, item, credit, name).await;
            }
        }

        async fn run(&self) {
            self.task
                .execute(&TaskProgress::default())
                .await
                .expect("run");
        }

        /// The names of the stored `Person` rows, sorted.
        async fn names(&self) -> Vec<String> {
            crate::people_repository::person_names(&self.db).await
        }

        fn refreshed(&self) -> Vec<Uuid> {
            let refreshed = self.providers.refreshed.lock().expect("lock");
            refreshed.iter().map(|(id, _)| *id).collect()
        }

        /// As a refresh that finds everything leaves `id`.
        async fn mark_refreshed(&self, id: Uuid) {
            crate::item_persistence_service::seed_refreshed_overview(
                &self.db,
                id,
                &datetime_to_db(Utc::now()),
                "Bio.",
            )
            .await;
        }
    }

    /// `PeopleValidator.Run`: "A person somebody locked is theirs, not ours,
    /// however little the library still credits them." The unlocked orphan
    /// beside it still goes.
    #[tokio::test]
    async fn refresh_people_keeps_a_locked_person_nothing_credits() {
        let run = PeopleRun::new().await;
        let (locked, orphan) = (Uuid::from_u128(0xD1), Uuid::from_u128(0xD2));
        seed_named_item(&run.db, locked, BaseItemKind::Person, "Locked Lena").await;
        seed_named_item(&run.db, orphan, BaseItemKind::Person, "Orphan Otto").await;
        crate::people_repository::lock_item(&run.db, locked).await;

        run.run().await;

        assert_eq!(run.names().await, ["Locked Lena"]);
    }

    /// The credit still says `AURORA`; a provider renamed the item it made.
    /// The item is the credit's by id, so nothing is deleted or created. The
    /// name-keyed sweep deleted it, and the next people write made it again.
    #[tokio::test]
    async fn refresh_people_keeps_a_person_renamed_away_from_their_credit() {
        let run = PeopleRun::new().await;
        run.credit(0xE0, &["AURORA"]).await;
        let id = run.id_of("AURORA");
        seed_named_item(&run.db, id, BaseItemKind::Person, "Aurora Aksnes").await;
        run.mark_refreshed(id).await;

        run.run().await;

        assert_eq!(run.names().await, ["Aurora Aksnes"]);
    }

    /// `GetOrCreatePerson` for a credit with no item: the row the people write
    /// makes, its folder, and one first refresh with the default options. The
    /// next run has nothing to do, so a refreshed person costs no more
    /// requests.
    #[tokio::test]
    async fn refresh_people_creates_an_item_for_a_credit_with_none() {
        use ferrofin_traits::providers::MetadataRefreshMode::Default as DefaultMode;
        let run = PeopleRun::new().await;
        run.credit(0xF0, &["Wanted Person"]).await;
        let id = run.id_of("Wanted Person");

        run.run().await;

        assert_eq!(run.names().await, ["Wanted Person"]);
        let row = crate::test_support::item_repository_over(run.db.clone())
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("the credit's item exists");
        assert_eq!(row.clean_name.as_deref(), Some("wanted person"));
        assert_eq!(row.sort_name.as_deref(), Some("Wanted Person"));
        assert_eq!(
            row.presentation_unique_key.as_deref(),
            Some("Person-Wanted Person")
        );
        let path = row.path.expect("the row has its metadata path");
        assert!(Path::new(&path).is_dir(), "{path} is created");
        let first = run.providers.refreshed.lock().expect("lock")[0].clone();
        assert_eq!(first.0, id);
        assert_eq!(first.1.metadata_refresh_mode, DefaultMode);

        run.mark_refreshed(id).await;
        crate::item_persistence_service::seed_primary_image(
            &run.db,
            Uuid::from_u128(0xF9),
            id,
            "/p.jpg",
        )
        .await;
        run.providers.refreshed.lock().expect("lock").clear();
        run.run().await;
        assert_eq!(run.names().await, ["Wanted Person"]);
        assert_eq!(
            run.refreshed(),
            Vec::<Uuid>::new(),
            "a refreshed person costs nothing more"
        );
    }

    /// Spellings sharing a clean name are two people, as `GetPerson` reads
    /// them (gl-1079): a library an earlier Ferrofin scanned kept the second
    /// spelling on the first one's item, and the run gives it an item of its
    /// own, refreshed with the providers like any new person.
    #[tokio::test]
    async fn refresh_people_gives_a_second_spelling_an_item_of_its_own() {
        let run = PeopleRun::new().await;
        run.credit(0xA10, &["H Jon Benjamin", "H. Jon Benjamin"])
            .await;
        let first = run.id_of("H. Jon Benjamin");
        seed_named_item(&run.db, first, BaseItemKind::Person, "H. Jon Benjamin").await;
        crate::test_support::set_clean_name(&run.db, first, "H. Jon Benjamin").await;
        run.mark_refreshed(first).await;

        run.run().await;

        assert_eq!(run.names().await, ["H Jon Benjamin", "H. Jon Benjamin"]);
        let refreshed = run.refreshed();
        assert_eq!(refreshed.first(), Some(&run.id_of("H Jon Benjamin")));
        assert!(!refreshed.contains(&first), "{refreshed:?}");
    }

    /// An item whose id is not the derived one, as in a database whose metadata
    /// moved: its exact-name credit keeps it, and no second item is made for
    /// the credit, which would refresh every person of such a library. It is
    /// the item the person reads open, too.
    #[tokio::test]
    async fn refresh_people_keeps_a_credited_name_under_another_id() {
        use ferrofin_traits::persistence::PeopleRepository as _;
        let run = PeopleRun::new().await;
        run.credit(0xA20, &["Moved Mary"]).await;
        let moved = Uuid::from_u128(0xA2F);
        seed_named_item(&run.db, moved, BaseItemKind::Person, "Moved Mary").await;
        crate::test_support::set_clean_name(&run.db, moved, "Moved Mary").await;
        run.mark_refreshed(moved).await;

        run.run().await;

        assert_eq!(run.names().await, ["Moved Mary"]);
        assert_ne!(moved, run.id_of("Moved Mary"));
        assert_eq!(
            run.refreshed(),
            Vec::<Uuid>::new(),
            "nothing new to refresh"
        );
        let people = crate::people_repository::FerrofinPeopleRepository::new(run.db.clone())
            .with_identity(PeopleRun::mode(), PeopleRun::root(&run.people_root));
        assert_eq!(
            people
                .find_person_item_ids(&["Moved Mary".to_owned()])
                .await
                .expect("read"),
            [Some(moved)]
        );
    }

    /// A [`ProviderManager`] fake recording `refresh_single_item` calls; the
    /// refresh of an item in `failing` errors, as a store write would.
    #[derive(Default)]
    struct RecordingProviders {
        refreshed: Mutex<Vec<(Uuid, MetadataRefreshOptions)>>,
        failing: Vec<Uuid>,
        /// A run token this fake cancels after its first refresh, as a stop
        /// arriving during the run.
        stop: Option<crate::ScanCancel>,
    }

    #[async_trait]
    impl ProviderManager for RecordingProviders {
        async fn queue_refresh(
            &self,
            _item_id: Uuid,
            _options: &MetadataRefreshOptions,
            _priority: ferrofin_traits::providers::RefreshPriority,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn refresh_full_item(
            &self,
            _item_id: Uuid,
            _options: &MetadataRefreshOptions,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn refresh_single_item(
            &self,
            item_id: Uuid,
            options: &MetadataRefreshOptions,
        ) -> Result<ferrofin_traits::providers::ItemUpdateType, ServiceError> {
            self.refreshed
                .lock()
                .expect("lock")
                .push((item_id, options.clone()));
            if let Some(stop) = &self.stop {
                stop.cancel();
            }
            if self.failing.contains(&item_id) {
                return Err(ServiceError::backend("disk I/O error"));
            }
            Ok(ferrofin_traits::providers::ItemUpdateType::default())
        }
        async fn save_image_from_url(
            &self,
            _item_id: Uuid,
            _url: &str,
            _image_type: ferrofin_model::entities::ImageType,
            _image_index: Option<i32>,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn save_image(
            &self,
            _item_id: Uuid,
            _content: &[u8],
            _mime_type: &str,
            _image_type: ferrofin_model::entities::ImageType,
            _image_index: Option<i32>,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_available_remote_images(
            &self,
            _item_id: Uuid,
            _query: &ferrofin_model::providers::RemoteImageQuery,
        ) -> Result<Vec<ferrofin_model::providers::RemoteImageInfo>, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_remote_image_provider_info(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::providers::ImageProviderInfo>, ServiceError> {
            unimplemented!("fake")
        }
        async fn save_metadata(
            &self,
            _item_id: Uuid,
            _update_type: ferrofin_traits::providers::ItemUpdateType,
        ) -> Result<(), ServiceError> {
            unimplemented!("fake")
        }
        async fn get_external_id_infos(
            &self,
            _item_id: Uuid,
        ) -> Result<Vec<ferrofin_model::providers::ExternalIdInfo>, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_all_metadata_plugins(
            &self,
        ) -> Result<Vec<ferrofin_model::configuration::MetadataPluginSummary>, ServiceError>
        {
            unimplemented!("fake")
        }
        async fn get_metadata_options(
            &self,
            _item_id: Uuid,
        ) -> Result<ferrofin_model::configuration::MetadataOptions, ServiceError> {
            unimplemented!("fake")
        }
        async fn get_refresh_queue(&self) -> Result<Vec<Uuid>, ServiceError> {
            unimplemented!("fake")
        }
    }

    // -- Keyframe Extractor --------------------------------------------------

    #[tokio::test]
    async fn keyframe_task_skips_extracted_items_and_survives_probe_failure() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library = library_manager_over(db.clone());
        let keyframes: Arc<dyn KeyframeRepository> =
            Arc::new(crate::FerrofinKeyframeRepository::new(db.clone()));

        let (done, fresh) = (Uuid::from_u128(0xB1), Uuid::from_u128(0xB2));
        for (id, name) in [(done, "done.mkv"), (fresh, "fresh.mkv")] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            // The task asks for video items only.
            set_media_type(&db, id, "Video").await;
            let path = media.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, id, &path.to_string_lossy()).await;
        }
        let existing = KeyframeDataEntity {
            item_id: guid_to_db(done),
            keyframe_ticks: Some("[1,2,3]".to_owned()),
            total_duration: 42,
        };
        keyframes
            .save_keyframe_data(done, &existing)
            .await
            .expect("seed keyframes");

        // A probe that finds nothing, behind the repository cache: the
        // extracted item is served from its row, the new one reaches the
        // probe, and an empty answer must not fail the task.
        let log = Arc::new(Mutex::new(Vec::new()));
        let probe = crate::keyframe_extractors::CachedKeyframeExtractor::new(
            Arc::clone(&keyframes),
            Arc::new(LoggingExtractor {
                name: "probe",
                metadata_based: false,
                answers_for: ".none",
                log: Arc::clone(&log),
            }),
            "probe",
        );
        let task = KeyframeExtractionTask::with_extractors(library, vec![Arc::new(probe)]);
        assert_eq!(task.key(), "KeyframeExtraction");
        let default_triggers = task.default_triggers();
        assert!(default_triggers.is_empty(), "{default_triggers:?}");
        task.execute(&TaskProgress::default()).await.expect("run");

        assert_eq!(*log.lock().expect("log"), ["probe:fresh.mkv"]);
        // The pre-extracted item is untouched.
        let kept = keyframes.get_keyframe_data(done).await.expect("kept");
        assert_eq!(kept[0].total_duration, 42);
        assert_eq!(kept[0].keyframe_ticks.as_deref(), Some("[1,2,3]"));
        // The failed probe stored nothing for the new item.
        let keyframe_data = keyframes.get_keyframe_data(fresh).await.expect("read");
        assert!(keyframe_data.is_empty(), "{keyframe_data:?}");
    }

    /// `ThrowIfCancellationRequested` before each video: a stop requested
    /// while one is extracted ends the run before the next, as stopped.
    #[tokio::test]
    async fn keyframe_task_stops_before_the_next_video_once_asked() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        for (id, name) in [
            (Uuid::from_u128(0xB6), "one.mkv"),
            (Uuid::from_u128(0xB7), "two.mkv"),
        ] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_media_type(&db, id, "Video").await;
            let path = media.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, id, &path.to_string_lossy()).await;
        }
        let progress = TaskProgress::default();
        let extracted = Arc::new(Mutex::new(Vec::new()));
        let task = KeyframeExtractionTask::with_extractors(
            library_manager_over(db.clone()),
            vec![Arc::new(StoppingExtractor {
                stop: progress.cancel_token().clone(),
                extracted: Arc::clone(&extracted),
            })],
        );
        task.execute(&progress).await.expect("run");
        assert_eq!(
            extracted.lock().expect("log").len(),
            1,
            "the second video is never reached"
        );
        assert!(progress.was_stopped(), "the run is recorded Cancelled");
    }

    /// A keyframe extractor that asks its run to stop as it extracts.
    struct StoppingExtractor {
        stop: crate::ScanCancel,
        extracted: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl KeyframeExtractor for StoppingExtractor {
        fn is_metadata_based(&self) -> bool {
            false
        }

        async fn try_extract_keyframes(
            &self,
            _item_id: Uuid,
            file_path: &str,
        ) -> Option<ferrofin_keyframes::keyframe_data::KeyframeData> {
            self.extracted
                .lock()
                .expect("log")
                .push(file_path.to_owned());
            self.stop.cancel();
            None
        }
    }

    /// A keyframe extractor that logs `name:file` for each call and answers
    /// for files ending in `answers_for`.
    struct LoggingExtractor {
        name: &'static str,
        metadata_based: bool,
        answers_for: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl KeyframeExtractor for LoggingExtractor {
        fn is_metadata_based(&self) -> bool {
            self.metadata_based
        }

        async fn try_extract_keyframes(
            &self,
            _item_id: Uuid,
            file_path: &str,
        ) -> Option<ferrofin_keyframes::keyframe_data::KeyframeData> {
            let file = Path::new(file_path)
                .file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned());
            self.log
                .lock()
                .expect("log")
                .push(format!("{}:{file}", self.name));
            file.ends_with(self.answers_for)
                .then(|| ferrofin_keyframes::keyframe_data::KeyframeData::new(10, vec![0]))
        }
    }

    #[tokio::test]
    async fn keyframe_task_tries_metadata_extractors_first_and_stops_at_the_first_answer() {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library = library_manager_over(db.clone());
        let (mkv, mp4, gone) = (
            Uuid::from_u128(0xB3),
            Uuid::from_u128(0xB4),
            Uuid::from_u128(0xB5),
        );
        for (id, name) in [(mkv, "a.mkv"), (mp4, "b.mp4")] {
            seed_item(&db, id, BaseItemKind::Movie).await;
            set_media_type(&db, id, "Video").await;
            let path = media.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, id, &path.to_string_lossy()).await;
        }
        // A video whose file is gone: the task finds it and skips it.
        seed_item(&db, gone, BaseItemKind::Episode).await;
        set_media_type(&db, gone, "Video").await;
        set_path(&db, gone, &media.path().join("gone.mkv").to_string_lossy()).await;
        // A disc rip's folder: `File.Exists` is false for a directory, so it
        // is skipped too.
        let rip = Uuid::from_u128(0xB8);
        let rip_dir = media.path().join("rip.mkv");
        std::fs::create_dir(&rip_dir).expect("rip folder");
        seed_item(&db, rip, BaseItemKind::Movie).await;
        set_media_type(&db, rip, "Video").await;
        set_path(&db, rip, &rip_dir.to_string_lossy()).await;

        let log = Arc::new(Mutex::new(Vec::new()));
        // Registered ffprobe first, as upstream registers them.
        let task = KeyframeExtractionTask::with_extractors(
            library,
            vec![
                Arc::new(LoggingExtractor {
                    name: "ffprobe",
                    metadata_based: false,
                    answers_for: "",
                    log: Arc::clone(&log),
                }),
                Arc::new(LoggingExtractor {
                    name: "matroska",
                    metadata_based: true,
                    answers_for: ".mkv",
                    log: Arc::clone(&log),
                }),
            ],
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        let mut calls = log.lock().expect("log").clone();
        calls.sort();
        // The Matroska extractor answers for the `.mkv`, so ffprobe never sees
        // it; the `.mp4` falls through to ffprobe; the missing file and the
        // rip's folder are skipped.
        assert_eq!(calls, ["ffprobe:b.mp4", "matroska:a.mkv", "matroska:b.mp4"]);
    }

    /// `KeyframeExtractionScheduledTask` queries with `IncludeOwnedItems`: a
    /// movie's alternate version gets keyframes too, not only its primary.
    #[tokio::test]
    async fn keyframe_task_extracts_alternate_versions_too() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let (primary, alternate) = (Uuid::from_u128(0xC1), Uuid::from_u128(0xC2));
        // A movie row over a real file of that name, written here.
        let movie = |id: Uuid, name: &str, version_of: Option<Uuid>| {
            let path = media.path().join(name);
            std::fs::write(&path, b"x").expect("write");
            BaseItemEntity {
                id: guid_to_db(id),
                type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                    .expect("Movie has a stored type")
                    .to_owned(),
                name: Some(name.to_owned()),
                path: Some(path.to_string_lossy().into_owned()),
                media_type: Some("Video".to_owned()),
                // A local alternate version is owned by its primary.
                owner_id: version_of.map(guid_to_db),
                primary_version_id: version_of.map(guid_to_db),
                ..BaseItemEntity::default()
            }
        };
        crate::FerrofinItemPersistenceService::new(db.clone())
            .save_items(&[
                movie(primary, "Heat.mkv", None),
                movie(alternate, "Heat - 2160p.mkv", Some(primary)),
            ])
            .await
            .expect("seed the versions");

        // An extractor that answers for every file, so the log shows which
        // items the task's query reached.
        let log = Arc::new(Mutex::new(Vec::new()));
        let task = KeyframeExtractionTask::with_extractors(
            library_manager_over(db.clone()),
            vec![Arc::new(LoggingExtractor {
                name: "ffprobe",
                metadata_based: false,
                answers_for: "",
                log: Arc::clone(&log),
            })],
        );
        task.execute(&TaskProgress::default()).await.expect("run");

        let mut calls = log.lock().expect("log").clone();
        calls.sort();
        assert_eq!(calls, ["ffprobe:Heat - 2160p.mkv", "ffprobe:Heat.mkv"]);
    }

    // -- Extract Chapter Images ----------------------------------------------

    fn chapter_at(ticks: i64) -> ChapterInfo {
        ChapterInfo {
            start_position_ticks: ticks,
            name: Some("Chapter".to_owned()),
            ..ChapterInfo::default()
        }
    }

    async fn chapter_task_fixture(
        fail_extract: bool,
    ) -> (
        tempfile::TempDir,
        Uuid,
        Arc<FakeChapters>,
        ChapterImagesTask,
    ) {
        chapter_task_fixture_for(fail_extract, &["film.mkv"]).await
    }

    /// [`chapter_task_fixture`] over one video per file name; returns the
    /// first video's id.
    async fn chapter_task_fixture_for(
        fail_extract: bool,
        files: &[&str],
    ) -> (
        tempfile::TempDir,
        Uuid,
        Arc<FakeChapters>,
        ChapterImagesTask,
    ) {
        let (media, movie, chapters, _streams, task) =
            chapter_task_parts(fail_extract, files).await;
        (media, movie, chapters, task)
    }

    /// [`chapter_task_fixture_for`], with the streams fake the task reads.
    async fn chapter_task_parts(
        fail_extract: bool,
        files: &[&str],
    ) -> (
        tempfile::TempDir,
        Uuid,
        Arc<FakeChapters>,
        Arc<FakeStreams>,
        ChapterImagesTask,
    ) {
        let db = test_db().await;
        let media = tempfile::tempdir().expect("tempdir");
        let library: Arc<dyn LibraryManager> =
            Arc::new(OnePageAtATime(library_manager_over(db.clone())));

        let movie = Uuid::from_u128(0xC1);
        for (offset, file) in (0u128..).zip(files) {
            let id = Uuid::from_u128(0xC1 + offset);
            seed_named_item(&db, id, BaseItemKind::Movie, file).await;
            set_media_type(&db, id, "Video").await;
            let path = media.path().join(file);
            std::fs::write(&path, b"x").expect("write");
            set_path(&db, id, &path.to_string_lossy()).await;
            let mut video = crate::test_support::fetch_item(&db, id).await;
            video.run_time_ticks = Some(1_800_000_000);
            video.data = Some(r#"{"DefaultVideoStreamIndex":0}"#.to_owned());
            crate::test_support::save_item(&db, &video).await;
        }

        let chapters = Arc::new(FakeChapters {
            chapters: Mutex::new(vec![chapter_at(0), chapter_at(600_000_000)]),
            fail_read: std::sync::atomic::AtomicBool::new(false),
            fail_save: std::sync::atomic::AtomicBool::new(false),
            stall_after_reads: std::sync::atomic::AtomicUsize::new(usize::MAX),
            reads: std::sync::atomic::AtomicUsize::new(0),
            stalled: tokio::sync::Notify::new(),
            stop_on_read: Mutex::new(None),
        });
        let streams = Arc::new(FakeStreams::new(vec![MediaStreamInfoEntity {
            item_id: movie.to_string(),
            stream_index: 0,
            stream_type: media_stream_type_disc(StreamTypeEnum::Video),
            codec: Some("h264".to_owned()),
            ..MediaStreamInfoEntity::default()
        }]));
        let app_paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            media.path().join("data"),
            media.path().join("logs"),
            media.path().join("config"),
            media.path().join("cache"),
            media.path().join("web"),
        ));
        let path_manager: Arc<dyn PathManager> =
            Arc::new(crate::FerrofinPathManager::new(Arc::clone(&app_paths)));
        let folders: Arc<dyn VirtualFolderManager> = Arc::new(folder_with(
            LibraryOptions {
                enable_chapter_image_extraction: true,
                ..LibraryOptions::default()
            },
            None,
            &media.path().to_string_lossy(),
        ));
        let extractor = Arc::new(crate::chapter_image_extractor::ChapterImageExtractor::new(
            Arc::clone(&folders),
            Arc::clone(&streams) as Arc<dyn MediaStreamRepository>,
            Arc::new(FakeEncoder { fail_extract }),
            path_manager,
        ));
        let task = ChapterImagesTask::new(
            library,
            folders,
            Arc::clone(&chapters) as Arc<dyn ChapterManager>,
            extractor,
            app_paths,
        );
        (media, movie, chapters, streams, task)
    }

    #[tokio::test]
    async fn chapter_images_page_past_the_first_page() {
        let files: Vec<String> = Vec::from_fn(past_one_page(), |n| format!("{n}.mkv"));
        let names: Vec<&str> = files.iter().map(String::as_str).collect();
        let (media, _movie, chapters, streams, task) = chapter_task_parts(false, &names).await;
        task.execute(&TaskProgress::default()).await.expect("run");

        let reads = chapters.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(reads, files.len(), "every video was reconciled");
        // Each page's streams in one read (gl-1279), none per video.
        let batches: Vec<usize> = streams
            .batches
            .lock()
            .expect("lock")
            .iter()
            .map(Vec::len)
            .collect();
        let page = usize::try_from(PAGE_SIZE).expect("page size");
        assert_eq!(batches, [page, files.len() - page]);
        assert_eq!(
            streams
                .single_reads
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        drop(media);
    }

    #[tokio::test]
    async fn chapter_task_skips_a_video_whose_id_is_not_a_guid() {
        let (media, movie, chapters, task) = chapter_task_fixture(false).await;
        let mut damaged = task.library.get_item_by_id(movie).await.unwrap().unwrap();
        damaged.id = "not-a-guid".to_owned();
        task.library.update_items(&[damaged], None).await.unwrap();

        task.execute(&TaskProgress::default())
            .await
            .expect("one damaged row does not fail the run");
        let reads = chapters.reads.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(reads, 1, "the valid video was still reconciled");
        drop(media);
    }

    // A multi-thread runtime, so the extractor's file work runs through
    // `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    async fn chapter_images_are_extracted_and_stored() {
        let (media, _movie, chapters, task) = chapter_task_fixture(false).await;
        assert_eq!(task.key(), "RefreshChapterImages");
        task.execute(&TaskProgress::default()).await.expect("run");

        let saved = chapters.chapters.lock().expect("lock").clone();
        assert_eq!(saved.len(), 2);
        for chapter in &saved {
            let image = chapter.image_path.as_deref().expect("image path set");
            assert!(Path::new(image).exists(), "extracted image exists");
        }
        drop(media);
    }

    #[tokio::test]
    async fn chapter_image_failure_lands_in_the_failure_history() {
        let (media, _movie, chapters, task) = chapter_task_fixture(true).await;
        task.execute(&TaskProgress::default()).await.expect("run");

        // No image was stored, and the video landed in the failure history.
        assert!(
            chapters
                .chapters
                .lock()
                .expect("lock")
                .iter()
                .all(|c| c.image_path.is_none())
        );
        let history =
            std::fs::read_to_string(media.path().join("cache").join("chapter-failures.txt"))
                .expect("history written");
        assert!(history.contains("film.mkv"));
        drop(media);
    }

    /// A stop landing while a video refreshes ends the run without
    /// blocklisting the video: upstream's history write takes the cancelled
    /// token and throws before it writes.
    #[tokio::test]
    async fn a_chapter_refresh_cut_off_by_a_stop_is_not_a_failure() {
        let (media, _movie, chapters, task) =
            chapter_task_fixture_for(true, &["first.mkv", "second.mkv"]).await;
        let progress = TaskProgress::default();
        *chapters.stop_on_read.lock().expect("lock") = Some(progress.cancel_token().clone());
        task.execute(&progress).await.expect("run");

        assert!(progress.was_stopped(), "the run is recorded Cancelled");
        assert_eq!(
            chapters.reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second video is never reached"
        );
        assert!(
            !media
                .path()
                .join("cache")
                .join("chapter-failures.txt")
                .exists(),
            "nothing blocklisted"
        );
    }

    // The scheduler drops a run's future (shutdown, or a stop the run did not
    // answer in time); a failure found before that must already be on
    // disk, or the next run retries it — upstream writes it per failure.
    #[tokio::test]
    async fn a_failure_is_recorded_before_an_aborted_run_reaches_the_end() {
        let (media, _movie, chapters, task) =
            chapter_task_fixture_for(true, &["first.mkv", "second.mkv"]).await;
        chapters
            .stall_after_reads
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let run = tokio::spawn(async move { task.execute(&TaskProgress::default()).await });
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            chapters.stalled.notified(),
        )
        .await
        .expect("the second video's read stalls");
        run.abort();
        assert!(run.await.expect_err("aborted").is_cancelled());

        let history =
            std::fs::read_to_string(media.path().join("cache").join("chapter-failures.txt"))
                .expect("history written before the abort");
        assert_eq!(
            history.split('|').filter(|key| !key.is_empty()).count(),
            1,
            "exactly the one video that failed before the abort: {history}"
        );
    }

    #[tokio::test]
    async fn chapter_task_includes_owned_video_extras_like_the_source_query() {
        use ferrofin_traits::persistence::ChapterRepository as _;
        let fixture = crate::chapter_image_extractor::tests::Fixture::new(
            crate::chapter_image_extractor::tests::RecordingEncoder::default(),
        )
        .await;
        let original = Uuid::parse_str(&fixture.video.id).unwrap();
        let owned_id = Uuid::from_u128(0xC2800);
        let mut owned = fixture.video.clone();
        owned.id = guid_to_db(owned_id);
        owned.type_ = crate::item_type_lookup::stored_type_name(BaseItemKind::Video)
            .unwrap()
            .to_owned();
        owned.owner_id = Some(guid_to_db(original));
        owned.path = Some(format!("{}.owned.mkv", owned.path.as_deref().unwrap()));
        std::fs::write(owned.path.as_deref().unwrap(), b"owned video").unwrap();
        crate::test_support::save_item(&fixture.db, &owned).await;
        fixture
            .streams
            .save_media_streams(
                owned_id,
                &[MediaStreamInfoEntity {
                    item_id: owned.id.clone(),
                    stream_index: 2,
                    stream_type: media_stream_type_disc(StreamTypeEnum::Video),
                    codec: Some("h264".to_owned()),
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let repo = Arc::new(crate::FerrofinChapterRepository::new(fixture.db.clone()));
        repo.save_chapters(
            owned_id,
            &[ferrofin_db::entities::base_items::ChapterEntity {
                item_id: owned.id.clone(),
                chapter_index: 0,
                image_date_modified: None,
                image_path: None,
                start_position_ticks: 0,
                name: Some("Owned chapter".to_owned()),
            }],
        )
        .await
        .unwrap();
        let library = library_manager_over(fixture.db.clone());
        let chapters = Arc::new(crate::FerrofinChapterManager::new(
            repo.clone(),
            library.clone(),
        ));
        let temp = tempfile::tempdir().unwrap();
        let paths = Arc::new(crate::FerrofinServerApplicationPaths::new(
            temp.path().join("data"),
            temp.path().join("log"),
            temp.path().join("config"),
            temp.path().join("cache"),
            temp.path().join("web"),
        ));
        let task = ChapterImagesTask::new(
            library,
            fixture.folders.clone(),
            chapters,
            fixture.extractor.clone(),
            paths,
        );
        task.execute(&TaskProgress::default()).await.unwrap();
        let saved = repo.get_chapters(owned_id).await.unwrap();
        assert_eq!(saved.len(), 1);
        assert!(
            saved[0]
                .image_path
                .as_deref()
                .is_some_and(|image| Path::new(image).exists()),
            "owned extras participate in the actual scheduled query"
        );
        assert_eq!(fixture.encoder.calls.lock().unwrap().len(), 1);
    }

    /// gl-1694: a changed file's prune while the task refreshes a video's
    /// chapter images, followed by the scan's save of the new file's chapters,
    /// is not undone by the task saving the old file's chapters back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chapter_refresh_the_prune_lands_in_saves_nothing() {
        use ferrofin_traits::persistence::ChapterRepository as _;
        let (entered, release) = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        let fixture = crate::chapter_image_extractor::tests::Fixture::new(
            crate::chapter_image_extractor::tests::RecordingEncoder::holding(
                Arc::clone(&entered),
                Arc::clone(&release),
            ),
        )
        .await;
        let id = Uuid::parse_str(&fixture.video.id).unwrap();
        let chapter =
            |name: &str, start_position_ticks| ferrofin_db::entities::base_items::ChapterEntity {
                item_id: fixture.video.id.clone(),
                chapter_index: 0,
                image_date_modified: None,
                image_path: None,
                start_position_ticks,
                name: Some(name.to_owned()),
            };
        let repo = Arc::new(crate::FerrofinChapterRepository::new(fixture.db.clone()));
        repo.save_chapters(id, &[chapter("Old", 0)]).await.unwrap();
        let library = library_manager_over(fixture.db.clone());
        let chapters = Arc::new(crate::FerrofinChapterManager::new(
            repo.clone(),
            library.clone(),
        ));
        let temp = tempfile::tempdir().unwrap();
        let task = ChapterImagesTask::new(
            library,
            fixture.folders.clone(),
            Arc::clone(&chapters) as Arc<dyn ChapterManager>,
            fixture.extractor.clone(),
            Arc::new(crate::FerrofinServerApplicationPaths::new(
                temp.path().join("data"),
                temp.path().join("log"),
                temp.path().join("config"),
                temp.path().join("cache"),
                temp.path().join("web"),
            )),
        );
        let run = tokio::spawn(async move { task.execute(&TaskProgress::default()).await });

        entered.notified().await;
        chapters.delete_chapter_data(id).await.expect("prune");
        let new = [chapter("New", 0), chapter("New 2", 300_000_000)];
        repo.save_chapters(id, &new).await.expect("the scan's save");
        release.notify_one();
        run.await.unwrap().expect("run");

        let saved = repo.get_chapters(id).await.unwrap();
        let names: Vec<_> = saved.iter().map(|c| c.name.as_deref()).collect();
        assert_eq!(names, [Some("New"), Some("New 2")]);
        assert!(saved.iter().all(|c| c.image_path.is_none()), "{saved:?}");
    }

    #[tokio::test]
    async fn temporary_chapter_service_errors_fail_without_poisoning_extraction_history() {
        for read_failure in [true, false] {
            let (media, _, chapters, task) = chapter_task_fixture(false).await;
            let flag = if read_failure {
                &chapters.fail_read
            } else {
                &chapters.fail_save
            };
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            let error = task
                .execute(&TaskProgress::default())
                .await
                .expect_err("service errors fail the task");
            assert!(error.to_string().contains(if read_failure {
                "read failure"
            } else {
                "save failure"
            }));
            let history = media.path().join("cache/chapter-failures.txt");
            assert!(
                !history.exists(),
                "a transient repository error must not blocklist extraction"
            );
            assert!(
                chapters
                    .chapters
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|chapter| chapter.image_path.is_none())
            );
            flag.store(false, std::sync::atomic::Ordering::SeqCst);
            task.execute(&TaskProgress::default()).await.unwrap();
            assert!(
                chapters
                    .chapters
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|chapter| chapter
                        .image_path
                        .as_deref()
                        .is_some_and(|path| Path::new(path).exists())),
                "retry must extract or adopt frames after service recovery"
            );
            assert!(!history.exists());
        }
    }

    #[test]
    fn failure_history_appends_create_the_directory_and_report_write_errors() {
        let temp = tempfile::tempdir().unwrap();
        let history = temp.path().join("chapter-failures.txt");
        std::fs::create_dir(&history).unwrap();
        let error = append_failure_history(&history, "film.mkv123")
            .expect_err("history I/O failure fails execution");
        assert!(error.to_string().contains("chapter-failures.txt"));

        // An existing history (upstream's or an earlier run's) keeps its
        // entries; each failure adds one `|`-separated key.
        let nested = temp.path().join("new-cache/chapter-failures.txt");
        append_failure_history(&nested, "film.mkv123").unwrap();
        append_failure_history(&nested, "other.mkv456").unwrap();
        assert_eq!(
            std::fs::read_to_string(nested).unwrap(),
            "|film.mkv123|other.mkv456"
        );
        // A whole-file history (upstream's `Join('|')`, or this task's before
        // it appended) keeps its entries.
        let rewritten = temp.path().join("rewritten.txt");
        std::fs::write(&rewritten, "a.mkv1|b.mkv2").unwrap();
        append_failure_history(&rewritten, "c.mkv3").unwrap();
        assert_eq!(
            std::fs::read_to_string(rewritten).unwrap(),
            "a.mkv1|b.mkv2|c.mkv3"
        );
    }

    // The failure mode that cost a real library every chapter image: the
    // extraction temp directory was owned by another user, so ffmpeg produced
    // nothing for every chapter of every video, and the run recorded ~3000
    // videos as permanently failed. A directory the run cannot write is a
    // server misconfiguration — fail the task and leave the history alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unwritable_temp_directory_fails_the_run_without_blocklisting_anything() {
        use std::os::unix::fs::PermissionsExt as _;

        let (media, _movie, chapters, task) = chapter_task_fixture(false).await;
        let temp = std::path::PathBuf::from(task.paths.temp_path());
        std::fs::create_dir_all(&temp).expect("create temp");
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o555)).expect("chmod");

        let outcome = task.execute(&TaskProgress::default()).await;

        // Running as root ignores the mode bits; only assert when the probe is
        // meaningful for this uid.
        if std::fs::File::create(temp.join("probe")).is_err() {
            let err = outcome.expect_err("an unwritable temp directory must fail the task");
            assert!(
                err.to_string().contains("temp"),
                "the error must name the directory: {err}"
            );
            assert!(
                chapters
                    .chapters
                    .lock()
                    .expect("lock")
                    .iter()
                    .all(|c| c.image_path.is_none())
            );
            assert!(
                !media
                    .path()
                    .join("cache")
                    .join("chapter-failures.txt")
                    .exists(),
                "a misconfigured server must not blocklist the library"
            );
        }

        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755)).expect("restore");
        drop(media);
    }

    /// `TmdbUpcomingEpisodesTask` with the TMDb settings at their defaults
    /// (both options off): `RemoveAllVirtualItems` removes the provider's
    /// virtual episodes (virtual, with a TMDb id) and its virtual season left
    /// empty, and nothing else.
    #[tokio::test]
    async fn tmdb_upcoming_episodes_turned_off_removes_what_the_provider_created() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;

        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let persistence = crate::FerrofinItemPersistenceService::new(db.clone());
        let (season, ours, theirs, file) = (
            Uuid::from_u128(0x71),
            Uuid::from_u128(0x72),
            Uuid::from_u128(0x73),
            Uuid::from_u128(0x74),
        );
        let row = |id: Uuid, kind: BaseItemKind, virtual_item: bool| BaseItemEntity {
            id: guid_to_db(id),
            type_: crate::item_type_lookup::stored_type_name(kind)
                .expect("type")
                .to_owned(),
            name: Some(format!("{id}")),
            is_virtual_item: virtual_item,
            is_folder: kind == BaseItemKind::Season,
            path: (!virtual_item).then(|| format!("/tv/Show/{id}.mkv")),
            ..BaseItemEntity::default()
        };
        persistence
            .save_items(&[
                row(season, BaseItemKind::Season, true),
                BaseItemEntity {
                    parent_id: Some(guid_to_db(season)),
                    ..row(ours, BaseItemKind::Episode, true)
                },
                row(theirs, BaseItemKind::Episode, true),
                row(file, BaseItemKind::Episode, false),
            ])
            .await
            .expect("save");
        persistence
            .set_ancestors(ours, &[season])
            .await
            .expect("ancestors");
        for id in [season, ours, file] {
            persistence
                .save_provider_id(id, "Tmdb", "63057")
                .await
                .expect("tmdb id");
        }

        let task = TmdbUpcomingEpisodesTask::new(
            Arc::new(ferrofin_providers::TmdbClient::new()),
            Arc::clone(&library),
        );
        assert_eq!(task.key(), "TmdbRefreshUpcomingEpisodes");
        // gl-1709: a stop requested before the run removes nothing, and the
        // run is stopped.
        let stopped = TaskProgress::default();
        stopped.cancel_token().cancel();
        task.execute(&stopped).await.expect("stopped run");
        assert!(stopped.was_stopped(), "recorded Cancelled");
        assert!(
            library.get_item_by_id(ours).await.expect("read").is_some(),
            "a stopped run removes no virtual episode"
        );
        // gl-275: one info line for the run, each episode's at debug.
        let logs = crate::test_support::CapturedLogs::default();
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::INFO)
                    .finish(),
            );
            task.execute(&TaskProgress::default()).await.expect("run");
            // Nothing left to remove: no line.
            task.execute(&TaskProgress::default()).await.expect("rerun");
        }
        let text = logs.text();
        assert!(!text.contains("removing a virtual episode"), "{text}");
        let summaries: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("removed the virtual episodes"))
            .collect();
        assert_eq!(summaries.len(), 1, "{text}");
        assert!(
            summaries[0].ends_with("the TMDb missing episode provider is disabled removed=1"),
            "{text}"
        );

        let alive = |id| {
            let library = Arc::clone(&library);
            async move { library.get_item_by_id(id).await.expect("read").is_some() }
        };
        assert!(!alive(ours).await, "the provider's virtual episode goes");
        assert!(!alive(season).await, "and its emptied virtual season");
        assert!(
            alive(theirs).await,
            "another provider's virtual episode stays"
        );
        assert!(alive(file).await, "a file's episode stays");
    }

    /// gl-1709: with no virtual episode left, a stop is seen before the first
    /// virtual season, which stays.
    #[tokio::test]
    async fn tmdb_upcoming_episodes_stops_before_its_first_virtual_season() {
        use ferrofin_traits::persistence::ItemPersistenceService as _;

        let db = test_db().await;
        let library = library_manager_over(db.clone());
        let persistence = crate::FerrofinItemPersistenceService::new(db.clone());
        let season = Uuid::from_u128(0x75);
        persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(season),
                type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Season)
                    .expect("type")
                    .to_owned(),
                name: Some("Season 1".to_owned()),
                is_virtual_item: true,
                is_folder: true,
                ..BaseItemEntity::default()
            }])
            .await
            .expect("save");
        persistence
            .save_provider_id(season, "Tmdb", "63057")
            .await
            .expect("tmdb id");
        let task = TmdbUpcomingEpisodesTask::new(
            Arc::new(ferrofin_providers::TmdbClient::new()),
            Arc::clone(&library),
        );
        let progress = TaskProgress::default();
        progress.cancel_token().cancel();
        task.execute(&progress).await.expect("run");
        assert!(progress.was_stopped(), "recorded Cancelled");
        assert!(
            library
                .get_item_by_id(season)
                .await
                .expect("read")
                .is_some(),
            "the empty virtual season stays"
        );
        // Without the stop it goes: the check, not the query, kept it.
        task.execute(&TaskProgress::default()).await.expect("run");
        assert!(
            library
                .get_item_by_id(season)
                .await
                .expect("read")
                .is_none()
        );
    }

    /// `GetDefaultTriggers`: every `MissingEpisodeRefreshIntervalDays` days,
    /// 7 when the setting is not a positive number of days.
    #[tokio::test]
    async fn tmdb_upcoming_episodes_runs_on_the_settings_interval() {
        let task = TmdbUpcomingEpisodesTask::new(
            Arc::new(ferrofin_providers::TmdbClient::new()),
            library_manager_over(test_db().await),
        );
        let days = |task: &TmdbUpcomingEpisodesTask| {
            task.default_triggers()[0].interval_ticks.expect("interval")
                / (24 * 3600 * TICKS_PER_SECOND)
        };
        assert_eq!(days(&task), 7);
        task.set_interval_days(3);
        assert_eq!(days(&task), 3);
        task.set_interval_days(0);
        assert_eq!(days(&task), 7);
    }
}
