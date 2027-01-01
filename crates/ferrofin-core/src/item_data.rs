//! `BaseItems.Data` JSON — Jellyfin's serialized-item payload, where a
//! Jellyfin database keeps a playlist's ownership and shares. Membership lives
//! in the `LinkedChildren` table since 12.0 (`Folder.LinkedChildren` is
//! `[JsonIgnore]`); a 10.11 `Data` copy of it is imported once, on adoption.
//!
//! Jellyfin serializes the whole runtime item object into the `Data` column
//! (`BaseItemRepository`: `entity.Data = JsonSerializer.Serialize(dto, dtoType,
//! JsonDefaults.Options)`), PascalCase, GUIDs in the lowercase un-hyphenated
//! N-format, enums as strings. Observed real 10.11.8 shapes:
//!
//! ```json
//! // Playlist
//! {"OwnerUserId":"dc68cd36…","OpenAccess":true,"Shares":[],
//!  "PlaylistMediaType":"Video","LinkedChildren":[
//!    {"Path":"/media/…/M.mkv","Type":"Manual","ItemId":"d37ecb9d…"}], …}
//! // BoxSet (children are path-only)
//! {"DisplayOrder":"PremiereDate","LinkedChildren":[
//!    {"Path":"/media/…/M.mkv","Type":"Manual"}], …}
//! ```
//!
//! Once a playlist has a `FerrofinPlaylists` row, the `FerrofinPlaylists` /
//! `FerrofinPlaylistShares` tables are the **source of truth** for its
//! permissions, and `Data` is a write-through copy: every ownership or share
//! mutation writes through to `Data` via `sync_container_data_in` in the
//! mutation's transaction, and a whole-row save of a playlist the tables hold
//! rewrites those keys from them in the save's transaction. The copy is kept
//! exact because an earlier Ferrofin re-imports it over the tables on every
//! boot (a downgrade), and because a playlist without its row is imported from
//! it: [`reconcile_playlist_permissions`] imports, at startup, only the
//! playlists that have no row yet (an adopted database, or a scan that stopped
//! before writing the row).
//!
//! Writes are **read-modify-write** over the raw JSON object: keys Ferrofin does
//! not model (`DisplayOrder`, `DateLastSaved`, `IsHD`, …) are preserved
//! byte-for-byte, so they survive Ferrofin's writes.

use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::db_error::db_err;
use crate::item_type_lookup::stored_type_name;

// The readers live in `ferrofin-db`, so the crates beside core share them.
pub use ferrofin_db::item_data::{
    TMDB_COLLECTION_NAME, VideoFormat, is_disc_folder, parse_data, read_collection_name,
    read_data_f64, read_data_i32, read_data_string, video_format,
};

/// One entry of the `LinkedChildren` array (C# `LinkedChild`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct LinkedChildJson {
    /// The child's on-disk path — Jellyfin's primary link key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `"Manual"` or `"Shortcut"` (enum serialized as a string).
    #[serde(rename = "Type")]
    pub child_type: String,
    /// The child's id in N-format lowercase, when linked by id (playlists).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// The library item id for shortcut links, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_item_id: Option<String>,
}

/// One entry of a playlist's `Shares` array (C# `PlaylistUserPermissions`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub struct ShareJson {
    /// The shared-with user's id, N-format lowercase.
    pub user_id: String,
    /// Whether that user may edit the playlist.
    pub can_edit: bool,
}

/// The stored `LinkedChildren.ChildType` discriminants and their JSON
/// enum-string forms (C# `LinkedChildType`).
const CHILD_TYPES: [(i64, &str); 4] = [
    (0, "Manual"),
    (1, "Shortcut"),
    (2, "LocalAlternateVersion"),
    (3, "LinkedAlternateVersion"),
];

/// `LinkedChildType::LocalAlternateVersion`.
pub(crate) const LOCAL_ALTERNATE_VERSION: i64 = 2;
/// `LinkedChildType::LinkedAlternateVersion`.
pub(crate) const LINKED_ALTERNATE_VERSION: i64 = 3;

/// A [`Uuid`] in Jellyfin's Data-JSON GUID form: N-format lowercase.
#[must_use]
pub fn json_guid(id: Uuid) -> String {
    id.simple().to_string()
}

/// A library's type (`CollectionFolder.CollectionType`) from its row's `Data`,
/// bound as Jellyfin binds it ([`CollectionType::from_item_data`]), by its C#
/// `ToString()` name. A mixed library (`mixed`, no member) has none.
///
/// [`CollectionType::from_item_data`]: ferrofin_model::data::CollectionType::from_item_data
pub(crate) fn stored_collection_type(data: Option<&str>) -> Option<String> {
    ferrofin_model::data::CollectionType::from_item_data(data, "CollectionType")
        .map(|kind| kind.json_name().into_owned())
}

