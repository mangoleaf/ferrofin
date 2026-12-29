// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! Where lists are kept: upstream's `SmartListFileSystem`, `PlaylistStore`,
//! `CollectionStore` and `StorageMigrationHostedService`.
//!
//! Each list is `{data}/smartlists/{id}/config.json` (its images beside it).
//! Older versions of the plugin kept a list as `{data}/smartlists/{id}.json`, or
//! as `{data}/smartplaylists/{id}.json`, with images in
//! `{data}/smartlists/images/{id}/`. Every read looks in all three, the newest
//! layout winning ([`SmartListFileSystem::all_file_paths`]); a save writes the
//! newest layout and removes the older copies; and [`migrate_storage`], run
//! once at startup, moves everything into the newest layout and leaves the
//! `.migration_v2_complete` marker.
//!
//! A save writes `config.json.tmp` and renames it over `config.json`, so a
//! reader never sees half a file.
//!
//! Two changes from the pinned release, both bug fixes that upstream made in
//! `v12.4.0.4-rc` (`PlaylistStore`/`CollectionStore`):
//! - saves and deletes run one at a time ([`SmartListStore`]'s lock): two
//!   saves of one list share its `config.json.tmp`;
//! - a playlist found by the fallback scan of
//!   [`SmartListStore::get_playlist`] has its legacy single-user fields moved
//!   into `UserPlaylists`, as one found by its path always had.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use uuid::Uuid;

use super::model::{
    MEDIA_TYPE_COLLECTION, MEDIA_TYPE_PLAYLIST, ModelError, SmartCollectionDto, SmartListType,
    SmartPlaylistDto, UserPlaylistMapping, is_container_type, to_stj_json,
};

/// The folder of every list under the data directory.
pub const SMART_LISTS_DIR: &str = "smartlists";
/// The folder the oldest versions kept their lists in.
pub const LEGACY_DIR: &str = "smartplaylists";
/// A list's file in its folder.
pub const CONFIG_FILE: &str = "config.json";
/// What [`migrate_storage`] leaves once it has run.
pub const MIGRATION_MARKER: &str = ".migration_v2_complete";

/// Files that do not keep a folder from being empty (`FileSystemHelper.SystemFiles`).
const SYSTEM_FILES: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

