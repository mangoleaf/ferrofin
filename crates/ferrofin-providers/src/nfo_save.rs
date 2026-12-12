//! Automatic NFO sidecar saving after a metadata or artwork update.
//! Selection follows Jellyfin's ProviderManager and the per-kind NFO savers.

mod mapping;
pub(crate) mod paths;
mod policy;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use ferrofin_db::entities::base_items::{BaseItemEntity, PeopleEntity};
use ferrofin_model::configuration::XbmcMetadataOptions;
use ferrofin_traits::configuration::ServerConfigurationManager;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{
    SelfWrite, SelfWriteGuard, UserDataManager, UserManager, VirtualFolderManager,
};
use ferrofin_traits::localization::LocalizationManager;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{
    ItemPersistenceService, ItemRepository, MediaStreamRepository, PeopleRepository,
};
use ferrofin_traits::providers::ItemUpdateType;
use uuid::Uuid;

use crate::container_types::{MetadataResult, PersonInfo};
use crate::xbmc::{
    config::{NfoConfiguration, NfoConfigurationFile},
    item::{NfoBaseItem, NfoItemKind},
    saver,
};

/// The credit's kind as upstream's saver sees it: the `PersonInfo.Type`
/// `PeopleRepository` read back with `Enum.TryParse<PersonKind>` (case-sensitive,
/// `Unknown` when it does not parse).
fn person_kind(person: &PeopleEntity) -> ferrofin_model::data::PersonKind {
    person.person_type.as_deref().map_or(
        ferrofin_model::data::PersonKind::Unknown,
        ferrofin_model::data::PersonKind::from_stored,
    )
}

type SaveLocks = Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>;

/// The saved `xbmcmetadata` options' file, `{config}/xbmcmetadata.json`.
fn options_path(configuration: &dyn ServerConfigurationManager) -> PathBuf {
    PathBuf::from(
        configuration
            .application_paths()
            .configuration_directory_path(),
    )
    .join("xbmcmetadata.json")
}

/// Whether the Nfo saver is enabled for `row` at `MetadataEdit`: upstream's
/// `isSavingMetadata` (`ProviderManager.GetMetadataSavers(item,
/// libraryOptions).Any()`, `MetadataService.cs:184`), under which "Replace
/// all metadata" skips the local readers (`:803`). With no saver list and
/// local saving off, an existing sidecar does not turn it on (upstream's
/// `ProviderManager.IsSaverEnabledForItem` lets it; owner decision
/// 2026-11-19, gl-1870), so "Replace all metadata" reads that sidecar there.
///
/// `library` is the item's library options and `global` the server-wide
/// options for its kind, as [`NfoSaver`] resolves them.
#[must_use]
pub fn saves_metadata(
    row: &BaseItemEntity,
    library: Option<&ferrofin_model::configuration::LibraryOptions>,
    global: Option<&ferrofin_model::configuration::MetadataOptions>,
) -> bool {
    let (Some(kind), Some(path)) = (policy::kind(row), policy::save_path(row)) else {
        return false;
    };
    policy::enabled(
        library,
        global,
        kind,
        ItemUpdateType::MetadataEdit,
        false,
        &path,
    )
}

/// The registered Nfo saver, using repository interfaces rather than SQL.
/// A per-path lock keeps concurrent edits from interleaving file replacement.
pub struct NfoSaver {
    items: Arc<dyn ItemRepository>,
    persistence: Arc<dyn ItemPersistenceService>,
    people: Arc<dyn PeopleRepository>,
    streams: Arc<dyn MediaStreamRepository>,
    folders: Arc<dyn VirtualFolderManager>,
    configuration: Arc<dyn ServerConfigurationManager>,
    users: Option<(Arc<dyn UserManager>, Arc<dyn UserDataManager>)>,
    localization: Option<Arc<dyn LocalizationManager>>,
    locks: SaveLocks,
    /// Brackets the files written beside the media (`ILibraryMonitor`).
    /// `None` in unit tests.
    self_writes: Option<Arc<dyn SelfWriteGuard>>,
    /// The saved `xbmcmetadata` options as `GetNfoConfiguration()` reads
    /// them, without an await, for the user-data consumer's selection check.
    selection: NfoConfigurationFile,
}