/// A library row's `PhysicalLocationsList` from its `Data`, as stored: a virtual-path token stays
/// in it. No list, or `Data` that does not parse, reads as none; an entry that is not a string is
/// left out.
pub(crate) fn stored_physical_locations(data: Option<&str>) -> Vec<String> {
    #[cfg(test)]
    PHYSICAL_LOCATION_PARSES.with(|parses| parses.set(parses.get() + 1));
    parse_data(data)
        .get("PhysicalLocationsList")
        .and_then(Value::as_array)
        .map_or_default(|locations| {
            locations
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}

#[cfg(test)]
thread_local! {
    /// How many times [`stored_physical_locations`] parsed a `Data` on this thread.
    static PHYSICAL_LOCATION_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only: how many times [`stored_physical_locations`] parsed a `Data` on this thread, for the
/// tests that pin how often a path does. A plain `#[tokio::test]` runs on the test's own thread;
/// a `multi_thread` runtime or `spawn_blocking` would parse where this cannot see it.
#[cfg(test)]
pub(crate) fn physical_location_parses() -> usize {
    PHYSICAL_LOCATION_PARSES.with(std::cell::Cell::get)
}

/// The `LinkedChildren` array from a parsed `Data` object, or empty.
#[must_use]
pub fn read_linked_children(data: &Map<String, Value>) -> Vec<LinkedChildJson> {
    data.get("LinkedChildren")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Reads the `RemoteTrailers` array from a `Data` column value as
/// `(name, url)` pairs, in stored order. Entries without a URL are dropped.
///
/// Jellyfin stores every item's remote trailers here (`MediaUrl` objects:
/// `{"Url": …, "Name": …}`) — it is the only home for them in the 10.11.8
/// schema, so reading and writing it keeps the drop-in round trip lossless.
#[must_use]
pub fn read_remote_trailers(data: Option<&str>) -> Vec<(Option<String>, String)> {
    parse_data(data)
        .get("RemoteTrailers")
        .and_then(Value::as_array)
        .map_or_default(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    let url = e.get("Url")?.as_str()?.to_owned();
                    let name = e
                        .get("Name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .filter(|n| !n.is_empty());
                    Some((name, url))
                })
                .collect()
        })
}

/// Merges `trailers` into a `Data` column value's `RemoteTrailers` array,
/// returning the new column text — or `None` when nothing changed (every URL
/// was already present), so callers can skip a pointless write.
///
/// De-duplicates by URL and appends, mirroring upstream's
/// `MetadataService.MergeBaseItemData` (`DistinctBy(t => t.Url)`). Every other
/// key in the blob is preserved.
#[must_use]
pub fn merge_remote_trailers(
    data: Option<&str>,
    trailers: &[(Option<String>, String)],
) -> Option<String> {
    let existing = read_remote_trailers(data);
    let mut merged = existing.clone();
    for (name, url) in trailers {
        if !merged.iter().any(|(_, u)| u == url) {
            merged.push((name.clone(), url.clone()));
        }
    }
    if merged.len() == existing.len() {
        return None;
    }
    let mut object = parse_data(data);
    let entries: Vec<Value> = merged
        .into_iter()
        .map(|(name, url)| {
            let mut e = Map::new();
            e.insert("Url".to_owned(), Value::String(url));
            if let Some(name) = name {
                e.insert("Name".to_owned(), Value::String(name));
            }
            Value::Object(e)
        })
        .collect();
    object.insert("RemoteTrailers".to_owned(), Value::Array(entries));
    serde_json::to_string(&Value::Object(object)).ok()
}

/// Sets a string field on a `Data` column value, returning the new column
/// text. Every other key is preserved.
///
/// Used for the fields Ferrofin has no dedicated column for and Jellyfin only
/// keeps in the blob (`VideoType`, `IsoType` — what the `videoTypes` browse
/// filter matches on).
#[must_use]
pub fn set_data_field(data: Option<&str>, key: &str, value: &str) -> Option<String> {
    let mut object = parse_data(data);
    object.insert(key.to_owned(), Value::String(value.to_owned()));
    serde_json::to_string(&Value::Object(object)).ok()
}

/// The path lists `Video.UpdateFromResolvedItem` takes from the resolver
/// (`Video.cs:506-516`): a stacked movie's other parts and a primary's local
/// alternate versions, each a `string[]` of paths.
pub const RESOLVED_VIDEO_PATH_LISTS: [&str; 2] = ["AdditionalParts", "LocalAlternateVersions"];

/// `stored` with the resolver's video fields (read from `resolved`) in place
/// of its own — `Video.UpdateFromResolvedItem` (`Video.cs:500-526`), which
/// runs on every existing item a scan resolves, locked or not, before any
/// refresh: `AdditionalParts` and `LocalAlternateVersions` when they differ
/// as ordinal sequences ([`RESOLVED_VIDEO_PATH_LISTS`]), and `VideoType`.
///
/// The resolver's blob speaks for a `Video` (`if (newItem is Video
/// newVideo)`) only when it names a `VideoType`, which every video the
/// planner resolves carries; otherwise nothing changes. A path list the
/// resolver's blob does not carry is left as stored: the planner speaks for
/// a list only by writing its key. One it carries replaces the stored list
/// whole when they differ, a stored list that is absent or JSON `null`
/// being the empty one C# initialises it to (a resolved `null` or non-list
/// is `[]` too) — so this rule alone never rewrites a row that lacks the
/// key to hold `[]`, which keeps a locked row's blob as stored. An unlocked
/// row's save still gains a resolved `[]` from the refresh merge
/// (`merge_data_blob` takes every other source key), so once the planner
/// writes both keys every saved unlocked video holds both — as upstream,
/// which serializes both arrays on every `Video`.
///
/// Upstream replaces both lists on every resolve, so a stack or version
/// group that dissolves clears them; the movie and TV walks write both keys
/// (`[]` when empty) for every video they plan, so it does here too.
///
/// `None` when that changes nothing, or `stored` is not a JSON object (a
/// blob that cannot be read is never rewritten). An empty or absent `stored`
/// is an empty object.
///
/// The returned text is `serde_json`'s rendering (keys sorted): an unlocked
/// row is saved with it. A locked row's save applies the same rule in SQL
/// instead (`json_patch`, the persistence service's `locked_data_sql`),
/// which keeps every other key and its value in their order but returns the
/// document re-rendered minified; when nothing changes, the SQL leaves the
/// stored text as it is.
#[must_use]
pub fn with_resolved_video_fields(stored: Option<&str>, resolved: Option<&str>) -> Option<String> {
    const VIDEO_TYPE: &str = "VideoType";
    let resolved = parse_data(resolved);
    let video_type = read_data_string(&resolved, VIDEO_TYPE)?;
    let mut object = match stored.filter(|d| !d.is_empty()) {
        None => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text).ok()? {
            Value::Object(map) => map,
            _ => return None,
        },
    };
    let mut changed = false;
    if read_data_string(&object, VIDEO_TYPE).as_deref() != Some(video_type.as_str()) {
        object.insert(VIDEO_TYPE.to_owned(), Value::String(video_type));
        changed = true;
    }
    for key in RESOLVED_VIDEO_PATH_LISTS {
        let new = match resolved.get(key) {
            None => continue,
            Some(list @ Value::Array(_)) => list.clone(),
            Some(_) => Value::Array(Vec::new()),
        };
        let same = match object.get(key) {
            None | Some(Value::Null) => new.as_array().is_some_and(Vec::is_empty),
            Some(old) => *old == new,
        };
        if !same {
            object.insert(key.to_owned(), new);
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&Value::Object(object)).ok()
}

/// The `Data` keys the media probe owns: `Container` (`FFProbeVideoInfo.cs:206`,
/// `AudioFileProber.cs:138`), a video's `Timestamp`, `DefaultVideoStreamIndex`
/// and `HasSubtitles` (`FFProbeVideoInfo.cs:247,268-270`), a track's `LyricFiles`
/// (`AudioFileProber.cs:584`) and a `.strm` item's `ShortcutPath`
/// (`ProbeProvider.FetchShortcutInfo`). Upstream's probe is a pre-refresh
/// provider, run before a refresh's lock check (`MetadataService.cs:780-788`),
/// and the item is saved whole after it, so a locked item's keys follow its
/// file too. No user edits any of them. Each holds a scalar or a list: a
/// locked row's save sets them whole with a merge patch, which would merge an
/// object instead.
pub const PROBE_OWNED_KEYS: [&str; 6] = [
    "Container",
    "DefaultVideoStreamIndex",
    "HasSubtitles",
    "LyricFiles",
    "ShortcutPath",
    "Timestamp",
];

/// The one [`PROBE_OWNED_KEYS`] entry a probe removes when it finds none: a
/// track with no lyric file stores no `LyricFiles`.
pub const PROBE_CLEARED_KEY: &str = "LyricFiles";

/// The one [`PROBE_OWNED_KEYS`] entry whose JSON `null` is the probe's answer
/// and is stored as one: a TS video's `Timestamp` when its header could not be
/// read, which marks the file probed for it (gl-2040).
pub const PROBE_NULL_KEPT_KEY: &str = "Timestamp";

/// `stored` as a locked row's scan save leaves it: the resolver's video
/// fields ([`with_resolved_video_fields`]), then each of the
/// [`PROBE_OWNED_KEYS`] `incoming` carries, as it holds it (a JSON `null`
/// reads as absent and is stored absent, but the [`PROBE_NULL_KEPT_KEY`]'s,
/// which is stored as a `null`). A key `incoming` does not carry is
/// kept as stored, since a scan that could not read the stored row sends the
/// planner's blob, which a failed probe leaves without them; except the
/// [`PROBE_CLEARED_KEY`], whose absence is the probe's answer (a row a scan
/// read carries its stored list unless the probe cleared it, and one it could
/// not read loses the list only until the lyric check re-probes it). Every
/// other key is kept. A probe that found no `Timestamp` sends a JSON `null`
/// for a TS header it could not read, and over a stored row the scan read for
/// any other container (`overlay_probe_data`), so a row it could not read
/// keeps its stored timestamp until its next probe. A locked row keeps that
/// null too, so its file is probed for the timestamp once
/// (`library_scan.rs` `timestamp_unprobed`).
///
/// `None` when that changes nothing, or either blob is not a JSON object (an
/// empty or absent `stored` is an empty object). The SQL twin is the
/// persistence service's `locked_data_sql`, whose changed-or-not answer this
/// is; its text can differ (it stores no other probe key as a JSON `null`).
#[must_use]
pub fn with_locked_scan_fields(stored: Option<&str>, incoming: Option<&str>) -> Option<String> {
    let Value::Object(probed) = serde_json::from_str::<Value>(incoming?).ok()? else {
        return None;
    };
    let resolved = with_resolved_video_fields(stored, incoming);
    let mut object = match resolved.as_deref().or(stored).filter(|d| !d.is_empty()) {
        None => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text).ok()? {
            Value::Object(map) => map,
            _ => return None,
        },
    };
    let mut changed = resolved.is_some();
    for key in PROBE_OWNED_KEYS {
        if key != PROBE_CLEARED_KEY && !probed.contains_key(key) {
            continue;
        }
        let null_kept = key == PROBE_NULL_KEPT_KEY;
        let value = probed
            .get(key)
            .filter(|value| null_kept || !value.is_null());
        if object
            .get(key)
            .filter(|value| null_kept || !value.is_null())
            != value
        {
            match value {
                Some(value) => object.insert(key.to_owned(), value.clone()),
                None => object.remove(key),
            };
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_string(&Value::Object(object)).ok()
}

/// The `Data` key a series' status lives under — C# `Series.Status`
/// (`SeriesStatus?`), serialized by name (`"Status":"Ended"`) into the blob
/// like every other non-column property (`BaseItemMapper.cs:234`).
pub const SERIES_STATUS_KEY: &str = "Status";

/// The `Data` key a series' air days live under — C# `Series.AirDays`
/// (`DayOfWeek[]`, serialized by name: `"AirDays":["Monday"]`).
pub const SERIES_AIR_DAYS_KEY: &str = "AirDays";

/// The `Data` key a series' air time lives under — C# `Series.AirTime`
/// (`"AirTime":"20:00"`).
pub const SERIES_AIR_TIME_KEY: &str = "AirTime";

/// The three `Series` properties that live only in the `Data` blob and come
/// back out on the DTO (v12 DtoService.cs:1481-1483: `AirDays`, `AirTime`,
/// `Status`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SeriesFields {
    /// `Series.AirDays` — `None` when the blob has no key; the DTO serves
    /// `[]` for that, as an unset C# array does.
    #[serde(rename = "AirDays")]
    pub air_days: Option<Vec<ferrofin_model::dto::DayOfWeek>>,
    /// `Series.AirTime`.
    #[serde(rename = "AirTime")]
    pub air_time: Option<String>,
    /// `Series.Status` by name (`Continuing` / `Ended` / `Unreleased`).
    #[serde(rename = "Status")]
    pub status: Option<String>,
}

/// Reads a series' `AirDays`/`AirTime`/`Status` out of its `Data` column
/// value in one pass. Deserializing into the narrow [`SeriesFields`] instead
/// of [`parse_data`]'s full `Map` skips every other key without allocating
/// for it — the blob is parsed once per Series row on every list page, so the
/// cheap form matters.
///
/// A `NULL`/empty/malformed blob reads as all-`None`; so does a key that is
/// JSON `null` or an empty string (an unset C# property).
#[must_use]
pub fn read_series_fields(data: Option<&str>) -> SeriesFields {
    let Some(blob) = data.filter(|d| !d.is_empty()) else {
        return SeriesFields::default();
    };
    let mut fields = serde_json::from_str::<SeriesFields>(blob).unwrap_or_default();
    fields.air_time = fields.air_time.filter(|t| !t.is_empty());
    fields.status = fields.status.filter(|s| !s.is_empty());
    fields
}

/// Reads a series' stored status name (`Continuing` / `Ended` / `Unreleased`)
/// from its `Data` column value — the value `DtoService` emits as `Status`
/// (v12 DtoService.cs:1483: `dto.Status = series.Status?.ToString()`).
#[must_use]
pub fn read_series_status(data: Option<&str>) -> Option<String> {
    if !data.is_some_and(|d| d.contains(SERIES_STATUS_KEY)) {
        return None;
    }
    read_series_fields(data).status
}

/// Writes a series' status name into the `Data` column value when the blob
/// carries none yet (the fill-if-empty rule every scan applier follows, so a
/// local NFO's `<status>` outranks a provider's). Returns the new column text,
/// or `None` when nothing changed.
#[must_use]
pub fn fill_series_status(data: Option<&str>, status: &str) -> Option<String> {
    if read_series_status(data).is_some() {
        return None;
    }
    set_data_field(data, SERIES_STATUS_KEY, status)
}

/// Writes a series' air days and air time into the `Data` column value —
/// each only when the blob carries none yet (`SeriesMetadataService.MergeData`
/// :156-168 fills `AirTime` when empty and `AirDays` when null or empty; the
/// scan appliers take the fill-if-empty half, the refresh's replace pass is
/// the provider manager's). Returns the new column text, or `None` when
/// nothing changed.
#[must_use]
pub fn fill_series_air(
    data: Option<&str>,
    air_days: &[ferrofin_model::dto::DayOfWeek],
    air_time: Option<&str>,
) -> Option<String> {
    let stored = read_series_fields(data);
    let mut fields: Vec<(&str, Option<Value>)> = Vec::with_capacity(2);
    if !air_days.is_empty()
        && stored.air_days.as_ref().is_none_or(Vec::is_empty)
        && let Ok(days) = serde_json::to_value(air_days)
    {
        fields.push((SERIES_AIR_DAYS_KEY, Some(days)));
    }
    if let Some(time) = air_time.filter(|t| !t.is_empty())
        && stored.air_time.is_none()
    {
        fields.push((SERIES_AIR_TIME_KEY, Some(Value::String(time.to_owned()))));
    }
    if fields.is_empty() {
        return None;
    }
    merge_data_fields(data, &fields)
}

/// The `Data` keys a photo's EXIF fields round-trip through, in the C# `Photo`
/// property spelling — the same names Jellyfin serializes, so a database
/// adopted in either direction keeps its photo metadata.
#[cfg(test)]
pub const PHOTO_EXIF_KEYS: [&str; 12] = [
    "CameraMake",
    "CameraModel",
    "Software",
    "ExposureTime",
    "FocalLength",
    "Orientation",
    "Aperture",
    "ShutterSpeed",
    "Latitude",
    "Longitude",
    "Altitude",
    "IsoSpeedRating",
];

/// Merges `fields` into the row's `Data` blob, dropping any key whose value is
/// `None` so a re-scan of a photo whose EXIF was stripped clears the stale
/// value. Returns `None` when nothing changed.
#[must_use]
pub fn merge_data_fields(data: Option<&str>, fields: &[(&str, Option<Value>)]) -> Option<String> {
    let mut object = parse_data(data);
    let before = object.clone();
    for (key, value) in fields {
        match value {
            Some(value) => {
                object.insert((*key).to_owned(), value.clone());
            }
            None => {
                object.remove(*key);
            }
        }
    }
    if object == before {
        return None;
    }
    serde_json::to_string(&Value::Object(object)).ok()
}

/// `BaseItem.Container`: the container a probe stored in `data`
/// (`FFProbeVideoInfo`/`AudioFileProber`), if any. The text is read first: a
/// blob with no `"Container"` key is not parsed. A list reads this for every
/// item and every media source, so only this key is kept
/// ([`read_series_fields`]' reason).
#[must_use]
pub fn stored_container(data: Option<&str>) -> Option<String> {
    #[derive(Deserialize)]
    struct Stored {
        #[serde(rename = "Container")]
        container: Option<String>,
    }
    let text = data.filter(|text| text.contains("\"Container\""))?;
    let stored: Stored = serde_json::from_str(text).ok()?;
    stored.container.filter(|c| !c.is_empty())
}

/// `Video.Timestamp`: the transport stream timestamp a video probe stored in
/// `data` (`FFProbeVideoInfo.cs:247`), if any. The text is read first: a blob
/// with no `"Timestamp"` key is not parsed.
#[must_use]
pub fn stored_timestamp(
    data: Option<&str>,
) -> Option<ferrofin_model::media_info::TransportStreamTimestamp> {
    let text = data.filter(|text| text.contains("\"Timestamp\""))?;
    serde_json::from_value(parse_data(Some(text)).remove("Timestamp")?).ok()
}

/// A video's `IHasAspectRatio.AspectRatio` and `ISupportsPlaceHolders.
/// IsPlaceHolder`, which `BaseItemMapper` keeps in `Data`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoDisplay {
    /// `Video.AspectRatio`, as stored.
    pub aspect_ratio: Option<String>,
    /// `Video.IsPlaceHolder`: an offline disc stub (`.disc`).
    pub is_place_holder: bool,
}

/// The [`VideoDisplay`] `data` stores. The text is read first: a blob naming
/// neither field — nearly every video's — is not parsed.
#[must_use]
pub fn video_display(data: Option<&str>) -> VideoDisplay {
    let Some(text) =
        data.filter(|t| t.contains("\"AspectRatio\"") || t.contains("\"IsPlaceHolder\""))
    else {
        return VideoDisplay::default();
    };
    let data = parse_data(Some(text));
    VideoDisplay {
        aspect_ratio: data
            .get("AspectRatio")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_place_holder: data
            .get("IsPlaceHolder")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Whether `item`'s path names a directory: a folder's, or a disc rip's
/// ([`is_disc_folder`]) — a `Video`, which upstream never stores as a folder
/// (`BaseItem.IsFolder`, `BaseItem.cs:803`), whose path is the rip's
/// directory all the same. A directory has no `DateModified` (owner
/// decision D2: `GetFileSystemMetadata` fills no times for one, and its
/// `MinValue` is stored as `NULL`). An item with no path names none: a
/// path-less folder (a season with no folder of its own) keeps the
/// `DateModified` it was created with, which no save restats
/// (`SaveInternal` reads only a file-protocol path).
///
/// A playlist FILE (`Playlist.IsFile`) is the one folder whose path is a
/// file: it keeps the file's `DateModified`, which its refresh compares.
#[must_use]
pub fn path_is_directory(item: &ferrofin_db::entities::base_items::BaseItemEntity) -> bool {
    item.path.as_deref().is_some_and(|p| !p.is_empty())
        && ((item.is_folder && !is_playlist_file_row(item)) || is_disc_folder(item.data.as_deref()))
}

/// Whether `item` is a `Playlist` stored at a playlist file
/// (`Playlist.IsFile`), told by its extension rather than a stat — a
/// playlist FOLDER is named anything but `*.m3u`.
fn is_playlist_file_row(item: &ferrofin_db::entities::base_items::BaseItemEntity) -> bool {
    crate::item_type_lookup::kind_from_type_name(&item.type_)
        == Some(ferrofin_model::data::BaseItemKind::Playlist)
        && item
            .path
            .as_deref()
            .is_some_and(ferrofin_providers::is_playlist_file)
}

/// Whether the library scan's save writes `item`'s `DateModified` as the
/// saved row carries it, `NULL` too, rather than keeping a stored one over a
/// `NULL`: a directory's (it has none, [`path_is_directory`]), and a
/// path-less item's — no stat ever sets it, so the saved row's is the
/// stored one, `Folder.AddChild`'s stamp on a new row, or none after a
/// replace (`MergeBaseItemData` takes the provider result's `MinValue`).
#[must_use]
pub fn date_modified_follows_save(
    item: &ferrofin_db::entities::base_items::BaseItemEntity,
) -> bool {
    path_is_directory(item) || item.path.as_deref().is_none_or(str::is_empty)
}

/// Whether the parsed `Data` object carries a `LinkedChildren` key at all —
/// the presence signal that Jellyfin (or a prior Ferrofin sync) owns this blob.
#[cfg(test)]
#[must_use]
pub fn has_linked_children_key(data: &Map<String, Value>) -> bool {
    data.contains_key("LinkedChildren")
}

/// Serializes a mutated `Data` object back to its column text.
///
/// # Errors
/// Never in practice (`Map<String, Value>` always serializes); surfaced as a
/// [`ServiceError`] to keep callers on one error path.
fn data_to_string(data: &Map<String, Value>) -> Result<String, ServiceError> {
    serde_json::to_string(&Value::Object(data.clone()))
        .map_err(|e| ServiceError::Backend(format!("serialize Data JSON: {e}")))
}

/// The stored type names of playlists and box sets (the containers whose
/// 10.11 `Data` JSON carried membership).
fn container_type_names() -> [&'static str; 2] {
    [
        stored_type_name(BaseItemKind::Playlist)
            .unwrap_or("MediaBrowser.Controller.Playlists.Playlist"),
        stored_type_name(BaseItemKind::BoxSet)
            .unwrap_or("MediaBrowser.Controller.Entities.Movies.BoxSet"),
    ]
}

/// [`sync_container_data_in`] in a writer transaction of its own.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
#[cfg(test)]
pub async fn sync_container_data(db: &Database, container: Uuid) -> Result<(), ServiceError> {
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    sync_container_data_in(&mut tx, container).await?;
    tx.commit().await.map_err(db_err)
}

/// Rewrites a playlist's owner / open-access / shares keys in its `Data` JSON
/// from the Ferrofin tables — call after any ownership / share mutation (12.0
/// still stores those in `Data`; membership it does not — see the body). A
/// missing row or a non-playlist type is a no-op (deletions race here harmlessly).
///
/// It runs on a connection the caller holds, normally a writer transaction, so
/// a table change and its `Data` sync commit together and each sync reflects
/// the tables at its own point in the writer's order: a sync that read before a
/// share change committed cannot write its older `Shares` after that change's
/// own sync, where it would leave `Data` disagreeing with the tables (see the
/// module doc for why the copy must stay exact).
pub(crate) async fn sync_container_data_in(
    conn: &mut sql::Conn<'_>,
    container: Uuid,
) -> Result<(), ServiceError> {
    let [playlist_type, _] = container_type_names();
    let container_db = guid_to_db(container);
    let Some((type_, data)): Option<(String, Option<String>)> =
        sql::query_as(r#"SELECT "Type", "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&container_db)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?
    else {
        return Ok(());
    };
    if !container_type_names().contains(&type_.as_str()) {
        return Ok(());
    }
    let is_playlist = type_ == playlist_type;

    // 12.0 marks `Folder.LinkedChildren` `[JsonIgnore]`: membership lives in
    // the `LinkedChildren` table only and is never written into `Data` any
    // more. Only the playlist fields 12.0 still serialises are kept current.
    if !is_playlist {
        return Ok(());
    }
    let mut map = parse_data(data.as_deref());

    if is_playlist {
        sync_playlist_meta(conn, &container_db, &mut map).await?;
    }

    sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
        .bind(&container_db)
        .bind(data_to_string(&map)?)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// [`sync_container_data_in`] after a whole-row save of `playlist`, when the
/// permission tables hold its permissions (it has a `FerrofinPlaylists` row):
/// the saved row was read earlier, and its copy of the keys must not undo a
/// share change committed since. Without that row the playlist has no share
/// rows either (a share change imports it first,
/// [`import_playlist_meta_if_missing_in`]), and `Data` is the only record of
/// its permissions (visibility reads them there), so it keeps what the save
/// wrote.
pub(crate) async fn sync_saved_playlist_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
) -> Result<(), ServiceError> {
    let has_row: Option<i32> =
        sql::query_scalar(r#"SELECT 1 FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1"#)
            .bind(guid_to_db(playlist))
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
    if has_row.is_none() {
        return Ok(());
    }
    sync_container_data_in(conn, playlist).await
}

/// Imports a playlist's owner / open-access / shares from its `Data` keys
/// when it has no `FerrofinPlaylists` row yet, as the next boot's
/// [`reconcile_playlist_permissions`] would: call before a share change, so
/// the change lands in tables that hold all of the playlist's permissions,
/// which a later whole-row save re-derives `Data` from
/// ([`sync_saved_playlist_in`]). A playlist with that row, or no playlist, is
/// a no-op.
pub(crate) async fn import_playlist_meta_if_missing_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
) -> Result<(), ServiceError> {
    let [playlist_type, _] = container_type_names();
    let container_db = guid_to_db(playlist);
    let pending: Option<Option<String>> = sql::query_scalar(
        r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1 AND "Type" = ?2
           AND NOT EXISTS (SELECT 1 FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1)"#,
    )
    .bind(&container_db)
    .bind(playlist_type)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some(data) = pending else {
        return Ok(());
    };
    import_playlist_meta(conn, &container_db, &parse_data(data.as_deref())).await
}

/// A playlist's owner, open access and shares (C# `Playlist.OwnerUserId`,
/// `OpenAccess` and `Shares`), as [`playlist_permissions_in`] reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlaylistPermissions {
    /// The owner; `None` for an unowned playlist.
    pub(crate) owner: Option<Uuid>,
    /// Whether every user may read the playlist.
    pub(crate) open_access: bool,
    /// The shares of users that exist, in `Shares` order.
    pub(crate) shares: Vec<ferrofin_model::entities_media::PlaylistUserPermissions>,
}

/// The playlists `user` owns: those whose `FerrofinPlaylists` row names
/// them, and those no boot has imported yet whose `Data` `OwnerUserId` does.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying query fails.
pub(crate) async fn playlists_owned_by(
    db: &Database,
    user: Uuid,
) -> Result<Vec<Uuid>, ServiceError> {
    let [playlist_type, _] = container_type_names();
    let rows: Vec<(String, bool, Option<String>)> = sql::query_as(
        r#"SELECT bi."Id", p."PlaylistId" IS NOT NULL,
                  CASE WHEN p."PlaylistId" IS NULL THEN bi."Data" END
           FROM "BaseItems" bi
           LEFT JOIN "FerrofinPlaylists" p ON p."PlaylistId" = bi."Id"
           WHERE bi."Type" = ?1 AND (p."OwnerUserId" = ?2 OR p."PlaylistId" IS NULL)"#,
    )
    .bind(playlist_type)
    .bind(guid_to_db(user))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .filter(|(_, imported, data)| {
            *imported
                || parse_data(data.as_deref())
                    .get("OwnerUserId")
                    .and_then(Value::as_str)
                    .and_then(|owner| Uuid::parse_str(owner).ok())
                    == Some(user)
        })
        .filter_map(|(id, _, _)| Uuid::parse_str(&id).ok())
        .collect())
}

/// A playlist's permissions from its `FerrofinPlaylists` and
/// `FerrofinPlaylistShares` rows. The shares are those of users that still
/// have a `Users` row (a deleted user's share stays on the playlist), in
/// share order (the `Playlist.Shares` order upstream reads; see
/// [`share_playlist_in`]). `None` when the playlist has no
/// `FerrofinPlaylists` row.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn playlist_permissions_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
) -> Result<Option<PlaylistPermissions>, ServiceError> {
    let playlist_db = guid_to_db(playlist);
    let row: Option<(Option<String>, bool)> = sql::query_as(
        r#"SELECT p."OwnerUserId", p."OpenAccess"
           FROM "FerrofinPlaylists" p JOIN "BaseItems" bi ON bi."Id" = p."PlaylistId"
           WHERE p."PlaylistId" = ?1"#,
    )
    .bind(&playlist_db)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    let Some((owner, open_access)) = row else {
        return Ok(None);
    };
    let rows: Vec<(String, bool)> = sql::query_as(
        r#"SELECT s."UserId", s."CanEdit" FROM "FerrofinPlaylistShares" s
           WHERE s."PlaylistId" = ?1
             AND EXISTS (SELECT 1 FROM "Users" u WHERE u."Id" = s."UserId")
           ORDER BY s.rowid"#,
    )
    .bind(&playlist_db)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let shares = rows
        .into_iter()
        .filter_map(|(user, can_edit)| {
            Uuid::parse_str(&user).ok().map(|user| {
                ferrofin_model::entities_media::PlaylistUserPermissions::new(user, can_edit)
            })
        })
        .collect();
    Ok(Some(PlaylistPermissions {
        owner: owner.as_deref().and_then(|o| Uuid::parse_str(o).ok()),
        open_access,
        shares,
    }))
}

/// Records that `container`'s `playlist.xml` or `collection.xml` is older than
/// the database (gl-2318), on the transaction of the change that made it so:
/// until the file is written, a refresh writes it instead of reading it. Each
/// change is a mark of its own, so writing the file for one leaves a later
/// one's ([`ItemPersistenceService::clear_stale_container_file`]).
///
/// [`ItemPersistenceService::clear_stale_container_file`]: ferrofin_traits::persistence::ItemPersistenceService::clear_stale_container_file
///
/// # Errors
/// Returns [`ServiceError`] if the underlying query fails.
pub(crate) async fn mark_file_stale_in(
    conn: &mut sql::Conn<'_>,
    container_db: &str,
) -> Result<(), ServiceError> {
    sql::query(
        r#"INSERT INTO "FerrofinStaleContainerFiles" ("ItemId", "Change")
           SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM "BaseItems" WHERE "Id" = ?1)
           ON CONFLICT ("ItemId") DO UPDATE SET "Change" = excluded."Change""#,
    )
    .bind(container_db)
    .bind(Uuid::new_v4().simple().to_string())
    .execute(conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// The mark [`mark_file_stale_in`] left on `container`, if it has one.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying query fails.
pub(crate) async fn stale_file_in(
    conn: &mut sql::Conn<'_>,
    container_db: &str,
) -> Result<Option<String>, ServiceError> {
    sql::query_scalar(r#"SELECT "Change" FROM "FerrofinStaleContainerFiles" WHERE "ItemId" = ?1"#)
        .bind(container_db)
        .fetch_optional(conn)
        .await
        .map_err(db_err)
}

/// Makes `heir` the owner of `playlist` and drops `heir`'s share, with the
/// `Data` sync and the file's mark ([`mark_file_stale_in`]), on a connection
/// the caller holds (normally a writer transaction, so they commit together):
/// C# `RemovePlaylistsAsync`'s `OwnerUserId = rankedShares[0].UserId` and
/// `Shares = rankedShares.Skip(1)`.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn hand_playlist_to_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
    heir: Uuid,
) -> Result<(), ServiceError> {
    let (playlist_db, heir_db) = (guid_to_db(playlist), guid_to_db(heir));
    sql::query(r#"UPDATE "FerrofinPlaylists" SET "OwnerUserId" = ?2 WHERE "PlaylistId" = ?1"#)
        .bind(&playlist_db)
        .bind(&heir_db)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1 AND "UserId" = ?2"#)
        .bind(&playlist_db)
        .bind(&heir_db)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    // `Shares = rankedShares.Skip(1)`: the rest, editors first, each group in
    // its share order (`OrderByDescending(x => x.CanEdit)` is stable).
    let mut rest: Vec<(String, bool)> = sql::query_as(
        r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares"
           WHERE "PlaylistId" = ?1 ORDER BY rowid"#,
    )
    .bind(&playlist_db)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    rest.sort_by_key(|(_, can_edit)| !can_edit);
    sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#)
        .bind(&playlist_db)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    for (user, can_edit) in rest {
        sql::query(
            r#"INSERT INTO "FerrofinPlaylistShares" ("PlaylistId", "UserId", "CanEdit")
               VALUES (?1, ?2, ?3)"#,
        )
        .bind(&playlist_db)
        .bind(user)
        .bind(can_edit)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    }
    mark_file_stale_in(conn, &playlist_db).await?;
    sync_container_data_in(conn, playlist).await
}

/// Shares `playlist` with `user`, last in its share order, on a connection the
/// caller holds, so it commits with its `Data` sync: C# `AddUserToShares`
/// removes an existing entry and appends (a re-share moves the user to the
/// end, with its new `CanEdit`).
///
/// The share order is the rows' `rowid` order. Every writer inserts in the
/// order upstream's `Shares` list holds (a create or an update in the
/// request's order, the boot import in `Data`'s, a hand-over editors
/// first), and every reader and the `Data` sync read in it. A whole list is
/// written with [`add_listed_shares_in`].
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn share_playlist_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
    user: Uuid,
    can_edit: bool,
) -> Result<(), ServiceError> {
    let (playlist_db, user_db) = (guid_to_db(playlist), guid_to_db(user));
    sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1 AND "UserId" = ?2"#)
        .bind(&playlist_db)
        .bind(&user_db)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    sql::query(
        r#"INSERT INTO "FerrofinPlaylistShares" ("PlaylistId", "UserId", "CanEdit")
           VALUES (?1, ?2, ?3)"#,
    )
    .bind(&playlist_db)
    .bind(&user_db)
    .bind(can_edit)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Writes the share list a create, an update or the boot import gives
/// `playlist` (C# `Shares = request.Users`, or `Data`'s `Shares`), in its
/// order, after the caller cleared the old rows.
///
/// Upstream stores every entry and grants edit when any entry for the caller
/// can (`Shares.Any(s => s.CanEdit && …)`). The share table holds one row per
/// user, so a user listed more than once keeps one share, at their first
/// entry's place (where upstream's `FirstOrDefault` readers find them), that
/// can edit when any of their entries can.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn add_listed_shares_in(
    conn: &mut sql::Conn<'_>,
    playlist_db: &str,
    shares: &[(Uuid, bool)],
) -> Result<(), ServiceError> {
    for &(user, can_edit) in shares {
        sql::query(
            r#"INSERT INTO "FerrofinPlaylistShares" ("PlaylistId", "UserId", "CanEdit")
               VALUES (?1, ?2, ?3)
               ON CONFLICT("PlaylistId", "UserId") DO UPDATE
               SET "CanEdit" = "CanEdit" OR excluded."CanEdit""#,
        )
        .bind(playlist_db)
        .bind(guid_to_db(user))
        .bind(can_edit)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    }
    Ok(())
}

/// A playlist's owner and every share row, in share order, from the
/// permission tables (what the `Data` copy is synced from); `None` when it
/// has no `FerrofinPlaylists` row.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn playlist_ownership(
    db: &Database,
    playlist: Uuid,
) -> Result<Option<ferrofin_traits::persistence::PlaylistOwnership>, ServiceError> {
    let playlist_db = guid_to_db(playlist);
    let owner: Option<Option<String>> = sql::query_scalar(
        r#"SELECT "OwnerUserId" FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1"#,
    )
    .bind(&playlist_db)
    .fetch_optional(db.pool())
    .await
    .map_err(db_err)?;
    let Some(owner) = owner else {
        return Ok(None);
    };
    let shares: Vec<(String, bool)> = sql::query_as(
        r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares"
           WHERE "PlaylistId" = ?1 ORDER BY rowid"#,
    )
    .bind(&playlist_db)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    Ok(Some(ferrofin_traits::persistence::PlaylistOwnership {
        owner: owner
            .as_deref()
            .and_then(|owner| Uuid::parse_str(owner).ok()),
        shares: shares
            .into_iter()
            .filter_map(|(user, can_edit)| {
                Uuid::parse_str(&user).ok().map(|user| {
                    ferrofin_model::entities_media::PlaylistUserPermissions::new(user, can_edit)
                })
            })
            .collect(),
    }))
}

/// Merges the shares a playlist's `playlist.xml` names into its share rows,
/// as `PlaylistMetadataService.MergeData` merges `Shares`: `file` replaces the
/// stored rows when `replace` is set or none is stored — an empty `file`
/// removes every share — else its entries come first and the stored shares
/// of the users it does not name follow, each user once (`DistinctBy(s =>
/// s.UserId)`, the first entry kept). The playlist has its
/// `FerrofinPlaylists` row by then (the caller writes it), and `Data`
/// follows the rows. On a connection the caller holds, normally a writer
/// transaction.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn merge_playlist_shares_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
    file: &[ferrofin_model::entities_media::PlaylistUserPermissions],
    replace: bool,
) -> Result<(), ServiceError> {
    let playlist_db = guid_to_db(playlist);
    let stored: Vec<(String, bool)> = sql::query_as(
        r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares"
           WHERE "PlaylistId" = ?1 ORDER BY rowid"#,
    )
    .bind(&playlist_db)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let mut merged: Vec<(Uuid, bool)> = file.iter().map(|s| (s.user_id, s.can_edit)).collect();
    if !replace && !stored.is_empty() {
        merged.extend(
            stored
                .iter()
                .filter_map(|(user, can_edit)| Some((Uuid::parse_str(user).ok()?, *can_edit))),
        );
        let mut seen = std::collections::HashSet::new();
        merged.retain(|(user, _)| seen.insert(*user));
    }
    sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#)
        .bind(&playlist_db)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    add_listed_shares_in(conn, &playlist_db, &merged).await?;
    sync_container_data_in(conn, playlist).await
}