/// Why a list could not be stored.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The id is not a GUID, or is the empty one.
    #[error("{0}")]
    InvalidId(String),
    /// The file could not be written or removed.
    #[error("smart list storage: {0}")]
    Io(#[from] io::Error),
    /// The list could not be serialized.
    #[error("smart list serialization: {0}")]
    Json(#[from] serde_json::Error),
}

/// `Guid.TryParse` for the formats a list id comes in: 32 digits, or with
/// hyphens, braces or parentheses.
#[must_use]
pub fn parse_guid(text: &str) -> Option<Uuid> {
    let inner = text
        .strip_prefix('{')
        .and_then(|t| t.strip_suffix('}'))
        .or_else(|| text.strip_prefix('(').and_then(|t| t.strip_suffix(')')))
        .unwrap_or(text);
    if inner.len() != 32 && inner.len() != 36 {
        return None;
    }
    Uuid::try_parse(inner).ok()
}

/// The lists [`SmartListFileSystem::read_all`] found.
#[derive(Debug, Default)]
pub struct StoreRead {
    /// Every playlist.
    pub playlists: Vec<SmartPlaylistDto>,
    /// Every collection.
    pub collections: Vec<SmartCollectionDto>,
    /// Files found but not read (unreadable, not JSON, not a list). A caller
    /// that deletes what is missing must not trust the read while this is
    /// above zero.
    pub skipped_files: usize,
}

/// The list folders (`SmartListFileSystem`).
#[derive(Debug, Clone)]
pub struct SmartListFileSystem {
    base_path: PathBuf,
    legacy_base_path: PathBuf,
}

impl SmartListFileSystem {
    /// The folders under `data_dir`, creating `smartlists/`.
    ///
    /// # Errors
    /// When `smartlists/` cannot be created.
    pub fn new(data_dir: &Path) -> io::Result<Self> {
        let base_path = data_dir.join(SMART_LISTS_DIR);
        fs::create_dir_all(&base_path)?;
        Ok(Self {
            base_path,
            legacy_base_path: data_dir.join(LEGACY_DIR),
        })
    }

    /// `{data}/smartlists`.
    #[must_use]
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }

    /// A list's folder, `{data}/smartlists/{id}`.
    ///
    /// # Errors
    /// When `id` is not a GUID.
    pub fn folder_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if parse_guid(id).is_none() {
            return Err(StoreError::InvalidId(
                "Smart list ID must be a valid GUID".to_owned(),
            ));
        }
        Ok(self.base_path.join(id))
    }

    /// A list's file, `{data}/smartlists/{id}/config.json`.
    ///
    /// # Errors
    /// When `id` is not a GUID.
    pub fn config_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        Ok(self.folder_path(id)?.join(CONFIG_FILE))
    }

    /// The flat file of the previous layout, `{data}/smartlists/{id}.json`.
    ///
    /// # Errors
    /// When `id` is not a GUID.
    pub fn flat_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if parse_guid(id).is_none() {
            return Err(StoreError::InvalidId(
                "File name must be a valid GUID".to_owned(),
            ));
        }
        Ok(self.base_path.join(format!("{id}.json")))
    }

    /// The file of the oldest layout, `{data}/smartplaylists/{id}.json`.
    ///
    /// # Errors
    /// When `id` is not a GUID.
    pub fn legacy_path(&self, id: &str) -> Result<PathBuf, StoreError> {
        if parse_guid(id).is_none() {
            return Err(StoreError::InvalidId(
                "File name must be a valid GUID".to_owned(),
            ));
        }
        Ok(self.legacy_base_path.join(format!("{id}.json")))
    }

    /// The file a list is in, newest layout first (`GetSmartListFilePath`).
    #[must_use]
    pub fn file_path(&self, id: &str) -> Option<PathBuf> {
        parse_guid(id)?;
        [
            self.base_path.join(id).join(CONFIG_FILE),
            self.base_path.join(format!("{id}.json")),
            self.legacy_base_path.join(format!("{id}.json")),
        ]
        .into_iter()
        .find(|path| path.is_file())
    }

    /// Every list's file (`GetAllSmartListFilePaths`): the `{id}/config.json`
    /// files, then the flat `{id}.json` files, then the oldest folder's, an id
    /// found once kept from the first layout it is in (its name compared in
    /// any case).
    #[must_use]
    pub fn all_file_paths(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for dir in sorted_entries(&self.base_path, Path::is_dir) {
            let Some(name) = file_name(&dir) else {
                continue;
            };
            let config = dir.join(CONFIG_FILE);
            if parse_guid(&name).is_some() && config.is_file() {
                files.push(config);
                seen.insert(name.to_lowercase());
            }
        }
        for folder in [&self.base_path, &self.legacy_base_path] {
            for file in json_files(folder) {
                let Some(stem) =
                    file_name(&file).and_then(|n| n.strip_suffix(".json").map(str::to_owned))
                else {
                    continue;
                };
                if parse_guid(&stem).is_some() && seen.insert(stem.to_lowercase()) {
                    files.push(file);
                }
            }
        }
        files
    }

    /// Reads every list once (`GetAllSmartListsAsync`). A file that cannot
    /// be read is skipped, logged and counted.
    #[must_use]
    pub fn read_all(&self) -> StoreRead {
        let mut read = StoreRead::default();
        for path in self.all_file_paths() {
            match read_list_file(&path) {
                Ok(ListFile::Playlist(mut playlist)) => {
                    apply_playlist_post_processing(&mut playlist);
                    read.playlists.push(playlist);
                }
                Ok(ListFile::Collection(mut collection)) => {
                    apply_collection_post_processing(&mut collection);
                    read.collections.push(collection);
                }
                Err(reason) => {
                    read.skipped_files += 1;
                    tracing::warn!(path = %path.display(), %reason, "skipping an unreadable smart list file");
                }
            }
        }
        read
    }
}