impl NfoSaver {
    /// Creates the saver with the repositories used to serialize a complete item.
    #[must_use]
    pub fn new(
        items: Arc<dyn ItemRepository>,
        persistence: Arc<dyn ItemPersistenceService>,
        people: Arc<dyn PeopleRepository>,
        streams: Arc<dyn MediaStreamRepository>,
        folders: Arc<dyn VirtualFolderManager>,
        configuration: Arc<dyn ServerConfigurationManager>,
    ) -> Self {
        Self {
            selection: NfoConfigurationFile::new(options_path(configuration.as_ref())),
            items,
            persistence,
            people,
            streams,
            folders,
            configuration,
            users: None,
            localization: None,
            locks: Mutex::default(),
            self_writes: None,
        }
    }

    /// Brackets each file this saver writes on `guard`, as upstream does
    /// (`ReportFileSystemChangeBeginning`/`Complete` in `ProviderManager.SaveMetadataAsync`), so the
    /// library monitor takes it for the server's own write. Called once by
    /// the composition root.
    #[must_use]
    pub fn with_self_writes(mut self, guard: Arc<dyn SelfWriteGuard>) -> Self {
        self.self_writes = Some(guard);
        self
    }

    /// Attaches the selected user's playback/favorite data for NFO export.
    #[must_use]
    pub fn with_users(
        mut self,
        users: Arc<dyn UserManager>,
        data: Arc<dyn UserDataManager>,
    ) -> Self {
        self.users = Some((users, data));
        self
    }

    /// Attaches the culture table the `BaseItem.OriginalLanguage` setter
    /// resolves through, so a stored `"English"` is written as `en` — the
    /// value upstream's loaded item (and Ferrofin's DTO) carries.
    #[must_use]
    pub fn with_localization(mut self, localization: Arc<dyn LocalizationManager>) -> Self {
        self.localization = Some(localization);
        self
    }

    /// Writes the selected saver after reading the item's current persisted data.
    ///
    /// # Errors
    /// Returns a repository, configuration or filesystem failure. The provider
    /// manager logs this without undoing the successful metadata edit.
    pub async fn save(&self, item_id: Uuid, update: ItemUpdateType) -> Result<(), ServiceError> {
        let Some(row) = self.items.retrieve_item(item_id).await? else {
            return Ok(());
        };
        self.save_read(item_id, &row, update).await
    }