/// Folds a playlist's owner / open-access / shares permission rows into its
/// parsed `Data` object (the `OwnerUserId` / `OpenAccess` / `Shares` keys).
async fn sync_playlist_meta(
    conn: &mut sql::Conn<'_>,
    container_db: &str,
    map: &mut Map<String, Value>,
) -> Result<(), ServiceError> {
    let meta: Option<(Option<String>, bool)> = sql::query_as(
        r#"SELECT "OwnerUserId", "OpenAccess" FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1"#,
    )
    .bind(container_db)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    if let Some((owner, open_access)) = meta {
        if let Some(owner_id) = owner.as_deref().and_then(|o| Uuid::parse_str(o).ok()) {
            map.insert("OwnerUserId".to_owned(), Value::String(json_guid(owner_id)));
        }
        map.insert("OpenAccess".to_owned(), Value::Bool(open_access));
    }
    let shares: Vec<(String, bool)> = sql::query_as(
        r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares"
           WHERE "PlaylistId" = ?1 ORDER BY rowid"#,
    )
    .bind(container_db)
    .fetch_all(&mut *conn)
    .await
    .map_err(db_err)?;
    let shares: Vec<ShareJson> = shares
        .into_iter()
        .filter_map(|(user, can_edit)| {
            Uuid::parse_str(&user).ok().map(|u| ShareJson {
                user_id: json_guid(u),
                can_edit,
            })
        })
        .collect();
    map.insert(
        "Shares".to_owned(),
        serde_json::to_value(&shares)
            .map_err(|e| ServiceError::Backend(format!("serialize Shares: {e}")))?,
    );
    Ok(())
}