/// The entries of `dir` that `keep` admits, by name.
fn sorted_entries(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| keep(p))
        .collect();
    paths.sort();
    paths
}

/// The `*.json` files of `dir`: the suffix matched case-sensitively, as .NET's
/// `Directory.GetFiles` matches on Linux.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn json_files(dir: &Path) -> Vec<PathBuf> {
    sorted_entries(dir, |p| {
        p.is_file() && file_name(p).is_some_and(|n| n.ends_with(".json"))
    })
}

fn file_name(path: &Path) -> Option<String> {
    path.file_name().and_then(|n| n.to_str()).map(str::to_owned)
}

/// A list file's content, by its kind.
enum ListFile {
    Playlist(SmartPlaylistDto),
    Collection(SmartCollectionDto),
}

/// Why a list file was not read.
#[derive(Debug, thiserror::Error)]
enum ReadError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("not JSON: {0}")]
    NotJson(serde_json::Error),
    #[error("{0}")]
    Model(String),
}

impl From<ModelError> for ReadError {
    fn from(e: ModelError) -> Self {
        Self::Model(e.to_string())
    }
}

/// A file's text, without the byte-order mark `File.ReadAllText` drops.
fn read_text(path: &Path) -> io::Result<String> {
    let text = fs::read_to_string(path)?;
    Ok(text
        .strip_prefix('\u{feff}')
        .map(str::to_owned)
        .unwrap_or(text))
}

/// The kind a file's `Type` member (matched case-sensitively) gives, as
/// `TryGetSmartListType` reads it, or `None` where the member is there but
/// the file does not read (`System.Text.Json` refuses the member, or names
/// a kind that is neither).
///
/// A file without `Type` is a playlist. A name (any case) or a number written
/// as text gives its kind; a number gives a collection for 1 and a playlist
/// for any other.
fn disk_list_type(root: &serde_json::Value) -> Option<SmartListType> {
    let Some(type_value) = root.get("Type") else {
        return Some(SmartListType::Playlist);
    };
    match type_value {
        serde_json::Value::String(text) => SmartListType::parse(text),
        serde_json::Value::Number(n) => {
            let n = n.as_i64().filter(|n| i32::try_from(*n).is_ok())?;
            Some(if n == 1 {
                SmartListType::Collection
            } else {
                SmartListType::Playlist
            })
        }
        // `null`, a flag, an object or an array: the deserializer refuses it.
        _ => None,
    }
}

/// Reads one list file as its `Type` says.
fn read_list_file(path: &Path) -> Result<ListFile, ReadError> {
    let mut root: serde_json::Value =
        serde_json::from_str(&read_text(path)?).map_err(ReadError::NotJson)?;
    let list_type = disk_list_type(&root)
        .ok_or_else(|| ReadError::Model("the Type member is not a list type".to_owned()))?;
    // Post-processing sets the kind; a number the enum does not define, which
    // `System.Text.Json` stores, must not fail the read here.
    if let Some(members) = root.as_object_mut() {
        members.insert(
            "Type".to_owned(),
            serde_json::Value::String(list_type.name().to_owned()),
        );
    }
    let model = |e: serde_json::Error| ReadError::Model(e.to_string());
    Ok(match list_type {
        SmartListType::Playlist => ListFile::Playlist(serde_json::from_value(root).map_err(model)?),
        SmartListType::Collection => {
            ListFile::Collection(serde_json::from_value(root).map_err(model)?)
        }
    })
}

// ---- Post-processing (`SmartListFileSystem.ApplyPostProcessing`) ------------------------------

