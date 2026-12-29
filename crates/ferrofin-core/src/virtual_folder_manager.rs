//! [`FerrofinVirtualFolderManager`] — the concrete [`VirtualFolderManager`].
//!
//! Port of the **virtual-folder** surface of
//! `Emby.Server.Implementations.Library.LibraryManager`
//! (`GetVirtualFolders`, `AddVirtualFolder`, `RemoveVirtualFolder`,
//! `AddMediaPath`, `UpdateMediaPath`, `RemoveMediaPath`, `CreateShortcut`) plus
//! the rename + library-option-update flows that live directly in
//! `LibraryStructureController`.
//!
//! A "virtual folder" is a directory under
//! `ServerApplicationPaths::default_user_views_path`; inside it Jellyfin keeps:
//! - one `.mblink` **shortcut** file per media path — a plain-text file whose
//!   whole content is the target path (see `MbLinkShortcutHandler`);
//! - an optional `<type>.collection` marker naming the collection type;
//! - `options.xml` — the serialized [`LibraryOptions`].
//!
//! Port simplifications, all faithful to the on-disk contract:
//! - **`options.json` instead of `options.xml`.** Ferrofin drops the C#
//!   `IXmlSerializer` everywhere and stores structured config as JSON (exactly as
//!   [`FerrofinServerConfigurationManager`](crate::FerrofinServerConfigurationManager)
//!   stores `system.json` in place of C# `system.xml`). The per-library options
//!   are therefore `options.json`; the shortcut and marker files are byte-for-byte
//!   the same as C#.
//! - The API coordinates the library refresh and monitor stop/start around
//!   these filesystem mutations.
//! - The configured virtual-path expander resolves adopted shortcut tokens.
//! - When an item store is attached ([`with_item_store`](FerrofinVirtualFolderManager::with_item_store)),
//!   add/remove also creates/deletes the library's `CollectionFolder` `BaseItem`,
//!   and `GetVirtualFolders` projects its deterministic id onto
//!   [`VirtualFolderInfo::item_id`] (so the library appears in `/UserViews` and is
//!   editable). The shared scan tracker supplies live refresh state.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::entities_media::VirtualFolderInfo;

use std::sync::Arc;

use chrono::Utc;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::VirtualFolderManager;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService, ItemRepository};

use crate::item_type_lookup;
use crate::library_monitor::trim_separators;
use crate::user_root_folder::UserRootFolderStore;

/// The shortcut-file extension Jellyfin uses (`MbLinkShortcutHandler.Extension`).
const SHORTCUT_EXTENSION: &str = "mblink";

/// The per-library options file name (JSON counterpart of C# `options.xml`).
const OPTIONS_FILE: &str = "options.json";

/// The per-library options file Jellyfin writes (`LibraryOptions` through
/// `IXmlSerializer`). Read once, when an adopted library folder has no
/// [`OPTIONS_FILE`] yet, and converted — see
/// [`FerrofinVirtualFolderManager::load_options`].
const JELLYFIN_OPTIONS_FILE: &str = "options.xml";

/// The [`OPTIONS_FILE`]s and [`JELLYFIN_OPTIONS_FILE`]s whose failure has been
/// logged at error and that have not loaded since, so a listing repeated on
/// every dashboard load names a damaged file once. A file that loads again is
/// forgotten, so a later failure is logged anew, and so is an XML that is gone
/// or that an [`OPTIONS_FILE`] beside it, usable or not, has taken over from.
/// Also the library folders whose adopted XML could not be saved as an
/// [`OPTIONS_FILE`] (logged at warn), keyed by the folder so a torn
/// [`OPTIONS_FILE`] is still reported apart, and forgotten once a save
/// succeeds or an [`OPTIONS_FILE`] appears.
static UNUSABLE_OPTIONS: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Records that `path` failed to load (a library folder: that its adopted
/// options failed to save): `true` the first time since it last loaded or
/// saved, when the failure is logged at error (warn) rather than debug.
fn first_options_failure(path: &Path) -> bool {
    UNUSABLE_OPTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(path.to_path_buf())
}

/// Forgets a file that loaded (a library folder: whose adopted options saved
/// or gained an options.json), so its next failure is logged anew.
fn forget_options_failure(path: &Path) {
    UNUSABLE_OPTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(path);
}

/// The adopted [`JELLYFIN_OPTIONS_FILE`]s that converted with fields left at
/// their defaults, and those fields. Every read converts the XML again while no
/// [`OPTIONS_FILE`] is saved beside it, so each file's loss is logged at warn
/// once and at debug after; a file is forgotten once it converts whole, fails
/// to convert, is gone, or an [`OPTIONS_FILE`] takes over.
static UNIMPORTED_OPTIONS: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, crate::config_import::Unimported>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Logs the fields the adopted XML at `xml_path` converted without: at warn
/// the first time for that file and those fields, at debug while it converts
/// the same way. An empty `unimported` forgets the file.
fn report_unimported_options(xml_path: &Path, unimported: &crate::config_import::Unimported) {
    let mut reported = UNIMPORTED_OPTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if unimported.is_empty() {
        reported.remove(xml_path);
        return;
    }
    let first = reported.get(xml_path) != Some(unimported);
    if first {
        reported.insert(xml_path.to_path_buf(), unimported.clone());
    }
    drop(reported);
    unimported.log("LibraryOptions", Some(xml_path), first);
}

/// Converts the adopted XML read from `xml_path`, reporting the fields it
/// converts without through [`report_unimported_options`].
fn import_jellyfin_options(xml_path: &Path, xml: &str) -> Result<LibraryOptions, String> {
    match crate::config_import::import_reporting(
        &LibraryOptions::default(),
        xml,
        "LibraryOptions",
        &[],
    ) {
        Ok((options, unimported)) => {
            report_unimported_options(xml_path, &unimported);
            Ok(options)
        }
        Err(error) => {
            report_unimported_options(xml_path, &crate::config_import::Unimported::default());
            Err(error.to_string())
        }
    }
}

/// Whether `path` is a shortcut: its .NET extension (`Path.GetExtension`,
/// which counts a leading dot — `.mblink` is one) is `.mblink`, compared
/// `OrdinalIgnoreCase` as `ManagedFileSystem.IsShortcut` compares it.
fn is_shortcut(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case(SHORTCUT_EXTENSION))
}

/// .NET's `Path.GetFileNameWithoutExtension`: the text after the last native
/// separator, up to its last `.`. A path ending in a separator gives `""`, so
/// its shortcut is the `.mblink` dotfile upstream writes too.
fn file_name_without_extension(path: &str) -> &str {
    let name = path.rsplit(std::path::is_separator).next().unwrap_or(path);
    name.rfind('.').map_or(name, |dot| &name[..dot])
}

/// Expands every non-empty `PathInfos[].Path` of `options` through `paths`
/// (`CollectionFolder.LoadLibraryOptions`' `ApplicationHost.ExpandVirtualPath`).
fn expand_path_infos(
    options: &mut LibraryOptions,
    paths: &crate::virtual_paths::VirtualPathExpander,
) {
    for info in &mut options.path_infos {
        if !info.path.is_empty() {
            info.path = paths.expand(&info.path);
        }
    }
}

/// The directory a caller-supplied library `name` denotes directly under
/// `parent`, or `None` when the name would land anywhere else.
///
/// Port of `FileSystemHelper.GetChildPath` (upstream "Secure library paths"):
/// blank names, NUL, anything that is not exactly one path segment (a
/// separator, an absolute path, a Windows volume) and `.`/`..` are rejected.
/// The check is lexical, like upstream's `Path.GetFullPath`; it never
/// canonicalizes, because the root may legitimately sit behind a symlink.
fn child_path(parent: &Path, name: &str) -> Option<PathBuf> {
    if name.trim().is_empty() || name.contains('\0') {
        return None;
    }
    // `file_name` is `None` for `.`/`..` and drops everything up to the last
    // separator, so only a single normal segment equals the input.
    if Path::new(name).file_name() != Some(std::ffi::OsStr::new(name)) {
        return None;
    }
    // Windows strips trailing dots and spaces, so `...` would resolve to the
    // parent itself and `Movies.` to a different child.
    if cfg!(windows) && name.ends_with(['.', ' ']) {
        return None;
    }
    Some(parent.join(name))
}

/// A library rename, as users' preferences see it.
struct LibraryRename {
    old_id: uuid::Uuid,
    new_id: uuid::Uuid,
    old_name: String,
    new_name: String,
    /// The library's view type (`movies`), empty for none.
    view_type: &'static str,
}

/// C# `LibraryStructureController.ReplaceIds`: maps each GUID in `values`
/// through `map` (a later pair wins, as a later dictionary write does), keeping
/// the value's spelling (`D` when it has a dash, `N` otherwise) and dropping a
/// repeat of an id already kept. Values are parsed as `Guid.TryParse` parses
/// them ([`parse_dotnet_guid`](ferrofin_util::guid_extensions::parse_dotnet_guid));
/// a value that is not a GUID is left alone. `None` when nothing changed.
fn replace_ids(values: &[String], map: &[(uuid::Uuid, uuid::Uuid)]) -> Option<Vec<String>> {
    let mut rewritten = Vec::with_capacity(values.len());
    let mut seen = std::collections::HashSet::new();
    let mut touched = false;
    for value in values {
        let Some(parsed) = ferrofin_util::guid_extensions::parse_dotnet_guid(value) else {
            rewritten.push(value.clone());
            continue;
        };
        let replacement = map
            .iter()
            .rev()
            .find(|(old, _)| *old == parsed)
            .map(|(_, new)| *new)
            .filter(|new| *new != parsed);
        touched |= replacement.is_some();
        if !seen.insert(replacement.unwrap_or(parsed)) {
            touched = true;
            continue;
        }
        rewritten.push(match replacement {
            Some(new) if value.contains('-') => new.hyphenated().to_string(),
            Some(new) => new.simple().to_string(),
            None => value.clone(),
        });
    }
    touched.then_some(rewritten)
}

/// The collection-marker file extension (`<type>.collection`).
const COLLECTION_EXTENSION: &str = "collection";

/// The library listing [`library_folders`](VirtualFolderManager::library_folders)
/// serves, and the write generation it belongs to.
#[derive(Default)]
struct LibrarySnapshot {
    /// Bumped when a write through the manager ends. A listing begun under an
    /// older generation is not stored: the write may have changed the folders
    /// while it ran.
    generation: u64,
    /// The cached listing, `None` until the first lookup after a write.
    folders: Option<Arc<[VirtualFolderInfo]>>,
}

/// Drops the library snapshot when the write holding it ends, whether it
/// succeeds, fails part-way or is cancelled.
struct SnapshotInvalidation<'a>(
    &'a std::sync::Mutex<LibrarySnapshot>,
    Option<&'a ferrofin_db::Database>,
);

impl Drop for SnapshotInvalidation<'_> {
    fn drop(&mut self) {
        let mut snapshot = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshot.generation = snapshot.generation.wrapping_add(1);
        snapshot.folders = None;
        // The library set the visibility check caches (ferrofin_db::row_cache) holds these
        // libraries' options too.
        if let Some(db) = self.1 {
            db.invalidate_libraries();
        }
    }
}

/// The concrete filesystem-backed virtual-folder manager.
///
/// Owns only the user-views root path; every operation is a directory read/write
/// beneath it, so the manager is composition-root agnostic and fully testable
/// over a temp directory.
#[derive(Clone)]
pub struct FerrofinVirtualFolderManager {
    /// Live library counts, shared with dashboard readers.
    scan_progress: crate::scan_progress::ScanProgressTracker,
    /// The `DefaultUserViewsPath` root under which each virtual folder lives.
    root: PathBuf,
    /// The item store, set by the composition root. When present, adding/removing
    /// a library also creates/deletes its `CollectionFolder` [`BaseItemEntity`] —
    /// the row whose id is `VirtualFolderInfo.ItemId` (jellyfin-web rejects a
    /// library with a null `ItemId`) and that `/UserViews` returns. `None` in unit
    /// tests keeps the manager filesystem-only.
    persistence: Option<Arc<dyn ItemPersistenceService>>,
    /// Storage and physical root for preserving pre-D1 library children.
    physical_root: Option<(ferrofin_db::Database, uuid::Uuid)>,
    /// Where a rename remaps every user's library preferences, and the auth
    /// cache to clear after (see
    /// [`with_user_preferences`](Self::with_user_preferences)). `None` in unit
    /// tests that do not need it.
    user_preferences: Option<(ferrofin_db::Database, Arc<crate::auth_cache::AuthCache>)>,
    /// The item *reader*, set by the composition root alongside
    /// [`persistence`](Self::persistence). Only the orphan prune needs it: it has
    /// to enumerate the `UserRootFolder`'s existing `CollectionFolder` children to
    /// find the rows whose directory has vanished, and
    /// [`ItemPersistenceService`] is write-only. `None` in unit tests makes
    /// [`prune_orphan_collection_folders`](FerrofinVirtualFolderManager::prune_orphan_collection_folders)
    /// a no-op.
    items: Option<Arc<dyn ItemRepository>>,
    /// The per-database item-id derivation mode (see
    /// [`item_type_lookup::IdDerivation`]).
    id_derivation: item_type_lookup::IdDerivation,
    /// `CollectionFolder` ids whose parent link to the `UserRootFolder` has
    /// been verified (or written) in this process. A listing is a hot read
    /// path: it skips the self-heal of a library whose row is stored and known
    /// to be parented.
    parented: Arc<std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>>,
    /// Written by each library-structure change for its whole run, and tried
    /// for reading by the listing's self-heal, which skips a listing's heals
    /// while a change is under way or waiting: the change writes its
    /// library's row itself, and a heal from a folder it is still building
    /// would record no locations and mark the row set up, so the change's own
    /// write would be skipped. Listings share it, so their heals never skip
    /// each other's.
    structure_change: Arc<tokio::sync::RwLock<()>>,
    /// The libraries whose recorded locations changed since their refresh last
    /// began: `CollectionFolder._requiresRefresh`, which `CreateResolveArgs`
    /// sets when the resolved `PhysicalLocations` differ from the stored ones
    /// and `BeforeMetadataRefresh` clears. Here
    /// [`sync_physical_folders`](Self::sync_physical_folders) sets it, as it is
    /// what records new locations on the row, and the library's next refresh
    /// takes it ([`VirtualFolderManager::take_library_requires_refresh`]). Held
    /// in memory as upstream's field is.
    requires_refresh: Arc<std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>>,
    /// `{data}/playlists` — the `PlaylistsFolder` `LibraryManager.CreateRootFolder`
    /// adds to the root as a virtual child, set by the composition root. It is a
    /// root child like any library, so its location is part of
    /// [`get_physical_paths`](VirtualFolderManager::get_physical_paths). `None`
    /// in unit tests keeps the manager library-only.
    playlists_path: Option<PathBuf>,
    /// The shared `UserRootFolder` provisioner, injected by the composition
    /// root so this manager settles the root **with** the other holders
    /// instead of re-deriving it. [`UserRootFolderStore`] memoizes its pass in
    /// an `Arc<OnceCell>` that survives cloning, so sharing the one instance
    /// is what makes `GET /Library/VirtualFolders` stop paying a per-call
    /// `item_exists` probe. `None` falls back to a private store built from
    /// this manager's own fields — the shape unit tests use.
    user_root: Option<UserRootFolderStore>,
    /// Expands the virtual-path tokens a shortcut Jellyfin wrote may carry
    /// (`%AppDataPath%/collections`). Identity until the composition root
    /// sets it.
    virtual_paths: crate::virtual_paths::VirtualPathExpander,
    /// The `.mblink` shortcuts whose read failure has been logged at error and
    /// that have not been read since, so a listing repeated on every dashboard
    /// load names a broken shortcut once instead of on every call. A shortcut
    /// that reads again is forgotten, so a later failure is logged anew.
    unreadable_shortcuts: Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
    /// The listing per-item and per-request lookups read, shared by every
    /// clone. Upstream keeps each `CollectionFolder`'s options in memory and
    /// refreshes them when they are saved; here every write through this
    /// manager drops the snapshot and the full listing refreshes it.
    snapshot: Arc<std::sync::Mutex<LibrarySnapshot>>,
    /// The server configuration whose folder content-type overrides a new
    /// library location drops ([`Self::remove_content_type_overrides`]). Set by
    /// the composition root; `None` in unit tests leaves the overrides alone.
    server_configuration:
        Option<Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>>,
}

impl std::fmt::Debug for FerrofinVirtualFolderManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinVirtualFolderManager")
            .field("root", &self.root)
            .field("has_item_store", &self.persistence.is_some())
            .field("has_item_reader", &self.items.is_some())
            .field("id_derivation", &self.id_derivation)
            .field("playlists_path", &self.playlists_path)
            .finish_non_exhaustive()
    }
}

impl FerrofinVirtualFolderManager {
    /// Shares scan progress with the library dashboard reader.
    #[must_use]
    pub fn with_scan_progress(
        mut self,
        tracker: crate::scan_progress::ScanProgressTracker,
    ) -> Self {
        self.scan_progress = tracker;
        self
    }

    /// Creates a manager rooted at `default_user_views_path`.
    ///
    /// The directory is created lazily on first write; a read of a missing root
    /// yields an empty folder list (a fresh server has configured no libraries).
    #[must_use]
    pub fn new(default_user_views_path: impl Into<PathBuf>) -> Self {
        Self {
            root: default_user_views_path.into(),
            scan_progress: crate::scan_progress::ScanProgressTracker::default(),
            persistence: None,
            physical_root: None,
            user_preferences: None,
            items: None,
            id_derivation: item_type_lookup::IdDerivation::LegacyLowercase,
            parented: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            structure_change: Arc::default(),
            requires_refresh: Arc::default(),
            playlists_path: None,
            user_root: None,
            virtual_paths: crate::virtual_paths::VirtualPathExpander::identity(),
            unreadable_shortcuts: Arc::default(),
            snapshot: Arc::default(),
            server_configuration: None,
        }
    }

    /// Lets a new library location drop the folder content-type overrides at
    /// or below it, as `LibraryManager.CreateShortcut` does. Called once by the
    /// composition root.
    #[must_use]
    pub fn with_server_configuration(
        mut self,
        configuration: Arc<dyn ferrofin_traits::configuration::ServerConfigurationManager>,
    ) -> Self {
        self.server_configuration = Some(configuration);
        self
    }

    /// `LibraryManager.RemoveContentTypeOverrides(path)`, which upstream's
    /// `CreateShortcut` runs for every new library location (a new library, an
    /// added media path, a path a library-options update adds): the overrides
    /// at or below it (and any without a name) are dropped, and the
    /// configuration is saved when one was.
    async fn remove_content_type_overrides(&self, path: &str) -> Result<(), ServiceError> {
        let Some(config) = &self.server_configuration else {
            return Ok(());
        };
        config
            .edit_configuration(Box::new(|configuration| {
                ferrofin_model::content_type_overrides::remove_content_type_overrides(
                    &mut configuration.content_types,
                    path,
                )
            }))
            .await
    }