/// Imports the owner / open-access / shares of each playlist that has no
/// `FerrofinPlaylists` row yet from its `Data` JSON into the Ferrofin
/// permission tables — run on every boot, before the first request is served:
/// a playlist without its row is treated as owner-accessible by every caller.
/// That is every playlist of a newly adopted database (12.0 still serialises
/// these keys) and one a scan saved but stopped before writing its row. A
/// playlist with a row is left alone: the tables are the source of truth once
/// imported, so a `Data` that fell behind them brings nothing back. One whose
/// `Data` names none of the keys is skipped and keeps no row. Membership is
/// deliberately NOT imported here (the JSON copy is frozen on a 12.0 database)
/// — that is the one-shot [`crate::adoption_repairs::import_membership_once`].
///
/// Returns the number of playlists imported.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub async fn reconcile_playlist_permissions(db: &Database) -> Result<usize, ServiceError> {
    let [playlist_type, _] = container_type_names();
    let rows: Vec<(String, Option<String>)> = sql::query_as(
        r#"SELECT bi."Id", bi."Data" FROM "BaseItems" bi
           WHERE bi."Type" = ?1
             AND NOT EXISTS (SELECT 1 FROM "FerrofinPlaylists" p WHERE p."PlaylistId" = bi."Id")"#,
    )
    .bind(playlist_type)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)?;
    let mut imported = 0usize;
    for (id, data) in rows {
        let map = parse_data(data.as_deref());
        let keys = ["OwnerUserId", "OpenAccess", "Shares"];
        let present = keys.iter().filter(|k| map.contains_key(**k)).count();
        if present == 0 {
            continue;
        }
        let Ok(playlist) = Uuid::parse_str(&id) else {
            continue;
        };
        if present < keys.len() {
            tracing::debug!(
                item_id = %playlist,
                "playlist Data lacks some permission keys; importing their defaults"
            );
        }
        // The import re-checks for the row and reads before it writes: take the
        // write lock first, as the previous version may still be writing.
        let mut tx = db.writer().begin_write().await.map_err(db_err)?;
        import_playlist_meta_if_missing_in(&mut tx, playlist).await?;
        tx.commit().await.map_err(db_err)?;
        imported += 1;
    }
    if imported > 0 {
        tracing::debug!(imported, "imported playlist permissions from Data JSON");
    }
    Ok(imported)
}