/// What every playlist goes through once read: its kind set, the legacy
/// fields migrated, the include-only flags (which never worked on a
/// playlist) stripped, the container media types and `GroupIntoCollections`
/// (collection-only) dropped.
pub fn apply_playlist_post_processing(playlist: &mut SmartPlaylistDto) {
    playlist.common.r#type = SmartListType::Playlist;
    playlist.common.migrate_legacy_fields();
    strip_include_only_flags(playlist);
    playlist
        .common
        .media_types
        .retain(|t| !is_container_type(t));
    playlist.common.group_into_collections = false;
}

/// What every collection goes through once read: its kind set, the legacy
/// fields migrated, the include-only rules turned into container media
/// types, and a `MaxPlayTimeMinutes` (playlist-only, its input hidden for a
/// collection) cleared.
pub fn apply_collection_post_processing(collection: &mut SmartCollectionDto) {
    collection.common.r#type = SmartListType::Collection;
    collection.common.migrate_legacy_fields();
    migrate_include_only_rules_to_media_types(collection);
    if collection
        .common
        .max_play_time_minutes
        .is_some_and(|m| m > 0)
    {
        collection.common.max_play_time_minutes = None;
    }
}

/// `MigrateIncludeOnlyRulesToMediaTypes`: each include-only `Collections` /
/// `Playlists` rule becomes a `Name` rule against the container (operator,
/// value and search depth kept), and the list gains the container's media
/// type. A list whose every group has such a rule only ever produced
/// containers, so its item media types are dropped. Idempotent.
fn migrate_include_only_rules_to_media_types(collection: &mut SmartCollectionDto) {
    let Some(sets) = collection.common.expression_sets.as_mut() else {
        return;
    };
    if sets.is_empty() {
        return;
    }
    let all_sets_are_include_only = sets.iter().all(|set| {
        set.expressions.iter().flatten().any(|e| {
            (e.member() == "Collections" && e.include_collection_only == Some(true))
                || (e.member() == "Playlists" && e.include_playlist_only == Some(true))
        })
    });
    let mut needs_collection_type = false;
    let mut needs_playlist_type = false;
    for expression in sets
        .iter_mut()
        .flat_map(|set| set.expressions.iter_mut().flatten())
    {
        if expression.member() == "Collections" && expression.include_collection_only == Some(true)
        {
            expression.member_name = Some("Name".to_owned());
            needs_collection_type = true;
        } else if expression.member() == "Playlists"
            && expression.include_playlist_only == Some(true)
        {
            expression.member_name = Some("Name".to_owned());
            needs_playlist_type = true;
        }
        expression.include_collection_only = None;
        expression.include_playlist_only = None;
    }
    if !needs_collection_type && !needs_playlist_type {
        return;
    }
    let media_types = &mut collection.common.media_types;
    if all_sets_are_include_only {
        media_types.clear();
    }
    for (needed, media_type) in [
        (needs_collection_type, MEDIA_TYPE_COLLECTION),
        (needs_playlist_type, MEDIA_TYPE_PLAYLIST),
    ] {
        if needed && !media_types.iter().any(|t| t == media_type) {
            media_types.push(media_type.to_owned());
        }
    }
}

/// `StripIncludeOnlyFlags`: a playlist group with an include-only rule never
/// contributed (the legacy engine skipped it), so it is removed, unless every
/// group has one (removing them all would turn "nothing" into "everything"),
/// when only the flags go. Idempotent.
fn strip_include_only_flags(playlist: &mut SmartPlaylistDto) {
    let Some(sets) = playlist.common.expression_sets.as_mut() else {
        return;
    };
    let is_dead = |set: &super::model::ExpressionSet| {
        set.expressions.iter().flatten().any(|e| {
            e.include_collection_only == Some(true) || e.include_playlist_only == Some(true)
        })
    };
    let dead = sets.iter().filter(|s| is_dead(s)).count();
    if dead > 0 && dead < sets.len() {
        sets.retain(|s| !is_dead(s));
    }
    for expression in sets
        .iter_mut()
        .flat_map(|set| set.expressions.iter_mut().flatten())
    {
        expression.include_collection_only = None;
        expression.include_playlist_only = None;
    }
}