    /// [`save`](Self::save) for an item whose row the caller has just read
    /// (`read`), so the savers of one save share that read. It only gates:
    /// the row is read again under the file's lock, and that one is written.
    ///
    /// # Errors
    /// As [`save`](Self::save).
    pub async fn save_read(
        &self,
        item_id: Uuid,
        read: &BaseItemEntity,
        update: ItemUpdateType,
    ) -> Result<(), ServiceError> {
        let Some(path) = policy::save_path(read) else {
            return Ok(());
        };
        // `IsSaverEnabledForItem` asks the saver first (`saver.IsEnabledFor(
        // item, updateType)`, `ProviderManager.cs:868`), and no option makes it
        // write what the update type refuses: a scan's `MetadataImport` of
        // anything but a season with its `season.nfo`.
        if policy::kind(read).is_some_and(|kind| policy::update_refused(kind, update, &path)) {
            return Ok(());
        }
        let lock = {
            let mut locks = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            locks.retain(|_, lock| lock.strong_count() > 0);
            let lock = locks
                .get(&path)
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| Arc::new(tokio::sync::Mutex::new(())));
            locks.insert(path.clone(), Arc::downgrade(&lock));
            lock
        };
        let _guard = lock.lock().await;
        // Another editor may have saved while this call waited for the path.
        let Some(row) = self.items.retrieve_item(item_id).await? else {
            return Ok(());
        };
        if policy::save_path(&row).as_ref() != Some(&path) {
            return Err(ServiceError::backend(
                "item path changed while waiting to save NFO",
            ));
        }
        let Some(kind) = policy::kind(&row) else {
            return Ok(());
        };
        // The libraries' snapshot, as upstream's `GetLibraryOptions(item)`
        // reads them from memory (`ProviderManager.cs:804`).
        let folders = self.folders.library_folders().await?;
        let library = ferrofin_model::entities_media::owning_library(
            &folders,
            row.top_parent_id.as_deref(),
            row.path.as_deref(),
        )
        .and_then(|folder| folder.library_options.as_ref());
        let server = self.configuration.configuration().await?;
        let global = crate::library_options::global_metadata_options(
            &server.metadata_options,
            row.type_.rsplit('.').next().unwrap_or_default(),
        );
        let options = self.options().await?;
        if !policy::enabled(
            library,
            global,
            kind,
            update,
            options.save_image_paths_in_nfo,
            &path,
        ) {
            return Ok(());
        }
        self.write_document(item_id, &row, &options, &server.path_substitutions, path)
            .await
    }

    async fn write_document(
        &self,
        item_id: Uuid,
        row: &BaseItemEntity,
        options: &XbmcMetadataOptions,
        substitutions: &[ferrofin_model::configuration::PathSubstitution],
        path: PathBuf,
    ) -> Result<(), ServiceError> {
        let mut result = self
            .metadata(item_id, row, options.save_image_paths_in_nfo)
            .await?;
        if let Some(people) = &mut result.people {
            for person in people {
                if let Some(path) = &mut person.image_url {
                    *path = paths::substitute(path, substitutions);
                }
            }
        }
        let config = NfoConfiguration {
            user_id: options.user_id.clone(),
            release_date_format: options.release_date_format.clone(),
        };
        let xml = self.serialize(item_id, &result, &config).await?;
        let images = if options.save_image_paths_in_nfo {
            self.items.get_image_infos(item_id).await?
        } else {
            Vec::new()
        };
        let streams = if policy::kind(row).is_some_and(NfoItemKind::is_video) {
            self.streams
                .get_media_streams(&ferrofin_traits::persistence::MediaStreamQuery {
                    item_id,
                    ..Default::default()
                })
                .await?
        } else {
            Vec::new()
        };
        let user = self.user_data(item_id, row, options).await?;
        // `BaseNfoSaver` reads the old document through `new StreamReader(fs,
        // Encoding.UTF8)`, so a Latin-1 or UTF-16 NFO merges instead of failing.
        let old = match tokio::fs::read(&path).await {
            Ok(old) => Some(ferrofin_util::stream_extensions::decode_stream_text(old)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(ServiceError::backend(format!(
                    "read NFO {}: {error}",
                    path.display()
                )));
            }
        };
        let xml = saver::complete_document(
            xml,
            saver::DocumentExtras {
                item: &result.item,
                images: &images,
                image_substitutions: substitutions,
                streams: &streams,
                user: user.as_ref(),
                save_images: options.save_image_paths_in_nfo,
                existing: old.as_deref(),
            },
        )?;
        if old.as_deref() == Some(&xml) {
            return Ok(());
        }
        let _write = SelfWrite::begin(self.self_writes.as_ref(), path.to_string_lossy());
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            // A media-folder file: Kodi or a share's other users read it.
            ferrofin_util::file_helper::atomic_write_media(&path, xml.as_bytes())
        })
        .await
        .map_err(|error| ServiceError::backend(error.to_string()))?
        .map_err(|error| ServiceError::backend(format!("write NFO: {error}")))
    }

    async fn options(&self) -> Result<XbmcMetadataOptions, ServiceError> {
        let path = options_path(self.configuration.as_ref());
        match tokio::fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| ServiceError::backend(format!("read NFO options: {error}"))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(XbmcMetadataOptions::default())
            }
            Err(error) => Err(ServiceError::backend(format!("read NFO options: {error}"))),
        }
    }

    async fn metadata(
        &self,
        id: Uuid,
        row: &BaseItemEntity,
        save_images: bool,
    ) -> Result<MetadataResult<NfoBaseItem>, ServiceError> {
        let mut item = mapping::item(row, self.localization.as_deref())
            .ok_or_else(|| ServiceError::backend("unsupported NFO kind"))?;
        for (key, value) in self
            .persistence
            .provider_ids_for_items(&[id])
            .await?
            .remove(&id)
            .unwrap_or_default()
        {
            item.set_provider_id(&key, &value);
        }
        item.locked_fields = self
            .persistence
            .locked_fields_for_items(&[id])
            .await?
            .remove(&id)
            .unwrap_or_default();
        let credits = crate::metadata_merge::stored_people(self.people.as_ref(), id, row).await?;
        let actor_images = if save_images {
            self.actor_primary_images(&credits).await?
        } else {
            HashMap::new()
        };
        let mut people = Vec::new();
        for person in credits {
            let person_id = Uuid::parse_str(&person.id).unwrap_or_default();
            let kind = person_kind(&person);
            let image_url = actor_images.get(&person.name).cloned();
            people.push(PersonInfo {
                id: person_id,
                item_id: id,
                name: person.name,
                role: person.role,
                type_: kind,
                sort_order: person
                    .sort_order
                    .and_then(|order| i32::try_from(order).ok()),
                image_url,
                ..Default::default()
            });
        }
        Ok(MetadataResult {
            item,
            people: Some(people),
            ..Default::default()
        })
    }

    async fn actor_primary_images(
        &self,
        credits: &[PeopleEntity],
    ) -> Result<HashMap<String, String>, ServiceError> {
        use ferrofin_model::data::PersonKind;
        let mut names: Vec<String> = credits
            .iter()
            .filter(|person| {
                !matches!(
                    person_kind(person),
                    PersonKind::Director | PersonKind::Writer
                )
            })
            .map(|person| person.name.clone())
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            return Ok(HashMap::new());
        }
        let resolved = self.people.get_person_item_ids(&names).await?;
        if resolved.len() != names.len() {
            return Err(ServiceError::backend(
                "person identity lookup returned mismatched slots",
            ));
        }
        let mut ids: Vec<Uuid> = resolved.iter().flatten().copied().collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        // Source GetPerson accepts only the exact derived row when it is a
        // Person, even if a credit or another kind has artwork at another id.
        let people: HashSet<Uuid> = self
            .items
            .retrieve_items(&ids)
            .await?
            .into_iter()
            .filter(|row| row.type_.rsplit('.').next() == Some("Person"))
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        let mut images = HashMap::new();
        for id in ids {
            if people.contains(&id)
                && let Some(image) = self
                    .items
                    .get_image_infos(id)
                    .await?
                    .into_iter()
                    .find(|image| image.image_type == ferrofin_model::entities::ImageType::Primary)
            {
                images.insert(id, image.path);
            }
        }
        Ok(names
            .into_iter()
            .zip(resolved)
            .filter_map(|(name, id)| {
                id.and_then(|id| images.get(&id).cloned())
                    .map(|path| (name, path))
            })
            .collect())
    }

    async fn serialize(
        &self,
        id: Uuid,
        result: &MetadataResult<NfoBaseItem>,
        config: &NfoConfiguration,
    ) -> Result<String, ServiceError> {
        use ferrofin_model::data::BaseItemKind;
        if let Some(reason) = saver::release_date_format_error(&result.item, config) {
            return Err(ServiceError::invalid_input(reason));
        }
        Ok(match result.item.kind {
            NfoItemKind::Episode => saver::save_episode(result, config),
            NfoItemKind::Series => saver::save_series(result, config),
            NfoItemKind::Season => saver::save_season(result, config),
            NfoItemKind::MusicAlbum | NfoItemKind::MusicArtist => {
                let album = result.item.kind == NfoItemKind::MusicAlbum;
                let children = self
                    .items
                    .get_item_list(&InternalItemsQuery {
                        parent_id: id,
                        recursive: true,
                        include_item_types: vec![if album {
                            BaseItemKind::Audio
                        } else {
                            BaseItemKind::MusicAlbum
                        }],
                        ..Default::default()
                    })
                    .await?;
                if album {
                    let tracks: Vec<_> = children
                        .into_iter()
                        .map(|track| saver::NfoTrack {
                            disc: track
                                .parent_index_number
                                .and_then(|n| i32::try_from(n).ok()),
                            position: track.index_number.and_then(|n| i32::try_from(n).ok()),
                            title: track.name,
                            run_time_ticks: track.run_time_ticks,
                            sort_name: track.forced_sort_name.or(track.sort_name),
                        })
                        .collect();
                    saver::save_album(result, &tracks, config)
                } else {
                    let albums: Vec<_> = children
                        .into_iter()
                        .map(|album| saver::NfoAlbum {
                            title: album.name,
                            year: album.production_year.and_then(|n| i32::try_from(n).ok()),
                            sort_name: album.forced_sort_name.or(album.sort_name),
                        })
                        .collect();
                    saver::save_artist(result, &albums, config)
                }
            }
            _ => saver::save_movie(result, config),
        })
    }

    async fn user_data(
        &self,
        id: Uuid,
        row: &BaseItemEntity,
        options: &XbmcMetadataOptions,
    ) -> Result<Option<ferrofin_model::dto::UserItemDataDto>, ServiceError> {
        let Some(selected) = options
            .user_id
            .as_deref()
            .filter(|selected| !selected.trim().is_empty())
        else {
            return Ok(None);
        };
        // Source Guid.Parse throws for a malformed nonempty selection. Failing
        // before atomic replacement preserves the existing user export rather
        // than silently replacing it with a document that drops those fields.
        let user = ferrofin_util::guid_extensions::parse_dotnet_guid(selected)
            .ok_or_else(|| ServiceError::invalid_input("invalid NFO UserId selection"))?;
        // Pinned UserManager.GetUserById throws for Guid.Empty, before the
        // folder guard. It is a failing selection, not an unknown user.
        if user.is_nil() {
            return Err(ServiceError::invalid_input("NFO UserId cannot be empty"));
        }
        let Some((users, data)) = &self.users else {
            return Ok(None);
        };
        if users.get_user_by_id(user).await?.is_none() || row.is_folder {
            return Ok(None);
        }
        data.get_user_data_dto(id, user).await
    }
}