/// Sets a single key in an item's `Data` JSON, preserving everything else, on
/// a connection the caller holds — normally a writer transaction, so the key
/// commits with the change it belongs to, and the read sees that change's
/// uncommitted rows.
///
/// # Errors
/// Returns [`ServiceError`] if the underlying queries fail.
pub(crate) async fn set_data_key_in(
    conn: &mut sql::Conn<'_>,
    item: Uuid,
    key: &str,
    value: Value,
) -> Result<(), ServiceError> {
    let item_db = guid_to_db(item);
    let data: Option<Option<String>> =
        sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&item_db)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
    let Some(data) = data else { return Ok(()) };
    let mut map = parse_data(data.as_deref());
    map.insert(key.to_owned(), value);
    sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
        .bind(&item_db)
        .bind(data_to_string(&map)?)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// What [`import_membership`] did with one container's entries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImportedMembership {
    /// Rows written.
    pub(crate) written: usize,
    /// Entries [`resolve_linked_child`] could not resolve.
    pub(crate) dropped: usize,
}

/// Replaces `container_db`'s `LinkedChildren` rows with the `LinkedChildren`
/// array of its `Data` JSON (C# `MigrateLinkedChildren.Perform`). Each entry
/// is resolved by [`resolve_linked_child`] against `containing_folder`, and
/// one that does not resolve is dropped and counted; ordinals count resolved
/// entries. A playlist (`keep_repeats`) keeps every entry; any other container
/// keeps one row per child, a `LocalAlternateVersion` before a
/// `LinkedAlternateVersion` before the rest, each at its own ordinal.
pub(crate) async fn import_membership(
    tx: &mut sql::Conn<'_>,
    container_db: &str,
    containing_folder: Option<&str>,
    keep_repeats: bool,
    map: &Map<String, Value>,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<ImportedMembership, ServiceError> {
    let mut resolved: Vec<(i64, String, i64)> = Vec::new();
    let mut dropped = 0usize;
    for child in &read_linked_children(map) {
        let Some(child_db) =
            resolve_linked_child(tx, child, containing_folder, virtual_paths).await?
        else {
            tracing::debug!(
                item_id = %container_db.to_ascii_lowercase(),
                child_id = child.item_id.as_deref(),
                path = child.path.as_deref(),
                "dropping unresolvable LinkedChildren entry"
            );
            dropped += 1;
            continue;
        };
        let discriminant = CHILD_TYPES
            .iter()
            .find(|(_, n)| *n == child.child_type)
            .map_or(0, |(d, _)| *d);
        let order = i64::try_from(resolved.len()).unwrap_or(i64::MAX);
        resolved.push((order, child_db, discriminant));
    }
    if !keep_repeats {
        // Stable, so the first entry of a rank wins.
        resolved.sort_by_key(|(_, _, t)| match *t {
            LOCAL_ALTERNATE_VERSION => 0,
            LINKED_ALTERNATE_VERSION => 1,
            _ => 2,
        });
        let mut seen = std::collections::HashSet::new();
        resolved.retain(|(_, child, _)| seen.insert(child.clone()));
    }
    sql::query(r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1"#)
        .bind(container_db)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    for (order, child_db, discriminant) in &resolved {
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, ?2, ?3, ?4)"#,
        )
        .bind(container_db)
        .bind(order)
        .bind(child_db)
        .bind(discriminant)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    }
    Ok(ImportedMembership {
        written: resolved.len(),
        dropped,
    })
}

/// C# `MigrateLinkedChildren.ResolveChildId`: the cached `ItemId` while its
/// row exists (10.x re-resolved a stale one from the path), then the exact
/// `Path`, then a relative `Path` made absolute against `containing_folder`
/// (10.x resolved entries relative to their container), then `LibraryItemId`
/// while its row exists. `None` when nothing resolves.
pub(crate) async fn resolve_linked_child(
    tx: &mut sql::Conn<'_>,
    child: &LinkedChildJson,
    containing_folder: Option<&str>,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<Option<String>, ServiceError> {
    if let Some(id) = live_item(tx, child.item_id.as_deref()).await? {
        return Ok(Some(id));
    }
    if let Some(path) = child.path.as_deref().filter(|p| !p.is_empty()) {
        if let Some(id) = item_by_path(tx, path, virtual_paths).await? {
            return Ok(Some(id));
        }
        let rooted = matches!(
            std::path::Path::new(path).components().next(),
            Some(std::path::Component::RootDir | std::path::Component::Prefix(_))
        );
        // `Path.GetFullPath(Path.Combine(folder, path))`: a relative folder
        // (a relative `--data-dir`) is anchored at the working directory.
        let absolute = containing_folder
            .filter(|f| !rooted && !f.is_empty())
            .and_then(|f| std::path::absolute(std::path::Path::new(f).join(path)).ok())
            .map(|p| ferrofin_util::path_helper::get_full_path(&p.to_string_lossy()));
        if let Some(absolute) = absolute
            && let Some(id) = item_by_path(tx, &absolute.to_string_lossy(), virtual_paths).await?
        {
            return Ok(Some(id));
        }
    }
    live_item(tx, child.library_item_id.as_deref()).await
}

/// `raw` as a stored id when it parses as a GUID whose row exists.
async fn live_item(
    tx: &mut sql::Conn<'_>,
    raw: Option<&str>,
) -> Result<Option<String>, ServiceError> {
    let Some(id) = raw.and_then(|r| Uuid::parse_str(r).ok()) else {
        return Ok(None);
    };
    sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)
}

/// The id of an item stored at exactly `path` (the lowest id on a tie):
/// `FindByPath` seeks the stored form (`GetPathToSave`), which is how
/// Jellyfin stores a row under its data or metadata directory, and the
/// resolved one too (gl-1581).
pub(crate) async fn item_by_path(
    tx: &mut sql::Conn<'_>,
    path: &str,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<Option<String>, ServiceError> {
    sql::query_scalar(
        r#"SELECT "Id" FROM "BaseItems" WHERE "Path" IN (?1, ?2) ORDER BY "Id" LIMIT 1"#,
    )
    .bind(virtual_paths.reverse(path))
    .bind(path)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)
}

/// Upserts a playlist's owner / open-access row and replaces its shares from
/// the `OwnerUserId` / `OpenAccess` / `Shares` keys of its `Data` JSON — the
/// fields 12.0 still serialises there, so the JSON is current on every path.
pub(crate) async fn import_playlist_meta(
    tx: &mut sql::Conn<'_>,
    container_db: &str,
    map: &Map<String, Value>,
) -> Result<(), ServiceError> {
    {
        let owner = map
            .get("OwnerUserId")
            .and_then(Value::as_str)
            .and_then(|s| Uuid::parse_str(s).ok());
        let open_access = map
            .get("OpenAccess")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        sql::query(
            r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
               VALUES (?1, ?2, ?3)
               ON CONFLICT("PlaylistId") DO UPDATE
               SET "OwnerUserId" = excluded."OwnerUserId",
                   "OpenAccess" = excluded."OpenAccess""#,
        )
        .bind(container_db)
        .bind(owner.map(guid_to_db))
        .bind(open_access)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let shares: Vec<ShareJson> = map
            .get("Shares")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#)
            .bind(container_db)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let shares: Vec<(Uuid, bool)> = shares
            .iter()
            .filter_map(|share| {
                Uuid::parse_str(&share.user_id)
                    .ok()
                    .map(|user| (user, share.can_edit))
            })
            .collect();
        add_listed_shares_in(tx, container_db, &shares).await?;
    }
    Ok(())
}

/// Test-only: records `owner` as the owner of `playlist` in
/// `FerrofinPlaylists`, keeping the raw SQL inside the persistence boundary.
#[cfg(test)]
pub(crate) async fn seed_playlist_owner(db: &Database, playlist: Uuid, owner: Uuid) {
    sql::query(
        r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
           VALUES (?1, ?2, 0)"#,
    )
    .bind(guid_to_db(playlist))
    .bind(guid_to_db(owner))
    .execute(db.writer())
    .await
    .expect("seed playlist owner");
}