/// `PlaylistStore.MigrateToUserPlaylists`: `UserPlaylists` with every user
/// once, as 32 lower-case digits (an entry that is not a GUID, or is the
/// empty one, dropped); or, when there are none, one built from the legacy
/// `UserId` and `JellyfinPlaylistId`.
pub fn migrate_to_user_playlists(playlist: &mut SmartPlaylistDto) {
    if let Some(mappings) = playlist.user_playlists.as_ref().filter(|m| !m.is_empty()) {
        let mut seen = HashSet::new();
        let normalized = mappings
            .iter()
            .filter_map(|m| {
                let id = parse_guid(&m.user_id).filter(|id| !id.is_nil())?;
                seen.insert(id).then(|| UserPlaylistMapping {
                    user_id: id.simple().to_string(),
                    jellyfin_playlist_id: m.jellyfin_playlist_id.clone(),
                })
            })
            .collect();
        playlist.user_playlists = Some(normalized);
        return;
    }
    if let Some(id) = playlist
        .common
        .user_id
        .as_deref()
        .and_then(parse_guid)
        .filter(|id| !id.is_nil())
    {
        playlist.user_playlists = Some(vec![UserPlaylistMapping {
            user_id: id.simple().to_string(),
            jellyfin_playlist_id: playlist.jellyfin_playlist_id.clone(),
        }]);
    }
}

// ---- The stores --------------------------------------------------------------------------------

/// `PlaylistStore` and `CollectionStore` over one [`SmartListFileSystem`].
#[derive(Debug)]
pub struct SmartListStore {
    fs: SmartListFileSystem,
}

/// Saves and deletes run one at a time (upstream `v12.4.0.4-rc`'s
/// `WithConfigWriteLockAsync`), across every store of the process: the
/// routes' store and the cleanup task's write the same folders.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

impl SmartListStore {
    /// The stores over `fs`.
    #[must_use]
    pub fn new(fs: SmartListFileSystem) -> Self {
        Self { fs }
    }

    /// The folders.
    #[must_use]
    pub fn file_system(&self) -> &SmartListFileSystem {
        &self.fs
    }

    /// Every list, read once.
    #[must_use]
    pub fn read_all(&self) -> StoreRead {
        self.fs.read_all()
    }

    /// The playlist `id` (`PlaylistStore.GetByIdAsync`): from its file when
    /// that is a playlist, else from a scan of every list.
    #[must_use]
    pub fn get_playlist(&self, id: Uuid) -> Option<SmartPlaylistDto> {
        if id.is_nil() {
            return None;
        }
        let key = id.to_string();
        if let Some(path) = self.fs.file_path(&key) {
            match read_list_file(&path) {
                Ok(ListFile::Playlist(mut playlist)) => {
                    migrate_to_user_playlists(&mut playlist);
                    apply_playlist_post_processing(&mut playlist);
                    return Some(playlist);
                }
                Ok(ListFile::Collection(_)) => {}
                Err(reason) => tracing::debug!(
                    path = %path.display(),
                    %reason,
                    "smart list file unreadable by its path, scanning every list"
                ),
            }
        }
        let mut playlist = self.fs.read_all().playlists.into_iter().find(|p| {
            p.common
                .id
                .as_deref()
                .is_some_and(|i| i.eq_ignore_ascii_case(&key))
        })?;
        migrate_to_user_playlists(&mut playlist);
        Some(playlist)
    }