    /// Marks the start of a write: the library snapshot is dropped when the
    /// returned guard is.
    fn invalidate_on_drop(&self) -> SnapshotInvalidation<'_> {
        let db = self.user_preferences.as_ref().map(|(db, _)| db);
        SnapshotInvalidation(
            &self.snapshot,
            db.or_else(|| self.physical_root.as_ref().map(|(db, _)| db)),
        )
    }

    /// The current write generation and the snapshot taken under it, if any.
    fn cached_libraries(&self) -> (u64, Option<Arc<[VirtualFolderInfo]>>) {
        let snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (snapshot.generation, snapshot.folders.clone())
    }

    /// Stores `folders` as the snapshot, unless a write ended since the
    /// listing began under `generation`.
    fn store_libraries(&self, generation: u64, folders: Arc<[VirtualFolderInfo]>) {
        let mut snapshot = self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if snapshot.generation == generation {
            snapshot.folders = Some(folders);
        }
    }

    /// Expands the virtual-path tokens in shortcut targets
    /// (`ExpandVirtualPath`), as Jellyfin reads the shortcuts it wrote with
    /// `ReverseVirtualPath`. Called once by the composition root.
    #[must_use]
    pub fn with_virtual_paths(
        mut self,
        virtual_paths: crate::virtual_paths::VirtualPathExpander,
    ) -> Self {
        self.virtual_paths = virtual_paths;
        self
    }

    /// Attaches the item store so add/remove also creates/deletes the library's
    /// `CollectionFolder` row. Called once by the composition root.
    #[must_use]
    pub fn with_item_store(mut self, persistence: Arc<dyn ItemPersistenceService>) -> Self {
        self.persistence = Some(persistence);
        self
    }

    /// Lets a library rename remap every user's preferences that name the
    /// library from its old id to its new one, as Jellyfin 12.2 does, and clear
    /// `auth_cache` afterwards (it caches users' assembled preferences).
    #[must_use]
    pub fn with_user_preferences(
        mut self,
        db: ferrofin_db::Database,
        auth_cache: Arc<crate::auth_cache::AuthCache>,
    ) -> Self {
        self.user_preferences = Some((db, auth_cache));
        self
    }

    /// Enables atomic conversion of legacy library children before removing
    /// their collection folder. Media identities and metadata remain intact.
    #[must_use]
    pub fn with_physical_root(mut self, db: ferrofin_db::Database, root: uuid::Uuid) -> Self {
        self.physical_root = Some((db, root));
        self
    }

    async fn preserve_legacy_children(&self, id: uuid::Uuid) -> Result<(), ServiceError> {
        if let Some((db, aggregate)) = &self.physical_root {
            crate::library_structure_repository::preserve_children(
                db,
                id,
                *aggregate,
                &self.id_derivation,
                &self.virtual_paths,
            )
            .await?;
        }
        Ok(())
    }

    /// Attaches the item reader used by
    /// [`prune_orphan_collection_folders`](Self::prune_orphan_collection_folders)
    /// to enumerate the user root's existing library rows. Called once by the
    /// composition root, alongside [`with_item_store`](Self::with_item_store).
    #[must_use]
    pub fn with_items(mut self, items: Arc<dyn ItemRepository>) -> Self {
        self.items = Some(items);
        self
    }

    /// Sets the per-database id-derivation mode. Called once by the
    /// composition root (unit tests keep the legacy default).
    #[must_use]
    pub fn with_id_derivation(mut self, mode: item_type_lookup::IdDerivation) -> Self {
        self.id_derivation = mode;
        self
    }

    /// Sets the `{data}/playlists` folder's path, so it is reported among the
    /// root's physical locations. Called once by the composition root with the
    /// same path the user-view manager provisions the folder at.
    #[must_use]
    pub fn with_playlists_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.playlists_path = Some(path.into());
        self
    }

    /// Shares the composition root's one [`UserRootFolderStore`], so the root
    /// row (and the playlists plugin folder it provisions) is resolved once
    /// per process across every holder rather than once per manager.
    ///
    /// Without it this manager builds its own store on each call, which has a
    /// cold `OnceCell` and therefore re-probes the root on every
    /// `GET /Library/VirtualFolders`.
    #[must_use]
    pub fn with_user_root(mut self, store: UserRootFolderStore) -> Self {
        self.user_root = Some(store);
        self
    }

    /// The deterministic `CollectionFolder` item id for a virtual-folder directory
    /// (`GetNewItemIdInternal` over the folder path) — both the created row's id
    /// and the value projected onto [`VirtualFolderInfo::item_id`]. Under the
    /// Jellyfin derivation this reproduces the ids an adopted 10.11.8 database
    /// already carries, so the self-healing upsert lands on the existing rows.
    fn collection_folder_id(&self, folder_path: &Path) -> Option<uuid::Uuid> {
        item_type_lookup::derive_item_id_with(
            &self.id_derivation,
            BaseItemKind::CollectionFolder,
            &folder_path.to_string_lossy(),
        )
    }

    /// What a rename of the library at `current` to `target` changes in users'
    /// preferences, captured before the directory moves. Port of the prelude of
    /// C# `RenameVirtualFolder`: the old id is the stored row's when there is
    /// one, because the id derivation's case handling may have changed since
    /// the library was created, and the derived one otherwise.
    async fn library_rename(
        &self,
        current: &Path,
        target: &Path,
    ) -> Result<Option<LibraryRename>, ServiceError> {
        let Some((db, _)) = &self.user_preferences else {
            return Ok(None);
        };
        let stored =
            crate::library_preference_repository::library_at(db, &current.to_string_lossy())
                .await?;
        let file_name = |path: &Path| {
            path.file_name()
                .map_or_default(|n| n.to_string_lossy().into_owned())
        };
        let (Some(old_id), Some(new_id)) = (
            stored
                .as_ref()
                .map(|(id, _)| *id)
                .or_else(|| self.collection_folder_id(current)),
            self.collection_folder_id(target),
        ) else {
            return Ok(None);
        };
        // `CollectionFolder.CollectionType` parses the `<type>.collection`
        // marker into the `CollectionType` enum, which has no `mixed`. Upstream
        // takes it from the stored library only, so a library with no row maps
        // its views with no type; the marker on disk is the same value, and is
        // read here even without a row.
        let view_type = Self::read_collection_type(current)
            .await
            .map(Self::collection_type_marker)
            .filter(|marker| *marker != "mixed")
            .unwrap_or_default();
        Ok(Some(LibraryRename {
            old_id,
            new_id,
            old_name: stored
                .and_then(|(_, name)| name)
                .unwrap_or_else(|| file_name(current)),
            new_name: file_name(target),
            view_type,
        }))
    }

    /// Moves every user's library preferences from the row `old_id`, which held
    /// a `boxsets` library, to the `boxsets` library `new_id`: the same rewrite a
    /// rename makes, for a library whose row is being replaced.
    pub(crate) async fn move_boxsets_preferences(
        &self,
        (old_id, old_name): (uuid::Uuid, &str),
        (new_id, new_name): (uuid::Uuid, &str),
    ) -> Result<(), ServiceError> {
        self.remap_user_preferences(&LibraryRename {
            old_id,
            new_id,
            old_name: old_name.to_owned(),
            new_name: new_name.to_owned(),
            view_type: Self::collection_type_marker(CollectionTypeOptions::boxsets),
        })
        .await
    }

    /// Rewrites every user's library preferences from the renamed library's old
    /// ids to its new ones. Port of C# `ReplaceLibraryIdInUserPreferencesAsync`:
    /// seven list preferences map the library id; `MyMediaExcludes` and
    /// `OrderedViews`, which hold what "My Media" shows, also map the library's
    /// shadow view and the user's own view of it. Nothing is written when
    /// neither the library id nor the shadow view id changed.
    async fn remap_user_preferences(&self, rename: &LibraryRename) -> Result<(), ServiceError> {
        use ferrofin_db::enums::PreferenceKind;
        const LIBRARY_PREFERENCES: [PreferenceKind; 7] = [
            PreferenceKind::EnabledFolders,
            PreferenceKind::BlockedMediaFolders,
            PreferenceKind::EnableContentDeletionFromFolders,
            PreferenceKind::LatestItemExcludes,
            PreferenceKind::MyMediaExcludes,
            PreferenceKind::GroupedFolders,
            PreferenceKind::OrderedViews,
        ];
        let Some((db, auth_cache)) = &self.user_preferences else {
            return Ok(());
        };
        let derivation = &self.id_derivation;
        let LibraryRename {
            old_id,
            new_id,
            old_name,
            new_name,
            view_type,
        } = rename;
        let shadow = (
            crate::user_view_manager::shadow_view_id(derivation, old_name, *old_id, view_type),
            crate::user_view_manager::shadow_view_id(derivation, new_name, *new_id, view_type),
        );
        if old_id == new_id && shadow.0 == shadow.1 {
            return Ok(());
        }
        let rewritten = crate::library_preference_repository::rewrite_preferences(
            db,
            &LIBRARY_PREFERENCES,
            |user, kind, values| {
                let mut map = vec![(*old_id, *new_id)];
                if matches!(
                    kind,
                    PreferenceKind::MyMediaExcludes | PreferenceKind::OrderedViews
                ) {
                    let user_view = (
                        crate::user_view_manager::named_view_id(
                            derivation, user, *old_id, view_type,
                        ),
                        crate::user_view_manager::named_view_id(
                            derivation, user, *new_id, view_type,
                        ),
                    );
                    for pair in [shadow, user_view] {
                        if let (Some(old), Some(new)) = pair {
                            map.push((old, new));
                        }
                    }
                }
                replace_ids(values, &map)
            },
        )
        .await?;
        if rewritten > 0 {
            auth_cache.clear();
            db.invalidate_all_user_policies();
            tracing::info!(
                users = rewritten,
                %old_id,
                %new_id,
                "moved users' library preferences to the renamed library"
            );
        }
        Ok(())
    }

    /// The `UserRootFolder` provisioner — the parent every `CollectionFolder`
    /// row hangs off (its directory is a child of `root/default/`, and so is
    /// its row).
    ///
    /// The shared store from the composition root when one was injected (see
    /// [`with_user_root`](Self::with_user_root)); otherwise a private one over
    /// this manager's root, item store and derivation mode. `None` without an
    /// item store wired and no shared store.
    fn user_root(&self) -> Option<UserRootFolderStore> {
        if let Some(shared) = &self.user_root {
            return Some(shared.clone());
        }
        let persistence = self.persistence.as_ref()?;
        Some(UserRootFolderStore::new(
            Arc::clone(persistence),
            self.id_derivation.clone(),
            self.root.clone(),
        ))
    }

    /// Upserts the library's `CollectionFolder` row for `folder_path` when it is
    /// missing (idempotent). No-op without an item store wired. This is the single
    /// place the row is created — on add and, self-healingly, on a
    /// [`get_virtual_folders`](VirtualFolderManager::get_virtual_folders) read that
    /// misses it — so
    /// the projected `ItemId` always backs a real row and children can parent to it
    /// without a foreign-key failure.
    ///
    /// The row's parent is the `UserRootFolder` (ensured first, as Jellyfin's
    /// `GetUserRootFolder()` does before resolving its children); a row that
    /// predates the root is re-parented in place, so the ancestor chain of
    /// every library climbs to `Items/Root` on old and adopted databases alike.
    async fn ensure_collection_folder(
        &self,
        folder_path: &Path,
        name: &str,
    ) -> Result<(), ServiceError> {
        let (Some(persistence), Some(id), Some(root)) = (
            &self.persistence,
            self.collection_folder_id(folder_path),
            self.user_root(),
        ) else {
            return Ok(());
        };
        // The library's own collection type, from its `<type>.collection`
        // marker. It has to reach the ROW: `DtoService` emits `CollectionType`
        // for every `IHasCollectionType` item on every endpoint
        // (DtoService.cs:1061-1064) and reads it off the item, not off the
        // filesystem, so a row without it serves `CollectionType: null` to
        // `/Library/MediaFolders`, `/Items`, `/Items/{id}` and
        // `/Items/{id}/Ancestors` alike.
        let collection_type = Self::read_collection_type(folder_path)
            .await
            .map(Self::collection_type_marker);
        if persistence.item_exists(id).await? {
            if self.parented.lock().is_ok_and(|set| set.contains(&id)) {
                return Ok(());
            }
            let root_id = root.ensure().await?;
            persistence.set_parent_id(id, root_id).await?;
            // …and the ancestor closure, which a Ferrofin database never
            // carried for a library row. A 10.11.8 database holds exactly one
            // `AncestorIds` row per `CollectionFolder`, pointing at the user
            // root, and it is what makes an internal recursive query scoped to
            // the root resolve to the libraries — the source set
            // `FolderImageProvider` copies the root's Primary from.
            persistence.set_ancestors(id, &[root_id]).await?;
            // Backfill for a row written before the type was stored (an older
            // Ferrofin database, or one adopted from Jellyfin mid-migration).
            // Guarded by the same in-process `parented` set, so it costs one
            // read per library per boot, not one per request.
            if let Some(marker) = collection_type {
                persistence.set_collection_type(id, marker).await?;
            }
            self.sync_physical_folders(folder_path, id, true).await?;
            if let Ok(mut set) = self.parented.lock() {
                set.insert(id);
            }
            return Ok(());
        }
        let root_id = root.ensure().await?;
        let entity = BaseItemEntity {
            id: guid_to_db(id),
            type_: item_type_lookup::stored_type_name(BaseItemKind::CollectionFolder)
                .unwrap_or_default()
                .to_owned(),
            name: Some(name.to_owned()),
            sort_name: Some(ferrofin_util::sort_name::create_sort_name(name)),
            path: Some(folder_path.to_string_lossy().into_owned()),
            parent_id: Some(guid_to_db(root_id)),
            is_folder: true,
            date_created: Some(Utc::now()),
            data: collection_type.map(|marker| format!(r#"{{"CollectionType":"{marker}"}}"#)),
            ..BaseItemEntity::default()
        };
        persistence
            .save_items(std::slice::from_ref(&entity))
            .await?;
        persistence.set_ancestors(id, &[root_id]).await?;
        // A new row is refreshed for the first time, which runs everything.
        self.sync_physical_folders(folder_path, id, false).await?;
        if let Ok(mut set) = self.parented.lock() {
            set.insert(id);
        }
        Ok(())
    }

    /// Records the library's locations on its `CollectionFolder` row as
    /// Jellyfin keeps them (`CollectionFolder.PhysicalLocationsList` and
    /// `PhysicalFolderIds`): the folder's own path then each location, in the
    /// order the folder lists their shortcuts, unsorted, as
    /// `CollectionFolder.CreateResolveArgs` gathers them
    /// ([`Self::read_locations`]), and the id of the `Folder` row the scan
    /// keeps for each location (owner decision D1), in the same order
    /// (`GetPhysicalFolders`) — what every library read resolves a library's
    /// items through.
    ///
    /// With `track`, a row whose recorded locations or folder ids differ from
    /// these (compared in order, as `SequenceEqual`, the stored ones expanded)
    /// is marked as requiring its refresh
    /// ([`requires_refresh`](Self::requires_refresh)).
    async fn sync_physical_folders(
        &self,
        folder_path: &Path,
        id: uuid::Uuid,
        track: bool,
    ) -> Result<(), ServiceError> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        let locations = self.read_locations(folder_path).await?.0;
        let trimmed = |location: &str| match location.trim_end_matches('/') {
            "" => "/".to_owned(),
            rest => rest.to_owned(),
        };
        let mut paths = vec![serde_json::Value::String(
            folder_path.to_string_lossy().into_owned(),
        )];
        paths.extend(
            locations
                .iter()
                .map(|location| serde_json::Value::String(location.clone())),
        );
        let ids: Vec<serde_json::Value> = locations
            .iter()
            .filter_map(|location| {
                item_type_lookup::derive_item_id_with(
                    &self.id_derivation,
                    BaseItemKind::Folder,
                    &trimmed(location),
                )
            })
            .map(|folder| serde_json::Value::String(folder.simple().to_string()))
            .collect();
        let changed = track && self.recorded_locations_differ(id, &paths, &ids).await;
        let mut fields = serde_json::Map::new();
        fields.insert(
            "PhysicalLocationsList".to_owned(),
            serde_json::Value::Array(paths),
        );
        fields.insert(
            "PhysicalFolderIds".to_owned(),
            serde_json::Value::Array(ids),
        );
        persistence.merge_data_fields(id, &fields).await?;
        if changed {
            tracing::debug!(
                library = %id,
                path = %folder_path.display(),
                "the library's locations changed; its next refresh is required"
            );
            if let Ok(mut set) = self.requires_refresh.lock() {
                set.insert(id);
            }
        }
        Ok(())
    }

    /// Whether library row `id` records other locations or folder ids than
    /// `paths` and `ids`: `CollectionFolder.RequiresRefresh`'s two
    /// `SequenceEqual` arms. The stored locations are compared expanded, as
    /// upstream reads a row's paths. A row that cannot be read, or no item
    /// reader, reads as unchanged.
    async fn recorded_locations_differ(
        &self,
        id: uuid::Uuid,
        paths: &[serde_json::Value],
        ids: &[serde_json::Value],
    ) -> bool {
        let Some(items) = &self.items else {
            return false;
        };
        let row = match items.retrieve_item(id).await {
            Ok(Some(row)) => row,
            Ok(None) => return false,
            Err(err) => {
                tracing::warn!(%err, library = %id, "failed to read the library's recorded locations");
                return false;
            }
        };
        let stored_paths: Vec<String> =
            crate::item_data::stored_physical_locations(row.data.as_deref())
                .iter()
                .map(|path| self.virtual_paths.expand(path))
                .collect();
        // `PhysicalFolderIds` is a `Guid[]`: compared as ids, whatever their
        // spelling in the stored JSON.
        let as_ids = |values: &[serde_json::Value]| -> Vec<Option<uuid::Uuid>> {
            values
                .iter()
                .map(|value| value.as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()))
                .collect()
        };
        let data = crate::item_data::parse_data(row.data.as_deref());
        let stored_ids = data
            .get("PhysicalFolderIds")
            .and_then(serde_json::Value::as_array)
            .map_or_default(|values| as_ids(values));
        !stored_paths
            .iter()
            .map(String::as_str)
            .eq(paths.iter().filter_map(serde_json::Value::as_str))
            || stored_ids != as_ids(ids)
    }

    /// Points the row a rename keeps at the renamed directory `folder_path`:
    /// its `Path`, `Name` and `SortName` follow the new spelling and its
    /// locations are recorded again. Without it the row keeps the old
    /// spelling's `Path`, which the orphan prune deletes on a case-sensitive
    /// filesystem. No-op without an item reader and store wired.
    async fn repath_collection_folder(
        &self,
        id: uuid::Uuid,
        folder_path: &Path,
    ) -> Result<(), ServiceError> {
        let (Some(items), Some(persistence)) = (&self.items, &self.persistence) else {
            return Ok(());
        };
        let Some(mut row) = items.retrieve_item(id).await? else {
            return Ok(());
        };
        let name = folder_path
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        row.sort_name = Some(ferrofin_util::sort_name::create_sort_name(&name));
        row.name = Some(name);
        row.path = Some(folder_path.to_string_lossy().into_owned());
        persistence.save_items(std::slice::from_ref(&row)).await?;
        self.sync_physical_folders(folder_path, id, true).await
    }

    /// Forgets that the library at `folder_path` was set up this boot, so the
    /// next [`ensure_collection_folder`](Self::ensure_collection_folder)
    /// records its changed locations.
    fn forget_setup(&self, folder_path: &Path) {
        if let (Some(id), Ok(mut set)) =
            (self.collection_folder_id(folder_path), self.parented.lock())
        {
            set.remove(&id);
        }
    }

    /// Records the changed locations of the library at `folder_path` on its
    /// `CollectionFolder` row now ([`forget_setup`](Self::forget_setup), then
    /// [`ensure_collection_folder`](Self::ensure_collection_folder)), so the
    /// row's physical locations and folder ids, which access checks and views
    /// read, are current when the change returns. A failed write is logged,
    /// as the listing's self-heal logs it, and the next listing retries it:
    /// the change itself has been saved.
    async fn record_changed_locations(&self, folder_path: &Path) {
        self.forget_setup(folder_path);
        let Some(name) = folder_path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        if let Err(error) = self.ensure_collection_folder(folder_path, name).await {
            tracing::warn!(
                library = name,
                path = %folder_path.display(),
                %error,
                "could not record the library's changed locations on its CollectionFolder row; \
                 the next listing retries"
            );
        }
    }

    /// Deletes every `CollectionFolder` row under the `UserRootFolder` whose
    /// directory no longer exists, and reports how many were removed.
    ///
    /// Port of the tail of `LibraryManager.ValidateTopLibraryFolders`
    /// (`Emby.Server.Implementations/Library/LibraryManager.cs`, byte-identical in
    /// `v10.11.8` and `master`):
    ///
    /// ```text
    /// foreach (var child in rootFolder.Children!.OfType<Folder>())
    /// {
    ///     // If the user has somehow deleted the collection directory, remove the metadata from the database.
    ///     if (child is CollectionFolder collectionFolder && !Directory.Exists(collectionFolder.Path))
    ///     {
    ///         toDelete.Add(collectionFolder.Id);
    ///     }
    /// }
    /// if (toDelete.Count > 0) { _itemRepository.DeleteItem(toDelete.ToArray()); }
    /// ```
    ///
    /// This is the leg Ferrofin was missing. `CollectionFolder` ids are derived
    /// from the directory path, and
    /// [`get_virtual_folders`](VirtualFolderManager::get_virtual_folders) mints a
    /// row for every directory it finds, so any operation that MOVES or removes a
    /// library directory behind the DB's back (a rename, a `rm -rf` of the
    /// user-views directory, a half-migrated adopted database) leaves a row whose
    /// path points at nothing. Without this pass the stale row survives forever
    /// and shows up as a phantom library in `/UserViews` and `/Items`.
    ///
    /// The `Directory.Exists` test is the whole guard, exactly as upstream: a
    /// `CollectionFolder` whose directory is still there is never touched. Two
    /// extra safety stances, neither of which
    /// upstream needs because it holds the folders in memory:
    /// - a row with no `Path` at all is left alone (upstream cannot have one), and
    /// - if the user-views root itself is unreadable the pass is skipped entirely,
    ///   because every library would otherwise look deleted at once (the same
    ///   stance `LibraryScanner`'s unreachable-location guard takes).
    ///
    /// A no-op without both an item store and an item reader wired.
    ///
    /// # Errors
    /// Propagates the item store's failure to list the root's children or to
    /// delete the stale rows.
    pub async fn prune_orphan_collection_folders(&self) -> Result<usize, ServiceError> {
        let (Some(items), Some(persistence), Some(root)) =
            (&self.items, &self.persistence, self.user_root())
        else {
            return Ok(0);
        };
        // Safety valve: an unreadable root makes every library look deleted.
        if let Err(err) = tokio::fs::read_dir(&self.root).await {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    root = %self.root.display(),
                    %err,
                    "skipping the orphan-library prune: the user-views root is unreadable"
                );
            }
            return Ok(0);
        }
        let root_id = root.ensure().await?;
        let query = InternalItemsQuery {
            parent_id: root_id,
            include_item_types: vec![BaseItemKind::CollectionFolder],
            ..InternalItemsQuery::default()
        };
        let mut stale = Vec::new();
        for row in items.get_item_list(&query).await? {
            let Some(path) = row.path.as_deref().filter(|p| !p.is_empty()) else {
                continue;
            };
            let gone = match tokio::fs::metadata(path).await {
                Ok(meta) => !meta.is_dir(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                // Unreadable for any other reason (permissions, a stalled mount):
                // leave it be rather than delete a library we cannot see.
                Err(_) => false,
            };
            if !gone {
                continue;
            }
            let Ok(id) = uuid::Uuid::parse_str(&row.id) else {
                continue;
            };
            tracing::info!(
                item_id = %id,
                path,
                "removing the library row whose directory no longer exists"
            );
            stale.push(id);
        }
        if stale.is_empty() {
            return Ok(0);
        }
        for id in &stale {
            self.preserve_legacy_children(*id).await?;
        }
        persistence.delete_items(&stale).await?;
        if let Ok(mut set) = self.parented.lock() {
            for id in &stale {
                set.remove(id);
            }
        }
        Ok(stale.len())
    }

    /// Sanitizes a proposed library name to a safe single path segment.
    ///
    /// Port of `AddVirtualFolder`'s `GetValidFilename(name.Trim())`: trims
    /// surrounding whitespace, then replaces every invalid path character
    /// (separators, the Windows-reserved set and control characters) with a
    /// space, so the name maps to one directory under the root.
    fn valid_filename(name: &str) -> String {
        ferrofin_util::path_helper::get_valid_filename(name.trim())
    }

    /// The lowercase enum name Jellyfin writes as the `<type>.collection` marker
    /// (`collectionType.ToString().ToLowerInvariant()`).
    fn collection_type_marker(collection_type: CollectionTypeOptions) -> &'static str {
        match collection_type {
            CollectionTypeOptions::movies => "movies",
            CollectionTypeOptions::tvshows => "tvshows",
            CollectionTypeOptions::music => "music",
            CollectionTypeOptions::musicvideos => "musicvideos",
            CollectionTypeOptions::homevideos => "homevideos",
            CollectionTypeOptions::boxsets => "boxsets",
            CollectionTypeOptions::books => "books",
            CollectionTypeOptions::mixed => "mixed",
        }
    }

    /// Parses a `<type>.collection` marker's stem back to a [`CollectionTypeOptions`]
    /// (case-insensitive, mirroring C# `Enum.TryParse(..., ignoreCase: true)`).
    fn parse_collection_marker(stem: &str) -> Option<CollectionTypeOptions> {
        match stem.to_ascii_lowercase().as_str() {
            "movies" => Some(CollectionTypeOptions::movies),
            "tvshows" => Some(CollectionTypeOptions::tvshows),
            "music" => Some(CollectionTypeOptions::music),
            "musicvideos" => Some(CollectionTypeOptions::musicvideos),
            "homevideos" => Some(CollectionTypeOptions::homevideos),
            "boxsets" => Some(CollectionTypeOptions::boxsets),
            "books" => Some(CollectionTypeOptions::books),
            "mixed" => Some(CollectionTypeOptions::mixed),
            _ => None,
        }
    }

    /// Maps an I/O failure to a [`ServiceError::Backend`] with context.
    fn io_err(context: &str, err: &std::io::Error) -> ServiceError {
        ServiceError::backend(format!("{context}: {err}"))
    }

    /// Whether `root` lists `current`'s and `target`'s names as two entries:
    /// a case-only rename onto another library on a case-sensitive filesystem.
    /// A case-insensitive one lists one entry for both spellings, so a true
    /// case-only rename there is never taken for a conflict.
    async fn lists_both(root: &Path, current: &Path, target: &Path) -> Result<bool, ServiceError> {
        let (Some(current), Some(target)) = (current.file_name(), target.file_name()) else {
            return Ok(false);
        };
        if current == target {
            return Ok(false);
        }
        let mut entries = tokio::fs::read_dir(root)
            .await
            .map_err(|e| Self::io_err("list libraries", &e))?;
        let (mut has_current, mut has_target) = (false, false);
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| Self::io_err("list libraries", &e))?
        {
            let name = entry.file_name();
            has_current |= name == current;
            has_target |= name == target;
        }
        Ok(has_current && has_target)
    }

    /// Moves `current` to `target` through `temp`, so a case-insensitive
    /// filesystem does not treat a case-only rename as a no-op (C# path). When
    /// the second move fails, the folder is moved back to `current` rather
    /// than left under the temporary name.
    async fn case_hop(current: &Path, temp: &Path, target: &Path) -> Result<(), ServiceError> {
        tokio::fs::rename(current, temp)
            .await
            .map_err(|e| Self::io_err("rename (case hop)", &e))?;
        if let Err(err) = tokio::fs::rename(temp, target).await {
            if let Err(back) = tokio::fs::rename(temp, current).await {
                tracing::error!(
                    error = %back,
                    path = %temp.display(),
                    library = %current.file_name().unwrap_or_default().to_string_lossy(),
                    "a library folder could not be moved back after a failed rename"
                );
            }
            return Err(Self::io_err("rename (case hop 2)", &err));
        }
        Ok(())
    }

    /// Reads the [`LibraryOptions`] stored in a folder's `options.json`, or the
    /// default when the file is absent or unusable (matching C#
    /// `LoadLibraryOptions`, which falls back to `new LibraryOptions()`).
    ///
    /// An adopted Jellyfin library folder has no `options.json` but does have
    /// Jellyfin's `options.xml`; that is imported once (the same one-way
    /// `config/*.xml` import the configuration manager runs) and written out as
    /// `options.json`, so the library keeps its metadata downloaders, image
    /// fetchers and path settings instead of silently reverting to defaults.
    /// The XML is never touched again, and an `options.json` that exists always
    /// wins, even one that cannot be read or parsed ([`Self::stored_options`]).
    ///
    /// Every `PathInfos[].Path` is expanded as `CollectionFolder.LoadLibraryOptions`
    /// expands it, so a media path Jellyfin stored as `%AppDataPath%/…` or
    /// `%MetadataPath%/…` is served and compared as the real path, including
    /// from an `options.json` an earlier adoption persisted with the tokens.
    async fn load_options(&self, folder_path: &Path) -> LibraryOptions {
        let mut options = if let Some(options) = Self::stored_options(folder_path).await {
            options
        } else {
            // Persisted only while no structure change runs: the save would
            // recreate a folder a removal or rename just moved away. A change
            // reading the options saves them itself.
            let no_change = self.structure_change.try_read();
            Self::adopt_jellyfin_options(folder_path, &self.virtual_paths, no_change.is_ok())
                .await
                .unwrap_or_default()
        };
        expand_path_infos(&mut options, &self.virtual_paths);
        options
    }

    /// The options in a folder's `options.json`: `None` when there is none, and
    /// the defaults when it cannot be read or parsed, which is logged as
    /// `LoadLibraryOptions` logs "Error loading library options": at error the
    /// first time, at debug while it stays unusable, since the dashboard's
    /// listing reads it on every load.
    async fn stored_options(folder_path: &Path) -> Option<LibraryOptions> {
        let path = folder_path.join(OPTIONS_FILE);
        let read = tokio::fs::read(&path).await;
        if matches!(&read, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
            return None;
        }
        // An options.json, usable or not, wins over the XML, so a damage the
        // XML had, a failure to save it as JSON, or fields it lost, are moot.
        let xml_path = folder_path.join(JELLYFIN_OPTIONS_FILE);
        forget_options_failure(&xml_path);
        forget_options_failure(folder_path);
        report_unimported_options(&xml_path, &crate::config_import::Unimported::default());
        let error = match read {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(options) => {
                    forget_options_failure(&path);
                    return Some(options);
                }
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        if first_options_failure(&path) {
            tracing::error!(
                path = %path.display(),
                error,
                "could not load the library options; the library runs on the default options \
                 until they are saved again, which replaces the file"
            );
        } else {
            tracing::debug!(
                path = %path.display(),
                error,
                "library options still unusable; serving the defaults"
            );
        }
        Some(LibraryOptions::default())
    }

    /// Reads options for access checks without writing an adoption sidecar or
    /// provisioning library rows. Missing/unusable options use upstream defaults,
    /// reported once as the listing reports them ([`Self::adopt_jellyfin_options`]).
    /// `PathInfos` are expanded through `paths`, as [`Self::load_options`] does.
    pub(crate) async fn read_options(
        folder_path: &Path,
        paths: &crate::virtual_paths::VirtualPathExpander,
    ) -> LibraryOptions {
        let mut options = if let Some(options) = Self::stored_options(folder_path).await {
            options
        } else {
            Self::adopt_jellyfin_options(folder_path, paths, false)
                .await
                .unwrap_or_default()
        };
        expand_path_infos(&mut options, paths);
        options
    }

    /// Imports a Jellyfin `options.xml` beside a missing `options.json` and,
    /// when `persist`, persists the result as `options.json`, its `PathInfos`
    /// expanded through `paths` first so the persisted file holds real paths.
    /// `None` when there is no XML; the default when it cannot be read or
    /// converted, so one damaged file never blocks listing the library. That
    /// failure is logged as `LoadLibraryOptions` logs "Error loading library
    /// options": at error the first time, at debug while it stays so, since the
    /// dashboard's listing reads it on every load. A save that fails (a
    /// read-only folder) is logged the same way, at warn, and so are the fields
    /// the XML converts without ([`report_unimported_options`]).
    async fn adopt_jellyfin_options(
        folder_path: &Path,
        paths: &crate::virtual_paths::VirtualPathExpander,
        persist: bool,
    ) -> Option<LibraryOptions> {
        let xml_path = folder_path.join(JELLYFIN_OPTIONS_FILE);
        let converted = match tokio::fs::read_to_string(&xml_path).await {
            Ok(xml) => import_jellyfin_options(&xml_path, &xml),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                forget_options_failure(&xml_path);
                report_unimported_options(&xml_path, &crate::config_import::Unimported::default());
                return None;
            }
            Err(error) => {
                report_unimported_options(&xml_path, &crate::config_import::Unimported::default());
                Err(error.to_string())
            }
        };
        let imported = match converted {
            Ok(mut options) => {
                forget_options_failure(&xml_path);
                expand_path_infos(&mut options, paths);
                options
            }
            Err(error) => {
                // Nothing is persisted, so every listing imports it again.
                if first_options_failure(&xml_path) {
                    tracing::error!(
                        path = %xml_path.display(),
                        error,
                        "could not adopt the jellyfin library options; using defaults"
                    );
                } else {
                    tracing::debug!(
                        path = %xml_path.display(),
                        error,
                        "jellyfin library options still unusable; using defaults"
                    );
                }
                return Some(LibraryOptions::default());
            }
        };
        if !persist {
            return Some(imported);
        }
        if let Err(err) = Self::save_options(folder_path, &imported).await {
            // Nothing is persisted, so every listing converts and fails to
            // save again: warn once per folder, then debug.
            if first_options_failure(folder_path) {
                tracing::warn!(
                    path = %folder_path.join(OPTIONS_FILE).display(),
                    error = %err,
                    "adopted jellyfin library options but could not persist them; they will be re-imported on the next read"
                );
            } else {
                tracing::debug!(
                    path = %folder_path.join(OPTIONS_FILE).display(),
                    error = %err,
                    "adopted jellyfin library options still cannot be persisted; re-imported them"
                );
            }
        } else {
            forget_options_failure(folder_path);
            tracing::info!(
                path = %xml_path.display(),
                "adopted jellyfin library options"
            );
        }
        Some(imported)
    }

    /// `SyncLibraryOptionsToLocations`: restore paths represented by shortcuts
    /// when the counts differ. Existing option entries are preserved upstream.
    async fn sync_options_to_locations(
        &self,
        folder_path: &Path,
        options: &mut LibraryOptions,
    ) -> Result<(), ServiceError> {
        let locations = self.resolve_locations(folder_path).await?;
        if !locations.is_empty() && locations.len() != options.path_infos.len() {
            for path in locations {
                if !options.path_infos.iter().any(|info| info.path == path) {
                    options.path_infos.push(MediaPathInfo { path });
                }
            }
        }
        Ok(())
    }

    /// Writes `options` to a folder's `options.json` (C# `SaveLibraryOptions`),
    /// replacing it whole, so a crash or a full disk mid-save leaves the
    /// previous file in place rather than a truncated one.
    async fn save_options(
        folder_path: &Path,
        options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        let options_path = folder_path.join(OPTIONS_FILE);
        let json = serde_json::to_vec_pretty(options)
            .map_err(|e| ServiceError::backend(format!("serialize library options: {e}")))?;
        tokio::task::spawn_blocking(move || {
            ferrofin_util::file_helper::atomic_write(&options_path, &json)
        })
        .await
        .map_err(|e| ServiceError::backend(format!("options writer: {e}")))?
        .map_err(|e| Self::io_err("write options.json", &e))
    }

    /// Lists the resolved `.mblink` shortcut targets in a folder, expanded,
    /// as `GetVirtualFolderInfo` builds `VirtualFolderInfo.Locations`: a
    /// shortcut that cannot be read is logged and left out. They are sorted
    /// ordinally here, because the libraries' snapshot built from this list is
    /// also read by background work; [`get_virtual_folders`](VirtualFolderManager::get_virtual_folders)
    /// re-sorts its response in the request's culture, as upstream's `.Order()` does.
    /// The library's row records them unsorted ([`Self::sync_physical_folders`]).
    async fn resolve_locations(&self, folder_path: &Path) -> Result<Vec<String>, ServiceError> {
        let mut locations = self.read_locations(folder_path).await?.0;
        locations.sort();
        Ok(locations)
    }

    /// [`Self::resolve_locations`] in the order the folder lists its
    /// shortcuts, as `FileData.GetFilteredFileSystemEntries` adds them to the
    /// root's and a library's locations, with the first shortcut that resolved to no
    /// location: one that could not be read, or an empty one.
    async fn read_locations(
        &self,
        folder_path: &Path,
    ) -> Result<(Vec<String>, Option<PathBuf>), ServiceError> {
        let mut locations = Vec::new();
        let mut unresolved = None;
        let mut dir = match tokio::fs::read_dir(folder_path).await {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((locations, None)),
            Err(e) => return Err(Self::io_err("read folder", &e)),
        };
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| Self::io_err("iterate folder", &e))?
        {
            let path = entry.path();
            if !is_shortcut(&path) || Self::is_directory(&entry).await {
                continue;
            }
            match Self::resolve_shortcut(&path).await {
                Ok(Some(target)) => {
                    self.forget_unreadable_shortcut(&path);
                    locations.push(self.virtual_paths.expand(&target));
                }
                Ok(None) => {
                    self.forget_unreadable_shortcut(&path);
                    unresolved.get_or_insert(path);
                }
                Err(error) => {
                    self.report_unreadable_shortcut(&path, &error);
                    unresolved.get_or_insert(path);
                }
            }
        }
        Ok((locations, unresolved))
    }

    /// Whether a library folder's options say it has no media path: its
    /// `options.json`, or failing that the `options.xml` Jellyfin wrote, reads
    /// and lists none. `false` when neither exists or the one read fails.
    /// The same precedence as [`Self::stored_options`] and
    /// [`Self::adopt_jellyfin_options`], which serve the defaults for a file
    /// that fails where this must say so.
    async fn configured_without_location(folder_path: &Path) -> bool {
        let options = match tokio::fs::read(folder_path.join(OPTIONS_FILE)).await {
            Ok(bytes) => serde_json::from_slice::<LibraryOptions>(&bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let xml_path = folder_path.join(JELLYFIN_OPTIONS_FILE);
                match tokio::fs::read_to_string(&xml_path).await {
                    Ok(xml) => import_jellyfin_options(&xml_path, &xml).ok(),
                    Err(_) => None,
                }
            }
            Err(_) => None,
        };
        options.is_some_and(|options| options.path_infos.is_empty())
    }

    /// Logs a shortcut [`Self::resolve_shortcut`] could not read, as
    /// `GetVirtualFolderInfo` logs "Error resolving shortcut file": at error
    /// the first time, at debug while it stays unreadable, since the listing
    /// runs on every dashboard load.
    fn report_unreadable_shortcut(&self, shortcut: &Path, error: &std::io::Error) {
        let first = self
            .unreadable_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(shortcut.to_path_buf());
        if first {
            tracing::error!(
                path = %shortcut.display(),
                %error,
                "could not read a library shortcut; its media path is left out of the library"
            );
        } else {
            tracing::debug!(
                path = %shortcut.display(),
                %error,
                "library shortcut still unreadable"
            );
        }
    }

    /// Forgets a shortcut that reads again, so a later failure is logged anew.
    fn forget_unreadable_shortcut(&self, shortcut: &Path) {
        self.unreadable_shortcuts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(shortcut);
    }

    /// Resolves one `.mblink` shortcut to its target path (its whole text
    /// content, with a trailing separator trimmed — `MbLinkShortcutHandler.Resolve`).
    ///
    /// The file is decoded as `File.ReadAllText` decodes it: a UTF-8, UTF-16 or
    /// UTF-32 byte-order mark selects the encoding and is dropped, and invalid
    /// UTF-8 becomes U+FFFD. `Ok(None)` for an empty file.
    ///
    /// # Errors
    /// The read's I/O error (a missing or unreadable file).
    async fn resolve_shortcut(shortcut: &Path) -> std::io::Result<Option<String>> {
        let bytes = tokio::fs::read(shortcut).await?;
        let mut content = ferrofin_util::stream_extensions::decode_stream_text(bytes);
        // Path.TrimEndingDirectorySeparator removes one native separator,
        // stopping at the root (including a Windows drive/prefix when present).
        let root_length: usize = Path::new(&content)
            .components()
            .take_while(|component| {
                matches!(
                    component,
                    std::path::Component::Prefix(_) | std::path::Component::RootDir
                )
            })
            .map(|component| component.as_os_str().len())
            .sum();
        if content.len() > root_length && content.ends_with(std::path::is_separator) {
            content.pop();
        }
        Ok((!content.is_empty()).then_some(content))
    }

    /// Reads a folder's `<type>.collection` marker, if any (`GetCollectionType`).
    async fn read_collection_type(folder_path: &Path) -> Option<CollectionTypeOptions> {
        let mut dir = tokio::fs::read_dir(folder_path).await.ok()?;
        while let Ok(Some(entry)) = dir.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some(COLLECTION_EXTENSION)
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && let Some(collection_type) = Self::parse_collection_marker(stem)
            {
                return Some(collection_type);
            }
        }
        None
    }

    /// Creates a `.mblink` shortcut for `path_info` inside `folder_path` (C#
    /// `LibraryManager.CreateShortcut`): named `GetFileNameWithoutExtension`
    /// of the path, with `1`s appended while a shortcut of that name already
    /// exists, holding the path as plain text through `ReverseVirtualPath`,
    /// so a path under the data directory is stored as `%AppDataPath%/…`.
    async fn create_shortcut(
        &self,
        folder_path: &Path,
        path_info: &MediaPathInfo,
    ) -> Result<(), ServiceError> {
        let target = &path_info.path;
        let mut stem = file_name_without_extension(target).to_owned();
        let mut link = folder_path.join(format!("{stem}.{SHORTCUT_EXTENSION}"));
        while tokio::fs::try_exists(&link).await.unwrap_or(false) {
            stem.push('1');
            link = folder_path.join(format!("{stem}.{SHORTCUT_EXTENSION}"));
        }
        tokio::fs::write(&link, self.virtual_paths.reverse(target))
            .await
            .map_err(|e| Self::io_err("write shortcut", &e))
    }

    /// Deletes every `.mblink` shortcut in `folder_path` that resolves to
    /// `target` (C# `RemoveMediaPath` shortcut cleanup). Returns whether a
    /// shortcut was removed. `target` and each shortcut's target are compared
    /// past their trailing separators, as [`remove_media_path`](VirtualFolderManager::remove_media_path)
    /// compares the `PathInfos` entries, and every match goes, as every
    /// matching entry does, so no shortcut outlives its entry; upstream
    /// compares the raw `target` and deletes the first match (gl-1871).
    async fn delete_shortcut_for(
        &self,
        folder_path: &Path,
        target: &str,
    ) -> Result<bool, ServiceError> {
        let target = trim_separators(target);
        let mut removed = false;
        let mut dir = tokio::fs::read_dir(folder_path)
            .await
            .map_err(|e| Self::io_err("read folder", &e))?;
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| Self::io_err("iterate folder", &e))?
        {
            let path = entry.path();
            if !is_shortcut(&path) || Self::is_directory(&entry).await {
                continue;
            }
            // Upstream's `FirstOrDefault` over `ResolveShortcut` throws on an
            // unreadable shortcut met before the match, and reads none after it.
            let found = match Self::resolve_shortcut(&path).await {
                Ok(found) => found,
                Err(_) if removed => continue,
                Err(e) => {
                    return Err(Self::io_err(
                        &format!("read shortcut {}", path.display()),
                        &e,
                    ));
                }
            };
            if found.is_some_and(|found| {
                ferrofin_util::string_extensions::equals_ordinal_ignore_case(
                    trim_separators(&self.virtual_paths.expand(&found)),
                    target,
                )
            }) {
                tokio::fs::remove_file(&path)
                    .await
                    .map_err(|e| Self::io_err("delete shortcut", &e))?;
                removed = true;
            }
        }
        Ok(removed)
    }

    /// Errors when `name` does not resolve to an existing directory directly
    /// under the root (see [`child_path`]; upstream's `Directory.Exists`), else
    /// returns its path.
    async fn require_folder(&self, name: &str) -> Result<PathBuf, ServiceError> {
        match child_path(&self.root, name) {
            Some(folder_path)
                if tokio::fs::metadata(&folder_path)
                    .await
                    .is_ok_and(|metadata| metadata.is_dir()) =>
            {
                Ok(folder_path)
            }
            _ => Err(ServiceError::not_found(
                "The media collection does not exist.",
            )),
        }
    }
}