/// Test-only: drops `playlist`'s permission row and share rows (not its
/// `Data`), as for a playlist no boot has imported yet, then runs the boot
/// import, so the tables hold what `Data` alone gives them: a test proves
/// `Data` is an exact copy of the tables, or that the import reads it right.
#[cfg(test)]
pub(crate) async fn reimport_from_data(db: &Database, playlist: Uuid) {
    for table in ["FerrofinPlaylistShares", "FerrofinPlaylists"] {
        sql::query(sql::AssertSqlSafe(format!(
            r#"DELETE FROM "{table}" WHERE "PlaylistId" = ?1"#
        )))
        .bind(guid_to_db(playlist))
        .execute(db.writer())
        .await
        .expect("forget playlist permissions");
    }
    let imported = reconcile_playlist_permissions(db)
        .await
        .expect("boot import");
    assert_eq!(imported, 1, "`Data` names none of the permission keys");
}

/// Test-only: makes every write of `item`'s `Data` fail, to prove an edit that
/// changes no `Data` key never writes it, or to fail an edit at its `Data` sync.
#[cfg(test)]
pub(crate) async fn fail_data_writes_of(db: &Database, item: Uuid) {
    let of_item = format!(r#"OLD."Id" = '{}'"#, guid_to_db(item));
    ferrofin_db::test_support::writes::refuse_writes(
        db,
        r#"UPDATE OF "Data" ON "BaseItems""#,
        &of_item,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{seed_item, seed_named_item, test_db};
    use ferrofin_model::media_info::TransportStreamTimestamp;

    /// `PhysicalLocationsList` as the visibility check and the DTO's collection folders have always
    /// read it: anything but an array of strings in an object reads as no locations, and the
    /// strings of a mixed array are kept, tokens and case untouched.
    #[rstest::rstest]
    #[case::no_data(None, &[])]
    #[case::empty(Some(""), &[])]
    #[case::malformed(Some("{"), &[])]
    #[case::not_an_object(Some(r#"["/media/a"]"#), &[])]
    #[case::no_list(Some(r#"{"CollectionType":"movies"}"#), &[])]
    #[case::not_a_list(Some(r#"{"PhysicalLocationsList":"/media/a"}"#), &[])]
    #[case::other_casing(Some(r#"{"physicalLocationsList":["/media/a"]}"#), &[])]
    #[case::mixed_entries(
        Some(r#"{"PhysicalLocationsList":["/Media/A",1,null,"%MetadataPath%/b"]}"#),
        &["/Media/A", "%MetadataPath%/b"]
    )]
    fn stored_physical_locations_reads_the_list_as_stored(
        #[case] data: Option<&str>,
        #[case] expected: &[&str],
    ) {
        assert_eq!(stored_physical_locations(data), expected);
    }

    /// `Video.Timestamp` reads by Jellyfin's enum binding (a name, any case, or
    /// its number); a JSON null, an unknown name, no key and no blob are none.
    #[rstest::rstest]
    #[case(
        Some(r#"{"Timestamp":"Valid"}"#),
        Some(TransportStreamTimestamp::Valid)
    )]
    #[case(Some(r#"{"Timestamp":"none"}"#), Some(TransportStreamTimestamp::None))]
    #[case(Some(r#"{"Timestamp":1}"#), Some(TransportStreamTimestamp::Zero))]
    #[case(Some(r#"{"Timestamp":null}"#), None)]
    #[case(Some(r#"{"Timestamp":"sometimes"}"#), None)]
    #[case(Some(r#"{"Container":"ts"}"#), None)]
    #[case(None, None)]
    fn stored_timestamp_binds_as_jellyfin(
        #[case] data: Option<&str>,
        #[case] expected: Option<TransportStreamTimestamp>,
    ) {
        assert_eq!(stored_timestamp(data), expected);
    }

    /// A library's type reads by Jellyfin's binding and comes back by name: a
    /// number or a padded name classifies, an unknown name or `mixed` is none.
    #[rstest::rstest]
    #[case(Some(r#"{"CollectionType":"Movies"}"#), Some("movies"))]
    #[case(Some(r#"{"CollectionType":" boxsets "}"#), Some("boxsets"))]
    #[case(Some(r#"{"CollectionType":11}"#), Some("playlists"))]
    #[case(Some(r#"{"CollectionType":"mixed"}"#), None)]
    #[case(Some(r#"{"CollectionType":"nonsense"}"#), None)]
    #[case(Some(r#"{"ViewType":"movies"}"#), None)]
    #[case(None, None)]
    fn stored_collection_type_binds_as_jellyfin(
        #[case] data: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(stored_collection_type(data).as_deref(), expected);
    }

    /// `Video.UpdateFromResolvedItem` (`Video.cs:500-526`) over the `Data`
    /// blob: the `AdditionalParts`/`LocalAlternateVersions` the resolver's
    /// blob carries replace the stored ones when they differ as ordinal
    /// sequences (a stored list absent or `null` is `[]`), one it does not
    /// carry is left as stored, and its `VideoType` replaces the stored one;
    /// a blob naming no `VideoType` is no `Video` and moves nothing. The rule as the locked save's SQL runs it is checked against
    /// this one in the persistence service's tests.
    #[rstest::rstest]
    #[case::absent_is_empty(
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#),
        None
    )]
    #[case::empty_is_absent(
        Some(r#"{"AdditionalParts":[],"LocalAlternateVersions":[],"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        None
    )]
    #[case::null_is_empty(
        Some(r#"{"AdditionalParts":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#),
        None
    )]
    #[case::same_lists(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#),
        None
    )]
    #[case::parts_added(
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv","/m/c.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv","/m/c.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::reordered(
        Some(r#"{"AdditionalParts":["/m/c.mkv","/m/b.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv","/m/c.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv","/m/c.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::ordinal_case(
        Some(r#"{"LocalAlternateVersions":["/m/Heat - 4K.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"LocalAlternateVersions":["/m/heat - 4k.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"LocalAlternateVersions":["/m/heat - 4k.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::versions_gone(
        Some(
            r#"{"LocalAlternateVersions":["/m/x.mkv"],"Status":"Ended","VideoType":"VideoFile"}"#
        ),
        Some(r#"{"LocalAlternateVersions":[],"VideoType":"VideoFile"}"#),
        Some(r#"{"LocalAlternateVersions":[],"Status":"Ended","VideoType":"VideoFile"}"#)
    )]
    #[case::versions_not_resolved(
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        None
    )]
    #[case::parts_not_resolved_video_type_moves(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"Dvd"}"#),
        Some(r#"{"LocalAlternateVersions":[],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::resolved_null_is_empty(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#)
    )]
    #[case::video_type(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"Dvd"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::no_stored_blob(
        None,
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::not_a_video(
        Some(r#"{"AdditionalParts":["/m/b.mkv"]}"#),
        Some(r#"{"AdditionalParts":[]}"#),
        None
    )]
    #[case::no_resolved_blob(Some(r#"{"AdditionalParts":["/m/b.mkv"]}"#), None, None)]
    #[case::stored_not_an_object(Some("[1]"), Some(r#"{"VideoType":"VideoFile"}"#), None)]
    #[case::stored_malformed(Some("{"), Some(r#"{"VideoType":"VideoFile"}"#), None)]
    fn resolved_video_fields_replace_the_stored_ones(
        #[case] stored: Option<&str>,
        #[case] resolved: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            with_resolved_video_fields(stored, resolved).as_deref(),
            expected
        );
    }

    /// `Status` is read out of the blob as Jellyfin writes it
    /// (`"Status":"Ended"`), and only written when absent.
    #[test]
    fn series_status_round_trips_through_the_data_blob() {
        assert_eq!(read_series_status(None), None);
        assert_eq!(read_series_status(Some("")), None);
        assert_eq!(read_series_status(Some("not json")), None);
        assert_eq!(read_series_status(Some(r#"{"Status":null}"#)), None);
        assert_eq!(read_series_status(Some(r#"{"Status":""}"#)), None);
        assert_eq!(
            read_series_status(Some(r#"{"AirDays":[],"Status":"Ended","IsHD":false}"#)).as_deref(),
            Some("Ended")
        );

        let written = fill_series_status(Some(r#"{"AirDays":[]}"#), "Continuing").expect("written");
        assert_eq!(
            read_series_status(Some(&written)).as_deref(),
            Some("Continuing")
        );
        assert!(written.contains(r#""AirDays":[]"#), "other keys survive");
        // A NULL column grows a one-key blob.
        assert_eq!(
            fill_series_status(None, "Ended").as_deref(),
            Some(r#"{"Status":"Ended"}"#)
        );
        // Fill-if-empty: a stored value is never replaced.
        assert_eq!(fill_series_status(Some(&written), "Ended"), None);
    }

    /// `AirDays`/`AirTime` round-trip the same way, in the shape Jellyfin
    /// serializes (`"AirDays":["Monday"]`, `"AirTime":"20:00"`), and one
    /// parse yields all three series fields.
    #[test]
    fn series_air_days_and_time_round_trip_through_the_data_blob() {
        use ferrofin_model::dto::DayOfWeek;
        let fields = read_series_fields(Some(
            r#"{"AirDays":["Monday","Friday"],"AirTime":"20:00","Status":"Ended","IsHD":false}"#,
        ));
        assert_eq!(
            fields,
            SeriesFields {
                air_days: Some(vec![DayOfWeek::Monday, DayOfWeek::Friday]),
                air_time: Some("20:00".to_owned()),
                status: Some("Ended".to_owned()),
            }
        );
        // Absent, null and empty all read as unset.
        assert_eq!(read_series_fields(None), SeriesFields::default());
        assert_eq!(
            read_series_fields(Some(r#"{"AirDays":null,"AirTime":"","Status":null}"#)),
            SeriesFields::default()
        );
        // The empty array Jellyfin always writes reads as "no days".
        assert_eq!(
            read_series_fields(Some(r#"{"AirDays":[]}"#)).air_days,
            Some(Vec::new())
        );

        let written = fill_series_air(
            Some(r#"{"AirDays":[]}"#),
            &[DayOfWeek::Monday],
            Some("20:00"),
        )
        .expect("written");
        assert!(written.contains(r#""AirDays":["Monday"]"#), "{written}");
        assert!(written.contains(r#""AirTime":"20:00""#), "{written}");
        // Fill-if-empty per key: stored days stay, a missing time is filled.
        let again = fill_series_air(Some(&written), &[DayOfWeek::Sunday], Some("21:00"));
        assert_eq!(again, None);
        let only_time = fill_series_air(
            Some(r#"{"AirDays":["Monday"]}"#),
            &[DayOfWeek::Sunday],
            Some("21:00"),
        )
        .expect("time filled");
        assert!(only_time.contains(r#""AirDays":["Monday"]"#));
        assert!(only_time.contains(r#""AirTime":"21:00""#));
        // Nothing to write ⇒ no rewrite.
        assert_eq!(fill_series_air(None, &[], None), None);
        assert_eq!(fill_series_air(None, &[], Some("")), None);
    }

    /// Seeds a movie with an on-disk path so path-only links resolve.
    async fn seed_movie_with_path(db: &Database, id: Uuid, path: &str) {
        seed_item(db, id, BaseItemKind::Movie).await;
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .bind(path)
            .execute(db.writer())
            .await
            .expect("set path");
    }

    #[tokio::test]
    async fn sync_writes_playlist_data_in_jellyfin_shape() {
        let db = test_db().await;
        let playlist = Uuid::new_v4();
        let child = Uuid::new_v4();
        let owner = Uuid::new_v4();
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "Mix").await;
        seed_movie_with_path(&db, child, "/m/a.mkv").await;
        sql::query(
            r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
               VALUES (?1, ?2, 1)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(owner))
        .execute(db.writer())
        .await
        .expect("meta");
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "ChildId", "ChildType", "SortOrder")
               VALUES (?1, ?2, 0, 0)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(child))
        .execute(db.writer())
        .await
        .expect("edge");

        sync_container_data(&db, playlist).await.expect("sync");

        let data: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(playlist))
                .fetch_one(db.pool())
                .await
                .expect("data");
        let map = parse_data(data.as_deref());
        assert_eq!(
            map.get("OwnerUserId").and_then(Value::as_str),
            Some(json_guid(owner).as_str())
        );
        assert_eq!(map.get("OpenAccess").and_then(Value::as_bool), Some(true));
        // 12.0 marks Folder.LinkedChildren [JsonIgnore]: membership is table-only.
        assert!(!has_linked_children_key(&map));
        let _ = child;
    }

    /// `playlist_ownership` reads the permission rows, not a `Data` that lags
    /// them, and is `None` for a playlist without its row; the share merge
    /// replaces or unions (file first, each user once), its `Data` copy
    /// following the rows.
    #[tokio::test]
    async fn the_saver_reads_the_rows_and_the_file_merges_into_them() {
        use ferrofin_model::entities_media::PlaylistUserPermissions as Share;
        let db = test_db().await;
        let (playlist, legacy) = (Uuid::new_v4(), Uuid::new_v4());
        let (owner, a, b, c) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "Mix").await;
        seed_named_item(&db, legacy, BaseItemKind::Playlist, "Old").await;
        assert_eq!(playlist_ownership(&db, legacy).await.expect("read"), None);
        seed_playlist_owner(&db, playlist, owner).await;
        let merge = |file: Vec<Share>, replace: bool| {
            let db = db.clone();
            async move {
                let mut tx = db.writer().begin_write().await.expect("tx");
                merge_playlist_shares_in(&mut tx, playlist, &file, replace)
                    .await
                    .expect("merge");
                tx.commit().await.expect("commit");
            }
        };
        merge(vec![Share::new(a, true), Share::new(b, false)], false).await;
        // A `Data` that fell behind the rows is not what the saver writes.
        sql::query(r#"UPDATE "BaseItems" SET "Data" = '{"Shares":[]}' WHERE "Id" = ?1"#)
            .bind(guid_to_db(playlist))
            .execute(db.writer())
            .await
            .expect("lag");
        let read = playlist_ownership(&db, playlist)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(read.owner, Some(owner));
        assert_eq!(read.shares, [Share::new(a, true), Share::new(b, false)]);
        merge(vec![Share::new(c, false), Share::new(b, true)], false).await;
        let read = playlist_ownership(&db, playlist)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(
            read.shares,
            [
                Share::new(c, false),
                Share::new(b, true),
                Share::new(a, true)
            ]
        );
        merge(Vec::new(), true).await;
        let read = playlist_ownership(&db, playlist)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(read.shares, []);
        let data: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(playlist))
                .fetch_one(db.pool())
                .await
                .expect("data");
        assert_eq!(parse_data(data.as_deref())["Shares"], serde_json::json!([]));
    }

    /// An entry edit's `Data` sync that starts while a share revoke holds the
    /// writer must not write the pre-revoke `Shares` after the revoke's own
    /// sync: `Data` would then disagree with the tables, and an earlier
    /// Ferrofin's boot (a downgrade) rebuilds the shares from it.
    #[tokio::test]
    async fn a_sync_waiting_on_a_revoke_does_not_bring_the_share_back() {
        // File-backed: an in-memory database shares one connection between the
        // reader and writer pools, which hides the window.
        let dir = tempfile::tempdir().expect("tempdir");
        let db = ferrofin_db::test_support::file_db(&dir.path().join("sync.db")).await;
        let playlist = Uuid::new_v4();
        let bob = Uuid::new_v4();
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "Mix").await;
        seed_playlist_owner(&db, playlist, Uuid::new_v4()).await;
        sql::query(
            r#"INSERT INTO "FerrofinPlaylistShares" ("PlaylistId", "UserId", "CanEdit")
               VALUES (?1, ?2, 1)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(bob))
        .execute(db.writer())
        .await
        .expect("share");
        sync_container_data(&db, playlist).await.expect("sync");

        let mut revoke = db.writer().acquire().await.expect("writer");
        let edit_sync = tokio::spawn({
            let db = db.clone();
            async move { sync_container_data(&db, playlist).await }
        });
        // Long enough for a sync that reads outside the writer to read the
        // pre-revoke shares; the fixed sync waits for the writer whatever it is.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        sql::query(r#"DELETE FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#)
            .bind(guid_to_db(playlist))
            .execute(&mut revoke)
            .await
            .expect("revoke");
        sql::query(
            r#"UPDATE "BaseItems" SET "Data" = json_set("Data", '$.Shares', json('[]'))
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(playlist))
        .execute(&mut revoke)
        .await
        .expect("revoke sync");
        drop(revoke);
        edit_sync.await.expect("join").expect("edit sync");

        reimport_from_data(&db, playlist).await;
        let shares: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#,
        )
        .bind(guid_to_db(playlist))
        .fetch_one(db.pool())
        .await
        .expect("count");
        assert_eq!(shares, 0, "`Data` still names the revoked share");
    }

    #[tokio::test]
    async fn sync_leaves_box_sets_alone() {
        let db = test_db().await;
        let boxset = Uuid::new_v4();
        let child = Uuid::new_v4();
        seed_named_item(&db, boxset, BaseItemKind::BoxSet, "Set").await;
        seed_movie_with_path(&db, child, "/m/b.mkv").await;
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "ChildId", "ChildType", "SortOrder")
               VALUES (?1, ?2, 0, 0)"#,
        )
        .bind(guid_to_db(boxset))
        .bind(guid_to_db(child))
        .execute(db.writer())
        .await
        .expect("edge");

        sync_container_data(&db, boxset).await.expect("sync");

        let data: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(boxset))
                .fetch_one(db.pool())
                .await
                .expect("data");
        // A box set has nothing 12.0 still keeps in Data: no membership key.
        assert!(!has_linked_children_key(&parse_data(data.as_deref())));
    }

    #[tokio::test]
    async fn import_container_reads_jellyfin_written_data() {
        let db = test_db().await;
        let playlist = Uuid::new_v4();
        let by_id = Uuid::new_v4();
        let by_path = Uuid::new_v4();
        let owner = Uuid::new_v4();
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "FromJf").await;
        seed_movie_with_path(&db, by_id, "/m/one.mkv").await;
        seed_movie_with_path(&db, by_path, "/m/two.mkv").await;
        // A Jellyfin-shaped blob: first child linked by id, second by path only,
        // one share, owner set.
        let blob = format!(
            r#"{{"OwnerUserId":"{}","OpenAccess":false,
                "Shares":[{{"UserId":"{}","CanEdit":true}}],
                "LinkedChildren":[
                  {{"Path":"/m/one.mkv","Type":"Manual","ItemId":"{}"}},
                  {{"Path":"/m/two.mkv","Type":"Manual"}}]}}"#,
            json_guid(owner),
            json_guid(owner),
            json_guid(by_id)
        );
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(playlist))
            .bind(&blob)
            .execute(db.writer())
            .await
            .expect("plant blob");

        let map = parse_data(Some(&blob));
        let mut tx = db.writer().begin_write().await.expect("tx");
        import_membership(
            &mut tx,
            &guid_to_db(playlist),
            None,
            true,
            &map,
            &crate::virtual_paths::VirtualPathExpander::identity(),
        )
        .await
        .expect("import membership");
        import_playlist_meta(&mut tx, &guid_to_db(playlist), &map)
            .await
            .expect("import meta");
        tx.commit().await.expect("commit");
        // The every-boot permission pass leaves an imported playlist alone.
        let reconciled = reconcile_playlist_permissions(&db)
            .await
            .expect("reconcile");
        assert_eq!(reconciled, 0);

        let edges: Vec<(String, i64)> = sql::query_as(
            r#"SELECT "ChildId", "SortOrder" FROM "LinkedChildren"
               WHERE "ParentId" = ?1 ORDER BY "SortOrder""#,
        )
        .bind(guid_to_db(playlist))
        .fetch_all(db.pool())
        .await
        .expect("edges");
        assert_eq!(
            edges,
            vec![(guid_to_db(by_id), 0), (guid_to_db(by_path), 1)],
            "id-linked and path-only children both resolve, in order"
        );
        let (stored_owner, open): (Option<String>, bool) = sql::query_as(
            r#"SELECT "OwnerUserId", "OpenAccess" FROM "FerrofinPlaylists" WHERE "PlaylistId" = ?1"#,
        )
        .bind(guid_to_db(playlist))
        .fetch_one(db.pool())
        .await
        .expect("meta");
        assert_eq!(stored_owner.as_deref(), Some(guid_to_db(owner).as_str()));
        assert!(!open);
        let share: (String, bool) = sql::query_as(
            r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares" WHERE "PlaylistId" = ?1"#,
        )
        .bind(guid_to_db(playlist))
        .fetch_one(db.pool())
        .await
        .expect("share");
        assert_eq!(share, (guid_to_db(owner), true));
    }

    /// Once a playlist has its permission row the tables win: a boot leaves a
    /// revoked share revoked and a private playlist private whatever a stale
    /// `Data` says. A playlist with no row (adopted, or saved by a scan that
    /// stopped before its row) is still imported from `Data`, and one whose
    /// `Data` names no permission key still gets no row.
    #[tokio::test]
    async fn boot_imports_only_playlists_without_a_permission_row() {
        let db = test_db().await;
        let (imported, missing, keyless) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (owner, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let stale = serde_json::json!({
            "OwnerUserId": json_guid(owner),
            "OpenAccess": true,
            "Shares": [{"UserId": json_guid(bob), "CanEdit": true}],
        })
        .to_string();
        for playlist in [imported, missing] {
            crate::test_support::seed_item_with_data(
                &db,
                playlist,
                BaseItemKind::Playlist,
                "P",
                &stale,
            )
            .await;
        }
        crate::test_support::seed_item_with_data(
            &db,
            keyless,
            BaseItemKind::Playlist,
            "Keyless",
            r#"{"PlaylistMediaType":"Audio"}"#,
        )
        .await;
        // The tables hold `imported` private and unshared: a revoke whose
        // `Data` sync was lost.
        seed_playlist_owner(&db, imported, owner).await;

        let reconciled = reconcile_playlist_permissions(&db)
            .await
            .expect("reconcile");
        let meta = |playlist: Uuid| {
            let db = db.clone();
            async move {
                let row: Option<(Option<String>, bool)> = sql::query_as(
                    r#"SELECT "OwnerUserId", "OpenAccess" FROM "FerrofinPlaylists"
                       WHERE "PlaylistId" = ?1"#,
                )
                .bind(guid_to_db(playlist))
                .fetch_optional(db.pool())
                .await
                .expect("meta");
                let shares: Vec<(String, bool)> = sql::query_as(
                    r#"SELECT "UserId", "CanEdit" FROM "FerrofinPlaylistShares"
                       WHERE "PlaylistId" = ?1"#,
                )
                .bind(guid_to_db(playlist))
                .fetch_all(db.pool())
                .await
                .expect("shares");
                (row, shares)
            }
        };
        assert_eq!(
            meta(imported).await,
            (Some((Some(guid_to_db(owner)), false)), Vec::new()),
            "the tables win: no share and no open access come back"
        );
        assert_eq!(
            meta(missing).await,
            (
                Some((Some(guid_to_db(owner)), true)),
                vec![(guid_to_db(bob), true)]
            ),
            "a playlist without a row is imported from `Data`"
        );
        assert_eq!(meta(keyless).await, (None, Vec::new()));
        assert_eq!(reconciled, 1, "only the playlist without a row is imported");
    }

    #[tokio::test]
    async fn sync_keeps_membership_out_of_data_and_playlist_meta_in() {
        let db = test_db().await;
        let playlist = Uuid::new_v4();
        let child = Uuid::new_v4();
        let owner = Uuid::new_v4();
        seed_named_item(&db, playlist, BaseItemKind::Playlist, "Mine").await;
        seed_movie_with_path(&db, child, "/m/c.mkv").await;
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, 0, ?2, 0)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(child))
        .execute(db.writer())
        .await
        .expect("edge");
        sql::query(
            r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
               VALUES (?1, ?2, 1)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(owner))
        .execute(db.writer())
        .await
        .expect("meta");

        sync_container_data(&db, playlist).await.expect("sync");

        let data: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(playlist))
                .fetch_one(db.pool())
                .await
                .expect("data");
        let map = parse_data(data.as_deref());
        // 12.0 marks Folder.LinkedChildren [JsonIgnore]: the table is the store.
        assert!(!has_linked_children_key(&map));
        assert_eq!(
            map.get("OwnerUserId").and_then(Value::as_str),
            Some(json_guid(owner).as_str())
        );
        assert_eq!(map.get("OpenAccess").and_then(Value::as_bool), Some(true));
        assert!(map.get("Shares").and_then(Value::as_array).is_some());
    }

    /// A verbatim playlist `Data` blob captured from a real 10.11.8 database.
    const REAL_PLAYLIST_DATA: &str = r#"{"OwnerUserId":"dc68cd3609094b02b1298b1ba641a16a","OpenAccess":true,"Shares":[],"PlaylistMediaType":"Video","IsRoot":false,"LinkedChildren":[{"Path":"/media/synth/movies/Movie 0001 (2020)/Movie 0001 (2020).mkv","Type":"Manual","ItemId":"d37ecb9d75b0c0a8e9ecb0a864ec670e"},{"Path":"/media/synth/movies/Movie 0002 (2020)/Movie 0002 (2020).mkv","Type":"Manual","ItemId":"cadc886bd825b379272a2a9b70b975f1"}],"IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"ExtraIds":[],"DateLastSaved":"2026-08-11T17:47:45.2295144Z","RemoteTrailers":[]}"#;

    /// A verbatim box-set `Data` blob (path-only children) from the same DB.
    const REAL_BOXSET_DATA: &str = r#"{"DisplayOrder":"PremiereDate","LibraryFolderIds":["f137a2dd21bbc1b99aa5c0f6bf02a805"],"IsRoot":false,"LinkedChildren":[{"Path":"/media/synth/movies/Movie 0001 (2020)/Movie 0001 (2020).mkv","Type":"Manual"},{"Path":"/media/synth/movies/Movie 0002 (2020)/Movie 0002 (2020).mkv","Type":"Manual"}],"IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"ExtraIds":[],"DateLastSaved":"2026-08-11T17:47:45.7268844Z","RemoteTrailers":[]}"#;

    #[test]
    fn remote_trailers_merge_dedupes_and_preserves_other_keys() {
        // Starting from a real 10.11.8 blob (empty RemoteTrailers, plus keys
        // Ferrofin does not model), merging must append and keep the rest.
        let merged = merge_remote_trailers(
            Some(REAL_BOXSET_DATA),
            &[(
                Some("Official Trailer".to_owned()),
                "https://www.youtube.com/watch?v=abc".to_owned(),
            )],
        )
        .expect("first merge writes");
        let trailers = read_remote_trailers(Some(&merged));
        assert_eq!(
            trailers,
            vec![(
                Some("Official Trailer".to_owned()),
                "https://www.youtube.com/watch?v=abc".to_owned()
            )]
        );
        let map = parse_data(Some(&merged));
        assert_eq!(
            map.get("DisplayOrder").and_then(Value::as_str),
            Some("PremiereDate")
        );
        assert_eq!(read_linked_children(&map).len(), 2);

        // Re-merging the same URL changes nothing (no pointless write), even
        // under a different name.
        assert!(
            merge_remote_trailers(
                Some(&merged),
                &[(
                    Some("Teaser".to_owned()),
                    "https://www.youtube.com/watch?v=abc".to_owned()
                )]
            )
            .is_none()
        );

        // A new URL appends after the existing one.
        let two = merge_remote_trailers(
            Some(&merged),
            &[(None, "https://www.youtube.com/watch?v=def".to_owned())],
        )
        .expect("second merge writes");
        let trailers = read_remote_trailers(Some(&two));
        assert_eq!(trailers.len(), 2);
        assert_eq!(trailers[1].0, None);
        assert!(trailers[1].1.ends_with("def"));
    }

    #[test]
    fn remote_trailers_read_tolerates_missing_and_malformed() {
        let found = read_remote_trailers(None);
        assert!(found.is_empty(), "{found:?}");
        let found = read_remote_trailers(Some("not json"));
        assert!(found.is_empty(), "{found:?}");
        // Entries without a Url are dropped.
        let found = read_remote_trailers(Some(r#"{"RemoteTrailers":[{"Name":"x"}]}"#));
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn parses_real_playlist_data() {
        let map = parse_data(Some(REAL_PLAYLIST_DATA));
        let children = read_linked_children(&map);
        assert_eq!(children.len(), 2);
        assert_eq!(
            children[0].item_id.as_deref(),
            Some("d37ecb9d75b0c0a8e9ecb0a864ec670e")
        );
        assert_eq!(children[0].child_type, "Manual");
        assert!(
            children[0]
                .path
                .as_deref()
                .unwrap()
                .ends_with("Movie 0001 (2020).mkv")
        );
        assert_eq!(
            map.get("OwnerUserId").and_then(Value::as_str),
            Some("dc68cd3609094b02b1298b1ba641a16a")
        );
        assert_eq!(map.get("OpenAccess").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn parses_real_boxset_path_only_children() {
        let map = parse_data(Some(REAL_BOXSET_DATA));
        let children = read_linked_children(&map);
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].item_id, None);
        assert!(children[0].path.is_some());
    }

    #[test]
    fn rewrite_preserves_unknown_keys() {
        let mut map = parse_data(Some(REAL_BOXSET_DATA));
        map.insert("LinkedChildren".to_owned(), serde_json::json!([]));
        let out = data_to_string(&map).expect("serialize");
        let round = parse_data(Some(&out));
        // Jellyfin-only keys survive the rewrite untouched.
        assert_eq!(
            round.get("DisplayOrder").and_then(Value::as_str),
            Some("PremiereDate")
        );
        assert_eq!(
            round.get("DateLastSaved").and_then(Value::as_str),
            Some("2026-08-11T17:47:45.7268844Z")
        );
        let found = read_linked_children(&round);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn tolerates_null_empty_and_garbage() {
        assert!(parse_data(None).is_empty());
        assert!(parse_data(Some("")).is_empty());
        assert!(parse_data(Some("not json")).is_empty());
        assert!(parse_data(Some("[1,2]")).is_empty());
        assert!(!has_linked_children_key(&parse_data(None)));
    }

    #[test]
    fn json_guid_is_n_format_lowercase() {
        let id = Uuid::parse_str("D37ECB9D-75B0-C0A8-E9EC-B0A864EC670E").expect("uuid");
        assert_eq!(json_guid(id), "d37ecb9d75b0c0a8e9ecb0a864ec670e");
    }

    #[test]
    fn child_serialization_matches_jellyfin_shape() {
        let child = LinkedChildJson {
            path: Some("/m/x.mkv".to_owned()),
            child_type: "Manual".to_owned(),
            item_id: Some("d37ecb9d75b0c0a8e9ecb0a864ec670e".to_owned()),
            library_item_id: None,
        };
        let json = serde_json::to_string(&child).expect("serialize");
        assert_eq!(
            json,
            r#"{"Path":"/m/x.mkv","Type":"Manual","ItemId":"d37ecb9d75b0c0a8e9ecb0a864ec670e"}"#
        );
    }

    /// A disc rip's path is a directory though the row is no folder; a
    /// `.disc` placeholder's, an image's and a file's are not.
    #[rstest::rstest]
    #[case::folder(true, None, true)]
    #[case::dvd_rip(false, Some(r#"{"VideoType":"Dvd"}"#), true)]
    #[case::bluray_rip(false, Some(r#"{"VideoType": "BluRay"}"#), true)]
    #[case::placeholder(false, Some(r#"{"VideoType":"Dvd","IsPlaceHolder":true}"#), false)]
    #[case::iso(false, Some(r#"{"VideoType":"Iso","IsoType":"Dvd"}"#), false)]
    #[case::file(false, Some(r#"{"VideoType":"VideoFile"}"#), false)]
    #[case::unreadable(false, Some(r#"{"VideoType":"Dvd""#), false)]
    #[case::no_data(false, None, false)]
    fn a_disc_rips_path_is_a_directory(
        #[case] is_folder: bool,
        #[case] data: Option<&str>,
        #[case] expected: bool,
    ) {
        let item = ferrofin_db::entities::base_items::BaseItemEntity {
            is_folder,
            data: data.map(str::to_owned),
            path: Some("/media/item".to_owned()),
            ..Default::default()
        };
        assert_eq!(super::path_is_directory(&item), expected);
    }

    /// A folder with no path (a season with no folder of its own) names no
    /// directory: it keeps the `DateModified` it was created with.
    #[rstest::rstest]
    #[case::no_path(None)]
    #[case::empty_path(Some(""))]
    fn a_path_less_folder_names_no_directory(#[case] path: Option<&str>) {
        let item = ferrofin_db::entities::base_items::BaseItemEntity {
            is_folder: true,
            path: path.map(str::to_owned),
            ..Default::default()
        };
        assert!(!super::path_is_directory(&item));
    }
}