    /// The collection `id` (`CollectionStore.GetByIdAsync`): from its file
    /// when that says `Type` collection, else from a scan of every list.
    #[must_use]
    pub fn get_collection(&self, id: Uuid) -> Option<SmartCollectionDto> {
        if id.is_nil() {
            return None;
        }
        let key = id.to_string();
        if let Some(path) = self.fs.file_path(&key) {
            // Only a file that names its kind is read as a collection: one
            // without `Type` is a legacy playlist.
            let names_collection = read_text(&path)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .is_some_and(|root| {
                    root.get("Type").is_some()
                        && disk_list_type(&root) == Some(SmartListType::Collection)
                });
            if names_collection
                && let Ok(ListFile::Collection(mut collection)) = read_list_file(&path)
            {
                apply_collection_post_processing(&mut collection);
                return Some(collection);
            }
        }
        self.fs.read_all().collections.into_iter().find(|c| {
            c.common
                .id
                .as_deref()
                .is_some_and(|i| i.eq_ignore_ascii_case(&key))
        })
    }

    /// Saves a playlist (`PlaylistStore.SaveAsync`): its users folded into
    /// `UserPlaylists` (the legacy single-user members cleared once there
    /// are any), its id written as a lower-case GUID, into
    /// `{id}/config.json`, and the older layouts' copies removed.
    ///
    /// # Errors
    /// An id that is not a non-empty GUID, or a write that fails.
    pub fn save_playlist(
        &self,
        mut playlist: SmartPlaylistDto,
    ) -> Result<SmartPlaylistDto, StoreError> {
        let _guard = WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        playlist.common.r#type = SmartListType::Playlist;
        migrate_to_user_playlists(&mut playlist);
        if playlist
            .user_playlists
            .as_ref()
            .is_some_and(|m| !m.is_empty())
        {
            playlist.common.user_id = None;
            playlist.jellyfin_playlist_id = None;
        }
        let id = valid_id(
            playlist.common.id.as_deref(),
            "Playlist ID must be a valid non-empty GUID",
        )?;
        playlist.common.id = Some(id.to_string());
        playlist.common.file_name = Some(CONFIG_FILE.to_owned());
        self.write(id, &to_stj_json(&playlist)?)?;
        Ok(playlist)
    }

    /// Saves a collection (`CollectionStore.SaveAsync`), as
    /// [`SmartListStore::save_playlist`] does.
    ///
    /// # Errors
    /// An id that is not a non-empty GUID, or a write that fails.
    pub fn save_collection(
        &self,
        mut collection: SmartCollectionDto,
    ) -> Result<SmartCollectionDto, StoreError> {
        let _guard = WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        collection.common.r#type = SmartListType::Collection;
        let id = valid_id(
            collection.common.id.as_deref(),
            "Collection ID must be a valid non-empty GUID",
        )?;
        collection.common.id = Some(id.to_string());
        collection.common.file_name = Some(CONFIG_FILE.to_owned());
        self.write(id, &to_stj_json(&collection)?)?;
        Ok(collection)
    }

    /// Removes the list `id`: its folder (a failure logged), and the older
    /// layouts' copies (`DeleteAsync`).
    ///
    /// # Errors
    /// The empty id.
    pub fn delete(&self, id: Uuid) -> Result<(), StoreError> {
        let _guard = WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if id.is_nil() {
            return Err(StoreError::InvalidId("ID cannot be empty".to_owned()));
        }
        let key = id.to_string();
        let folder = self.fs.folder_path(&key)?;
        if folder.is_dir()
            && let Err(error) = fs::remove_dir_all(&folder)
        {
            tracing::warn!(path = %folder.display(), %error, "could not delete a smart list's folder");
        }
        self.cleanup_legacy_locations(&key);
        Ok(())
    }