#[async_trait]
impl crate::library_monitor::WatchRootsSource for FerrofinVirtualFolderManager {
    async fn watch_roots(&self) -> Vec<String> {
        // The roots the library monitor should watch: every location of every
        // library whose `EnableRealtimeMonitor` option is on (the per-library
        // "Enable real time monitoring" dashboard checkbox).
        match self.get_virtual_folders().await {
            Ok(folders) => folders
                .into_iter()
                .filter(|f| {
                    f.library_options
                        .as_ref()
                        .is_some_and(|o| o.enable_realtime_monitor)
                })
                .flat_map(|f| f.locations)
                .collect(),
            Err(err) => {
                tracing::warn!(%err, "failed to list libraries for watch roots");
                Vec::new()
            }
        }
    }

    async fn library_locations(&self) -> Vec<String> {
        // Every location of every library, monitored or not, from the
        // snapshot the `watch_roots` listing just refreshed.
        match self.library_folders().await {
            Ok(folders) => folders
                .iter()
                .flat_map(|f| f.locations.iter().cloned())
                .collect(),
            Err(err) => {
                tracing::warn!(%err, "failed to list libraries for their locations");
                Vec::new()
            }
        }
    }
}

/// Sorts each library's locations as `GetVirtualFolderInfo` does
/// (`Locations.Order()`, a comparison in the current culture). The snapshot
/// [`library_folders`](VirtualFolderManager::library_folders) serves keeps
/// them in ordinal order, so a response built from it re-sorts them here.
pub fn sort_locations_in_current_culture<'a>(lists: impl IntoIterator<Item = &'a mut Vec<String>>) {
    let mut cached = None;
    for locations in lists {
        if locations.len() < 2 {
            continue;
        }
        let Some(comparer) = cached.get_or_insert_with(|| {
            ferrofin_util::current_culture::comparer(&ferrofin_util::current_culture::capture())
                .ok()
        }) else {
            return;
        };
        locations.sort_by(|a, b| comparer.compare(a, b));
    }
}

impl FerrofinVirtualFolderManager {
    /// Lists every library on disk and in the item store, in the order the
    /// file system enumerates the root (`GetVirtualFolders` maps
    /// `Directory.EnumerateDirectories` without sorting), without the live
    /// refresh state.
    async fn list_libraries(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
        let mut dir = match tokio::fs::read_dir(&self.root).await {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Self::io_err("read user-views root", &e)),
        };
        let mut paths = Vec::new();
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| Self::io_err("iterate user-views root", &e))?
        {
            // A directory, or a symbolic link to one, as
            // `Directory.EnumerateDirectories` classifies a link by its target
            // (a dangling link is not one). The root is read one level deep, so
            // a link that leads back up needs no loop guard.
            if Self::is_directory(&entry).await {
                paths.push(entry.path());
            }
        }
        // Every library's row and images in one read each. A failed read of the
        // rows finds none, so the heal below looks at each library itself.
        let ids: Vec<uuid::Uuid> = paths
            .iter()
            .filter_map(|path| self.collection_folder_id(path))
            .collect();
        let (rows, images) = match &self.items {
            Some(items) => (
                items.retrieve_items(&ids).await.unwrap_or_default(),
                items.get_image_infos_batch(&ids).await.unwrap_or_default(),
            ),
            None => Default::default(),
        };
        let stored: std::collections::HashSet<String> =
            rows.into_iter().map(|row| row.id).collect();

        let mut folders = Vec::new();
        for path in paths {
            let library_id = self.collection_folder_id(&path);
            // Then `ensure_collection_folder` would find nothing to do.
            let stored_and_parented = library_id.is_some_and(|id| {
                stored.contains(&guid_to_db(id))
                    && self.parented.lock().is_ok_and(|set| set.contains(&id))
            });
            let name = path.file_name().and_then(|s| s.to_str()).map(str::to_owned);
            // Self-heal: the projected ItemId is deterministic and returned even
            // when no row backs it (e.g. a library created before CollectionFolder
            // rows existed). Ensure the row now, so parenting scanned children to it
            // doesn't hit a FOREIGN KEY failure and its ItemId always resolves.
            // Upstream's listing writes nothing, so a failed write must not fail
            // it: the library is listed with its projected id, and the next
            // listing retries the write (the id is not marked parented). Not
            // while a structure change is under way (it may be building this
            // folder, and writes its row itself): a later listing heals what
            // this one skips.
            if !stored_and_parented
                && let Some(name) = name.as_deref()
                && let Ok(_no_change) = self.structure_change.try_read()
                && let Err(error) = self.ensure_collection_folder(&path, name).await
            {
                tracing::warn!(
                    library = name,
                    path = %path.display(),
                    %error,
                    "could not heal the library's CollectionFolder row; listing it anyway"
                );
            }
            let locations = self.resolve_locations(&path).await?;
            let primary_image_item_id = library_id
                .filter(|id| {
                    images.get(id).is_some_and(|images| {
                        images
                            .iter()
                            .any(|i| i.image_type == ferrofin_model::entities::ImageType::Primary)
                    })
                })
                .map(|id| id.simple().to_string());
            folders.push(VirtualFolderInfo {
                name,
                locations,
                collection_type: Self::read_collection_type(&path).await,
                library_options: Some(self.load_options(&path).await),
                // `ToString("N")` as `LibraryManager.GetVirtualFolderInfo` does; the
                // dashboard matches it against `RefreshProgress.ItemId` as a string.
                item_id: library_id.map(|id| id.simple().to_string()),
                primary_image_item_id,
                ..VirtualFolderInfo::default()
            });
        }
        Ok(folders)
    }

    /// Whether a directory entry is a directory or a link to one, as .NET's
    /// enumeration classifies a link by its target. A library folder's
    /// shortcuts are its files (`GetFilePaths`), so a directory named
    /// `*.mblink` is not one.
    async fn is_directory(entry: &tokio::fs::DirEntry) -> bool {
        match entry.file_type().await {
            Ok(kind) if kind.is_symlink() => tokio::fs::metadata(entry.path())
                .await
                .is_ok_and(|metadata| metadata.is_dir()),
            Ok(kind) => kind.is_dir(),
            Err(_) => false,
        }
    }
}

#[async_trait]
impl VirtualFolderManager for FerrofinVirtualFolderManager {
    async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
        let (generation, _) = self.cached_libraries();
        let mut folders = self.list_libraries().await?;
        // The full listing reads everything afresh, so it also refreshes the
        // snapshot: a hand edit shows in lookups once the dashboard lists.
        self.store_libraries(generation, folders.clone().into());
        // `GetVirtualFolderInfo` sorts `Locations` with `.Order()`, a comparison
        // in the request's culture. Only the response is re-sorted: the snapshot
        // above keeps the ordinal order background readers get whatever
        // request refreshed it.
        sort_locations_in_current_culture(folders.iter_mut().map(|folder| &mut folder.locations));
        // Capture once after all filesystem/DB awaits, so every library uses
        // the same scan generation and we build the visible map only once.
        let progress: std::collections::HashMap<_, _> = self
            .scan_progress
            .libraries()
            .into_iter()
            .map(|p| (p.library_id.simple().to_string(), p))
            .collect();
        for folder in &mut folders {
            let current = folder.item_id.as_ref().and_then(|id| progress.get(id));
            let status = if let Some(current) = current {
                if current.phase == crate::scan_progress::ScanPhase::Queued {
                    "Queued"
                } else {
                    "Active"
                }
            } else if folder
                .item_id
                .as_deref()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .is_some_and(|id| self.scan_progress.is_queued(id, &folder.locations))
            {
                "Queued"
            } else {
                "Idle"
            };
            folder.refresh_progress = current.map(|p| p.percent());
            folder.refresh_status = Some(status.to_owned());
        }
        Ok(folders)
    }

    async fn library_folders(&self) -> Result<Arc<[VirtualFolderInfo]>, ServiceError> {
        let (generation, cached) = self.cached_libraries();
        if let Some(folders) = cached {
            return Ok(folders);
        }
        let folders: Arc<[VirtualFolderInfo]> = self.list_libraries().await?.into();
        self.store_libraries(generation, Arc::clone(&folders));
        Ok(folders)
    }

    /// Reads every library folder as [`Self::list_libraries`] does, in one
    /// pass, so a shortcut that fails between two reads cannot drop out of the
    /// list unnoticed, and outside a structure change, whose half-done folder
    /// (a rename's) could. What stops the removal is logged here, naming the
    /// library. The libraries and each one's shortcuts come in the order their
    /// folders list them, unsorted, as `AggregateFolder.CreateResolveArgs`
    /// gathers the root's locations.
    async fn locations_for_removal(&self) -> Result<Option<Vec<String>>, ServiceError> {
        let _no_change = self.structure_change.read().await;
        let mut dir = match tokio::fs::read_dir(&self.root).await {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Self::io_err("read user-views root", &e)),
        };
        let mut locations = Vec::new();
        let mut libraries = 0_usize;
        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| Self::io_err("iterate user-views root", &e))?
        {
            if !Self::is_directory(&entry).await {
                continue;
            }
            libraries += 1;
            let path = entry.path();
            let library = path.file_name().unwrap_or_default().to_string_lossy();
            let (listed, unresolved) = self.read_locations(&path).await?;
            if let Some(shortcut) = unresolved {
                tracing::warn!(
                    %library,
                    path = %shortcut.display(),
                    "a library shortcut resolves to no location; not pruning removed locations' folders"
                );
                return Ok(None);
            }
            if listed.is_empty() && !Self::configured_without_location(&path).await {
                tracing::warn!(
                    %library,
                    "a library lists no location and has no readable options listing none; \
                     not pruning removed locations' folders"
                );
                return Ok(None);
            }
            locations.extend(listed);
        }
        Ok((libraries > 0).then_some(locations))
    }

    /// Port of `LibraryController.GetPhysicalPaths`
    /// (`RootFolder.Children.SelectMany(c => c.PhysicalLocations)`).
    ///
    /// Overridden — rather than left on the trait default, which walks only the
    /// configured libraries — because the root's children are NOT just the
    /// libraries: `LibraryManager.CreateRootFolder` (LibraryManager.cs:1090-1120)
    /// unconditionally adds a `PlaylistsFolder` at `{data}/playlists` with
    /// `rootFolder.AddVirtualChild(folder)`, and it appears in this list. Its
    /// path is emitted whenever the composition root has wired one, not gated on
    /// the directory existing: upstream creates it in `CreateRootFolder`, before
    /// any request, so gating would make the answer depend on whether
    /// `/Library/MediaFolders` had been called first.
    ///
    /// The order is `SortName` ascending: `Folder.GetCachedChildren` issues an
    /// `InternalItemsQuery` with no `OrderBy`, and `BaseItemRepository.ApplyOrder`
    /// falls back to `query.OrderBy(e => e.SortName)`
    /// (BaseItemRepository.QueryBuilding.cs:328-331).
    async fn get_physical_paths(&self) -> Result<Vec<String>, ServiceError> {
        let mut rows: Vec<(String, Vec<String>)> = Vec::new();
        // Not `get_virtual_folders`: its locations are re-sorted for the request's
        // culture, and this endpoint needs neither that nor the refresh state.
        for folder in self.list_libraries().await? {
            let key =
                ferrofin_util::sort_name::create_sort_name(folder.name.as_deref().unwrap_or(""));
            rows.push((key, folder.locations));
        }
        if let Some(path) = &self.playlists_path {
            rows.push((
                ferrofin_util::sort_name::create_sort_name(
                    crate::user_view_manager::PLAYLISTS_FOLDER_NAME,
                ),
                vec![path.to_string_lossy().into_owned()],
            ));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(rows.into_iter().flat_map(|(_, l)| l).collect())
    }

    async fn add_virtual_folder(
        &self,
        name: &str,
        collection_type: Option<CollectionTypeOptions>,
        options: &LibraryOptions,
    ) -> Result<Option<uuid::Uuid>, ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        let name = Self::valid_filename(name);
        if name.is_empty() {
            return Err(ServiceError::invalid_input("library name cannot be empty"));
        }

        // Every configured media path must exist on disk (C# validation before
        // any side effect).
        for path_info in &options.path_infos {
            if !tokio::fs::metadata(&path_info.path)
                .await
                .is_ok_and(|metadata| metadata.is_dir())
            {
                return Err(ServiceError::invalid_input(format!(
                    "the specified path does not exist: {}.",
                    path_info.path
                )));
            }
        }

        // De-duplicate the directory name (`Movies`, `Movies2`, `Movies3`, …).
        // A candidate `child_path` refuses (`.`, `..`) counts as taken: upstream's
        // lexically normalizing `Directory.Exists` sees the root or its parent
        // there, so it always moves on to `.2`/`..2`, even before the root exists.
        let mut dedup_name = name.clone();
        let mut count = 1;
        let folder_path = loop {
            if let Some(path) = child_path(&self.root, &dedup_name)
                && !tokio::fs::try_exists(&path).await.unwrap_or(false)
            {
                break path;
            }
            count += 1;
            dedup_name = format!("{name}{count}");
        };

        tokio::fs::create_dir_all(&folder_path)
            .await
            .map_err(|e| Self::io_err("create virtual folder", &e))?;

        if let Some(collection_type) = collection_type {
            let marker = folder_path.join(format!(
                "{}.{COLLECTION_EXTENSION}",
                Self::collection_type_marker(collection_type)
            ));
            tokio::fs::write(&marker, [])
                .await
                .map_err(|e| Self::io_err("write collection marker", &e))?;
        }

        Self::save_options(&folder_path, options).await?;

        for path_info in &options.path_infos {
            self.create_shortcut(&folder_path, path_info).await?;
            self.remove_content_type_overrides(&path_info.path).await?;
        }

        // Create the library's CollectionFolder item so it appears in /UserViews
        // and its ItemId resolves (jellyfin-web's library editor rejects a null
        // ItemId). Its children are populated by the library scan. Its setup is
        // forgotten first, so the row records this folder's locations and
        // collection type whatever was written for the folder before.
        self.forget_setup(&folder_path);
        self.ensure_collection_folder(&folder_path, &dedup_name)
            .await?;

        Ok(self.collection_folder_id(&folder_path))
    }

    async fn remove_virtual_folder(&self, name: &str) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        if name.trim().is_empty() {
            return Err(ServiceError::invalid_input("name must not be empty"));
        }
        let folder_path = self.require_folder(name).await?;
        // Delete the CollectionFolder row before the directory (its id derives from
        // the path). The items hang off the locations' folders, which the next
        // library scan prunes once no library lists them
        // (`AggregateFolder.ValidateChildren`).
        if let (Some(persistence), Some(id)) =
            (&self.persistence, self.collection_folder_id(&folder_path))
        {
            self.preserve_legacy_children(id).await?;
            persistence.delete_items(std::slice::from_ref(&id)).await?;
        }
        tokio::fs::remove_dir_all(&folder_path)
            .await
            .map_err(|e| Self::io_err("remove virtual folder", &e))?;
        // Same convergence pass the rename does: upstream's
        // `ValidateTopLibraryFolders` runs after every structural change.
        self.prune_orphan_collection_folders().await?;
        Ok(())
    }

    fn take_library_requires_refresh(&self, library: uuid::Uuid) -> bool {
        self.requires_refresh
            .lock()
            .is_ok_and(|mut set| set.remove(&library))
    }

    async fn prune_orphan_collection_folders(&self) -> Result<usize, ServiceError> {
        FerrofinVirtualFolderManager::prune_orphan_collection_folders(self).await
    }

    async fn rename_virtual_folder(&self, name: &str, new_name: &str) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        if name.trim().is_empty() {
            return Err(ServiceError::invalid_input("name must not be empty"));
        }
        if new_name.trim().is_empty() {
            return Err(ServiceError::invalid_input("new name must not be empty"));
        }

        // Both names are caller supplied: confine them to the root, the new one
        // first (`400`), then the current one (`404`), in upstream's order.
        let target = child_path(&self.root, new_name).ok_or_else(|| {
            ServiceError::invalid_input("The new name is not a valid library name.")
        })?;
        let current = self.require_folder(name).await?;

        // `OrdinalIgnoreCase`, which folds every letter, not only ASCII.
        let same_case_insensitive = ferrofin_util::string_extensions::equals_ordinal_ignore_case(
            &current.to_string_lossy(),
            &target.to_string_lossy(),
        );

        // Upstream skips the check for a case-only rename. On a case-sensitive
        // filesystem the target's spelling can be another library, which its
        // second hop then fails on, the folder left under the temporary name.
        let taken = if same_case_insensitive {
            Self::lists_both(&self.root, &current, &target).await?
        } else {
            tokio::fs::try_exists(&target).await.unwrap_or(false)
        };
        if taken {
            // Upstream's message has the folder's path; the answer carries this one.
            return Err(ServiceError::conflict(format!(
                "The media library already exists at {new_name}."
            )));
        }

        // The row that the directory ABOUT to move backs. Captured before the
        // case-only hop reassigns `current` to a temporary uuid directory, whose
        // id is not the one to delete.
        let vacated = self.collection_folder_id(&current);
        // A rename onto the library's own id (the same name, or a case-only
        // rename under case-insensitive ids) keeps its row, as upstream's
        // `ValidateTopLibraryFolders` keeps a row whose `Path` still exists.
        let kept = vacated.filter(|id| self.collection_folder_id(&target) == Some(*id));
        let preferences = self.library_rename(&current, &target).await?;
        if let Some(id) = vacated.filter(|_| kept.is_none()) {
            self.preserve_legacy_children(id).await?;
        }

        // A case-only rename hops through a temporary directory so a
        // case-insensitive filesystem does not treat it as a no-op (C# path).
        // The same name moves nothing: upstream's hop there changes nothing
        // visible, and skipping it cannot fail half-way.
        if current != target {
            if same_case_insensitive {
                let temp = self.root.join(uuid::Uuid::new_v4().simple().to_string());
                Self::case_hop(&current, &temp, &target).await?;
            } else {
                tokio::fs::rename(&current, &target)
                    .await
                    .map_err(|e| Self::io_err("rename virtual folder", &e))?;
            }
        }
        // Jellyfin 12.2: once the directory has moved, the library's users
        // follow it to its new id. A failure is returned after the row cleanup
        // below, which the moved directory needs either way (upstream's
        // `finally` still runs `OnCollectionFolderChange`).
        let remapped = match &preferences {
            Some(rename) => self.remap_user_preferences(rename).await,
            None => Ok(()),
        };

        // The directory the old row pointed at is gone, so the row is now an
        // orphan: `get_virtual_folders` will mint a SECOND row for the new path on
        // the very next read (ids are path-derived), and nothing would ever remove
        // the first. This is what `LibraryManager.ValidateTopLibraryFolders` does
        // for upstream after a rename; do it eagerly here so a caller that passed
        // `refreshLibrary=false` still converges. Legacy children were moved
        // transactionally before the directory rename; the physical hierarchy
        // survives deletion of the old collection folder. A row the new path
        // keeps (`kept`) is not an orphan: it follows the directory instead.
        let cleaned = async {
            if let Some(id) = kept {
                self.repath_collection_folder(id, &target).await?;
            } else if let (Some(persistence), Some(id)) = (&self.persistence, vacated) {
                persistence.delete_items(std::slice::from_ref(&id)).await?;
                if let Ok(mut set) = self.parented.lock() {
                    set.remove(&id);
                }
            }
            // …and sweep anything else whose directory has since vanished, so a
            // rename also converges a root that drifted for some other reason.
            self.prune_orphan_collection_folders().await.map(drop)
        }
        .await;

        rename_outcome(remapped, cleaned)
    }

    async fn add_media_path(
        &self,
        virtual_folder_name: &str,
        path_info: &MediaPathInfo,
    ) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        if path_info.path.trim().is_empty() {
            return Err(ServiceError::invalid_input("path must not be empty"));
        }
        if !tokio::fs::metadata(&path_info.path)
            .await
            .is_ok_and(|metadata| metadata.is_dir())
        {
            return Err(ServiceError::not_found("the path does not exist"));
        }
        let folder_path = self.require_folder(virtual_folder_name).await?;

        self.create_shortcut(&folder_path, path_info).await?;
        self.remove_content_type_overrides(&path_info.path).await?;

        let mut options = self.load_options(&folder_path).await;
        options.path_infos.push(path_info.clone());
        self.sync_options_to_locations(&folder_path, &mut options)
            .await?;
        Self::save_options(&folder_path, &options).await?;
        self.record_changed_locations(&folder_path).await;
        Ok(())
    }

    async fn update_media_path(
        &self,
        virtual_folder_name: &str,
        _path_info: &MediaPathInfo,
    ) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        let folder_path = self.require_folder(virtual_folder_name).await?;
        let mut options = self.load_options(&folder_path).await;
        // The pinned UpdateMediaPath synchronizes existing shortcut locations;
        // it does not add or replace the caller's Path. AddMediaPath owns that.
        self.sync_options_to_locations(&folder_path, &mut options)
            .await?;
        Self::save_options(&folder_path, &options).await?;
        self.record_changed_locations(&folder_path).await;
        Ok(())
    }

    async fn remove_media_path(
        &self,
        virtual_folder_name: &str,
        path: &str,
    ) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        if path.trim().is_empty() {
            return Err(ServiceError::invalid_input("path must not be empty"));
        }
        let folder_path = self.require_folder(virtual_folder_name).await?;

        self.delete_shortcut_for(&folder_path, path).await?;

        let mut options = self.load_options(&folder_path).await;
        options
            .path_infos
            .retain(|i| trim_separators(&i.path) != trim_separators(path));
        Self::save_options(&folder_path, &options).await?;
        self.record_changed_locations(&folder_path).await;
        Ok(())
    }

    async fn update_library_options(
        &self,
        virtual_folder_name: &str,
        options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        let _change = self.structure_change.write().await;
        let _snapshot = self.invalidate_on_drop();
        let folder_path = self.require_folder(virtual_folder_name).await?;
        let existing = self.load_options(&folder_path).await;
        let new_paths = || {
            options
                .path_infos
                .iter()
                .filter(|p| !existing.path_infos.iter().any(|i| i.path == p.path))
        };

        // Upstream's CreateShortcut throws on an empty target and
        // RemoveContentTypeOverrides on a blank path, so the options are never
        // saved; refusing before the loop also keeps the earlier new paths'
        // shortcuts unwritten.
        if new_paths().any(|p| p.path.trim().is_empty()) {
            return Err(ServiceError::invalid_input("path must not be empty"));
        }

        // Create a shortcut for any newly-referenced media path (C# loops the
        // request's PathInfos and `CreateShortcut`s the ones not already present).
        for path_info in new_paths() {
            self.create_shortcut(&folder_path, path_info).await?;
            self.remove_content_type_overrides(&path_info.path).await?;
        }

        Self::save_options(&folder_path, options).await?;
        self.record_changed_locations(&folder_path).await;
        Ok(())
    }
}