#[async_trait::async_trait]
impl ferrofin_traits::library::UserDataSaveListener for NfoSaver {
    async fn user_data_saved(
        &self,
        _user_id: Uuid,
        item_id: Uuid,
        reason: ferrofin_model::entities::UserDataSaveReason,
    ) -> Result<(), ServiceError> {
        use ferrofin_model::entities::UserDataSaveReason;
        // Pinned NfoUserDataSaver observes these three reasons from any user;
        // the writer still exports the configured selected user's data.
        if !matches!(
            reason,
            UserDataSaveReason::PlaybackFinished
                | UserDataSaveReason::TogglePlayed
                | UserDataSaveReason::UpdateUserRating
        ) {
            return Ok(());
        }
        // Read before the first await, as upstream's handler reads
        // `GetNfoConfiguration().UserId`: `notify_saved` runs the rest in a
        // detached task, by when the selection may have changed.
        if self
            .selection
            .current()
            .user_id
            .as_deref()
            .is_none_or(|selected| selected.trim().is_empty())
        {
            return Ok(());
        }
        // Save applies live owning-library saver selection and the source
        // filesystem/local-metadata eligibility before writing Nfo alone.
        self.save(item_id, ItemUpdateType::MetadataDownload).await
    }
}

#[cfg(test)]
mod person_kind_tests {
    use ferrofin_db::entities::base_items::PeopleEntity;
    use ferrofin_model::data::PersonKind;

    /// The saver reads a stored `PersonType` as `PeopleRepository` does:
    /// case-sensitively, an integer as its C# value, anything else `Unknown`.
    #[rstest::rstest]
    #[case(Some("Penciller"), PersonKind::Penciller)]
    #[case(Some("actor"), PersonKind::Unknown)]
    #[case(Some("27"), PersonKind::Unrecognized(27))]
    #[case(None, PersonKind::Unknown)]
    fn stored_person_types_read_like_people_repository(
        #[case] stored: Option<&str>,
        #[case] expected: PersonKind,
    ) {
        let person = PeopleEntity {
            person_type: stored.map(str::to_owned),
            ..PeopleEntity::default()
        };
        assert_eq!(super::person_kind(&person), expected);
    }
}