    /// Writes `bytes` to the list `id`'s `config.json.tmp` and renames it over
    /// `config.json`, then removes the older layouts' copies. The temporary
    /// file never outlives the call.
    fn write(&self, id: Uuid, bytes: &[u8]) -> Result<(), StoreError> {
        let key = id.to_string();
        let folder = self.fs.folder_path(&key)?;
        let config = folder.join(CONFIG_FILE);
        let temp = folder.join(format!("{CONFIG_FILE}.tmp"));
        let written = (|| -> io::Result<()> {
            fs::create_dir_all(&folder)?;
            {
                use std::io::Write as _;
                let mut file = fs::File::create(&temp)?;
                file.write_all(bytes)?;
                file.sync_all()?;
            }
            fs::rename(&temp, &config)
        })();
        if temp.exists() {
            let _ = fs::remove_file(&temp);
        }
        written?;
        self.cleanup_legacy_locations(&key);
        Ok(())
    }

    /// `CleanupLegacyLocations`: the flat file, the oldest folder's file and
    /// the legacy images folder of `id`.
    fn cleanup_legacy_locations(&self, id: &str) {
        if let Ok(flat) = self.fs.flat_path(id) {
            safe_delete_file(&flat);
        }
        if let Ok(legacy) = self.fs.legacy_path(id) {
            safe_delete_file(&legacy);
        }
        let images = self.fs.base_path.join("images").join(id);
        if images.is_dir()
            && let Err(error) = fs::remove_dir_all(&images)
        {
            tracing::warn!(path = %images.display(), %error, "could not delete a legacy smart list images folder");
        }
    }
}

/// `id` as a non-empty GUID, or `message`.
fn valid_id(id: Option<&str>, message: &str) -> Result<Uuid, StoreError> {
    id.filter(|i| !i.trim().is_empty())
        .and_then(parse_guid)
        .filter(|id| !id.is_nil())
        .ok_or_else(|| StoreError::InvalidId(message.to_owned()))
}

/// `FileSystemHelper.SafeDeleteFile`: a failure is logged.
fn safe_delete_file(path: &Path) {
    if path.is_file()
        && let Err(error) = fs::remove_file(path)
    {
        tracing::warn!(path = %path.display(), %error, "could not delete a smart list file");
    }
}

/// `FileSystemHelper.IsDirectoryEffectivelyEmpty`: no folders, and no files
/// but [`SYSTEM_FILES`].
fn is_effectively_empty(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return true;
    };
    entries.filter_map(Result::ok).all(|entry| {
        let path = entry.path();
        !path.is_dir()
            && file_name(&path)
                .is_some_and(|n| SYSTEM_FILES.iter().any(|s| s.eq_ignore_ascii_case(&n)))
    })
}

/// `FileSystemHelper.TryDeleteEmptyDirectory`.
fn try_delete_empty_directory(dir: &Path) {
    if dir.is_dir()
        && is_effectively_empty(dir)
        && let Err(error) = fs::remove_dir_all(dir)
    {
        tracing::debug!(path = %dir.display(), %error, "could not delete an empty folder");
    }
}

// ---- Storage migration (`StorageMigrationHostedService`) ------------------------------------

/// What [`migrate_storage`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Whether the marker was already there, so nothing ran.
    pub already_complete: bool,
    /// List files moved (or dropped beside a newer copy).
    pub configs: usize,
    /// Image folders moved.
    pub image_folders: usize,
}

