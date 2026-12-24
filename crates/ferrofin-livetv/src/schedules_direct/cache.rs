//! What Schedules Direct sent, kept on disk so that a refresh downloads only
//! what changed: the schedule and lineup caches of jellyfin/jellyfin#18048
//! (`SchedulesDirectScheduleCache`, `SchedulesDirectLineupCache`), which is in
//! no release yet.
//!
//! Gzipped JSON under `{cache}/schedulesdirect`: `schedules/{station}.json.gz`
//! holds a station's days with their programmes' details, where upstream keeps
//! a file per day, and `lineups/{lineup}.json.gz` a lineup's channel map. A
//! file may be deleted at any time: what it held is downloaded again.
//!
//! No account is in the file names or needed there: a station's day is the same
//! whoever asks, and counts as current only under the md5 Schedules Direct gives
//! it now (an older one stands in for a day it did not send).
//! Nothing that carries a token is stored: artwork is asked for at every
//! refresh.
//!
//! The files hold the DTOs' members. One added to a DTO is missing from a day
//! already on disk until that day changes: rename [`ROOT`] with it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read as _, Write as _};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::dto::{ChannelDto, DayDto, ProgramDetailsDto};
use super::{SchedulesDirect, encode_query};

const ROOT: &str = "schedulesdirect";
const SCHEDULES: &str = "schedules";
const LINEUPS: &str = "lineups";

/// How long a file nothing wrote to is kept, such as a station's that left
/// every lineup.
///
/// Upstream's `ScheduleCacheMaxAgeDays`, not a setting (owner decision on
/// gl-2137).
const MAX_AGE_DAYS: u64 = 30;

/// One station's days and the details of their programmes
/// (`SchedulesDirectCachedDay`, for all its days).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct StationSchedule {
    /// By date, `yyyy-MM-dd`.
    pub days: BTreeMap<String, DayDto>,
    /// By programme id, at least those `days` name.
    pub programs: HashMap<String, ProgramDetailsDto>,
}

impl StationSchedule {
    /// Whether the day held for `date` is the one `md5` names.
    pub fn has(&self, date: &str, md5: &str) -> bool {
        self.days.get(date).and_then(|day| day.md5()) == Some(md5)
    }

    /// Keeps the days of `dates` and their programmes (`Prune`).
    pub fn keep(&mut self, dates: &[String]) {
        self.days.retain(|date, _| dates.contains(date));
        let used: HashSet<&str> = self.days.values().flat_map(DayDto::program_ids).collect();
        self.programs.retain(|id, _| used.contains(id.as_str()));
    }
}

/// A lineup's channel map, and the `modified` date `/status` gave for it.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct CachedLineup {
    pub modified: String,
    pub lineup: ChannelDto,
}

impl SchedulesDirect {
    /// The id is percent-encoded, so no two share a file and none leaves the
    /// directory.
    fn cache_file(&self, kind: &str, id: &str) -> PathBuf {
        let mut path = self.cache_dir.join(ROOT);
        path.push(kind);
        path.push(format!("{}.json.gz", encode_query(id)));
        path
    }

    /// What is held for `station_id`. A day without the details of all its
    /// programmes is left out, as if it had never been stored.
    pub(super) async fn cached_schedule(&self, station_id: &str) -> StationSchedule {
        let path = self.cache_file(SCHEDULES, station_id);
        let mut schedule: StationSchedule = read(path).await.unwrap_or_default();
        let StationSchedule { days, programs } = &mut schedule;
        days.retain(|_, day| day.program_ids().all(|id| programs.contains_key(id)));
        schedule
    }

    pub(super) async fn cache_schedule(&self, station_id: &str, schedule: &StationSchedule) {
        let path = self.cache_file(SCHEDULES, station_id);
        if let Err(error) = write(path, schedule).await {
            // One a station, so not a warning.
            tracing::debug!(station = station_id, %error, "could not cache a Schedules Direct schedule");
        }
    }

    pub(super) async fn cached_lineup(&self, lineup_id: &str) -> Option<CachedLineup> {
        read(self.cache_file(LINEUPS, lineup_id)).await
    }

    pub(super) async fn cache_lineup(&self, lineup_id: &str, lineup: &CachedLineup) {
        let path = self.cache_file(LINEUPS, lineup_id);
        if let Err(error) = write(path.clone(), lineup).await {
            tracing::warn!(path = %path.display(), %error, "could not cache the Schedules Direct lineup");
        }
    }

    /// `PruneStale`: deletes the files nothing wrote to for [`MAX_AGE_DAYS`].
    pub(super) async fn prune_cache(&self) {
        let root = self.cache_dir.join(ROOT);
        let pruned = tokio::task::spawn_blocking(move || {
            let oldest = SystemTime::now() - Duration::from_hours(MAX_AGE_DAYS * 24);
            for kind in [SCHEDULES, LINEUPS] {
                let entries = std::fs::read_dir(root.join(kind)).into_iter().flatten();
                for entry in entries.flatten() {
                    let stale = entry
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.modified().is_ok_and(|at| at < oldest));
                    if stale && let Err(error) = std::fs::remove_file(entry.path()) {
                        tracing::debug!(path = %entry.path().display(), %error, "could not delete an old Schedules Direct cache file");
                    }
                }
            }
        });
        let _ = pruned.await;
    }
}

/// Reads a cache file; a missing or damaged one is `None`. gzip's checksum
/// finds a file cut short or changed.
async fn read<T: DeserializeOwned + Send + 'static>(path: PathBuf) -> Option<T> {
    let read = tokio::task::spawn_blocking(move || {
        let value = std::fs::File::open(&path).and_then(|file| {
            let mut json = Vec::new();
            flate2::read::GzDecoder::new(file).read_to_end(&mut json)?;
            serde_json::from_slice(&json).map_err(io::Error::from)
        });
        match value {
            Ok(value) => Some(value),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::debug!(path = %path.display(), %error, "unreadable Schedules Direct cache file; downloading again");
                }
                None
            }
        }
    });
    read.await.ok().flatten()
}

/// Replaces a cache file whole: a reader sees the old one or the new one.
async fn write(path: PathBuf, value: &impl Serialize) -> io::Result<()> {
    let json = serde_json::to_vec(value)?;
    tokio::task::spawn_blocking(move || {
        ferrofin_util::file_helper::atomic_write_with(&path, |file| {
            let mut gzip = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            gzip.write_all(&json)?;
            gzip.finish().map(|_| ())
        })
    })
    .await
    .map_err(io::Error::other)
    .flatten()
}