/// A rename's result once its directory has moved: the preference remap's
/// failure is the caller's; a failure of the row cleanup that runs after it
/// anyway is logged, not returned in its place.
fn rename_outcome(
    remapped: Result<(), ServiceError>,
    cleaned: Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    match (remapped, cleaned) {
        (Err(first), Err(error)) => {
            tracing::warn!(%error, "could not clean up the renamed library's old row");
            Err(first)
        }
        (Err(first), Ok(())) => Err(first),
        (Ok(()), cleaned) => cleaned,
    }
}

#[cfg(test)]
mod tests {
    use super::{FerrofinVirtualFolderManager, OPTIONS_FILE, rename_outcome};
    use crate::item_persistence_service::FerrofinItemPersistenceService;
    use ferrofin_db::Database;
    use ferrofin_db::sql;
    use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
    use ferrofin_model::entities::CollectionTypeOptions;
    use ferrofin_traits::error::ServiceError;
    use ferrofin_traits::library::VirtualFolderManager;
    use std::sync::Arc;
    use tempfile::TempDir;

    /// Builds a manager rooted at a fresh temp user-views dir; returns both so the
    /// temp dir outlives the manager.
    fn manager() -> (TempDir, FerrofinVirtualFolderManager) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mgr = FerrofinVirtualFolderManager::new(tmp.path().join("default"));
        (tmp, mgr)
    }

    /// A manager backed by a real in-memory item store, so add/remove exercises
    /// the `CollectionFolder` row create/delete.
    async fn manager_with_store() -> (TempDir, Database, FerrofinVirtualFolderManager) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::test_support::test_db().await;
        let persistence = Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new());
        let items = Arc::new(crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            lookup,
        ));
        let mgr = FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(persistence)
            .with_items(items);
        (tmp, db, mgr)
    }

    #[tokio::test]
    async fn virtual_folders_restore_live_progress_and_clear_it_when_the_scan_stops() {
        let (tmp, _db, mgr) = manager_with_store().await;
        let tracker = crate::scan_progress::ScanProgressTracker::default();
        let mgr = mgr.with_scan_progress(tracker.clone());
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        let id = uuid::Uuid::parse_str(folder.item_id.as_deref().unwrap()).unwrap();
        let run = tracker.begin([id]);
        let active = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(active.refresh_status.as_deref(), Some("Active"));
        assert_eq!(active.refresh_progress, Some(0.0));
        run.planned([(id, 4)]);
        run.advance(id);
        let active = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(active.refresh_progress, Some(25.0));
        drop(run);
        let idle = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(idle.refresh_status.as_deref(), Some("Idle"));
        assert_eq!(idle.refresh_progress, None);
        tracker.set_queue_reader(Arc::new(move |library, _| library == id));
        let queued = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(queued.refresh_status.as_deref(), Some("Queued"));
    }

    /// Every `CollectionFolder` row currently parented to the user root, as
    /// `(name, path)` — the surface `/UserViews` and a root `/Items` browse read.
    async fn root_libraries(mgr: &FerrofinVirtualFolderManager) -> Vec<(String, String)> {
        let root_id = mgr
            .user_root()
            .expect("store")
            .ensure()
            .await
            .expect("root");
        let rows = mgr
            .items
            .as_ref()
            .expect("items")
            .get_item_list(&ferrofin_traits::options::InternalItemsQuery {
                parent_id: root_id,
                include_item_types: vec![ferrofin_model::data::BaseItemKind::CollectionFolder],
                ..Default::default()
            })
            .await
            .expect("list");
        let mut out: Vec<(String, String)> = rows
            .into_iter()
            .map(|r| (r.name.unwrap_or_default(), r.path.unwrap_or_default()))
            .collect();
        out.sort();
        out
    }

    /// A rename must leave exactly ONE library row, keyed on the NEW path.
    ///
    /// Regression guard for the orphan-view leak: `get_virtual_folders` mints a
    /// `CollectionFolder` row per directory it sees (ids are path-derived), so
    /// before the `ValidateTopLibraryFolders` prune was ported the row backing the
    /// vacated directory survived forever and `/UserViews` served a phantom
    /// library under the OLD name. `/Library/VirtualFolders` is filesystem-derived
    /// and never showed it, which is exactly why the parity journey stayed green.
    #[tokio::test]
    async fn rename_leaves_exactly_one_library_row_keyed_on_the_new_path() {
        let (tmp, _db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");
        // The listing is the self-heal that mints the row.
        let before = mgr.get_virtual_folders().await.expect("get");
        let old_id = before[0].item_id.clone().expect("ItemId");
        assert_eq!(root_libraries(&mgr).await.len(), 1);

        mgr.rename_virtual_folder("Movies", "Films")
            .await
            .expect("rename");
        // Read back through the same self-healing listing the journey uses.
        let after = mgr.get_virtual_folders().await.expect("get");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name.as_deref(), Some("Films"));
        let new_id = after[0].item_id.clone().expect("ItemId");
        assert_ne!(old_id, new_id, "the id is derived from the path");

        let rows = root_libraries(&mgr).await;
        assert_eq!(
            rows.len(),
            1,
            "the vacated directory's row must be gone, not orphaned: {rows:?}"
        );
        assert_eq!(rows[0].0, "Films");
        assert!(rows[0].1.ends_with("Films"), "{rows:?}");
    }

    /// A case-only rename hops through a temp directory; the row deleted must be
    /// the ORIGINAL path's, never the temp uuid directory's.
    #[tokio::test]
    async fn case_only_rename_leaves_exactly_one_library_row() {
        let (tmp, _db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("Movies", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        mgr.get_virtual_folders().await.expect("get");

        mgr.rename_virtual_folder("Movies", "MOVIES")
            .await
            .expect("rename");
        let after = mgr.get_virtual_folders().await.expect("get");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name.as_deref(), Some("MOVIES"));
        let rows = root_libraries(&mgr).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "MOVIES");
    }

    /// A rename onto the library's own id keeps its row, as upstream's
    /// `ValidateTopLibraryFolders` does for a row whose `Path` still exists:
    /// the same name (any id mode), or a case-only rename under the
    /// case-insensitive ids `new()` defaults to. The row keeps its id, its
    /// `DateCreated` and its images, and follows the new spelling.
    #[rstest::rstest]
    #[case::same_name("Movies", "Movies")]
    #[case::case_only("Movies", "MOVIES")]
    #[tokio::test]
    async fn a_rename_onto_the_same_id_keeps_the_library_row(
        #[case] name: &str,
        #[case] new_name: &str,
    ) {
        use ferrofin_traits::persistence::ItemPersistenceService as _;
        let (tmp, db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(name, None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        let before = mgr.get_virtual_folders().await.expect("get");
        let id = uuid::Uuid::parse_str(before[0].item_id.as_deref().expect("ItemId")).expect("id");
        let image = ferrofin_traits::options::ItemImageInfo {
            path: "/meta/library/primary.jpg".to_owned(),
            image_type: ferrofin_model::entities::ImageType::Primary,
            date_modified: chrono::Utc::now(),
            width: 0,
            height: 0,
            blur_hash: None,
        };
        FerrofinItemPersistenceService::new(db.clone())
            .save_item_images(id, std::slice::from_ref(&image))
            .await
            .expect("image");
        let items = mgr.items.clone().expect("items");
        let created = items
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row")
            .date_created;

        mgr.rename_virtual_folder(name, new_name)
            .await
            .expect("rename");
        let after = mgr.get_virtual_folders().await.expect("get");
        assert_eq!(after[0].item_id, before[0].item_id);
        let row = items
            .retrieve_item(id)
            .await
            .expect("read")
            .expect("row kept");
        assert_eq!(row.date_created, created);
        assert_eq!(row.name.as_deref(), Some(new_name));
        assert_eq!(
            row.sort_name,
            Some(ferrofin_util::sort_name::create_sort_name(new_name))
        );
        assert!(
            row.path.as_deref().is_some_and(|p| p.ends_with(new_name)),
            "{:?}",
            row.path
        );
        let images = items.get_image_infos(id).await.expect("images");
        assert_eq!(images.len(), 1, "{images:?}");
        assert_eq!(root_libraries(&mgr).await.len(), 1);
    }

    /// A user's stored preferences, by kind.
    async fn preference(
        db: &Database,
        user: &str,
        kind: ferrofin_db::enums::PreferenceKind,
    ) -> Vec<String> {
        crate::user_entity_ext::get_preference(db.pool(), user, kind)
            .await
            .expect("preference")
    }

    /// A failed preference remap stays the rename's error when the row
    /// cleanup after it fails too; with the remap done, the cleanup's
    /// result is the rename's.
    #[test]
    fn a_rename_reports_its_first_failure() {
        let remap = || Err(ServiceError::backend("remap"));
        let cleanup = || Err(ServiceError::backend("cleanup"));
        let message = |result: Result<(), ServiceError>| result.unwrap_err().to_string();
        assert!(message(rename_outcome(remap(), cleanup())).contains("remap"));
        assert!(message(rename_outcome(remap(), Ok(()))).contains("remap"));
        assert!(message(rename_outcome(Ok(()), cleanup())).contains("cleanup"));
        assert!(rename_outcome(Ok(()), Ok(())).is_ok());
    }

    /// Jellyfin 12.2 `LibraryStructureControllerTests.
    /// RenameLibrary_UserHasLibraryPreferences_RemapsLibraryId`: a rename moves
    /// every library preference to the new id, the views built from the
    /// library with it, keeps each value's spelling and drops a repeat.
    #[tokio::test]
    async fn rename_remaps_users_library_preferences() {
        use crate::user_view_manager::{named_view_id, shadow_view_id};
        use ferrofin_db::enums::PreferenceKind;

        let (tmp, db, mgr) = manager_with_store().await;
        let auth_cache = Arc::new(crate::auth_cache::AuthCache::default());
        let mgr = mgr.with_user_preferences(db.clone(), Arc::clone(&auth_cache));
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "rename-prefs-old",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");
        mgr.get_virtual_folders().await.expect("get");

        let derivation = &mgr.id_derivation;
        let old_id = mgr
            .collection_folder_id(&mgr.root.join("rename-prefs-old"))
            .expect("old id");
        let new_id = mgr
            .collection_folder_id(&mgr.root.join("rename-prefs-new"))
            .expect("new id");
        assert_ne!(old_id, new_id);
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x403)).await;
        let user_id = uuid::Uuid::parse_str(&user.id).expect("user id");
        let other = uuid::Uuid::from_u128(0xABC);
        let old_shadow =
            shadow_view_id(derivation, "rename-prefs-old", old_id, "movies").expect("shadow");
        let old_user_view =
            named_view_id(derivation, user_id, old_id, "movies").expect("user view");
        let d = |id: uuid::Uuid| id.hyphenated().to_string();
        let n = |id: uuid::Uuid| id.simple().to_string();
        for (kind, values) in [
            (
                PreferenceKind::EnabledFolders,
                vec![d(other), d(old_id), d(new_id)],
            ),
            (PreferenceKind::BlockedMediaFolders, vec![d(old_id)]),
            (
                PreferenceKind::EnableContentDeletionFromFolders,
                vec![d(old_id), d(other)],
            ),
            (PreferenceKind::LatestItemExcludes, vec![d(old_id)]),
            (
                PreferenceKind::MyMediaExcludes,
                vec![d(other), d(old_id), n(old_shadow)],
            ),
            (PreferenceKind::GroupedFolders, vec![d(old_id)]),
            (
                PreferenceKind::OrderedViews,
                vec![d(other), d(old_user_view), d(old_shadow), d(old_id)],
            ),
            (PreferenceKind::BlockedTags, vec!["keep".to_owned()]),
        ] {
            crate::user_entity_ext::set_preference(&db, &user.id, kind, &values)
                .await
                .expect("seed preference");
        }
        let generation = auth_cache.generation();

        mgr.rename_virtual_folder("rename-prefs-old", "rename-prefs-new")
            .await
            .expect("rename");

        let new_shadow =
            shadow_view_id(derivation, "rename-prefs-new", new_id, "movies").expect("shadow");
        let new_user_view =
            named_view_id(derivation, user_id, new_id, "movies").expect("user view");
        assert_ne!(old_shadow, new_shadow);
        assert_ne!(old_user_view, new_user_view);
        for (kind, expected) in [
            (PreferenceKind::EnabledFolders, vec![d(other), d(new_id)]),
            (PreferenceKind::BlockedMediaFolders, vec![d(new_id)]),
            (
                PreferenceKind::EnableContentDeletionFromFolders,
                vec![d(new_id), d(other)],
            ),
            (PreferenceKind::LatestItemExcludes, vec![d(new_id)]),
            (
                PreferenceKind::MyMediaExcludes,
                vec![d(other), d(new_id), n(new_shadow)],
            ),
            (PreferenceKind::GroupedFolders, vec![d(new_id)]),
            (
                PreferenceKind::OrderedViews,
                vec![d(other), d(new_user_view), d(new_shadow), d(new_id)],
            ),
            (PreferenceKind::BlockedTags, vec!["keep".to_owned()]),
        ] {
            assert_eq!(preference(&db, &user.id, kind).await, expected, "{kind:?}");
        }
        assert_ne!(
            auth_cache.generation(),
            generation,
            "cached users must not keep the old preferences"
        );
    }

    /// Jellyfin 12.2 `RenameLibrary_CapitalizationOnly_LeavesPreferencesAlone`:
    /// under case-sensitive ids (the Jellyfin derivation) a case-only rename
    /// derives a new library id and shadow view, and the preferences follow.
    #[tokio::test]
    async fn case_only_rename_remaps_to_the_new_spelling() {
        use crate::user_view_manager::shadow_view_id;
        use ferrofin_db::enums::PreferenceKind;

        let (tmp, db, mgr) = manager_with_store().await;
        let mgr = mgr
            .with_user_preferences(
                db.clone(),
                Arc::new(crate::auth_cache::AuthCache::default()),
            )
            .with_id_derivation(crate::item_type_lookup::IdDerivation::Jellyfin {
                program_data_path: None,
            });
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("rename-case-test", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        mgr.get_virtual_folders().await.expect("get");
        let derivation = &mgr.id_derivation;
        let old_id = mgr
            .collection_folder_id(&mgr.root.join("rename-case-test"))
            .expect("old id");
        let new_id = mgr
            .collection_folder_id(&mgr.root.join("RENAME-CASE-TEST"))
            .expect("new id");
        assert_ne!(old_id, new_id, "case-sensitive ids");
        let old_shadow = shadow_view_id(derivation, "rename-case-test", old_id, "").expect("old");
        let new_shadow = shadow_view_id(derivation, "RENAME-CASE-TEST", new_id, "").expect("new");
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x404)).await;
        for (kind, id) in [
            (PreferenceKind::EnabledFolders, old_id),
            (PreferenceKind::MyMediaExcludes, old_shadow),
        ] {
            crate::user_entity_ext::set_preference(
                &db,
                &user.id,
                kind,
                &[id.hyphenated().to_string()],
            )
            .await
            .expect("seed preference");
        }

        mgr.rename_virtual_folder("rename-case-test", "RENAME-CASE-TEST")
            .await
            .expect("rename");

        assert_eq!(
            preference(&db, &user.id, PreferenceKind::EnabledFolders).await,
            [new_id.hyphenated().to_string()]
        );
        assert_eq!(
            preference(&db, &user.id, PreferenceKind::MyMediaExcludes).await,
            [new_shadow.hyphenated().to_string()]
        );
    }

    /// C# `RenameVirtualFolder` takes the old id from the stored library, not a
    /// fresh derivation, "because the case sensitivity setting may have
    /// changed since the library was created". Here the library is created
    /// under case-sensitive ids and renamed under lowercased ones.
    #[tokio::test]
    async fn rename_maps_from_the_stored_library_id() {
        use ferrofin_db::enums::PreferenceKind;

        let (tmp, db, mgr) = manager_with_store().await;
        let mgr = mgr
            .with_user_preferences(
                db.clone(),
                Arc::new(crate::auth_cache::AuthCache::default()),
            )
            .with_id_derivation(crate::item_type_lookup::IdDerivation::Jellyfin {
                program_data_path: None,
            });
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("Movies", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        let stored = mgr.get_virtual_folders().await.expect("get")[0]
            .item_id
            .clone()
            .expect("ItemId");
        let stored = uuid::Uuid::parse_str(&stored).expect("stored id");
        let mgr = mgr.with_id_derivation(crate::item_type_lookup::IdDerivation::LegacyLowercase);
        assert_ne!(
            mgr.collection_folder_id(&mgr.root.join("Movies")),
            Some(stored),
            "the derivation changed"
        );
        let new_id = mgr
            .collection_folder_id(&mgr.root.join("Films"))
            .expect("new id");
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x405)).await;
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            PreferenceKind::EnabledFolders,
            &[stored.hyphenated().to_string()],
        )
        .await
        .expect("seed preference");

        mgr.rename_virtual_folder("Movies", "Films")
            .await
            .expect("rename");

        assert_eq!(
            preference(&db, &user.id, PreferenceKind::EnabledFolders).await,
            [new_id.hyphenated().to_string()]
        );
    }

    /// Under lowercased ids a case-only rename changes neither the library id
    /// nor its shadow view, so nothing is written and the auth cache is kept.
    #[tokio::test]
    async fn a_rename_that_moves_no_id_writes_nothing() {
        use ferrofin_db::enums::PreferenceKind;

        let (tmp, db, mgr) = manager_with_store().await;
        let auth_cache = Arc::new(crate::auth_cache::AuthCache::default());
        let mgr = mgr
            .with_user_preferences(db.clone(), Arc::clone(&auth_cache))
            .with_id_derivation(crate::item_type_lookup::IdDerivation::LegacyLowercase);
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("movies", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        mgr.get_virtual_folders().await.expect("get");
        let id = mgr
            .collection_folder_id(&mgr.root.join("movies"))
            .expect("id");
        assert_eq!(mgr.collection_folder_id(&mgr.root.join("MOVIES")), Some(id));
        let user = crate::test_support::seed_user(&db, uuid::Uuid::from_u128(0x406)).await;
        // A duplicate the remap would drop if it ran.
        let values = [id.hyphenated().to_string(), id.simple().to_string()];
        crate::user_entity_ext::set_preference(
            &db,
            &user.id,
            PreferenceKind::EnabledFolders,
            &values,
        )
        .await
        .expect("seed preference");
        let generation = auth_cache.generation();

        mgr.rename_virtual_folder("movies", "MOVIES")
            .await
            .expect("rename");

        assert_eq!(
            preference(&db, &user.id, PreferenceKind::EnabledFolders).await,
            values
        );
        assert_eq!(auth_cache.generation(), generation);
    }

    /// `ReplaceIds` leaves a value that is not a GUID alone, keeps the `N`
    /// spelling, and reports no change when nothing moved.
    #[test]
    fn replace_ids_keeps_spelling_and_foreign_values() {
        let old = uuid::Uuid::from_u128(1);
        let new = uuid::Uuid::from_u128(2);
        let map = [(old, new)];
        assert_eq!(
            super::replace_ids(&["junk".to_owned(), old.simple().to_string()], &map),
            Some(vec!["junk".to_owned(), new.simple().to_string()])
        );
        assert_eq!(
            super::replace_ids(&[new.hyphenated().to_string()], &map),
            None
        );
    }

    /// `ReplaceIds` parses with `Guid.TryParse`: padding is trimmed and the
    /// `(…)` form is a GUID (rewritten as `D`, as it holds a dash);
    /// `urn:uuid:` is not one, so it stays. (The `{0x…}` form holds commas,
    /// so it never survives the list's `,` split.)
    #[rstest::rstest]
    #[case::padded(
        " 00000000-0000-0000-0000-000000000001 ",
        Some("00000000-0000-0000-0000-000000000002")
    )]
    #[case::parenthesized(
        "(00000000-0000-0000-0000-000000000001)",
        Some("00000000-0000-0000-0000-000000000002")
    )]
    #[case::urn_is_not_a_guid("urn:uuid:00000000-0000-0000-0000-000000000001", None)]
    fn replace_ids_parses_values_as_dotnet_does(
        #[case] value: &str,
        #[case] expected: Option<&str>,
    ) {
        let map = [(uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2))];
        assert_eq!(
            super::replace_ids(&[value.to_owned()], &map),
            expected.map(|v| vec![v.to_owned()])
        );
    }

    /// A library directory removed behind the API's back converges on the next
    /// prune — the systemic leg (`ValidateTopLibraryFolders` runs it at scan
    /// start), which also covers an adopted database carrying a stale row.
    #[tokio::test]
    async fn prune_removes_the_row_of_an_externally_deleted_library_only() {
        let (tmp, _db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            None,
            &opts_with_paths(std::slice::from_ref(&media)),
        )
        .await
        .expect("add");
        mgr.add_virtual_folder("Shows", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        mgr.get_virtual_folders().await.expect("get");
        assert_eq!(root_libraries(&mgr).await.len(), 2);

        std::fs::remove_dir_all(tmp.path().join("default").join("Shows")).expect("rm");
        assert_eq!(
            mgr.prune_orphan_collection_folders().await.expect("prune"),
            1
        );
        let rows = root_libraries(&mgr).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "Movies");
        // Idempotent.
        assert_eq!(
            mgr.prune_orphan_collection_folders().await.expect("prune"),
            0
        );
    }

    /// The prune must never fire on a root it cannot read — otherwise a
    /// transiently missing user-views directory would delete every library at
    /// once. A missing root yields zero removals, not a wipe.
    #[tokio::test]
    async fn prune_skips_when_the_user_views_root_is_unreadable() {
        let (tmp, _db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("Movies", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        mgr.get_virtual_folders().await.expect("get");

        std::fs::remove_dir_all(tmp.path().join("default")).expect("rm root");
        assert_eq!(
            mgr.prune_orphan_collection_folders().await.expect("prune"),
            0,
            "an unreadable root must not delete every library"
        );
        assert_eq!(root_libraries(&mgr).await.len(), 1);
    }

    #[tokio::test]
    async fn add_creates_collection_folder_row_and_projects_matching_item_id() {
        let (tmp, db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");

        let folders = mgr.get_virtual_folders().await.expect("get");
        let item_id = folders[0].item_id.clone().expect("ItemId projected");
        // The DTO projects the id in display form; the row's Id is canonical.
        let db_id = super::guid_to_db(uuid::Uuid::parse_str(&item_id).expect("uuid"));

        // Jellyfin always emits a non-null RefreshStatus; at rest it is "Idle".
        assert_eq!(folders[0].refresh_status.as_deref(), Some("Idle"));

        // The persisted CollectionFolder row exists with the projected id.
        let (type_, is_folder): (String, bool) =
            sql::query_as(r#"SELECT "Type", "IsFolder" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&db_id)
                .fetch_one(db.pool())
                .await
                .expect("collection folder row exists");
        assert_eq!(type_, "MediaBrowser.Controller.Entities.CollectionFolder");
        assert!(is_folder);

        // Removing the library deletes the row.
        mgr.remove_virtual_folder("Movies").await.expect("remove");
        let remaining: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&db_id)
                .fetch_one(db.pool())
                .await
                .expect("count");
        assert_eq!(remaining, 0);
    }

    /// A `LibraryOptions` document as Jellyfin 10.11's `XmlSerializer` writes it
    /// for a TV library with one path and hand-picked fetchers.
    const JELLYFIN_OPTIONS_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<LibraryOptions xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <Enabled>true</Enabled>
  <EnablePhotos>false</EnablePhotos>
  <EnableRealtimeMonitor>true</EnableRealtimeMonitor>
  <EnableLUFSScan>false</EnableLUFSScan>
  <EnableChapterImageExtraction>true</EnableChapterImageExtraction>
  <ExtractChapterImagesDuringLibraryScan>false</ExtractChapterImagesDuringLibraryScan>
  <EnableTrickplayImageExtraction>true</EnableTrickplayImageExtraction>
  <ExtractTrickplayImagesDuringLibraryScan>false</ExtractTrickplayImagesDuringLibraryScan>
  <PathInfos>
    <MediaPathInfo>
      <Path>/srv/fastmedia/shows</Path>
    </MediaPathInfo>
  </PathInfos>
  <SaveLocalMetadata>true</SaveLocalMetadata>
  <EnableInternetProviders>true</EnableInternetProviders>
  <EnableAutomaticSeriesGrouping>true</EnableAutomaticSeriesGrouping>
  <EnableEmbeddedTitles>false</EnableEmbeddedTitles>
  <EnableEmbeddedExtrasTitles>false</EnableEmbeddedExtrasTitles>
  <EnableEmbeddedEpisodeInfos>false</EnableEmbeddedEpisodeInfos>
  <AutomaticRefreshIntervalDays>30</AutomaticRefreshIntervalDays>
  <PreferredMetadataLanguage>en</PreferredMetadataLanguage>
  <MetadataCountryCode>GB</MetadataCountryCode>
  <SeasonZeroDisplayName>Specials</SeasonZeroDisplayName>
  <MetadataSavers>
    <string>Nfo</string>
  </MetadataSavers>
  <DisabledLocalMetadataReaders />
  <LocalMetadataReaderOrder>
    <string>Nfo</string>
  </LocalMetadataReaderOrder>
  <DisabledSubtitleFetchers />
  <SubtitleFetcherOrder />
  <DisabledMediaSegmentProviders />
  <MediaSegmentProvideOrder />
  <SkipSubtitlesIfEmbeddedSubtitlesPresent>false</SkipSubtitlesIfEmbeddedSubtitlesPresent>
  <SkipSubtitlesIfAudioTrackMatches>false</SkipSubtitlesIfAudioTrackMatches>
  <SubtitleDownloadLanguages />
  <RequirePerfectSubtitleMatch>true</RequirePerfectSubtitleMatch>
  <SaveSubtitlesWithMedia>true</SaveSubtitlesWithMedia>
  <SaveLyricsWithMedia>true</SaveLyricsWithMedia>
  <SaveTrickplayWithMedia>false</SaveTrickplayWithMedia>
  <DisabledLyricFetchers />
  <LyricFetcherOrder />
  <PreferNonstandardArtistsTag>false</PreferNonstandardArtistsTag>
  <UseCustomTagDelimiters>false</UseCustomTagDelimiters>
  <CustomTagDelimiters />
  <DelimiterWhitelist />
  <AutomaticallyAddToCollection>false</AutomaticallyAddToCollection>
  <AllowEmbeddedSubtitles>AllowAll</AllowEmbeddedSubtitles>
  <TypeOptions>
    <TypeOptions>
      <Type>Series</Type>
      <MetadataFetchers>
        <string>TheMovieDb</string>
        <string>The Open Movie Database</string>
      </MetadataFetchers>
      <MetadataFetcherOrder>
        <string>TheMovieDb</string>
        <string>The Open Movie Database</string>
      </MetadataFetcherOrder>
      <ImageFetchers>
        <string>TheMovieDb</string>
      </ImageFetchers>
      <ImageFetcherOrder>
        <string>TheMovieDb</string>
      </ImageFetcherOrder>
      <ImageOptions>
        <ImageOption>
          <Type>Primary</Type>
          <Limit>1</Limit>
          <MinWidth>0</MinWidth>
        </ImageOption>
      </ImageOptions>
    </TypeOptions>
  </TypeOptions>
</LibraryOptions>"#;

    /// Every shortcut Jellyfin reads is a location: a dotfile `.mblink`
    /// (what a path entered with a trailing slash names) and any case of
    /// the extension count, and a target written with `ReverseVirtualPath`
    /// is expanded; removing the path, in any case, finds the shortcut the
    /// same way.
    #[tokio::test]
    async fn jellyfin_shortcuts_resolve_as_jellyfin_reads_them() {
        let (tmp, mgr) = manager();
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            tmp.path().join("srv").to_str().expect("utf-8"),
            "log",
            "config",
            "cache",
            "web",
        ));
        let mgr = mgr.with_virtual_paths(crate::virtual_paths::VirtualPathExpander::from_paths(
            Arc::clone(&paths),
        ));
        let folder = tmp.path().join("default").join("Educational");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join(".mblink"), "/media/cold/Educational/").expect("dotfile");
        std::fs::write(folder.join("Docs.MBLINK"), "/media/docs").expect("upper");
        std::fs::write(
            folder.join("collections.mblink"),
            "%AppDataPath%/collections",
        )
        .expect("virtual");

        let mut folders = mgr.get_virtual_folders().await.expect("list");
        // Sorted here: the response's order follows the ambient culture.
        folders[0].locations.sort();
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref());
        let mut want = vec![
            format!("{data}/collections"),
            "/media/cold/Educational".to_owned(),
            "/media/docs".to_owned(),
        ];
        want.sort();
        assert_eq!(folders[0].locations, want);

        mgr.remove_media_path("Educational", &format!("{data}/Collections"))
            .await
            .expect("remove");
        assert!(!folder.join("collections.mblink").exists());
    }

    /// `LibraryManager.CreateShortcut`: the link is named
    /// `Path.GetFileNameWithoutExtension(path)`, so a dotted folder loses its
    /// last suffix and a path entered with a trailing separator names a
    /// `.mblink` dotfile; a taken name gains `1`s.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shortcut_is_named_after_the_folder_without_its_extension() {
        let (tmp, mgr) = manager();
        let films = media_dir(&tmp, "Films.HD");
        let other_films = media_dir(&tmp, "other/Films.SD");
        let trailing = format!("{}/", media_dir(&tmp, "Docs"));
        mgr.add_virtual_folder(
            "Lib",
            None,
            &opts_with_paths(&[films, other_films, trailing]),
        )
        .await
        .expect("add");
        let root = mgr.require_folder("Lib").await.expect("folder");
        let mut names: Vec<String> = std::fs::read_dir(&root)
            .expect("read")
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".mblink"))
            .collect();
        names.sort();
        assert_eq!(names, [".mblink", "Films.mblink", "Films1.mblink"]);
    }

    /// `CreateShortcut` writes `ReverseVirtualPath(path)`: a media path
    /// under the data directory is stored as `%AppDataPath%/…`, which the
    /// listing and the removal expand back.
    #[tokio::test]
    async fn a_shortcut_under_the_data_directory_is_stored_virtual() {
        let (tmp, mgr) = manager();
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            tmp.path().join("srv").to_str().expect("utf-8"),
            "log",
            "config",
            "cache",
            "web",
        ));
        let mgr = mgr.with_virtual_paths(crate::virtual_paths::VirtualPathExpander::from_paths(
            Arc::clone(&paths),
        ));
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref());
        let media = format!("{data}/media/home");
        std::fs::create_dir_all(&media).expect("media");
        mgr.add_virtual_folder("Home", None, &opts_with_paths(std::slice::from_ref(&media)))
            .await
            .expect("add");
        let root = mgr.require_folder("Home").await.expect("folder");
        assert_eq!(
            std::fs::read_to_string(root.join("home.mblink")).expect("shortcut"),
            "%AppDataPath%/media/home"
        );
        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(folders[0].locations, vec![media.clone()]);
        mgr.remove_media_path("Home", &media).await.expect("remove");
        assert!(!root.join("home.mblink").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shortcut_resolution_trims_one_native_separator_and_preserves_root() {
        let (tmp, _mgr) = manager();
        let shortcut = tmp.path().join("case.mblink");
        for (input, expected) in [
            ("/", Some("/")),
            ("//", Some("/")),
            ("///", Some("//")),
            ("/media/", Some("/media")),
            ("/media//", Some("/media/")),
            ("/media\\", Some("/media\\")),
            ("relative/", Some("relative")),
            ("/media/\n", Some("/media/\n")),
            (" ", Some(" ")),
            ("", None),
        ] {
            tokio::fs::write(&shortcut, input).await.unwrap();
            assert_eq!(
                FerrofinVirtualFolderManager::resolve_shortcut(&shortcut)
                    .await
                    .expect("read")
                    .as_deref(),
                expected,
                "{input:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn root_location_round_trips_ownership_and_removal_without_scanning() {
        let (_tmp, _db, mgr) = manager_with_store().await;
        mgr.add_virtual_folder(
            "Root",
            None,
            &LibraryOptions {
                path_infos: vec![MediaPathInfo { path: "/".into() }],
                enable_realtime_monitor: false,
                save_subtitles_with_media: false,
                ..LibraryOptions::default()
            },
        )
        .await
        .unwrap();
        let folders = mgr.get_virtual_folders().await.unwrap();
        assert_eq!(folders[0].locations, ["/"]);
        assert_eq!(mgr.get_physical_paths().await.unwrap(), ["/"]);
        let owner = ferrofin_model::entities_media::owning_library(
            &folders,
            None,
            Some("/tmp/disposable/movie.mkv"),
        )
        .unwrap();
        assert_eq!(owner.name.as_deref(), Some("Root"));
        assert!(
            !owner
                .library_options
                .as_ref()
                .unwrap()
                .save_subtitles_with_media
        );
        mgr.remove_media_path("Root", "/").await.unwrap();
        let folders = mgr.get_virtual_folders().await.unwrap();
        assert!(
            folders[0].locations.is_empty(),
            "{:?}",
            folders[0].locations
        );
        let path_infos = &folders[0].library_options.as_ref().unwrap().path_infos;
        assert!(path_infos.is_empty(), "{path_infos:?}");
    }

    #[tokio::test]
    async fn adopted_jellyfin_options_xml_is_imported_once_and_persisted_as_json() {
        let (tmp, mgr) = manager();
        // An adopted Jellyfin library folder: shortcut + marker + options.xml,
        // no options.json.
        let folder = tmp.path().join("default").join("Shows");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("shows.mblink"), "/srv/fastmedia/shows").expect("mblink");
        std::fs::write(folder.join("tvshows.collection"), "").expect("marker");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            JELLYFIN_OPTIONS_XML,
        )
        .expect("xml");

        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(folders.len(), 1);
        let options = folders[0].library_options.clone().expect("options");
        // Scalars, strings, optionals.
        assert!(!options.enable_photos, "EnablePhotos=false carried");
        assert!(options.enable_realtime_monitor);
        assert_eq!(options.automatic_refresh_interval_days, 30);
        assert_eq!(options.preferred_metadata_language.as_deref(), Some("en"));
        assert_eq!(options.metadata_country_code.as_deref(), Some("GB"));
        assert_eq!(options.season_zero_display_name, "Specials");
        // A one-entry class-typed list (the common single-path library).
        assert_eq!(options.path_infos.len(), 1);
        assert_eq!(options.path_infos[0].path, "/srv/fastmedia/shows");
        // String lists, empty and populated.
        assert_eq!(
            options.metadata_savers.as_deref(),
            Some(&["Nfo".to_owned()][..])
        );
        assert!(
            options.disabled_local_metadata_readers.is_empty(),
            "{:?}",
            options.disabled_local_metadata_readers
        );
        // The nested per-type table with its own lists and ImageOption entries.
        assert_eq!(options.type_options.len(), 1);
        let series = &options.type_options[0];
        assert_eq!(series.type_.as_deref(), Some("Series"));
        assert_eq!(
            series.metadata_fetchers,
            ["TheMovieDb", "The Open Movie Database"]
        );
        assert_eq!(series.image_fetchers, ["TheMovieDb"]);
        assert_eq!(series.image_options.len(), 1);
        assert_eq!(series.image_options[0].limit, 1);

        // Persisted as options.json; the XML is untouched.
        let json_path = folder.join(super::OPTIONS_FILE);
        assert!(json_path.exists(), "options.json written on adoption");
        assert_eq!(
            std::fs::read_to_string(folder.join(super::JELLYFIN_OPTIONS_FILE)).expect("xml"),
            JELLYFIN_OPTIONS_XML
        );
        // From now on the JSON wins: edit it, and the XML is no longer consulted.
        let mut edited: LibraryOptions =
            serde_json::from_slice(&std::fs::read(&json_path).expect("json")).expect("parse");
        edited.season_zero_display_name = "Extras".to_owned();
        std::fs::write(&json_path, serde_json::to_vec(&edited).expect("ser")).expect("write");
        let again = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(
            again[0]
                .library_options
                .as_ref()
                .expect("options")
                .season_zero_display_name,
            "Extras"
        );
    }

    /// The locations a prune reads are read under the structure-change lock:
    /// a rename moves a library folder, and a read mid-move could leave its
    /// locations out. A read started during a change waits for it and takes
    /// the lock before it reads, so no change slips in first. No step depends
    /// on timing: the read cannot finish while the change holds the lock, and
    /// tokio's fair lock hands the released permit to the queued read inside
    /// the guard's drop (`batch_semaphore` `add_permits_locked`).
    #[tokio::test]
    async fn locations_for_removal_hold_out_a_structure_change() {
        use futures_util::FutureExt as _;
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            None,
            &opts_with_paths(std::slice::from_ref(&media)),
        )
        .await
        .expect("add");
        let change = mgr.structure_change.write().await;
        let mut read = Box::pin(mgr.locations_for_removal());
        assert!(
            (&mut read).now_or_never().is_none(),
            "the read waits for the change"
        );
        drop(change);
        assert!(
            mgr.structure_change.try_write().is_err(),
            "the queued read holds the lock once the change releases it"
        );
        assert_eq!(read.await.expect("read"), Some(vec![media]));
    }

    /// A library folder reads as created with no folder only from options that
    /// read and list none: an `options.json`, or Jellyfin's `options.xml`
    /// beside none. Missing or damaged options say nothing.
    #[tokio::test]
    async fn only_readable_options_listing_no_path_say_a_library_has_no_location() {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = tmp.path();
        let without = || FerrofinVirtualFolderManager::configured_without_location(folder);
        assert!(!without().await, "no options");
        let xml = folder.join(super::JELLYFIN_OPTIONS_FILE);
        std::fs::write(&xml, JELLYFIN_OPTIONS_XML).expect("xml");
        assert!(!without().await, "Jellyfin's options naming a path");
        std::fs::write(&xml, "<LibraryOptions><PathInfos /></LibraryOptions>").expect("xml");
        assert!(without().await, "Jellyfin's options naming none");
        std::fs::write(&xml, "<LibraryOptions>").expect("xml");
        assert!(!without().await, "Jellyfin's options damaged");
        let json = folder.join(super::OPTIONS_FILE);
        std::fs::write(&json, "{}").expect("json");
        assert!(without().await, "an options.json naming none wins");
        std::fs::write(&json, "{").expect("json");
        assert!(!without().await, "an options.json damaged");
    }

    #[tokio::test]
    async fn a_damaged_jellyfin_options_xml_yields_defaults_without_failing_the_listing() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Broken");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            "<NotLibraryOptions/>",
        )
        .expect("xml");
        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(folders.len(), 1);
        assert_eq!(
            folders[0].library_options,
            Some(LibraryOptions::default()),
            "unreadable XML falls back to defaults"
        );
        assert!(!folder.join(super::OPTIONS_FILE).exists());
    }

    /// gl-1510: a damaged `options.xml` with no `options.json` is imported
    /// again on every listing and by the access checks' reader. It is logged at
    /// error once and then at debug, as `LoadLibraryOptions` logs "Error loading
    /// library options", and is forgotten once an `options.json` takes over,
    /// even a torn one, so the damage is logged at error again when that file
    /// goes away.
    #[tokio::test]
    async fn a_damaged_options_xml_is_logged_once_until_an_options_json_takes_over() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Damaged");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            "<NotLibraryOptions/>",
        )
        .expect("xml");
        let json_path = folder.join(super::OPTIONS_FILE);

        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str| {
            logs.text()
                .lines()
                .filter(|line| line.contains(level) && line.contains("Damaged/options.xml"))
                .count()
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            for _ in 0..3 {
                let folders = mgr.get_virtual_folders().await.expect("list");
                assert_eq!(folders[0].library_options, Some(LibraryOptions::default()));
            }
            assert_eq!(
                FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths).await,
                LibraryOptions::default(),
                "the access checks read the same defaults"
            );
            assert!(!json_path.exists(), "nothing persisted");
            assert_eq!(count(" ERROR "), 1, "{}", logs.text());
            assert_eq!(count(" DEBUG "), 3, "{}", logs.text());

            std::fs::write(&json_path, br#"{"EnableRealtimeMonitor":tr"#).expect("torn json");
            mgr.get_virtual_folders().await.expect("list");
            std::fs::remove_file(&json_path).expect("remove json");
            mgr.get_virtual_folders().await.expect("list");
        }
        assert_eq!(count(" ERROR "), 2, "{}", logs.text());
        assert_eq!(count(" DEBUG "), 3, "{}", logs.text());
    }

    /// gl-1510: an `options.xml` that cannot be read (here a directory, which
    /// fails as an unreadable file would, even for root) is reported like one
    /// that does not convert, and one that converts again or goes away is
    /// forgotten, so a later damage is logged at error anew. Listed during a
    /// structure change, so the converted options are not persisted and the
    /// XML is read each time.
    #[tokio::test]
    async fn an_options_xml_that_converts_again_is_forgotten() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Flaky");
        let xml_path = folder.join(super::JELLYFIN_OPTIONS_FILE);
        std::fs::create_dir_all(&xml_path).expect("unreadable xml");

        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str| {
            logs.text()
                .lines()
                .filter(|line| line.contains(level) && line.contains("Flaky/options.xml"))
                .count()
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            let change = mgr.structure_change.write().await;
            for _ in 0..2 {
                let folders = mgr.get_virtual_folders().await.expect("list");
                assert_eq!(folders[0].library_options, Some(LibraryOptions::default()));
            }
            std::fs::remove_dir(&xml_path).expect("remove");
            std::fs::write(&xml_path, JELLYFIN_OPTIONS_XML).expect("xml");
            let folders = mgr.get_virtual_folders().await.expect("list");
            assert_ne!(folders[0].library_options, Some(LibraryOptions::default()));
            std::fs::write(&xml_path, "<NotLibraryOptions/>").expect("damaged xml");
            mgr.get_virtual_folders().await.expect("list");
            std::fs::remove_file(&xml_path).expect("remove xml");
            mgr.get_virtual_folders().await.expect("list");
            std::fs::write(&xml_path, "<NotLibraryOptions/>").expect("damaged xml");
            mgr.get_virtual_folders().await.expect("list");
            drop(change);
        }
        assert!(
            !folder.join(super::OPTIONS_FILE).exists(),
            "nothing persisted"
        );
        assert_eq!(count(" ERROR "), 3, "{}", logs.text());
        assert_eq!(count(" DEBUG "), 1, "{}", logs.text());
    }

    /// gl-271: an `options.json` that does not parse (a save torn by a crash)
    /// serves the defaults, as `LoadLibraryOptions` does, logged at error the
    /// first time and at debug while it stays so, and an `options.xml` beside
    /// it is not imported over it. A save replaces the file whole: a new file
    /// renamed in, never the old one truncated and rewritten.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unparseable_options_json_is_logged_once_and_a_save_replaces_it() {
        use std::os::unix::fs::MetadataExt as _;
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Torn");
        std::fs::create_dir_all(&folder).expect("folder");
        let json_path = folder.join(super::OPTIONS_FILE);
        let torn = br#"{"EnableRealtimeMonitor":tr"#;
        std::fs::write(&json_path, torn).expect("torn json");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            JELLYFIN_OPTIONS_XML,
        )
        .expect("xml");

        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str| {
            logs.text()
                .lines()
                .filter(|line| line.contains(level) && line.contains("Torn/options.json"))
                .count()
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            for _ in 0..3 {
                let folders = mgr.get_virtual_folders().await.expect("list");
                assert_eq!(folders[0].library_options, Some(LibraryOptions::default()));
            }
            assert_eq!(
                FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths).await,
                LibraryOptions::default(),
                "the access checks read the same defaults"
            );
        }
        assert_eq!(count(" ERROR "), 1, "{}", logs.text());
        assert_eq!(count(" DEBUG "), 3, "{}", logs.text());
        assert_eq!(
            std::fs::read(&json_path).expect("json"),
            torn,
            "not replaced"
        );

        let before = std::fs::metadata(&json_path).expect("meta").ino();
        let saved = LibraryOptions {
            season_zero_display_name: "Extras".to_owned(),
            ..LibraryOptions::default()
        };
        mgr.update_library_options("Torn", &saved)
            .await
            .expect("save");
        assert_ne!(
            std::fs::metadata(&json_path).expect("meta").ino(),
            before,
            "a new file renamed in"
        );
        let mut names: Vec<_> = std::fs::read_dir(&folder)
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["options.json", "options.xml"],
            "no temporary file left"
        );
        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(folders[0].library_options, Some(saved));
    }

    /// gl-271: an `options.json` that cannot be read (here a directory, which
    /// fails as an unreadable file would, even for root) serves the defaults,
    /// never the `options.xml` beside it.
    #[tokio::test]
    async fn an_unreadable_options_json_serves_the_defaults_not_the_xml() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Locked");
        std::fs::create_dir_all(folder.join(super::OPTIONS_FILE)).expect("unreadable");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            JELLYFIN_OPTIONS_XML,
        )
        .expect("xml");
        assert_eq!(mgr.load_options(&folder).await, LibraryOptions::default());
        assert_eq!(
            FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths).await,
            LibraryOptions::default()
        );
        assert!(folder.join(super::OPTIONS_FILE).is_dir(), "left alone");
    }

    /// gl-271: a listing during a structure change serves an adopted library's
    /// `options.xml` without persisting it, since the save would recreate a
    /// folder the change removed or renamed; the next listing persists it.
    #[tokio::test]
    async fn adopted_options_are_persisted_only_outside_a_structure_change() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Shows");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            JELLYFIN_OPTIONS_XML,
        )
        .expect("xml");
        let json_path = folder.join(super::OPTIONS_FILE);

        let change = mgr.structure_change.write().await;
        let listed = mgr.get_virtual_folders().await.expect("list");
        let options = listed[0].library_options.as_ref().expect("options");
        assert_eq!(
            options.preferred_metadata_language.as_deref(),
            Some("en"),
            "the XML served"
        );
        assert!(!json_path.exists(), "nothing persisted mid-change");

        drop(change);
        mgr.get_virtual_folders().await.expect("list");
        assert!(json_path.exists(), "the next listing persists it");
    }

    /// gl-1807: an adopted `options.xml` whose converted `options.json` cannot
    /// be saved (here a read-only library folder) is served converted on every
    /// listing, the failed save logged at warn the first time and at debug while
    /// it keeps failing. An `options.json` that appears or a save that succeeds
    /// forgets it, so a later failure is logged at warn again.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_adoption_that_cannot_be_saved_is_logged_once_until_it_is_saved() {
        use std::os::unix::fs::PermissionsExt as _;
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("ReadOnly");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            JELLYFIN_OPTIONS_XML,
        )
        .expect("xml");
        let json_path = folder.join(super::OPTIONS_FILE);
        let set_mode = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode))
                .expect("chmod");
        };
        set_mode(0o555);
        // Running as root ignores the mode bits: only assert when the folder
        // really cannot be written by this uid.
        if std::fs::File::create(folder.join("probe")).is_ok() {
            set_mode(0o755);
            eprintln!("skipped: the read-only folder is still writable (running as root?)");
            return;
        }

        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str| {
            logs.text()
                .lines()
                .filter(|line| line.contains(level) && line.contains("ReadOnly/options.json"))
                .count()
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            for _ in 0..3 {
                let folders = mgr.get_virtual_folders().await.expect("list");
                let options = folders[0].library_options.as_ref().expect("options");
                assert_eq!(
                    options.preferred_metadata_language.as_deref(),
                    Some("en"),
                    "the XML served"
                );
            }
            assert!(!json_path.exists(), "nothing persisted");
            assert_eq!(count(" WARN "), 1, "{}", logs.text());
            assert_eq!(count(" DEBUG "), 2, "{}", logs.text());

            // An options.json that appears takes over and forgets it. Its own
            // failure is keyed apart, so a torn one is still logged at error.
            set_mode(0o755);
            std::fs::write(&json_path, br#"{"EnableRealtimeMonitor":tr"#).expect("torn json");
            mgr.get_virtual_folders().await.expect("list");
            assert_eq!(count(" ERROR "), 1, "{}", logs.text());
            std::fs::remove_file(&json_path).expect("remove json");
            set_mode(0o555);
            mgr.get_virtual_folders().await.expect("list");

            // A save that succeeds forgets it too.
            set_mode(0o755);
            mgr.get_virtual_folders().await.expect("list");
            assert!(json_path.exists(), "persisted once writable");
            std::fs::remove_file(&json_path).expect("remove json");
            set_mode(0o555);
            mgr.get_virtual_folders().await.expect("list");
        }
        set_mode(0o755);
        assert_eq!(count(" WARN "), 3, "{}", logs.text());
        assert_eq!(count(" DEBUG "), 2, "{}", logs.text());
    }

    /// gl-1960: an adopted `options.xml` that converts with fields left at
    /// their defaults (Jellyfin 10.10's `MediaSegmentProvideOrder`, which
    /// Ferrofin has no field for, and an `AllowEmbeddedSubtitles` value no
    /// reading converts) names them and the file at warn the first time, and at
    /// debug while every read converts it again because its `options.json`
    /// cannot be saved. Another library with the same leftovers is reported
    /// apart, and an `options.json` that takes over forgets the file.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_adopted_xml_s_unimported_fields_are_reported_once_per_file() {
        use std::os::unix::fs::PermissionsExt as _;
        const IGNORED: &str = "have no ferrofin counterpart";
        const REJECTED: &str = "keeping ferrofin's default";
        let (tmp, mgr) = manager();
        let xml = JELLYFIN_OPTIONS_XML.replace(
            "<AllowEmbeddedSubtitles>AllowAll<",
            "<AllowEmbeddedSubtitles>Sometimes<",
        );
        let folder = tmp.path().join("default").join("ReadOnly");
        let writable = tmp.path().join("default").join("Writable");
        for dir in [&folder, &writable] {
            std::fs::create_dir_all(dir).expect("folder");
            std::fs::write(dir.join(super::JELLYFIN_OPTIONS_FILE), &xml).expect("xml");
        }
        let json_path = folder.join(super::OPTIONS_FILE);
        let set_mode = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode))
                .expect("chmod");
        };
        set_mode(0o555);
        // Running as root ignores the mode bits: only assert when the folder
        // really cannot be written by this uid.
        if std::fs::File::create(folder.join("probe")).is_ok() {
            set_mode(0o755);
            eprintln!("skipped: the read-only folder is still writable (running as root?)");
            return;
        }

        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str, message: &str, file: &str| {
            logs.text()
                .lines()
                .filter(|line| {
                    line.contains(level) && line.contains(message) && line.contains(file)
                })
                .count()
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            for _ in 0..3 {
                mgr.get_virtual_folders().await.expect("list");
            }
            // An access check's read shares the listing's report.
            FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths).await;
            assert!(!json_path.exists(), "nothing persisted");
            for message in [IGNORED, REJECTED] {
                assert_eq!(count(" WARN ", message, ""), 2, "{}", logs.text());
                assert_eq!(
                    count(" WARN ", message, "ReadOnly/options.xml"),
                    1,
                    "{}",
                    logs.text()
                );
                assert_eq!(
                    count(" DEBUG ", message, "ReadOnly/options.xml"),
                    3,
                    "{}",
                    logs.text()
                );
                assert_eq!(
                    count(" WARN ", message, "Writable/options.xml"),
                    1,
                    "{}",
                    logs.text()
                );
            }

            // An options.json that takes over forgets the file, so a later
            // adoption of it is reported anew.
            set_mode(0o755);
            std::fs::write(&json_path, b"{}").expect("json");
            mgr.get_virtual_folders().await.expect("list");
            std::fs::remove_file(&json_path).expect("remove json");
            set_mode(0o555);
            mgr.get_virtual_folders().await.expect("list");
        }
        set_mode(0o755);
        for message in [IGNORED, REJECTED] {
            assert_eq!(
                count(" WARN ", message, "ReadOnly/options.xml"),
                2,
                "{}",
                logs.text()
            );
        }
    }

    /// gl-1960: the once-per-file report of an adopted `options.xml`'s
    /// leftovers, through reads that never persist (an access check's, the
    /// prune path's): warned again when what the file loses changes, and after
    /// the file converts whole or is gone, so a later loss is a new finding.
    #[tokio::test]
    async fn an_adopted_xml_s_unimported_fields_are_reported_anew_when_they_change() {
        const IGNORED: &str = "have no ferrofin counterpart";
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Adopted");
        std::fs::create_dir_all(&folder).expect("folder");
        let xml_path = folder.join(super::JELLYFIN_OPTIONS_FILE);
        let whole = JELLYFIN_OPTIONS_XML.replace("<MediaSegmentProvideOrder />", "");
        let other = JELLYFIN_OPTIONS_XML.replace(
            "<MediaSegmentProvideOrder />",
            "<MediaSegmentProvideOrder /><LegacyField>1</LegacyField>",
        );
        let logs = crate::test_support::CapturedLogs::default();
        let count = |level: &str| {
            logs.text()
                .lines()
                .filter(|line| {
                    line.contains(level)
                        && line.contains(IGNORED)
                        && line.contains("Adopted/options.xml")
                })
                .count()
        };
        let read = || FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths);
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            std::fs::write(&xml_path, JELLYFIN_OPTIONS_XML).expect("xml");
            read().await;
            read().await;
            FerrofinVirtualFolderManager::configured_without_location(&folder).await;
            assert_eq!(
                (count(" WARN "), count(" DEBUG ")),
                (1, 2),
                "{}",
                logs.text()
            );

            // What it loses changes: a new finding.
            std::fs::write(&xml_path, &other).expect("xml");
            read().await;
            assert_eq!(count(" WARN "), 2, "{}", logs.text());

            // It converts whole, then loses a field again.
            std::fs::write(&xml_path, &whole).expect("xml");
            read().await;
            std::fs::write(&xml_path, &other).expect("xml");
            read().await;
            assert_eq!(count(" WARN "), 3, "{}", logs.text());

            // It is gone, then comes back.
            std::fs::remove_file(&xml_path).expect("remove xml");
            read().await;
            std::fs::write(&xml_path, &other).expect("xml");
            read().await;
        }
        assert_eq!(
            (count(" WARN "), count(" DEBUG ")),
            (4, 2),
            "{}",
            logs.text()
        );
        assert!(
            logs.text()
                .contains("fields=MediaSegmentProvideOrder, LegacyField"),
            "{}",
            logs.text()
        );
    }

    #[tokio::test]
    async fn get_virtual_folders_reheals_a_missing_collection_folder_row() {
        let (tmp, db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");
        let item_id = mgr.get_virtual_folders().await.expect("get")[0]
            .item_id
            .clone()
            .expect("ItemId");
        // The DTO projects the id in display form; the row's Id is canonical.
        let db_id = super::guid_to_db(uuid::Uuid::parse_str(&item_id).expect("uuid"));

        // Simulate a library created before CollectionFolder rows existed: the
        // on-disk folder remains but its BaseItems row is gone.
        sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&db_id)
            .execute(db.writer())
            .await
            .expect("delete row");

        // Reading the folders re-heals the row (so scanned children can parent to it
        // without a foreign-key failure).
        let folders = mgr.get_virtual_folders().await.expect("get");
        assert_eq!(folders[0].item_id.as_deref(), Some(item_id.as_str()));
        let exists: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&db_id)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(exists, 1, "the CollectionFolder row was re-created");
    }

    /// A listing that meets a library mid-change (its folder made, its
    /// shortcuts and collection marker not yet) leaves the row to the change.
    /// Healing it then would record no locations and mark the row set up, so
    /// the change's own write would be skipped and its media never scanned:
    /// the library monitor's restart lists the libraries right after each
    /// structure change, while the next one may already be running.
    #[tokio::test]
    async fn a_listing_during_a_structure_change_leaves_the_library_row_to_it() {
        use ferrofin_traits::persistence::ItemRepository as _;
        let (tmp, db, mgr) = manager_with_store().await;
        let items = crate::item_repository::FerrofinItemRepository::new(
            db,
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let change = mgr.structure_change.write().await;
        let folder = tmp.path().join("default").join("Movies");
        std::fs::create_dir_all(&folder).expect("folder");
        let id = mgr.collection_folder_id(&folder).expect("id");
        let row = || async { items.retrieve_item(id).await.expect("read").is_some() };

        let listed = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(listed.len(), 1, "the folder is listed");
        assert!(!row().await, "no row written mid-change");

        drop(change);
        // Another listing's heal under way does not hold this one back.
        let _other_listing = mgr.structure_change.read().await;
        mgr.get_virtual_folders().await.expect("list");
        assert!(row().await, "the next listing heals the row");
    }

    /// gl-1933: a library's row records its locations in the order its folder
    /// lists their shortcuts, as `CollectionFolder.CreateResolveArgs` gathers
    /// them (`FileData.GetFilteredFileSystemEntries`, unsorted), and its folder
    /// ids in that order (`GetPhysicalFolders`), so a Jellyfin reading the
    /// folder computes the same lists and does not save the row again.
    #[tokio::test]
    async fn a_librarys_row_records_its_locations_in_listing_order() {
        use ferrofin_traits::persistence::ItemRepository as _;
        let (tmp, db, mgr) = manager_with_store().await;
        let items = crate::item_repository::FerrofinItemRepository::new(
            db,
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        // Added out of path order, as in Jellyfin 12.4's run (gl-1933): where
        // the folder lists by creation order, its shortcuts list unsorted.
        let paths = [media_dir(&tmp, "shows"), media_dir(&tmp, "extra")];
        mgr.add_virtual_folder("Mixed", None, &opts_with_paths(&paths))
            .await
            .expect("add");
        let folder = tmp.path().join("default").join("Mixed");
        let id = mgr.collection_folder_id(&folder).expect("id");
        let listed: Vec<String> = std::fs::read_dir(&folder)
            .expect("folder")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "mblink"))
            .map(|path| std::fs::read_to_string(path).expect("shortcut"))
            .collect();
        assert_eq!(listed.len(), 2, "{listed:?}");

        let row = items.retrieve_item(id).await.expect("read").expect("row");
        let data = crate::item_data::parse_data(row.data.as_deref());
        let locations: Vec<String> = std::iter::once(folder.to_string_lossy().into_owned())
            .chain(listed.iter().cloned())
            .collect();
        assert_eq!(data["PhysicalLocationsList"], serde_json::json!(locations));
        let ids: Vec<String> = listed
            .iter()
            .map(|location| {
                crate::item_type_lookup::derive_item_id(
                    ferrofin_model::data::BaseItemKind::Folder,
                    location,
                )
                .expect("id")
                .simple()
                .to_string()
            })
            .collect();
        assert_eq!(data["PhysicalFolderIds"], serde_json::json!(ids));
    }

    /// A media-path change records the library's locations on its row before
    /// it returns, with no listing in between, and marks the library's refresh
    /// required, as the listing's heal did: access checks and views read the
    /// locations from the row, and nothing else lists the libraries right
    /// after a change now that the library monitor restarts on its own task.
    #[tokio::test]
    async fn a_media_path_change_records_the_rows_locations_before_it_returns() {
        use ferrofin_traits::persistence::ItemRepository as _;
        let (tmp, db, mgr) = manager_with_store().await;
        let items = crate::item_repository::FerrofinItemRepository::new(
            db,
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let (first, second) = (media_dir(&tmp, "first"), media_dir(&tmp, "second"));
        mgr.add_virtual_folder(
            "Movies",
            None,
            &opts_with_paths(std::slice::from_ref(&first)),
        )
        .await
        .expect("add");
        let id = mgr
            .collection_folder_id(&tmp.path().join("default").join("Movies"))
            .expect("id");
        let recorded = || async {
            let row = items.retrieve_item(id).await.expect("read").expect("row");
            let mut locations: Vec<String> =
                crate::item_data::stored_physical_locations(row.data.as_deref())
                    .into_iter()
                    .filter(|location| *location == first || *location == second)
                    .collect();
            locations.sort();
            locations
        };
        assert_eq!(recorded().await, std::slice::from_ref(&first));
        assert!(
            !mgr.take_library_requires_refresh(id),
            "a new library is refreshed for the first time"
        );

        mgr.add_media_path(
            "Movies",
            &MediaPathInfo {
                path: second.clone(),
            },
        )
        .await
        .expect("add path");
        let mut want = vec![first.clone(), second.clone()];
        want.sort();
        assert_eq!(recorded().await, want, "the added path is recorded");
        assert!(
            mgr.take_library_requires_refresh(id),
            "the change requires the library's refresh"
        );

        mgr.remove_media_path("Movies", &first)
            .await
            .expect("remove path");
        assert_eq!(
            recorded().await,
            std::slice::from_ref(&second),
            "the removed path is gone"
        );
        assert!(
            mgr.take_library_requires_refresh(id),
            "the removal requires the library's refresh too"
        );
    }

    /// An item store whose writes fail while `failing` is set, as a busy, full
    /// or read-only database's would; otherwise it records the rows saved.
    #[derive(Default)]
    struct FlakyStore {
        failing: std::sync::atomic::AtomicBool,
        saved: std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
    }

    impl FlakyStore {
        fn write(&self) -> Result<(), ServiceError> {
            if self.failing.load(std::sync::atomic::Ordering::SeqCst) {
                Err(ServiceError::backend("database or disk is full"))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::persistence::ItemPersistenceService for FlakyStore {
        async fn delete_items(&self, _: &[uuid::Uuid]) -> Result<Vec<uuid::Uuid>, ServiceError> {
            Ok(Vec::new())
        }
        async fn deletion_closure(
            &self,
            _: &[uuid::Uuid],
        ) -> Result<Vec<ferrofin_db::entities::base_items::BaseItemEntity>, ServiceError> {
            Ok(Vec::new())
        }
        async fn save_items(
            &self,
            items: &[ferrofin_db::entities::base_items::BaseItemEntity],
        ) -> Result<(), ServiceError> {
            self.write()?;
            let mut saved = self.saved.lock().expect("saved");
            saved.extend(
                items
                    .iter()
                    .filter_map(|item| uuid::Uuid::parse_str(&item.id).ok()),
            );
            Ok(())
        }
        async fn set_primary_version_id(
            &self,
            _: uuid::Uuid,
            _: Option<uuid::Uuid>,
        ) -> Result<(), ServiceError> {
            self.write()
        }
        async fn set_parent_id(&self, _: uuid::Uuid, _: uuid::Uuid) -> Result<(), ServiceError> {
            self.write()
        }
        async fn set_collection_type(&self, _: uuid::Uuid, _: &str) -> Result<(), ServiceError> {
            self.write()
        }
        async fn save_item_values(
            &self,
            _: uuid::Uuid,
            _: &[(i32, String)],
        ) -> Result<(), ServiceError> {
            self.write()
        }
        async fn save_item_images_if_unchanged(
            &self,
            _: uuid::Uuid,
            _: &[ferrofin_traits::options::ItemImageInfo],
            _: &[ferrofin_traits::options::ItemImageInfo],
        ) -> Result<bool, ServiceError> {
            self.write().map(|()| true)
        }
        async fn item_exists(&self, id: uuid::Uuid) -> Result<bool, ServiceError> {
            Ok(self.saved.lock().expect("saved").contains(&id))
        }
        async fn set_ancestors(&self, _: uuid::Uuid, _: &[uuid::Uuid]) -> Result<(), ServiceError> {
            self.write()
        }
        async fn reattach_user_data(
            &self,
            _: &ferrofin_db::entities::base_items::BaseItemEntity,
        ) -> Result<(), ServiceError> {
            self.write()
        }
        async fn update_inherited_values(&self) -> Result<(), ServiceError> {
            self.write()
        }
    }

    /// `GetVirtualFolders` writes nothing, so a failed self-heal write must not
    /// fail the listing: every library is listed with its projected id, the
    /// failure is logged at warn, and the next listing heals the row once
    /// writes succeed again.
    #[tokio::test]
    async fn a_failed_self_heal_write_still_lists_every_library() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(FlakyStore::default());
        let mgr = FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(Arc::clone(&store) as _);
        for name in ["Movies", "Shows"] {
            std::fs::create_dir_all(tmp.path().join("default").join(name)).expect("library");
        }
        store
            .failing
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let logs = crate::test_support::CapturedLogs::default();
        let folders = {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .finish(),
            );
            mgr.get_virtual_folders().await.expect("listing survives")
        };
        assert_eq!(folders.len(), 2);
        let ids: Vec<uuid::Uuid> = folders
            .iter()
            .map(|f| uuid::Uuid::parse_str(f.item_id.as_deref().expect("ItemId")).expect("uuid"))
            .collect();
        assert_eq!(mgr.library_folders().await.expect("snapshot").len(), 2);
        let text = logs.text();
        assert_eq!(
            text.lines()
                .filter(|line| line.contains(" WARN ")
                    && line.contains("could not heal the library's CollectionFolder row"))
                .count(),
            2,
            "one warning per library:\n{text}"
        );

        store
            .failing
            .store(false, std::sync::atomic::Ordering::SeqCst);
        mgr.get_virtual_folders().await.expect("list");
        let saved = store.saved.lock().expect("saved").clone();
        for id in ids {
            assert!(saved.contains(&id), "the next listing heals {id}");
        }
    }

    /// `GetVirtualFolders` maps `Directory.EnumerateDirectories` as the file
    /// system yields it, without sorting by name. The expected order is the
    /// file system's own; on one that happens to enumerate by name this
    /// cannot tell a sort apart (tmpfs, ext4 and btrfs do not).
    #[tokio::test]
    async fn libraries_list_in_directory_enumeration_order() {
        let (tmp, mgr) = manager();
        let root = tmp.path().join("default");
        for name in ["Shows", "Movies", "Music", "Books"] {
            std::fs::create_dir_all(root.join(name)).expect("library");
        }
        let enumerated: Vec<String> = std::fs::read_dir(&root)
            .expect("root")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf-8")
            })
            .collect();
        let listed: Vec<String> = mgr
            .get_virtual_folders()
            .await
            .expect("list")
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(listed, enumerated);
    }

    /// `GetVirtualFolderInfo` sorts `Locations` with `.Order()`, in the
    /// request's culture: `/media/kids` before `/media/Movies` under `en-US`,
    /// where an ordinal sort puts `M` (0x4D) first. The snapshot background
    /// readers get, and `/Library/PhysicalPaths`, keep the ordinal order.
    #[tokio::test]
    async fn locations_sort_in_the_request_culture() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Films");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("Movies.mblink"), "/media/Movies").expect("upper");
        std::fs::write(folder.join("kids.mblink"), "/media/kids").expect("lower");

        let folders =
            ferrofin_util::current_culture::scope("en-US".to_owned(), mgr.get_virtual_folders())
                .await
                .expect("list");
        assert_eq!(folders[0].locations, ["/media/kids", "/media/Movies"]);
        let snapshot = mgr.library_folders().await.expect("snapshot");
        assert_eq!(snapshot[0].locations, ["/media/Movies", "/media/kids"]);
        let physical =
            ferrofin_util::current_culture::scope("en-US".to_owned(), mgr.get_physical_paths())
                .await
                .expect("physical paths");
        assert_eq!(physical, ["/media/Movies", "/media/kids"]);
    }

    /// `Directory.EnumerateDirectories` classifies a link by its target, so a
    /// link to a directory under the libraries root is a library (keyed and
    /// addressed by the link's own path); a dangling link, a file and a link to
    /// a file are not.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_library_directory_is_listed() {
        let (tmp, mgr) = manager();
        let root = tmp.path().join("default");
        std::fs::create_dir_all(&root).expect("root");
        let target = tmp.path().join("elsewhere").join("Films");
        std::fs::create_dir_all(&target).expect("target");
        std::fs::write(target.join("films.mblink"), "/media/films").expect("shortcut");
        std::os::unix::fs::symlink(&target, root.join("Films")).expect("link");
        std::os::unix::fs::symlink(tmp.path().join("gone"), root.join("Dangling"))
            .expect("dangling");
        std::fs::write(root.join("notes.txt"), "").expect("file");
        std::os::unix::fs::symlink(root.join("notes.txt"), root.join("FileLink")).expect("link");

        let folders = mgr.get_virtual_folders().await.expect("list");
        let names: Vec<&str> = folders.iter().filter_map(|f| f.name.as_deref()).collect();
        assert_eq!(names, ["Films"]);
        assert_eq!(folders[0].locations, ["/media/films"]);
        assert_eq!(
            mgr.require_folder("Films").await.expect("by name"),
            root.join("Films")
        );
    }

    /// `CollectionFolder.LoadLibraryOptions` expands every `PathInfos[].Path`:
    /// an adopted `options.xml` that stores a media path as `%AppDataPath%/…`
    /// serves and persists the real path, an `options.json` an earlier
    /// adoption saved with the `%AppDataPath%` or `%MetadataPath%` token is
    /// expanded on read, and removing the path the dashboard shows removes the
    /// options entry too.
    #[tokio::test]
    async fn adopted_virtual_media_paths_in_library_options_are_expanded() {
        let (tmp, mgr) = manager();
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            tmp.path().join("srv").to_str().expect("utf-8"),
            "log",
            "config",
            "cache",
            "web",
        ));
        let mgr = mgr.with_virtual_paths(crate::virtual_paths::VirtualPathExpander::from_paths(
            Arc::clone(&paths),
        ));
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref());
        let media = format!("{data}/media");
        std::fs::create_dir_all(&media).expect("media");
        let folder = tmp.path().join("default").join("Home");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("media.mblink"), "%AppDataPath%/media").expect("shortcut");
        std::fs::write(
            folder.join(super::JELLYFIN_OPTIONS_FILE),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<LibraryOptions>\n  <PathInfos>\n    \
             <MediaPathInfo>\n      <Path>%AppDataPath%/media</Path>\n    </MediaPathInfo>\n  \
             </PathInfos>\n</LibraryOptions>\n",
        )
        .expect("xml");
        let path_infos = |folders: &[ferrofin_model::entities_media::VirtualFolderInfo]| {
            folders[0]
                .library_options
                .as_ref()
                .expect("options")
                .path_infos
                .iter()
                .map(|info| info.path.clone())
                .collect::<Vec<_>>()
        };

        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(folders[0].locations, std::slice::from_ref(&media));
        assert_eq!(path_infos(&folders), std::slice::from_ref(&media));
        let json_path = folder.join(OPTIONS_FILE);
        let persisted: LibraryOptions =
            serde_json::from_slice(&std::fs::read(&json_path).expect("json")).expect("parse");
        assert_eq!(persisted.path_infos[0].path, media, "persisted expanded");

        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(paths.as_ref());
        let stored_with_token = opts_with_paths(&[
            "%AppDataPath%/media".to_owned(),
            "%MetadataPath%/library".to_owned(),
        ]);
        std::fs::write(
            &json_path,
            serde_json::to_vec(&stored_with_token).expect("ser"),
        )
        .expect("write");
        let folders = mgr.get_virtual_folders().await.expect("list");
        assert_eq!(
            path_infos(&folders),
            [media.clone(), format!("{metadata}/library")]
        );
        assert_eq!(
            FerrofinVirtualFolderManager::read_options(&folder, &mgr.virtual_paths)
                .await
                .path_infos[0]
                .path,
            media
        );

        mgr.remove_media_path("Home", &media).await.expect("remove");
        let folders = mgr.get_virtual_folders().await.expect("list");
        assert!(
            folders[0].locations.is_empty(),
            "{:?}",
            folders[0].locations
        );
        assert_eq!(
            path_infos(&folders),
            [format!("{metadata}/library")],
            "the options entry went too"
        );
    }

    /// `MbLinkShortcutHandler.Resolve` reads with `File.ReadAllText`: a
    /// UTF-8 or UTF-16 byte-order mark is dropped, so both shortcuts resolve
    /// and a removal matches them. Only files are shortcuts (`GetFilePaths`),
    /// so a directory named `*.mblink` is passed over. A shortcut that cannot
    /// be read is left out and logged at error once, not on every listing;
    /// once it reads again it is forgotten, so breaking again logs again. A
    /// removal that meets it before its match fails, as upstream's
    /// `FirstOrDefault` over `ResolveShortcut` throws.
    #[cfg(unix)]
    #[tokio::test]
    async fn shortcuts_decode_as_read_all_text_and_an_unreadable_one_is_logged_once() {
        let (tmp, mgr) = manager();
        let folder = tmp.path().join("default").join("Mixed");
        std::fs::create_dir_all(&folder).expect("folder");
        std::fs::write(folder.join("bom.mblink"), b"\xEF\xBB\xBF/media/bom").expect("bom");
        let mut wide = vec![0xFF, 0xFE];
        wide.extend("/media/wide".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(folder.join("wide.mblink"), wide).expect("utf-16");
        std::fs::create_dir_all(folder.join("folder.mblink")).expect("not a shortcut");
        // A link to a missing file: reading it fails, as a file whose
        // permissions changed would, and it does so even for root.
        let target = tmp.path().join("target.txt");
        std::os::unix::fs::symlink(&target, folder.join("broken.mblink")).expect("unreadable");

        let logs = crate::test_support::CapturedLogs::default();
        let errors = || {
            let text = logs.text();
            let count = text
                .lines()
                .filter(|line| line.contains(" ERROR ") && line.contains("broken.mblink"))
                .count();
            (count, text)
        };
        {
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(logs.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::DEBUG)
                    .finish(),
            );
            for _ in 0..3 {
                let folders = mgr.get_virtual_folders().await.expect("list");
                assert_eq!(folders[0].locations, ["/media/bom", "/media/wide"]);
            }
            let (count, text) = errors();
            assert_eq!(count, 1, "one error for the unreadable shortcut:\n{text}");
            assert_eq!(
                text.lines()
                    .filter(|line| line.contains(" DEBUG ") && line.contains("broken.mblink"))
                    .count(),
                2,
                "the repeats go to debug:\n{text}"
            );
            assert!(!text.contains("folder.mblink"), "{text}");
            assert!(
                mgr.remove_media_path("Mixed", "/media/elsewhere")
                    .await
                    .is_err(),
                "a removal meeting an unreadable shortcut fails"
            );

            std::fs::write(&target, "/media/fixed").expect("readable again");
            let folders = mgr.get_virtual_folders().await.expect("list");
            assert_eq!(
                folders[0].locations,
                ["/media/bom", "/media/fixed", "/media/wide"]
            );
            std::fs::remove_file(&target).expect("unreadable again");
            mgr.get_virtual_folders().await.expect("list");
        }
        let (count, text) = errors();
        assert_eq!(
            count, 2,
            "a shortcut that broke again is logged again:\n{text}"
        );

        std::fs::remove_file(folder.join("broken.mblink")).expect("drop it");
        for media in ["/media/bom", "/media/wide"] {
            mgr.remove_media_path("Mixed", media).await.expect("remove");
        }
        assert!(!folder.join("bom.mblink").exists());
        assert!(!folder.join("wide.mblink").exists());
    }

    /// The composition root builds ONE [`UserRootFolderStore`] and shares it,
    /// so the root (and the playlists plugin folder it provisions) is resolved
    /// once per process instead of once per manager. Without the injection
    /// this manager built a private store on every call — a cold `OnceCell`,
    /// so `GET /Library/VirtualFolders` re-probed the root on every request.
    ///
    /// Discriminating by construction: the injected store is rooted at a
    /// DIFFERENT directory than the manager's own `root`, so a private store
    /// would derive a different `UserRootFolder` id and the library would be
    /// parented to it instead.
    #[tokio::test]
    async fn an_injected_user_root_store_is_the_one_libraries_parent_to() {
        use crate::test_support::fetch_item;
        let (tmp, db, mgr) = manager_with_store().await;
        let shared = crate::user_root_folder::UserRootFolderStore::new(
            Arc::new(
                crate::item_persistence_service::FerrofinItemPersistenceService::new(db.clone()),
            ),
            crate::item_type_lookup::IdDerivation::LegacyLowercase,
            tmp.path().join("shared-root"),
        );
        assert_ne!(
            shared.id(),
            mgr.user_root().expect("store").id(),
            "the fixture must separate the injected store from a private one"
        );
        // Settle it first: a shared store hands the memoized id to every later
        // holder, which is the whole point of injecting it.
        let root_id = shared.ensure().await.expect("ensure");
        assert_eq!(root_id, shared.id());

        let mgr = mgr.with_user_root(shared.clone());
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");
        let item_id = mgr.get_virtual_folders().await.expect("get")[0]
            .item_id
            .clone()
            .expect("ItemId");
        let library = uuid::Uuid::parse_str(&item_id).expect("uuid");

        assert_eq!(mgr.user_root().expect("store").id(), shared.id());
        assert_eq!(
            fetch_item(&db, library).await.parent_id.as_deref(),
            Some(super::guid_to_db(shared.id()).as_str()),
            "the library parents to the INJECTED root, not a privately built one"
        );
    }

    #[tokio::test]
    async fn collection_folder_rows_are_children_of_the_user_root_folder() {
        use crate::test_support::fetch_item;
        let (tmp, db, mgr) = manager_with_store().await;
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(&[media]),
        )
        .await
        .expect("add");
        let item_id = mgr.get_virtual_folders().await.expect("get")[0]
            .item_id
            .clone()
            .expect("ItemId");
        let library = uuid::Uuid::parse_str(&item_id).expect("uuid");
        let root_id = mgr.user_root().expect("store").id();

        // The UserRootFolder row exists (directory + row) with the derived id,
        // and the new library's row is its child.
        let root = fetch_item(&db, root_id).await;
        assert_eq!(
            root.type_,
            "MediaBrowser.Controller.Entities.UserRootFolder"
        );
        assert_eq!(root.name.as_deref(), Some("Media Folders"));
        assert_eq!(root.parent_id, None);
        let row = fetch_item(&db, library).await;
        assert_eq!(
            row.parent_id.as_deref(),
            Some(super::guid_to_db(root_id).as_str())
        );

        // A row created before the root existed (ParentId NULL) is re-parented
        // on the next listing by a fresh manager (a restarted server: the
        // parent memo is per process, so the orphan is re-checked).
        let persistence = FerrofinItemPersistenceService::new(db.clone());
        let orphaned = ferrofin_db::entities::base_items::BaseItemEntity {
            parent_id: None,
            ..row
        };
        ferrofin_traits::persistence::ItemPersistenceService::save_items(
            &persistence,
            std::slice::from_ref(&orphaned),
        )
        .await
        .expect("orphan");
        assert_eq!(fetch_item(&db, library).await.parent_id, None);
        let restarted = FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(Arc::new(persistence));
        restarted.get_virtual_folders().await.expect("get");
        assert_eq!(
            fetch_item(&db, library).await.parent_id.as_deref(),
            Some(super::guid_to_db(root_id).as_str()),
            "re-parented in place"
        );
    }

    /// What a test does to a library row's recorded locations before the
    /// manager records them again.
    #[derive(Debug, Clone, Copy)]
    enum Recorded {
        /// Nothing: they are as resolved.
        Unchanged,
        /// The location in `%AppDataPath%` form, as an adopted row stores it.
        TokenForm,
        /// The folder ids upper-case and hyphenated.
        IdSpelling,
        /// One location more than the library has.
        ExtraLocation,
        /// Another folder id.
        OtherId,
    }

    /// gl-337: `CollectionFolder.RequiresRefresh`'s `SequenceEqual` arms. A
    /// library whose row records other locations or folder ids than the ones
    /// resolved now requires its next refresh, once; a stored token or a GUID
    /// spelled another way is the same location or id.
    #[rstest::rstest]
    #[case::unchanged(Recorded::Unchanged, false)]
    #[case::token_form(Recorded::TokenForm, false)]
    #[case::id_spelling(Recorded::IdSpelling, false)]
    #[case::extra_location(Recorded::ExtraLocation, true)]
    #[case::other_id(Recorded::OtherId, true)]
    #[tokio::test]
    async fn changed_recorded_locations_require_the_librarys_refresh_once(
        #[case] recorded: Recorded,
        #[case] required: bool,
    ) {
        use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository as _};
        let (tmp, db, mgr) = manager_with_store().await;
        let paths = Arc::new(crate::app_paths::FerrofinServerApplicationPaths::new(
            tmp.path().join("srv").to_str().expect("utf-8"),
            "log",
            "config",
            "cache",
            "web",
        ));
        let mgr = mgr.with_virtual_paths(crate::virtual_paths::VirtualPathExpander::from_paths(
            Arc::clone(&paths),
        ));
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(paths.as_ref());
        let media = format!("{data}/movies");
        std::fs::create_dir_all(&media).expect("media");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(std::slice::from_ref(&media)),
        )
        .await
        .expect("add");
        mgr.get_virtual_folders().await.expect("list");
        let folder = tmp.path().join("default").join("Movies");
        let id = mgr.collection_folder_id(&folder).expect("id");
        assert!(
            !mgr.take_library_requires_refresh(id),
            "a new library is refreshed for the first time"
        );

        let items = crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let row = items.retrieve_item(id).await.expect("read").expect("row");
        let stored = crate::item_data::parse_data(row.data.as_deref());
        let mut locations = stored["PhysicalLocationsList"]
            .as_array()
            .expect("locations")
            .clone();
        let mut ids = stored["PhysicalFolderIds"].as_array().expect("ids").clone();
        match recorded {
            Recorded::Unchanged => {}
            Recorded::TokenForm => {
                let last = locations.last_mut().expect("a location");
                assert_eq!(last.as_str(), Some(media.as_str()));
                *last = serde_json::Value::String("%AppDataPath%/movies".to_owned());
            }
            Recorded::IdSpelling => {
                for id in &mut ids {
                    let parsed = uuid::Uuid::parse_str(id.as_str().expect("id")).expect("uuid");
                    *id = serde_json::Value::String(parsed.hyphenated().to_string().to_uppercase());
                }
            }
            Recorded::ExtraLocation => {
                locations.push(serde_json::Value::String("/media/gone".to_owned()));
            }
            Recorded::OtherId => {
                ids[0] = serde_json::Value::String(uuid::Uuid::new_v4().simple().to_string());
            }
        }
        let mut fields = serde_json::Map::new();
        fields.insert(
            "PhysicalLocationsList".to_owned(),
            serde_json::Value::Array(locations),
        );
        fields.insert(
            "PhysicalFolderIds".to_owned(),
            serde_json::Value::Array(ids),
        );
        FerrofinItemPersistenceService::new(db)
            .merge_data_fields(id, &fields)
            .await
            .expect("record");

        // A row recorded another way (a hand edit, an earlier version) is
        // recorded again by the first listing after a restart (here, once its
        // setup is forgotten).
        mgr.forget_setup(&folder);
        mgr.get_virtual_folders().await.expect("list");
        assert_eq!(mgr.take_library_requires_refresh(id), required);
        assert!(!mgr.take_library_requires_refresh(id), "taken once");
    }

    /// A manager with no item reader cannot read the recorded locations, so
    /// it never requires a library's refresh.
    #[tokio::test]
    async fn without_an_item_reader_no_refresh_is_required() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = crate::test_support::test_db().await;
        let mgr = FerrofinVirtualFolderManager::new(tmp.path().join("default"))
            .with_item_store(Arc::new(FerrofinItemPersistenceService::new(db)));
        let media = media_dir(&tmp, "movies");
        mgr.add_virtual_folder("Movies", None, &opts_with_paths(&[media]))
            .await
            .expect("add");
        let folder = tmp.path().join("default").join("Movies");
        let other = media_dir(&tmp, "more");
        mgr.add_media_path("Movies", &MediaPathInfo { path: other })
            .await
            .expect("add a location");
        mgr.get_virtual_folders().await.expect("list");
        let id = mgr.collection_folder_id(&folder).expect("id");
        assert!(!mgr.take_library_requires_refresh(id));
    }

    /// Creates a real on-disk media directory under `tmp` and returns its path.
    fn media_dir(tmp: &TempDir, name: &str) -> String {
        let p = tmp.path().join(name);
        std::fs::create_dir_all(&p).expect("mkdir media");
        p.to_string_lossy().into_owned()
    }

    fn opts_with_paths(paths: &[String]) -> LibraryOptions {
        LibraryOptions {
            path_infos: paths
                .iter()
                .map(|p| MediaPathInfo { path: p.clone() })
                .collect(),
            ..LibraryOptions::default()
        }
    }

    /// Sets `EnablePhotos` straight in a library's options file, as a hand edit
    /// would, bypassing the manager.
    fn edit_options_on_disk(tmp: &TempDir, folder: &str, enable_photos: bool) {
        let path = tmp.path().join("default").join(folder).join(OPTIONS_FILE);
        let mut options: LibraryOptions =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read options"))
                .expect("parse options");
        options.enable_photos = enable_photos;
        std::fs::write(&path, serde_json::to_string(&options).expect("serialize"))
            .expect("write options");
    }

    fn photos(folders: &[ferrofin_model::entities_media::VirtualFolderInfo]) -> Vec<bool> {
        folders
            .iter()
            .map(|f| f.library_options.as_ref().is_some_and(|o| o.enable_photos))
            .collect()
    }

    /// Per-item and per-request lookups read a snapshot, as upstream reads the
    /// `CollectionFolder`'s cached options, instead of walking every library
    /// on disk and in the database again. The full listing stays live and
    /// refreshes the snapshot, so a hand edit shows once the dashboard lists.
    #[tokio::test]
    async fn library_folders_serve_a_snapshot_that_the_full_listing_refreshes() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "movies");
        let options = LibraryOptions {
            enable_photos: false,
            ..opts_with_paths(std::slice::from_ref(&media))
        };
        mgr.add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [false]);

        edit_options_on_disk(&tmp, "Movies", true);
        assert_eq!(
            photos(&mgr.library_folders().await.unwrap()),
            [false],
            "the snapshot is not re-read from disk per lookup"
        );
        assert_eq!(photos(&mgr.get_virtual_folders().await.unwrap()), [true]);
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [true]);
    }

    /// Every change made through the manager is visible to the very next
    /// snapshot read.
    #[tokio::test]
    async fn every_write_through_the_manager_refreshes_the_library_snapshot() {
        let (tmp, mgr) = manager();
        let movies = media_dir(&tmp, "movies");
        let extra = media_dir(&tmp, "extra");
        let mut options = LibraryOptions {
            enable_photos: false,
            ..opts_with_paths(std::slice::from_ref(&movies))
        };
        mgr.add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [false]);
        // Sorted: the listing comes in the file system's order.
        let names = |folders: &[ferrofin_model::entities_media::VirtualFolderInfo]| {
            let mut names = folders
                .iter()
                .map(|f| f.name.clone().unwrap_or_default())
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        assert_eq!(names(&mgr.library_folders().await.unwrap()), ["Movies"]);

        options.enable_photos = true;
        mgr.update_library_options("Movies", &options)
            .await
            .unwrap();
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [true]);

        mgr.add_media_path(
            "Movies",
            &MediaPathInfo {
                path: extra.clone(),
            },
        )
        .await
        .unwrap();
        let mut locations = mgr.library_folders().await.unwrap()[0].locations.clone();
        locations.sort();
        let mut expected = vec![extra.clone(), movies.clone()];
        expected.sort();
        assert_eq!(locations, expected);

        mgr.remove_media_path("Movies", &extra).await.unwrap();
        assert_eq!(mgr.library_folders().await.unwrap()[0].locations, [movies]);

        mgr.rename_virtual_folder("Movies", "Films").await.unwrap();
        assert_eq!(names(&mgr.library_folders().await.unwrap()), ["Films"]);

        mgr.add_virtual_folder("Shows", Some(CollectionTypeOptions::tvshows), &options)
            .await
            .unwrap();
        assert_eq!(
            names(&mgr.library_folders().await.unwrap()),
            ["Films", "Shows"]
        );

        mgr.remove_virtual_folder("Films").await.unwrap();
        assert_eq!(names(&mgr.library_folders().await.unwrap()), ["Shows"]);
    }

    /// A listing that a write overtook does not become the snapshot: the
    /// write's own result is what the next lookup reads.
    #[tokio::test]
    async fn a_listing_overtaken_by_a_write_is_not_stored() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "movies");
        let mut options = LibraryOptions {
            enable_photos: false,
            ..opts_with_paths(std::slice::from_ref(&media))
        };
        mgr.add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();
        let (generation, _) = mgr.cached_libraries();
        let stale = mgr.list_libraries().await.unwrap();

        options.enable_photos = true;
        mgr.update_library_options("Movies", &options)
            .await
            .unwrap();
        mgr.store_libraries(generation, stale.into());
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [true]);
    }

    /// A write that fails part-way still drops the snapshot, since it may have
    /// changed something before failing.
    #[tokio::test]
    async fn a_failed_write_still_refreshes_the_library_snapshot() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "movies");
        let options = LibraryOptions {
            enable_photos: false,
            ..opts_with_paths(std::slice::from_ref(&media))
        };
        mgr.add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [false]);

        edit_options_on_disk(&tmp, "Movies", true);
        assert!(mgr.remove_virtual_folder("Missing").await.is_err());
        assert_eq!(photos(&mgr.library_folders().await.unwrap()), [true]);
    }

    #[tokio::test]
    async fn missing_root_lists_empty() {
        let (_tmp, mgr) = manager();
        let virtual_folders = mgr.get_virtual_folders().await.unwrap();
        assert!(virtual_folders.is_empty(), "{virtual_folders:?}");
        let physical_paths = mgr.get_physical_paths().await.unwrap();
        assert!(physical_paths.is_empty(), "{physical_paths:?}");
    }

    #[tokio::test]
    async fn add_then_get_round_trips_name_type_locations_and_options() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "movies");
        let mut options = opts_with_paths(std::slice::from_ref(&media));
        options.enable_photos = true;

        mgr.add_virtual_folder("Movies", Some(CollectionTypeOptions::movies), &options)
            .await
            .unwrap();

        let folders = mgr.get_virtual_folders().await.unwrap();
        assert_eq!(folders.len(), 1);
        let folder = &folders[0];
        assert_eq!(folder.name.as_deref(), Some("Movies"));
        assert_eq!(folder.collection_type, Some(CollectionTypeOptions::movies));
        assert_eq!(folder.locations, vec![media.clone()]);
        assert!(folder.library_options.as_ref().unwrap().enable_photos);
        // Physical paths are the union of resolved locations.
        assert_eq!(mgr.get_physical_paths().await.unwrap(), vec![media]);
    }

    /// `GetPhysicalPaths` walks the ROOT's children, and
    /// `LibraryManager.CreateRootFolder` adds the `PlaylistsFolder` at
    /// `{data}/playlists` as one of them — SortName-ordered with the libraries,
    /// not appended after them.
    #[tokio::test]
    async fn physical_paths_include_the_playlists_folder_in_sort_name_order() {
        let (tmp, mgr) = manager();
        let movies = media_dir(&tmp, "movies");
        let shows = media_dir(&tmp, "shows");
        mgr.add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &opts_with_paths(std::slice::from_ref(&movies)),
        )
        .await
        .unwrap();
        mgr.add_virtual_folder(
            "Shows",
            Some(CollectionTypeOptions::tvshows),
            &opts_with_paths(std::slice::from_ref(&shows)),
        )
        .await
        .unwrap();

        // Without a playlists path wired the list is libraries only.
        assert_eq!(
            mgr.get_physical_paths().await.unwrap(),
            vec![movies.clone(), shows.clone()]
        );

        let playlists = tmp.path().join("data").join("playlists");
        let mgr = mgr.with_playlists_path(&playlists);
        // Movies < Playlists < Shows by SortName, so it interleaves.
        assert_eq!(
            mgr.get_physical_paths().await.unwrap(),
            vec![
                movies,
                playlists.to_string_lossy().into_owned(),
                shows.clone(),
            ]
        );
    }

    #[tokio::test]
    async fn add_rejects_missing_media_path_and_empty_name() {
        let (tmp, mgr) = manager();
        let bad = opts_with_paths(&["/does/not/exist".to_owned()]);
        assert!(mgr.add_virtual_folder("X", None, &bad).await.is_err());
        // A blank `paths` piece binds as "" (`CommaDelimitedCollectionModelBinder`),
        // and upstream's `Directory.Exists("")` refuses it.
        let blank = opts_with_paths(&[media_dir(&tmp, "real"), String::new()]);
        assert!(matches!(
            mgr.add_virtual_folder("Y", None, &blank).await,
            Err(ServiceError::InvalidInput(_))
        ));
        assert_eq!(
            mgr.get_virtual_folders().await.unwrap().len(),
            0,
            "no library"
        );
        assert!(
            mgr.add_virtual_folder("   ", None, &LibraryOptions::default())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn add_deduplicates_folder_names() {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "a");
        let m2 = media_dir(&tmp, "b");
        let first = mgr
            .add_virtual_folder("Lib", None, &opts_with_paths(&[m1]))
            .await
            .unwrap();
        let second = mgr
            .add_virtual_folder("Lib", None, &opts_with_paths(&[m2]))
            .await
            .unwrap();
        let mut folders: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .map(|f| (f.name.unwrap(), f.item_id.unwrap()))
            .collect();
        // Sorted: the listing comes in the file system's order.
        folders.sort();
        // The returned id is the created library's, never the name-sake it
        // de-duplicated against: the add handler scopes its scan by it.
        assert_eq!(
            folders,
            vec![
                ("Lib".to_owned(), first.unwrap().simple().to_string()),
                ("Lib2".to_owned(), second.unwrap().simple().to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn remove_missing_is_not_found_and_present_deletes() {
        let (tmp, mgr) = manager();
        assert!(mgr.remove_virtual_folder("Nope").await.is_err());
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(&[media]))
            .await
            .unwrap();
        mgr.remove_virtual_folder("Lib").await.unwrap();
        let virtual_folders = mgr.get_virtual_folders().await.unwrap();
        assert!(virtual_folders.is_empty(), "{virtual_folders:?}");
    }

    #[tokio::test]
    async fn rename_moves_folder_and_guards_conflict_and_missing() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("Old", None, &opts_with_paths(std::slice::from_ref(&media)))
            .await
            .unwrap();

        // Missing source.
        assert!(mgr.rename_virtual_folder("Ghost", "New").await.is_err());

        mgr.rename_virtual_folder("Old", "New").await.unwrap();
        let names: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(names, vec!["New".to_owned()]);

        // Conflict: renaming another lib onto an existing name.
        mgr.add_virtual_folder("Other", None, &opts_with_paths(&[media]))
            .await
            .unwrap();
        assert!(mgr.rename_virtual_folder("Other", "New").await.is_err());
    }

    #[tokio::test]
    async fn rename_case_only_succeeds() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("lib", None, &opts_with_paths(&[media]))
            .await
            .unwrap();
        mgr.rename_virtual_folder("lib", "Lib").await.unwrap();
        let names: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(names, vec!["Lib".to_owned()]);
    }

    /// On a case-sensitive filesystem `lib` and `Lib` can be two libraries. A
    /// rename of one onto the other's exact spelling is a conflict like any
    /// other: both stay as they were, and nothing is left under a temporary
    /// name. (Upstream takes its case-only hop there and fails half-way.)
    #[tokio::test]
    async fn a_case_only_rename_onto_another_librarys_spelling_is_a_conflict() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        let opts = opts_with_paths(&[media]);
        mgr.add_virtual_folder("lib", None, &opts).await.unwrap();
        if mgr.add_virtual_folder("Lib", None, &opts).await.is_err() {
            // Needs a case-sensitive filesystem: a case-insensitive one holds
            // one library for both names, which `rename_case_only_succeeds`
            // covers.
            return;
        }
        let entries = || {
            let mut names: Vec<String> = std::fs::read_dir(&mgr.root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(entries(), ["Lib", "lib"]);

        let err = mgr.rename_virtual_folder("lib", "Lib").await.unwrap_err();
        assert!(matches!(err, ServiceError::Conflict(_)), "{err:?}");
        assert_eq!(entries(), ["Lib", "lib"], "both libraries where they were");
        let names: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
    }

    /// A case hop whose second move fails moves the folder back from its
    /// temporary name instead of stranding it there.
    #[tokio::test]
    async fn a_failed_case_hop_moves_the_folder_back() {
        let root = tempfile::tempdir().unwrap();
        let current = root.path().join("lib");
        let hop = root.path().join("hop");
        let target = root.path().join("other");
        for folder in [&current, &target] {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join(OPTIONS_FILE), b"x").unwrap();
        }
        let err = FerrofinVirtualFolderManager::case_hop(&current, &hop, &target)
            .await
            .unwrap_err();
        assert!(matches!(err, ServiceError::Backend(_)), "{err:?}");
        assert!(current.join(OPTIONS_FILE).is_file(), "moved back");
        assert!(!hop.exists());
        assert!(target.join(OPTIONS_FILE).is_file(), "the target untouched");
    }

    #[tokio::test]
    async fn add_update_remove_media_path_maintain_shortcuts_and_options() {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "one");
        let m2 = media_dir(&tmp, "two");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&m1)))
            .await
            .unwrap();

        // Add a second path.
        mgr.add_media_path("Lib", &MediaPathInfo { path: m2.clone() })
            .await
            .unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        let mut locs = folder.locations.clone();
        locs.sort();
        let mut expected = vec![m1.clone(), m2.clone()];
        expected.sort();
        assert_eq!(locs, expected);
        assert_eq!(folder.library_options.unwrap().path_infos.len(), 2);

        // Update (idempotent replace by path).
        mgr.update_media_path("Lib", &MediaPathInfo { path: m2.clone() })
            .await
            .unwrap();
        assert_eq!(
            mgr.get_virtual_folders().await.unwrap()[0]
                .library_options
                .as_ref()
                .unwrap()
                .path_infos
                .len(),
            2
        );

        // Remove one path: its shortcut and options entry both go.
        mgr.remove_media_path("Lib", &m1).await.unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(folder.locations, vec![m2.clone()]);
        assert_eq!(
            folder.library_options.unwrap().path_infos,
            vec![MediaPathInfo { path: m2 }]
        );
    }

    /// C# `RemoveMediaPath` matches a shortcut's target with
    /// `OrdinalIgnoreCase`, which folds every letter, not only ASCII.
    #[tokio::test]
    async fn remove_media_path_matches_a_shortcut_ignoring_non_ascii_case() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "Élan");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&media)))
            .await
            .unwrap();
        mgr.remove_media_path("Lib", &media.replace("Élan", "élan"))
            .await
            .unwrap();
        let folders = mgr.get_virtual_folders().await.unwrap();
        let locations = &folders[0].locations;
        assert!(locations.is_empty(), "{locations:?}");
    }

    /// The shortcut and the `PathInfos` entry are matched with their trailing
    /// separators trimmed, so the request removes both: a folder added with
    /// a trailing slash and removed with that stored path (what jellyfin-web
    /// sends, gl-1871), and either side spelled with or without one
    /// (gl-1205). Upstream compares the raw path with both, which keeps the
    /// shortcut of a folder stored with a slash.
    #[rstest::rstest]
    #[case::stored_with_a_slash("/", "/")]
    #[case::requested_without("/", "")]
    #[case::requested_with("", "/")]
    #[case::requested_with_two("", "//")]
    #[tokio::test]
    async fn remove_media_path_matches_past_trailing_separators(
        #[case] stored: &str,
        #[case] requested: &str,
    ) {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "one");
        let m2 = media_dir(&tmp, "two");
        mgr.add_virtual_folder(
            "Lib",
            None,
            &opts_with_paths(&[format!("{m1}{stored}"), m2.clone()]),
        )
        .await
        .unwrap();
        mgr.remove_media_path("Lib", &format!("{m1}{requested}"))
            .await
            .unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(folder.locations, std::slice::from_ref(&m2));
        let paths: Vec<String> = folder
            .library_options
            .unwrap()
            .path_infos
            .into_iter()
            .map(|info| info.path)
            .collect();
        assert_eq!(paths, [m2]);
    }

    /// A folder added twice has two shortcuts and two `PathInfos` entries;
    /// removing it drops both entries, so both shortcuts go too, or the
    /// folder would stay scanned with no entry left to remove. Upstream
    /// deletes the first shortcut only.
    #[rstest::rstest]
    #[case::twice_as_typed("")]
    #[case::again_with_a_slash("/")]
    #[tokio::test]
    async fn remove_media_path_deletes_every_matching_shortcut(#[case] again: &str) {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "one");
        let m2 = media_dir(&tmp, "two");
        mgr.add_virtual_folder(
            "Lib",
            None,
            &opts_with_paths(&[m1.clone(), format!("{m1}{again}"), m2.clone()]),
        )
        .await
        .unwrap();
        assert_eq!(
            mgr.get_virtual_folders().await.unwrap()[0].locations.len(),
            3
        );
        mgr.remove_media_path("Lib", &m1).await.unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(folder.locations, std::slice::from_ref(&m2));
        assert_eq!(
            folder.library_options.unwrap().path_infos,
            [MediaPathInfo { path: m2 }]
        );
    }

    /// A case-only rename that differs in a non-ASCII letter is case-only as
    /// C#'s `OrdinalIgnoreCase` sees it, so a case-insensitive filesystem,
    /// where the target spelling already exists, is not a conflict. (On a
    /// case-sensitive one the rename succeeds either way, as with
    /// `rename_case_only_succeeds`.)
    #[tokio::test]
    async fn a_non_ascii_case_only_rename_succeeds() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("élan", None, &opts_with_paths(&[media]))
            .await
            .unwrap();
        mgr.rename_virtual_folder("élan", "Élan").await.unwrap();
        let names: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(names, vec!["Élan".to_owned()]);
    }

    #[tokio::test]
    async fn media_roots_must_be_directories_before_mutating_library_options() {
        let (tmp, mgr) = manager();
        let file = tmp.path().join("file.mkv");
        std::fs::write(&file, "fixture").unwrap();
        let file = file.to_string_lossy().into_owned();
        assert!(
            mgr.add_virtual_folder("File", None, &opts_with_paths(std::slice::from_ref(&file)))
                .await
                .is_err()
        );
        let virtual_folders = mgr.get_virtual_folders().await.unwrap();
        assert!(virtual_folders.is_empty(), "{virtual_folders:?}");
        let media = media_dir(&tmp, "media");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&media)))
            .await
            .unwrap();
        assert!(
            mgr.add_media_path("Lib", &MediaPathInfo { path: file })
                .await
                .is_err()
        );
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(folder.locations, vec![media.clone()]);
        assert_eq!(
            folder.library_options.unwrap().path_infos,
            vec![MediaPathInfo { path: media }]
        );
    }

    #[tokio::test]
    async fn path_update_syncs_shortcuts_without_adding_the_request_path() {
        let (tmp, mgr) = manager();
        let first = media_dir(&tmp, "first");
        let second = media_dir(&tmp, "second");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&first)))
            .await
            .unwrap();
        let root = mgr.require_folder("Lib").await.unwrap();
        mgr.create_shortcut(
            &root,
            &MediaPathInfo {
                path: second.clone(),
            },
        )
        .await
        .unwrap();
        mgr.update_media_path(
            "Lib",
            &MediaPathInfo {
                path: "/never-added".into(),
            },
        )
        .await
        .unwrap();
        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        assert_eq!(
            folder.library_options.unwrap().path_infos,
            vec![
                MediaPathInfo { path: first },
                MediaPathInfo { path: second }
            ]
        );
    }

    #[tokio::test]
    async fn media_path_ops_require_existing_library() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        assert!(
            mgr.add_media_path("Ghost", &MediaPathInfo { path: media })
                .await
                .is_err()
        );
        assert!(
            mgr.update_media_path(
                "Ghost",
                &MediaPathInfo {
                    path: "/x".to_owned()
                }
            )
            .await
            .is_err()
        );
        assert!(mgr.remove_media_path("Ghost", "/x").await.is_err());
    }

    #[tokio::test]
    async fn add_media_path_rejects_missing_target() {
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(&[media]))
            .await
            .unwrap();
        assert!(
            mgr.add_media_path(
                "Lib",
                &MediaPathInfo {
                    path: "/nope".to_owned()
                }
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn update_library_options_replaces_and_creates_new_shortcuts() {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "one");
        let m2 = media_dir(&tmp, "two");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&m1)))
            .await
            .unwrap();

        // New options reference an additional path → a shortcut is created for it.
        let mut new_opts = opts_with_paths(&[m1.clone(), m2.clone()]);
        new_opts.enable_realtime_monitor = true;
        mgr.update_library_options("Lib", &new_opts).await.unwrap();

        let folder = mgr.get_virtual_folders().await.unwrap().remove(0);
        let mut locs = folder.locations.clone();
        locs.sort();
        let mut expected = vec![m1, m2];
        expected.sort();
        assert_eq!(locs, expected);
        assert!(folder.library_options.unwrap().enable_realtime_monitor);
    }

    /// A new path that is empty or blank is refused, and nothing is written:
    /// upstream's `CreateShortcut` throws on an empty target and
    /// `RemoveContentTypeOverrides` on a blank path, so its options are never
    /// saved (gl-1206). A blank path the stored options already hold is skipped
    /// as upstream skips it, so such a library can still be saved.
    #[tokio::test]
    async fn update_library_options_refuses_a_blank_new_path_and_writes_nothing() {
        let (tmp, mgr) = manager();
        let m1 = media_dir(&tmp, "one");
        let m2 = media_dir(&tmp, "two");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&m1)))
            .await
            .unwrap();
        let folder = tmp.path().join("default").join("Lib");
        let before = mgr.get_virtual_folders().await.unwrap();
        let options_before = std::fs::read(folder.join(OPTIONS_FILE)).unwrap();
        for blank in ["", "  "] {
            let mut new_opts = opts_with_paths(&[m1.clone(), m2.clone(), blank.to_owned()]);
            new_opts.enable_realtime_monitor.toggle();
            let error = mgr
                .update_library_options("Lib", &new_opts)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ServiceError::InvalidInput(_)),
                "{blank:?}: {error:?}"
            );
            assert_eq!(
                mgr.get_virtual_folders().await.unwrap(),
                before,
                "{blank:?}"
            );
            assert_eq!(
                std::fs::read(folder.join(OPTIONS_FILE)).unwrap(),
                options_before,
                "{blank:?}"
            );
            let mut files: Vec<_> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            files.sort();
            assert_eq!(files, ["one.mblink", OPTIONS_FILE], "{blank:?}");
        }

        // A blank path already stored is not new, so it neither fails nor gets a shortcut.
        let stored = opts_with_paths(&[m1.clone(), String::new()]);
        std::fs::write(
            folder.join(OPTIONS_FILE),
            serde_json::to_vec(&stored).unwrap(),
        )
        .unwrap();
        mgr.update_library_options("Lib", &stored).await.unwrap();
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn watch_roots_returns_only_realtime_enabled_library_locations() {
        use crate::library_monitor::WatchRootsSource;
        let (tmp, mgr) = manager();
        let watched = media_dir(&tmp, "watched");
        let unwatched = media_dir(&tmp, "unwatched");
        let mut on = opts_with_paths(std::slice::from_ref(&watched));
        on.enable_realtime_monitor = true;
        mgr.add_virtual_folder("Watched", None, &on).await.unwrap();
        let mut off = opts_with_paths(std::slice::from_ref(&unwatched));
        off.enable_realtime_monitor = false;
        mgr.add_virtual_folder("Silent", None, &off).await.unwrap();

        // Only the realtime-enabled library's locations are watch roots, but
        // both libraries' locations are library locations.
        assert_eq!(mgr.watch_roots().await, vec![watched.clone()]);
        let mut all = mgr.library_locations().await;
        all.sort();
        let mut expected = vec![watched, unwatched];
        expected.sort();
        assert_eq!(all, expected);
    }

    #[tokio::test]
    async fn monitor_restart_applies_saved_options_and_keeps_a_shared_enabled_root() {
        use crate::library_monitor::FerrofinLibraryMonitor;
        use crate::resolvers::FileSystemWatcher;
        use async_trait::async_trait;
        use ferrofin_traits::error::ServiceError;
        use ferrofin_traits::library::LibraryMonitor;
        use std::collections::BTreeSet;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Watcher(Mutex<BTreeSet<String>>);

        #[async_trait]
        impl FileSystemWatcher for Watcher {
            async fn watch(&self, path: &str) -> Result<(), ServiceError> {
                self.0.lock().unwrap().insert(path.to_owned());
                Ok(())
            }

            async fn unwatch(&self, path: &str) -> Result<(), ServiceError> {
                self.0.lock().unwrap().remove(path);
                Ok(())
            }

            async fn unwatch_all(&self) -> Result<(), ServiceError> {
                self.0.lock().unwrap().clear();
                Ok(())
            }
        }

        let (tmp, mgr) = manager();
        let one = media_dir(&tmp, "one");
        let shared = media_dir(&tmp, "shared");
        let mut first = opts_with_paths(&[one.clone(), shared.clone()]);
        first.enable_realtime_monitor = true;
        let mut second = opts_with_paths(std::slice::from_ref(&shared));
        second.enable_realtime_monitor = true;
        mgr.add_virtual_folder("First", None, &first).await.unwrap();
        mgr.add_virtual_folder("Second", None, &second)
            .await
            .unwrap();
        let mgr = Arc::new(mgr);
        let watcher = Arc::new(Watcher::default());
        let monitor = FerrofinLibraryMonitor::new(watcher.clone(), mgr.clone());

        for (enabled, expected) in [
            (true, BTreeSet::from([one.clone(), shared.clone()])),
            (false, BTreeSet::from([shared.clone()])),
            (true, BTreeSet::from([one, shared])),
        ] {
            first.enable_realtime_monitor = enabled;
            mgr.update_library_options("First", &first).await.unwrap();
            monitor.stop().await.unwrap();
            assert!(watcher.0.lock().unwrap().is_empty());
            monitor.start().await.unwrap();
            assert_eq!(*watcher.0.lock().unwrap(), expected);
        }

        first.enable_realtime_monitor = false;
        second.enable_realtime_monitor = false;
        mgr.update_library_options("First", &first).await.unwrap();
        mgr.update_library_options("Second", &second).await.unwrap();
        monitor.stop().await.unwrap();
        monitor.start().await.unwrap();
        assert!(watcher.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_library_options_missing_library_is_not_found() {
        let (_tmp, mgr) = manager();
        assert!(
            mgr.update_library_options("Ghost", &LibraryOptions::default())
                .await
                .is_err()
        );
    }

    /// `FileSystemHelperTests._parentPath`.
    fn child_parent() -> std::path::PathBuf {
        std::env::temp_dir()
            .join("jellyfin-test")
            .join("root")
            .join("default")
    }

    // The `child_path_*` cases are transliterated from upstream
    // `Jellyfin.Controller.Tests/IO/FileSystemHelperTests.cs`.
    #[rstest::rstest]
    #[case("Movies")]
    #[case("My Movies")]
    #[case("..2")]
    #[case("a.b")]
    fn child_path_valid_name_returns_path_inside_parent(#[case] name: &str) {
        assert_eq!(
            super::child_path(&child_parent(), name),
            Some(child_parent().join(name))
        );
    }

    #[rstest::rstest]
    #[case("")]
    #[case("   ")]
    #[case(".")]
    #[case("..")]
    #[case("../..")]
    #[case("../../etc")]
    #[case("Movies/../..")]
    #[case("/var/lib/jellyfin/data")]
    #[case("sub/folder")]
    #[case("with\0null")]
    fn child_path_escaping_name_returns_none(#[case] name: &str) {
        assert_eq!(super::child_path(&child_parent(), name), None);
    }

    #[rstest::rstest]
    #[case("..\\..")]
    #[case("sub\\folder")]
    #[case("C:\\Windows")]
    fn child_path_windows_separator_does_not_escape_parent(#[case] name: &str) {
        // Rejected on Windows; elsewhere a backslash is a legal file-name character.
        let path = super::child_path(&child_parent(), name);
        assert!(path.is_none_or(|p| p.parent() == Some(child_parent().as_path())));
    }

    #[rstest::rstest]
    #[case("...")]
    #[case("Movies.")]
    #[case("Movies ")]
    fn child_path_trailing_dot_or_space_rejected_on_windows(#[case] name: &str) {
        let expected = (!cfg!(windows)).then(|| child_parent().join(name));
        assert_eq!(super::child_path(&child_parent(), name), expected);
    }

    #[test]
    fn child_path_parent_with_trailing_separator_returns_path_inside_parent() {
        let parent = format!("{}{}", child_parent().display(), std::path::MAIN_SEPARATOR);
        // Compare the raw strings, as upstream's Ordinal compare does: `Path`
        // equality is per component and would accept a doubled separator.
        assert_eq!(
            super::child_path(std::path::Path::new(&parent), "Movies")
                .map(std::path::PathBuf::into_os_string),
            Some(child_parent().join("Movies").into_os_string())
        );
    }

    #[tokio::test]
    async fn names_outside_the_root_never_reach_the_filesystem() {
        // Upstream confines every caller-supplied library name with
        // `GetChildPath`. `.`, `..`, absolute and multi-segment names must
        // never reach `remove_dir_all`, a rename or the shortcut/options
        // writers. The root is `{tmp}/default`, so `../victim` is `{tmp}/victim`.
        let (tmp, mgr) = manager();
        let media = media_dir(&tmp, "m");
        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&media)))
            .await
            .unwrap();
        let victim = tmp.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("precious"), b"keep").unwrap();
        let victim_abs = victim.to_string_lossy().into_owned();
        let path_info = MediaPathInfo {
            path: media.clone(),
        };

        for name in [".", "..", "../victim", victim_abs.as_str(), "Lib/.."] {
            let not_found =
                |r: Result<(), ServiceError>| matches!(r, Err(ServiceError::NotFound(_)));
            assert!(
                not_found(mgr.remove_virtual_folder(name).await),
                "remove {name}"
            );
            assert!(
                not_found(mgr.rename_virtual_folder(name, "Stolen").await),
                "rename {name}"
            );
            assert!(
                not_found(mgr.add_media_path(name, &path_info).await),
                "add path {name}"
            );
            assert!(
                not_found(mgr.update_media_path(name, &path_info).await),
                "update path {name}"
            );
            assert!(
                not_found(mgr.remove_media_path(name, &media).await),
                "remove path {name}"
            );
            let options = LibraryOptions::default();
            assert!(
                not_found(mgr.update_library_options(name, &options).await),
                "options {name}"
            );
            // A bad new name is the caller's mistake (`400`), checked first.
            assert!(
                matches!(
                    mgr.rename_virtual_folder("Lib", name).await,
                    Err(ServiceError::InvalidInput(_))
                ),
                "rename to {name}"
            );
        }
        assert!(matches!(
            mgr.remove_virtual_folder("  ").await,
            Err(ServiceError::InvalidInput(_))
        ));

        assert!(victim.join("precious").exists());
        assert!(!victim.join(OPTIONS_FILE).exists());
        let names: Vec<_> = mgr
            .get_virtual_folders()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|f| f.name)
            .collect();
        assert_eq!(names, vec!["Lib".to_owned()]);
    }

    #[tokio::test]
    async fn add_dot_names_dedup_inside_a_root_that_does_not_exist_yet() {
        // A fresh install has no `root/default` until the first library is
        // added, so `default/..` does not resolve and an existence probe alone
        // would let `..` through to `create_dir_all`, writing the library into
        // the root's parent. Upstream's lexical `Directory.Exists` always moves
        // on to `..2`.
        for (name, deduped) in [("..", "..2"), (".", ".2")] {
            let (tmp, mgr) = manager();
            mgr.add_virtual_folder(name, None, &LibraryOptions::default())
                .await
                .unwrap();
            let names: Vec<_> = mgr
                .get_virtual_folders()
                .await
                .unwrap()
                .into_iter()
                .filter_map(|f| f.name)
                .collect();
            assert_eq!(names, vec![deduped.to_owned()], "{name}");
            assert!(!tmp.path().join(OPTIONS_FILE).exists(), "{name}");
            assert!(
                !tmp.path().join("default").join(OPTIONS_FILE).exists(),
                "{name}"
            );
        }
    }

    /// `AddVirtualFolder`'s `GetValidFilename(name.Trim())`: each invalid
    /// character, control characters included, becomes a space.
    #[test]
    fn valid_filename_replaces_invalid_characters_with_spaces() {
        assert_eq!(
            FerrofinVirtualFolderManager::valid_filename("  a/b:c  "),
            "a b c"
        );
        assert_eq!(
            FerrofinVirtualFolderManager::valid_filename("Kids:\tMovies"),
            "Kids  Movies"
        );
        assert_eq!(
            FerrofinVirtualFolderManager::valid_filename("Movies"),
            "Movies"
        );
    }

    #[test]
    fn collection_marker_round_trips_every_variant() {
        for ct in [
            CollectionTypeOptions::movies,
            CollectionTypeOptions::tvshows,
            CollectionTypeOptions::music,
            CollectionTypeOptions::musicvideos,
            CollectionTypeOptions::homevideos,
            CollectionTypeOptions::boxsets,
            CollectionTypeOptions::books,
            CollectionTypeOptions::mixed,
        ] {
            let marker = FerrofinVirtualFolderManager::collection_type_marker(ct);
            assert_eq!(
                FerrofinVirtualFolderManager::parse_collection_marker(&marker.to_uppercase()),
                Some(ct)
            );
        }
        assert_eq!(
            FerrofinVirtualFolderManager::parse_collection_marker("bogus"),
            None
        );
    }

    /// An adopted Jellyfin library: `options.xml` (12.0's shape, with the
    /// elements Ferrofin does not model) is imported once and persisted as
    /// `options.json`; the operator's settings survive.
    #[tokio::test]
    async fn get_virtual_folders_adopts_a_jellyfin_options_xml() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("root").join("default");
        let lib = root.join("Cold TV");
        tokio::fs::create_dir_all(&lib).await.expect("mkdir");
        tokio::fs::write(lib.join("tvshows.collection"), "")
            .await
            .expect("marker");
        tokio::fs::write(lib.join("TV.mblink"), "/media/cold/TV")
            .await
            .expect("mblink");
        tokio::fs::write(
            lib.join("options.xml"),
            r#"<?xml version="1.0" encoding="utf-8"?>
<LibraryOptions xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:xsd="http://www.w3.org/2001/XMLSchema">
  <EnableArchiveMediaFiles>false</EnableArchiveMediaFiles>
  <EnablePhotos>true</EnablePhotos>
  <EnableRealtimeMonitor>true</EnableRealtimeMonitor>
  <EnableInternetProviders>false</EnableInternetProviders>
  <EnableAutomaticSeriesGrouping>false</EnableAutomaticSeriesGrouping>
  <PreferredMetadataLanguage>en</PreferredMetadataLanguage>
  <MetadataCountryCode>US</MetadataCountryCode>
  <PathInfos>
    <MediaPathInfo>
      <Path>/media/cold/TV</Path>
    </MediaPathInfo>
  </PathInfos>
  <TypeOptions>
    <TypeOptions>
      <Type>Series</Type>
      <MetadataFetchers>
        <string>TheTVDB</string>
      </MetadataFetchers>
      <SimilarItemProviders>
        <string>Local Genre/Tag</string>
      </SimilarItemProviders>
      <SimilarItemProviderOrder />
    </TypeOptions>
  </TypeOptions>
</LibraryOptions>"#,
        )
        .await
        .expect("options.xml");
        let mgr = FerrofinVirtualFolderManager::new(root.clone());
        let folders = mgr.get_virtual_folders().await.expect("folders");
        let options = folders[0].library_options.as_ref().expect("options");
        assert!(!options.enable_automatic_series_grouping);
        assert_eq!(options.preferred_metadata_language.as_deref(), Some("en"));
        assert_eq!(options.metadata_country_code.as_deref(), Some("US"));
        assert_eq!(options.path_infos.len(), 1);
        assert_eq!(options.path_infos[0].path, "/media/cold/TV");
        assert!(
            lib.join("options.json").exists(),
            "persisted as JSON for the next read"
        );
        // The second read is the JSON one and agrees.
        let again = mgr.get_virtual_folders().await.expect("folders again");
        assert_eq!(again[0].library_options, folders[0].library_options);
    }

    /// A configuration holding one `ServerConfiguration`, counting its saves.
    #[derive(Default)]
    struct OverrideConfig {
        configuration: std::sync::Mutex<ferrofin_model::configuration::ServerConfiguration>,
        saves: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ferrofin_traits::configuration::ServerConfigurationManager for OverrideConfig {
        fn application_paths(&self) -> Arc<dyn ferrofin_traits::system::ServerApplicationPaths> {
            unreachable!("not needed")
        }
        async fn configuration(
            &self,
        ) -> Result<Arc<ferrofin_model::configuration::ServerConfiguration>, ServiceError> {
            Ok(Arc::new(self.configuration.lock().unwrap().clone()))
        }
        async fn update_configuration(
            &self,
            value: &ferrofin_model::configuration::ServerConfiguration,
        ) -> Result<(), ServiceError> {
            value.clone_into(&mut self.configuration.lock().unwrap());
            self.saves
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        async fn get_branding(
            &self,
        ) -> Result<ferrofin_model::branding::BrandingOptions, ServiceError> {
            unreachable!("not needed")
        }
        async fn update_branding(
            &self,
            _: &ferrofin_model::branding::BrandingOptions,
        ) -> Result<(), ServiceError> {
            unreachable!("not needed")
        }
    }

    /// `CreateShortcut` → `RemoveContentTypeOverrides`: a new library location
    /// (a new library, an added media path, a path an options update adds)
    /// drops the overrides at and below it, and keeps the rest unsaved when
    /// nothing went.
    #[tokio::test]
    async fn a_new_location_drops_the_content_type_overrides_at_and_below_it() {
        use ferrofin_model::dto::NameValuePair;
        let (tmp, mgr) = manager();
        let (one, two, three) = (
            media_dir(&tmp, "one"),
            media_dir(&tmp, "two"),
            media_dir(&tmp, "three"),
        );
        let config = Arc::new(OverrideConfig::default());
        let pair = |name: String| NameValuePair {
            name: Some(name),
            value: Some("movies".to_owned()),
        };
        config.configuration.lock().unwrap().content_types = vec![
            pair(one.clone()),
            pair(format!("{two}/Show")),
            pair(format!("{three}/Film")),
            pair(format!("{one}x")),
        ];
        let mgr = mgr.with_server_configuration(Arc::clone(&config) as _);
        let names = || -> Vec<String> {
            config
                .configuration
                .lock()
                .unwrap()
                .content_types
                .iter()
                .filter_map(|pair| pair.name.clone())
                .collect()
        };

        mgr.add_virtual_folder("Lib", None, &opts_with_paths(std::slice::from_ref(&one)))
            .await
            .unwrap();
        assert_eq!(
            names(),
            vec![
                format!("{two}/Show"),
                format!("{three}/Film"),
                format!("{one}x")
            ]
        );
        mgr.add_media_path("Lib", &MediaPathInfo { path: two.clone() })
            .await
            .unwrap();
        assert_eq!(names(), vec![format!("{three}/Film"), format!("{one}x")]);
        let sibling = format!("{one}x");
        mgr.update_library_options("Lib", &opts_with_paths(&[one, two, three]))
            .await
            .unwrap();
        assert_eq!(
            names(),
            vec![sibling],
            "a sibling is not below the location"
        );
        assert_eq!(config.saves.load(std::sync::atomic::Ordering::Relaxed), 3);

        let other = media_dir(&tmp, "other");
        mgr.add_media_path("Lib", &MediaPathInfo { path: other })
            .await
            .unwrap();
        assert_eq!(
            config.saves.load(std::sync::atomic::Ordering::Relaxed),
            3,
            "nothing dropped, nothing saved"
        );
    }

    /// Dropping an override keeps a configuration save that lands while its
    /// own waits for the save lock.
    #[tokio::test]
    async fn dropping_a_content_type_override_keeps_a_save_committed_first() {
        use ferrofin_traits::configuration::ServerConfigurationManager as _;
        let (tmp, mgr) = manager();
        let config = Arc::new(
            crate::configuration_manager::FerrofinServerConfigurationManager::load(
                crate::app_paths::test_paths(tmp.path()),
            )
            .await
            .expect("load"),
        );
        let mut configuration = config.snapshot();
        configuration.content_types = vec![ferrofin_model::dto::NameValuePair {
            name: Some("/media/one".to_owned()),
            value: Some("movies".to_owned()),
        }];
        config.update_configuration(&configuration).await.unwrap();
        let mgr = mgr.with_server_configuration(Arc::clone(&config) as _);
        config
            .commit_ahead_of(
                mgr.remove_content_type_overrides("/media/one"),
                |configuration| configuration.server_name = "saved first".to_owned(),
            )
            .await
            .unwrap();
        let saved = config.snapshot();
        assert_eq!(saved.content_types, Vec::new());
        assert_eq!(saved.server_name, "saved first");
    }
}