/// Moves every list into the newest layout, once (`StartAsync`): the flat
/// `smartlists/{id}.json` files and the `smartplaylists/{id}.json` files into
/// `smartlists/{id}/config.json` (the oldest folder removed when only clutter
/// is left), and `smartlists/images/{id}/` into `smartlists/{id}/`. A list
/// that already has its newest copy keeps it and loses the older one. A list
/// that fails is logged and keeps its old file, where every read still finds
/// it.
///
/// The marker it writes last makes it one-shot. When it fails as a whole the
/// error is logged, no marker is written, and the next start tries again.
pub fn migrate_storage(data_dir: &Path) -> MigrationReport {
    let base = data_dir.join(SMART_LISTS_DIR);
    let marker = base.join(MIGRATION_MARKER);
    if marker.exists() {
        tracing::debug!("SmartLists storage migration already complete");
        return MigrationReport {
            already_complete: true,
            ..MigrationReport::default()
        };
    }
    tracing::info!("migrating SmartLists storage to one folder per list");
    let mut report = MigrationReport::default();
    let result = (|| -> io::Result<()> {
        fs::create_dir_all(&base)?;
        report.configs += migrate_json_files(&base, &base);
        let legacy = data_dir.join(LEGACY_DIR);
        if legacy.is_dir() {
            report.configs += migrate_json_files(&legacy, &base);
            try_delete_empty_directory(&legacy);
        }
        report.image_folders = migrate_legacy_images(&base.join("images"), &base);
        let stamp = super::model::JsonDateTime::from_utc(chrono::Utc::now());
        fs::write(
            &marker,
            format!("Migration completed at {}", stamp.as_str()),
        )
    })();
    match result {
        Ok(()) => tracing::info!(
            configs = report.configs,
            image_folders = report.image_folders,
            "SmartLists storage migration complete"
        ),
        Err(error) => tracing::error!(
            %error,
            "SmartLists storage migration failed; it is retried on the next start, and some lists may be in the old layout until then"
        ),
    }
    report
}

/// Moves every `{id}.json` of `source` to `{base}/{id}/config.json`.
fn migrate_json_files(source: &Path, base: &Path) -> usize {
    let mut migrated = 0;
    for file in json_files(source) {
        let Some(id) = file_name(&file).and_then(|n| n.strip_suffix(".json").map(str::to_owned))
        else {
            continue;
        };
        if parse_guid(&id).is_none() {
            continue;
        }
        match migrate_config_file(&file, base, &id) {
            Ok(()) => migrated += 1,
            Err(error) => tracing::warn!(
                path = %file.display(),
                %error,
                "could not migrate a smart list file; it stays where it is"
            ),
        }
    }
    migrated
}

/// `MigrateSingleConfigFileAsync`: copies `source` into `{base}/{id}/config.json`
/// and removes it, or only removes it when the list already has that file.
fn migrate_config_file(source: &Path, base: &Path, id: &str) -> io::Result<()> {
    let folder = base.join(id);
    let target = folder.join(CONFIG_FILE);
    if target.exists() {
        safe_delete_file(source);
        return Ok(());
    }
    fs::create_dir_all(&folder)?;
    fs::copy(source, &target)?;
    if !target.exists() {
        return Err(io::Error::other(format!(
            "failed to copy the config file to {}",
            target.display()
        )));
    }
    safe_delete_file(source);
    Ok(())
}

/// `MigrateLegacyImagesAsync`: moves each `images/{id}/` file into
/// `{base}/{id}/` (an image the list already has wins), then removes the
/// emptied folders. A folder that is not named by a GUID is left alone.
fn migrate_legacy_images(images: &Path, base: &Path) -> usize {
    if !images.is_dir() {
        return 0;
    }
    let mut migrated = 0;
    for dir in sorted_entries(images, Path::is_dir) {
        let Some(id) = file_name(&dir).filter(|n| parse_guid(n).is_some()) else {
            continue;
        };
        let moved = (|| -> io::Result<()> {
            let target = base.join(&id);
            fs::create_dir_all(&target)?;
            for image in sorted_entries(&dir, Path::is_file) {
                let Some(name) = image.file_name() else {
                    continue;
                };
                let destination = target.join(name);
                if destination.exists() {
                    safe_delete_file(&image);
                } else {
                    fs::rename(&image, &destination)?;
                }
            }
            try_delete_empty_directory(&dir);
            Ok(())
        })();
        match moved {
            Ok(()) => migrated += 1,
            Err(error) => tracing::warn!(
                list_id = %id,
                %error,
                "could not migrate a smart list's images; they stay where they are"
            ),
        }
    }
    try_delete_empty_directory(images);
    migrated
}

#[cfg(test)]
#[path = "store/tests.rs"]
mod tests;
