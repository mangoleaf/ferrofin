// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3.

//! The factory over the real catalog, item store, users and user data of
//! an in-memory database. Visibility, the libraries and the catalog's people,
//! streams and containers are fakes the tests set directly.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use ferrofin_core::smart_list_catalog::FerrofinSmartListCatalog;
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinMediaStreamRepository,
    FerrofinPeopleRepository, FerrofinUserDataManager, FerrofinUserManager,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo};
use ferrofin_model::data::BaseItemKind;
use ferrofin_model::dto::UpdateUserItemDataDto;
use ferrofin_model::entities::{CollectionTypeOptions, MediaStreamType};
use ferrofin_model::entities_media::{MediaStream, VirtualFolderInfo};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::{UserDataManager, UserManager, VirtualFolderManager};
use ferrofin_traits::persistence::ItemPersistenceService;
use ferrofin_traits::smart_lists::{
    CatalogContainer, CatalogPerson, ContainerKind, SmartListCatalog,
};
use ferrofin_traits::stubs::virtual_folders::DisabledVirtualFolderManager;
use rstest::rstest;
use uuid::Uuid;

use super::*;

/// The real catalog, with people, streams and containers the tests set.
pub(crate) struct TestCatalog {
    inner: FerrofinSmartListCatalog,
    pub(crate) people: Mutex<HashMap<Uuid, Vec<CatalogPerson>>>,
    pub(crate) streams: Mutex<HashMap<Uuid, Vec<MediaStream>>>,
    pub(crate) box_sets: Mutex<Vec<CatalogContainer>>,
    pub(crate) playlists: Mutex<Vec<CatalogContainer>>,
    /// How often each read ran, to check that `prepare` is additive.
    calls: Mutex<HashMap<&'static str, usize>>,
}

impl TestCatalog {
    fn count(&self, read: &'static str) {
        *self.calls.lock().expect("calls").entry(read).or_default() += 1;
    }

    fn calls(&self, read: &'static str) -> usize {
        self.calls
            .lock()
            .expect("calls")
            .get(read)
            .copied()
            .unwrap_or_default()
    }
}

#[async_trait]
impl SmartListCatalog for TestCatalog {
    async fn items(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
        self.count("items");
        self.inner.items(ids).await
    }

    async fn provider_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, HashMap<String, String>>, ServiceError> {
        self.count("provider_ids");
        self.inner.provider_ids(ids).await
    }

    async fn people(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<CatalogPerson>>, ServiceError> {
        self.count("people");
        let people = self.people.lock().expect("people");
        Ok(ids
            .iter()
            .filter_map(|id| people.get(id).map(|p| (*id, p.clone())))
            .collect())
    }

    async fn media_streams(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<MediaStream>>, ServiceError> {
        self.count("media_streams");
        let streams = self.streams.lock().expect("streams");
        Ok(ids
            .iter()
            .filter_map(|id| streams.get(id).map(|s| (*id, s.clone())))
            .collect())
    }

    async fn descendants(
        &self,
        ancestor_ids: &[Uuid],
        kind: BaseItemKind,
        exclude_virtual: bool,
    ) -> Result<Vec<(Uuid, BaseItemEntity)>, ServiceError> {
        self.count("descendants");
        self.inner
            .descendants(ancestor_ids, kind, exclude_virtual)
            .await
    }

    async fn containers(&self, kind: ContainerKind) -> Result<Vec<CatalogContainer>, ServiceError> {
        self.count("containers");
        Ok(match kind {
            ContainerKind::BoxSet => self.box_sets.lock().expect("box sets").clone(),
            ContainerKind::Playlist => self.playlists.lock().expect("playlists").clone(),
        })
    }

    async fn alternate_versions(
        &self,
        ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<BaseItemEntity>>, ServiceError> {
        self.count("alternate_versions");
        self.inner.alternate_versions(ids).await
    }
}

/// Every item visible but the hidden ones.
#[derive(Default)]
pub(crate) struct FakeVisibility {
    pub(crate) hidden: Mutex<HashSet<Uuid>>,
}

#[async_trait]
impl ItemVisibility for FakeVisibility {
    async fn visible_ids(
        &self,
        ids: &[Uuid],
        _user: &UserEntity,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let hidden = self.hidden.lock().expect("hidden");
        Ok(ids
            .iter()
            .copied()
            .filter(|id| !hidden.contains(id))
            .collect())
    }
}

/// Libraries the tests set.
#[derive(Default)]
pub(crate) struct FakeFolders(pub(crate) Mutex<Vec<VirtualFolderInfo>>);

#[async_trait]
impl VirtualFolderManager for FakeFolders {
    async fn get_virtual_folders(&self) -> Result<Vec<VirtualFolderInfo>, ServiceError> {
        Ok(self.0.lock().expect("folders").clone())
    }
    async fn add_virtual_folder(
        &self,
        name: &str,
        collection_type: Option<CollectionTypeOptions>,
        options: &LibraryOptions,
    ) -> Result<Option<Uuid>, ServiceError> {
        DisabledVirtualFolderManager
            .add_virtual_folder(name, collection_type, options)
            .await
    }
    async fn remove_virtual_folder(&self, name: &str) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .remove_virtual_folder(name)
            .await
    }
    async fn rename_virtual_folder(&self, name: &str, new_name: &str) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .rename_virtual_folder(name, new_name)
            .await
    }
    async fn add_media_path(&self, name: &str, path: &MediaPathInfo) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .add_media_path(name, path)
            .await
    }
    async fn update_media_path(
        &self,
        name: &str,
        path: &MediaPathInfo,
    ) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .update_media_path(name, path)
            .await
    }
    async fn remove_media_path(&self, name: &str, path: &str) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .remove_media_path(name, path)
            .await
    }
    async fn update_library_options(
        &self,
        name: &str,
        options: &LibraryOptions,
    ) -> Result<(), ServiceError> {
        DisabledVirtualFolderManager
            .update_library_options(name, options)
            .await
    }
}

pub(crate) struct Harness {
    pub(crate) persistence: FerrofinItemPersistenceService,
    pub(crate) users: Arc<FerrofinUserManager>,
    pub(crate) user_data: Arc<FerrofinUserDataManager>,
    pub(crate) catalog: Arc<TestCatalog>,
    pub(crate) visibility: Arc<FakeVisibility>,
    pub(crate) folders: Arc<FakeFolders>,
    pub(crate) services: CatalogServices,
}

impl Harness {
    pub(crate) async fn new() -> Self {
        let db = ferrofin_db::test_support::test_db().await;
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let items = Arc::new(FerrofinItemRepository::new(db.clone(), lookup));
        let catalog = Arc::new(TestCatalog {
            inner: FerrofinSmartListCatalog::new(
                db.clone(),
                items,
                Arc::new(FerrofinPeopleRepository::new(db.clone())),
                Arc::new(FerrofinMediaStreamRepository::new(db.clone())),
            ),
            people: Mutex::default(),
            streams: Mutex::default(),
            box_sets: Mutex::default(),
            playlists: Mutex::default(),
            calls: Mutex::default(),
        });
        let users = Arc::new(FerrofinUserManager::new(db.clone()));
        let user_data = Arc::new(FerrofinUserDataManager::new(
            db.clone(),
            Arc::new(crate::tests::SpecialsWithinSeasons(false)),
        ));
        let visibility = Arc::new(FakeVisibility::default());
        let folders = Arc::new(FakeFolders::default());
        let services = CatalogServices {
            catalog: Arc::clone(&catalog) as Arc<dyn SmartListCatalog>,
            library: Arc::clone(&visibility) as Arc<dyn ItemVisibility>,
            user_data: Arc::clone(&user_data) as Arc<dyn UserDataManager>,
            users: Arc::clone(&users) as Arc<dyn UserManager>,
            virtual_folders: Arc::clone(&folders) as Arc<dyn VirtualFolderManager>,
        };
        Self {
            persistence: FerrofinItemPersistenceService::new(db),
            users,
            user_data,
            catalog,
            visibility,
            folders,
            services,
        }
    }

    pub(crate) async fn user(&self, name: &str) -> Uuid {
        let user = self.users.create_user(name).await.expect("user");
        Uuid::parse_str(&user.id).expect("user id")
    }

    pub(crate) async fn save(&self, row: BaseItemEntity) {
        self.persistence.save_items(&[row]).await.expect("save");
    }

    pub(crate) async fn ancestors(&self, item: Uuid, ancestors: &[Uuid]) {
        self.persistence
            .set_ancestors(item, ancestors)
            .await
            .expect("ancestors");
    }

    pub(crate) async fn play(&self, user: Uuid, item: Uuid, data: UpdateUserItemDataDto) {
        self.user_data
            .save_user_data(user, item, &data)
            .await
            .expect("user data");
    }

    /// Prepares and builds one operand.
    pub(crate) async fn operand(
        &self,
        item: Uuid,
        user: Uuid,
        options: &ExtractionOptions,
    ) -> Operand {
        let mut cache = RefreshCache::new();
        cache
            .prepare(&self.services, &[item], user, options)
            .await
            .expect("prepare");
        cache.operand(item, user, options).expect("operand")
    }
}

pub(crate) fn row(id: Uuid, kind: BaseItemKind, name: &str) -> BaseItemEntity {
    BaseItemEntity {
        id: guid_to_db(id),
        type_: kind.stored_type_name().expect("stored type").to_owned(),
        name: Some(name.to_owned()),
        ..BaseItemEntity::default()
    }
}

pub(crate) fn with(groups: ExtractionGroup) -> ExtractionOptions {
    ExtractionOptions {
        required_groups: groups,
        ..ExtractionOptions::default()
    }
}

pub(crate) fn played() -> UpdateUserItemDataDto {
    UpdateUserItemDataDto {
        played: Some(true),
        ..UpdateUserItemDataDto::default()
    }
}

pub(crate) fn stream(kind: MediaStreamType) -> MediaStream {
    MediaStream {
        stream_type: kind,
        ..MediaStream::default()
    }
}

/// A series with episodes `(season, episode, virtual)`, each linked below
/// the series (and a season row per season) for the descendants read.
async fn seed_series(h: &Harness, episodes: &[(i64, i64, bool)]) -> (Uuid, Vec<Uuid>) {
    let series = Uuid::new_v4();
    h.save(row(series, BaseItemKind::Series, "Andor")).await;
    let mut ids = Vec::new();
    for (season, episode, virtual_item) in episodes {
        let id = Uuid::new_v4();
        h.save(BaseItemEntity {
            series_id: Some(guid_to_db(series)),
            parent_index_number: Some(*season),
            index_number: Some(*episode),
            is_virtual_item: *virtual_item,
            premiere_date: Some(
                Utc.with_ymd_and_hms(2022, 1, u32::try_from(*episode).expect("day"), 0, 0, 0)
                    .single()
                    .expect("date"),
            ),
            ..row(id, BaseItemKind::Episode, &format!("S{season}E{episode}"))
        })
        .await;
        h.ancestors(id, &[series]).await;
        ids.push(id);
    }
    (series, ids)
}

#[tokio::test]
async fn tier_zero_is_always_filled() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(BaseItemEntity {
        community_rating: Some(7.5),
        official_rating: Some("PG-13".into()),
        extra_type: Some(2),
        data: Some(r#"{"Video3DFormat":"HalfSideBySide"}"#.into()),
        ..row(movie, BaseItemKind::Movie, "Alien")
    })
    .await;
    h.persistence
        .save_provider_id(movie, "Imdb", "tt0078748")
        .await
        .expect("provider");
    let operand = h.operand(movie, user, &with(ExtractionGroup::NONE)).await;
    assert_eq!(operand.name, "Alien");
    assert!((operand.community_rating - 7.5).abs() < f32::EPSILON);
    assert_eq!(operand.media_type, "Unknown");
    assert_eq!(operand.item_type, "Movie");
    assert_eq!(operand.official_rating, "PG-13");
    assert_eq!(operand.imdb_id, "tt0078748");
    assert_eq!(operand.tmdb_id, "");
    assert_eq!(operand.extra_type, "Trailer");
    assert!(operand.is_3d);
    // No user-data group: the fallbacks.
    let key = user.simple().to_string();
    assert_eq!(operand.playback_status_by_user[&key], UNPLAYED);
    assert!((operand.rating_by_user[&key] + 1.0).abs() < f64::EPSILON);
    // Groups not asked for stay empty.
    assert!(operand.genres.is_empty() && operand.overview.is_empty());
}

#[rstest]
#[case(BaseItemKind::AudioBook, "Audio")]
#[case(BaseItemKind::Trailer, "Video")]
#[case(BaseItemKind::BoxSet, "Collection")]
#[case(BaseItemKind::Folder, "Folder")]
#[case(BaseItemKind::MusicArtist, "MusicArtist")]
#[tokio::test]
async fn item_type_follows_the_class_switch(#[case] kind: BaseItemKind, #[case] expected: &str) {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let id = Uuid::new_v4();
    h.save(row(id, kind, "x")).await;
    assert_eq!(
        h.operand(id, user, &with(ExtractionGroup::NONE))
            .await
            .item_type,
        expected
    );
}

#[tokio::test]
async fn numbers_come_from_the_kind() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let track = Uuid::new_v4();
    h.save(BaseItemEntity {
        index_number: Some(4),
        parent_index_number: Some(2),
        ..row(track, BaseItemKind::Audio, "Song")
    })
    .await;
    let operand = h.operand(track, user, &with(ExtractionGroup::NONE)).await;
    assert_eq!(
        (operand.track_number, operand.disc_number),
        (Some(4), Some(2))
    );
    assert_eq!(
        (operand.season_number, operand.episode_number),
        (None, None)
    );
}

#[tokio::test]
async fn cheap_groups_read_the_row() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    let created = Utc
        .with_ymd_and_hms(2020, 1, 2, 3, 4, 5)
        .single()
        .expect("date");
    h.save(BaseItemEntity {
        genres: Some("Horror|Sci-Fi".into()),
        tags: Some("classic".into()),
        production_locations: Some("UK|USA".into()),
        overview: Some("In space".into()),
        run_time_ticks: Some(70_200_000_000),
        path: Some("/media/movies/Alien (1979)/Alien.mkv".into()),
        date_created: Some(created),
        premiere_date: Some(created),
        production_year: Some(1979),
        ..row(movie, BaseItemKind::Movie, "Alien")
    })
    .await;
    let options = with(
        ExtractionGroup::ITEM_LISTS
            | ExtractionGroup::TEXT_CONTENT
            | ExtractionGroup::FILE_INFO
            | ExtractionGroup::DATES,
    );
    let operand = h.operand(movie, user, &options).await;
    assert_eq!(operand.genres, ["Horror", "Sci-Fi"]);
    assert_eq!(operand.tags, ["classic"]);
    assert_eq!(operand.production_locations, ["UK", "USA"]);
    assert_eq!(operand.overview, "In space");
    assert!((operand.runtime_minutes - 117.0).abs() < 1e-9);
    assert_eq!(operand.folder_path, "/media/movies/Alien (1979)");
    assert_eq!(operand.file_name, "Alien.mkv");
    #[allow(clippy::cast_precision_loss)]
    let seconds = created.timestamp() as f64;
    assert!((operand.date_created - seconds).abs() < f64::EPSILON);
    assert!((operand.release_date - seconds).abs() < f64::EPSILON);
    assert_eq!(operand.production_year, 1979);
}

#[test]
fn unix_seconds_treats_the_minimum_date_as_unset() {
    let min = Utc
        .with_ymd_and_hms(1, 1, 1, 0, 0, 0)
        .single()
        .expect("date");
    assert!(unix_seconds(Some(min)).abs() < f64::EPSILON);
    assert!(unix_seconds(None).abs() < f64::EPSILON);
    let epoch_plus = Utc
        .with_ymd_and_hms(1970, 1, 1, 0, 1, 0)
        .single()
        .expect("date");
    assert!((unix_seconds(Some(epoch_plus)) - 60.0).abs() < f64::EPSILON);
}

#[test]
fn categorize_people_files_credits_and_dedups_roles() {
    let credit = |name: &str, kind: &str, role: Option<&str>| CatalogPerson {
        name: name.into(),
        person_type: Some(kind.into()),
        role: role.map(str::to_owned),
    };
    let people = categorize_people(&[
        credit("Diego Luna", "Actor", Some(" Cassian ")),
        credit("Diego Luna", "Actor", Some("cassian")),
        credit("Tony Gilroy", "Creator", None),
        credit("Tony Gilroy", "Writer", None),
        credit("Forest Whitaker", "GuestStar", Some("Saw")),
        credit("Nicholas Britell", "Composer", None),
    ]);
    assert_eq!(
        people.all_people,
        [
            "Diego Luna",
            "Tony Gilroy",
            "Forest Whitaker",
            "Nicholas Britell"
        ]
    );
    assert_eq!(people.actors, ["Diego Luna"]);
    assert_eq!(people.actor_roles, ["Cassian", "Saw"]);
    assert_eq!(people.creators, ["Tony Gilroy"]);
    assert_eq!(people.writers, ["Tony Gilroy"]);
    assert_eq!(people.guest_stars, ["Forest Whitaker"]);
    assert_eq!(people.composers, ["Nicholas Britell"]);
}

/// Upstream `MediaStreamHelperAspectRatioTests.GetAspectRatio_ReturnsFirstValidVideoRatioVerbatim`.
#[test]
fn get_aspect_ratio_returns_first_valid_video_ratio_verbatim() {
    let with_ratio = |kind, ratio: &str| MediaStream {
        aspect_ratio: Some(ratio.into()),
        ..stream(kind)
    };
    let streams = [
        with_ratio(MediaStreamType::Audio, "16:9"),
        with_ratio(MediaStreamType::Video, "invalid"),
        with_ratio(MediaStreamType::Video, "2.35:1"),
        with_ratio(MediaStreamType::Video, "16:9"),
    ];
    assert_eq!(aspect_ratio_of(&streams), "2.35:1");
}

/// Upstream `MediaStreamHelperAspectRatioTests.GetAspectRatio_ReturnsEmptyWhenNoVideoHasAValidRatio`.
#[test]
fn get_aspect_ratio_returns_empty_when_no_video_has_a_valid_ratio() {
    let streams = [
        stream(MediaStreamType::Audio),
        stream(MediaStreamType::Video),
    ];
    assert_eq!(aspect_ratio_of(&streams), "");
}

#[rstest]
#[case(&[], "")]
#[case(&[480], "480p")]
#[case(&[481], "720p")]
#[case(&[720, 1080], "1080p")]
#[case(&[1440], "1440p")]
#[case(&[2160], "4K")]
#[case(&[2161], "8K")]
fn resolution_follows_the_tallest_video(#[case] heights: &[i32], #[case] expected: &str) {
    let streams: Vec<MediaStream> = heights
        .iter()
        .map(|h| MediaStream {
            height: Some(*h),
            ..stream(MediaStreamType::Video)
        })
        .collect();
    assert_eq!(resolution_label(&streams), expected);
}

#[tokio::test]
async fn stream_groups_read_languages_and_quality() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    h.catalog.streams.lock().expect("streams").insert(
        movie,
        vec![
            MediaStream {
                codec: Some("hevc".into()),
                profile: Some("Main 10".into()),
                height: Some(2160),
                aspect_ratio: Some("16:9".into()),
                real_frame_rate: Some(23.976),
                ..stream(MediaStreamType::Video)
            },
            MediaStream {
                language: Some("eng".into()),
                is_default: true,
                ..stream(MediaStreamType::Audio)
            },
            MediaStream {
                language: Some("fre".into()),
                codec: Some("ac3".into()),
                channels: Some(6),
                bit_rate: Some(640_000),
                ..stream(MediaStreamType::Audio)
            },
            MediaStream {
                language: Some("ger".into()),
                codec: Some("aac".into()),
                ..stream(MediaStreamType::Audio)
            },
            MediaStream {
                language: Some("eng".into()),
                ..stream(MediaStreamType::Subtitle)
            },
        ],
    );
    let options = with(
        ExtractionGroup::AUDIO_LANGUAGES
            | ExtractionGroup::AUDIO_QUALITY
            | ExtractionGroup::VIDEO_QUALITY,
    );
    let operand = h.operand(movie, user, &options).await;
    assert_eq!(operand.audio_languages, ["eng", "fre", "ger"]);
    assert_eq!(operand.default_audio_languages, ["eng"]);
    assert_eq!(operand.subtitle_languages, ["eng"]);
    // The first audio stream says nothing, so the second is the one read.
    assert_eq!(operand.audio_codec, "AC3");
    assert_eq!(operand.audio_channels, 6);
    assert_eq!(operand.audio_bitrate, 640);
    assert_eq!(operand.resolution, "4K");
    assert_eq!(operand.aspect_ratio, "16:9");
    assert_eq!(operand.framerate, Some(23.976));
    assert_eq!(operand.video_codec, "HEVC");
    assert_eq!(operand.video_profile, "Main 10");
    assert_eq!(operand.video_range, "SDR");
}

#[tokio::test]
async fn series_status_counts_valid_present_episodes() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    // A special, a missing episode and two regular episodes.
    let (series, episodes) = seed_series(
        &h,
        &[(0, 1, false), (1, 1, false), (1, 2, false), (1, 3, true)],
    )
    .await;
    let options = with(ExtractionGroup::USER_DATA);
    let key = user.simple().to_string();
    let status = |o: &Operand| o.playback_status_by_user[&key].clone();

    assert_eq!(status(&h.operand(series, user, &options).await), UNPLAYED);
    // The special does not count.
    h.play(user, episodes[0], played()).await;
    assert_eq!(status(&h.operand(series, user, &options).await), UNPLAYED);
    h.play(user, episodes[1], played()).await;
    assert_eq!(
        status(&h.operand(series, user, &options).await),
        IN_PROGRESS
    );
    // The missing episode does not count either.
    h.play(user, episodes[2], played()).await;
    assert_eq!(status(&h.operand(series, user, &options).await), PLAYED);
}

/// A series expanded into its episodes for a collection keeps the missing
/// ones, as upstream's `GetSeriesEpisodes` sets no `IsVirtualItem`.
#[tokio::test]
async fn a_series_expands_into_its_episodes_missing_ones_included() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (series, episodes) = seed_series(&h, &[(1, 1, false), (1, 2, true)]).await;
    let mut cache = RefreshCache::new();
    let mut found = cache
        .series_episodes(&h.services, series, user)
        .await
        .expect("episodes");
    found.sort();
    let mut expected = episodes;
    expected.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn a_hidden_episode_is_not_counted() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (series, episodes) = seed_series(&h, &[(1, 1, false), (1, 2, false)]).await;
    h.play(user, episodes[0], played()).await;
    h.visibility
        .hidden
        .lock()
        .expect("hidden")
        .insert(episodes[1]);
    let operand = h
        .operand(series, user, &with(ExtractionGroup::USER_DATA))
        .await;
    assert_eq!(
        operand.playback_status_by_user[&user.simple().to_string()],
        PLAYED
    );
}

#[tokio::test]
async fn album_play_count_is_the_least_played_track() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let album = Uuid::new_v4();
    h.save(row(album, BaseItemKind::MusicAlbum, "Blue")).await;
    let mut tracks = Vec::new();
    for n in 0..2 {
        let id = Uuid::new_v4();
        h.save(row(id, BaseItemKind::Audio, &format!("t{n}"))).await;
        h.ancestors(id, &[album]).await;
        tracks.push(id);
    }
    h.play(
        user,
        tracks[0],
        UpdateUserItemDataDto {
            played: Some(true),
            play_count: Some(3),
            last_played_date: Some(
                Utc.with_ymd_and_hms(2024, 5, 1, 0, 0, 0)
                    .single()
                    .expect("d"),
            ),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    let key = user.simple().to_string();
    let operand = h
        .operand(album, user, &with(ExtractionGroup::USER_DATA))
        .await;
    assert_eq!(operand.play_count_by_user[&key], 0);
    assert_eq!(operand.playback_status_by_user[&key], IN_PROGRESS);
    let expected = Utc
        .with_ymd_and_hms(2024, 5, 1, 0, 0, 0)
        .single()
        .expect("d");
    #[allow(clippy::cast_precision_loss)]
    let expected = expected.timestamp() as f64;
    assert!((operand.last_played_date_by_user[&key] - expected).abs() < f64::EPSILON);
}

#[tokio::test]
async fn user_data_covers_every_rule_user_and_fails_on_a_missing_one() {
    let h = Harness::new().await;
    let owner = h.user("ana").await;
    let other = h.user("ben").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    h.play(
        other,
        movie,
        UpdateUserItemDataDto {
            is_favorite: Some(true),
            rating: Some(8.0),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    let mut options = with(ExtractionGroup::USER_DATA);
    options.additional_user_ids = vec![other.to_string(), "not-a-guid".into()];
    let operand = h.operand(movie, owner, &options).await;
    assert!(operand.is_favorite_by_user[&other.simple().to_string()]);
    assert!(!operand.is_favorite_by_user[&owner.simple().to_string()]);
    assert!((operand.rating_by_user[&other.simple().to_string()] - 8.0).abs() < f64::EPSILON);

    let gone = Uuid::new_v4();
    options.additional_user_ids = vec![gone.to_string()];
    let mut cache = RefreshCache::new();
    let error = cache
        .prepare(&h.services, &[movie], owner, &options)
        .await
        .expect_err("missing user");
    assert!(matches!(error, FactoryError::UserNotFound(_)));
    assert!(error.to_string().contains("no longer exists"));
}

#[tokio::test]
async fn next_unwatched_is_the_first_unplayed_regular_episode() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (_, episodes) = seed_series(&h, &[(0, 1, false), (1, 1, false), (1, 2, false)]).await;
    let key = user.simple().to_string();
    let mut options = with(ExtractionGroup::NEXT_UNWATCHED);
    let next = |o: &Operand| o.next_unwatched_by_user[&key];

    assert!(next(&h.operand(episodes[1], user, &options).await));
    assert!(!next(&h.operand(episodes[2], user, &options).await));
    // A special is never the next episode.
    assert!(!next(&h.operand(episodes[0], user, &options).await));
    // A series nobody started has none when unwatched series are left out.
    options.include_unwatched_series = false;
    assert!(!next(&h.operand(episodes[1], user, &options).await));
    h.play(user, episodes[1], played()).await;
    assert!(next(&h.operand(episodes[2], user, &options).await));
}

#[tokio::test]
async fn last_episode_air_date_is_the_latest_present_premiere() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (series, _) = seed_series(&h, &[(1, 1, false), (1, 5, false), (1, 9, true)]).await;
    let operand = h
        .operand(series, user, &with(ExtractionGroup::LAST_EPISODE_AIR_DATE))
        .await;
    let expected = Utc
        .with_ymd_and_hms(2022, 1, 5, 0, 0, 0)
        .single()
        .expect("d");
    #[allow(clippy::cast_precision_loss)]
    let expected = expected.timestamp() as f64;
    assert!((operand.last_episode_air_date - expected).abs() < f64::EPSILON);
}

#[tokio::test]
async fn series_name_comes_from_the_series_row() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (_, episodes) = seed_series(&h, &[(1, 1, false)]).await;
    let operand = h
        .operand(episodes[0], user, &with(ExtractionGroup::SERIES_NAME))
        .await;
    assert_eq!(operand.series_name, "Andor");
}

pub(crate) fn container(name: &str, members: &[Uuid]) -> CatalogContainer {
    CatalogContainer {
        id: Uuid::new_v4(),
        name: name.into(),
        smart_list_id: None,
        owner_user_id: None,
        open_access: false,
        member_ids: members.to_vec(),
    }
}

#[tokio::test]
async fn collections_follow_nesting_to_the_depth_and_leave_out_the_origin() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    let inner = container("Alien films", &[movie]);
    let outer = container("Sci-fi", &[inner.id]);
    let mut own = container("My smart list", &[movie]);
    own.smart_list_id = Some("ABC".into());
    let hidden = container("Hidden", &[movie]);
    h.visibility
        .hidden
        .lock()
        .expect("hidden")
        .insert(hidden.id);
    *h.catalog.box_sets.lock().expect("box sets") = vec![inner.clone(), outer.clone(), own, hidden];

    let mut options = with(ExtractionGroup::COLLECTIONS);
    options.origin = Some(ListOrigin::new("abc", []));
    options.collection_recursion_depth = 0;
    assert_eq!(
        h.operand(movie, user, &options).await.collections,
        ["Alien films"]
    );
    options.collection_recursion_depth = 1;
    assert_eq!(
        h.operand(movie, user, &options).await.collections,
        ["Alien films", "Sci-fi"]
    );
    // By stored id too.
    options.origin = Some(ListOrigin::new("other", [inner.id]));
    assert_eq!(
        h.operand(movie, user, &options).await.collections,
        ["Sci-fi", "My smart list"]
    );
}

#[test]
fn nested_collections_never_loop() {
    let (a, b, item) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let a_members = [b, item];
    let b_members = [a];
    let direct: HashMap<Uuid, &[Uuid]> = HashMap::from([(a, &a_members[..]), (b, &b_members[..])]);
    let members = members_recursive(a, 0, MAX_COLLECTION_DEPTH, &HashSet::new(), &direct);
    assert_eq!(members, HashSet::from([a, b, item]));
}

#[tokio::test]
async fn playlists_need_ownership_or_open_access() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    let mut mine = container("Mine", &[movie]);
    mine.owner_user_id = Some(user);
    let mut open = container("Open", &[movie]);
    open.owner_user_id = Some(Uuid::new_v4());
    open.open_access = true;
    let mut private = container("Private", &[movie]);
    private.owner_user_id = Some(Uuid::new_v4());
    *h.catalog.playlists.lock().expect("playlists") = vec![mine, open, private];
    assert_eq!(
        h.operand(movie, user, &with(ExtractionGroup::PLAYLISTS))
            .await
            .playlists,
        ["Mine", "Open"]
    );
}

#[tokio::test]
async fn libraries_and_parent_values_come_from_the_tree() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (library, series, season, episode) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    h.save(BaseItemEntity {
        path: Some("/media/shows".into()),
        is_folder: true,
        ..row(library, BaseItemKind::CollectionFolder, "Shows")
    })
    .await;
    h.save(BaseItemEntity {
        parent_id: Some(guid_to_db(library)),
        tags: Some("prestige".into()),
        genres: Some("Drama".into()),
        path: Some("/media/shows/Andor".into()),
        is_folder: true,
        ..row(series, BaseItemKind::Series, "Andor")
    })
    .await;
    h.save(BaseItemEntity {
        parent_id: Some(guid_to_db(series)),
        studios: Some("Lucasfilm".into()),
        is_folder: true,
        ..row(season, BaseItemKind::Season, "Season 1")
    })
    .await;
    h.save(BaseItemEntity {
        parent_id: Some(guid_to_db(season)),
        path: Some("/media/shows/Andor/S01E01.mkv".into()),
        ..row(episode, BaseItemKind::Episode, "Kassa")
    })
    .await;
    *h.folders.0.lock().expect("folders") = vec![
        VirtualFolderInfo {
            name: Some("Shows".into()),
            locations: vec!["/media/shows".into()],
            item_id: Some(library.simple().to_string()),
            ..VirtualFolderInfo::default()
        },
        VirtualFolderInfo {
            name: Some("Everything".into()),
            locations: vec!["/MEDIA/".into()],
            ..VirtualFolderInfo::default()
        },
    ];
    h.play(
        user,
        series,
        UpdateUserItemDataDto {
            is_favorite: Some(true),
            ..UpdateUserItemDataDto::default()
        },
    )
    .await;
    let options = with(
        ExtractionGroup::LIBRARY_INFO
            | ExtractionGroup::PARENT_TAGS
            | ExtractionGroup::PARENT_STUDIOS
            | ExtractionGroup::PARENT_GENRES
            | ExtractionGroup::PARENT_FAVORITE,
    );
    let operand = h.operand(episode, user, &options).await;
    assert_eq!(&*operand.library_names, ["Shows", "Everything"]);
    assert_eq!(operand.library_name, "Shows; Everything");
    assert!(operand.parent_tags.contains(&"prestige".to_owned()));
    assert!(operand.parent_studios.contains(&"Lucasfilm".to_owned()));
    assert!(operand.parent_genres.contains(&"Drama".to_owned()));
    assert!(operand.parent_is_favorite_by_user[&user.simple().to_string()]);
}

#[tokio::test]
async fn audio_metadata_is_for_music_kinds_only() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let (song, movie) = (Uuid::new_v4(), Uuid::new_v4());
    h.save(BaseItemEntity {
        album: Some("Blue".into()),
        artists: Some("Joni Mitchell|Joni Mitchell".into()),
        album_artists: Some("Joni Mitchell".into()),
        ..row(song, BaseItemKind::Audio, "River")
    })
    .await;
    h.save(BaseItemEntity {
        album: Some("Soundtrack".into()),
        ..row(movie, BaseItemKind::Movie, "Alien")
    })
    .await;
    let options = with(ExtractionGroup::AUDIO_METADATA);
    let operand = h.operand(song, user, &options).await;
    assert_eq!(operand.album, "Blue");
    assert_eq!(operand.artists, ["Joni Mitchell"]);
    assert_eq!(operand.album_artists, ["Joni Mitchell"]);
    assert_eq!(h.operand(movie, user, &options).await.album, "");
}

#[tokio::test]
async fn people_come_from_the_catalog() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    h.catalog.people.lock().expect("people").insert(
        movie,
        vec![CatalogPerson {
            name: "Ridley Scott".into(),
            person_type: Some("Director".into()),
            role: None,
        }],
    );
    let operand = h.operand(movie, user, &with(ExtractionGroup::PEOPLE)).await;
    assert_eq!(operand.people.directors, ["Ridley Scott"]);
}

/// The second phase loads only what it adds.
#[tokio::test]
async fn prepare_is_additive() {
    let h = Harness::new().await;
    let user = h.user("ana").await;
    let movie = Uuid::new_v4();
    h.save(row(movie, BaseItemKind::Movie, "Alien")).await;
    let mut cache = RefreshCache::new();
    let cheap = with(ExtractionGroup::ITEM_LISTS);
    cache
        .prepare(&h.services, &[movie], user, &cheap)
        .await
        .expect("cheap");
    let full = with(ExtractionGroup::ITEM_LISTS | ExtractionGroup::PEOPLE);
    cache
        .prepare(&h.services, &[movie], user, &full)
        .await
        .expect("full");
    cache
        .prepare(&h.services, &[movie], user, &full)
        .await
        .expect("again");
    assert_eq!(h.catalog.calls("items"), 1);
    assert_eq!(h.catalog.calls("provider_ids"), 1);
    assert_eq!(h.catalog.calls("people"), 1);
    assert!(cache.operand(Uuid::new_v4(), user, &full).is_none());
}

#[test]
fn extraction_groups_combine() {
    let groups = ExtractionGroup::USER_DATA | ExtractionGroup::DATES;
    assert!(!groups.is_expensive());
    assert!((groups | ExtractionGroup::PEOPLE).is_expensive());
    assert!(groups.contains(ExtractionGroup::DATES));
    assert!(!groups.contains(ExtractionGroup::DATES | ExtractionGroup::PEOPLE));
    assert!(groups.intersects(ExtractionGroup::DATES | ExtractionGroup::PEOPLE));
    assert_eq!(ExtractionGroup::PARENT_FAVORITE.bits(), 1 << 21);
}

#[rstest]
#[case(Some("/media/shows/Andor"), "/media/shows", true)]
#[case(Some("/media/shows"), "/media/shows/", true)]
#[case(Some("C:\\Media\\Shows\\x"), "c:/media/shows", true)]
#[case(Some("/media/showsextra"), "/media/shows", false)]
#[case(None, "/media", false)]
fn path_prefix_matches_whole_segments(
    #[case] path: Option<&str>,
    #[case] location: &str,
    #[case] expected: bool,
) {
    assert_eq!(is_path_in_location(path, location), expected);
}

// ---- `DateUtilsTests` (the release date), transliterated ----
//
// The `DateTimeKind` cases have no Rust form: stored dates are UTC.

/// 1970-01-01 to 2000-01-01: 10957 days.
const EPOCH_2000: f64 = 946_684_800.0;

#[test]
fn release_date_utc_date_returns_exact_epoch_seconds() {
    let date = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).single();
    assert_eq!(unix_seconds(date), EPOCH_2000);
}

#[test]
fn release_date_no_premiere_date_returns_zero() {
    assert_eq!(unix_seconds(None), 0.0);
}

#[test]
fn release_date_min_value_is_no_date() {
    let min = Utc.with_ymd_and_hms(1, 1, 1, 0, 0, 0).single();
    assert_eq!(unix_seconds(min), 0.0);
}

#[test]
fn release_date_exact_unix_epoch_returns_zero_same_as_missing_date() {
    let epoch = Utc.with_ymd_and_hms(1970, 1, 1, 0, 0, 0).single();
    assert_eq!(unix_seconds(epoch), 0.0);
    assert_eq!(unix_seconds(epoch), unix_seconds(None));
}

#[test]
fn release_date_pre_epoch_date_returns_negative_seconds() {
    let date = Utc.with_ymd_and_hms(1969, 12, 31, 0, 0, 0).single();
    assert_eq!(unix_seconds(date), -86_400.0);
}

#[test]
fn release_date_sub_second_precision_is_truncated() {
    let date = Utc
        .with_ymd_and_hms(2000, 1, 1, 0, 0, 0)
        .single()
        .map(|d| d + chrono::TimeDelta::milliseconds(999));
    assert_eq!(unix_seconds(date), EPOCH_2000);
}

#[test]
fn release_date_max_value_returns_max_epoch_seconds() {
    // `DateTime.MaxValue`: 9999-12-31T23:59:59.9999999.
    let max = Utc
        .with_ymd_and_hms(9999, 12, 31, 23, 59, 59)
        .single()
        .map(|d| d + chrono::TimeDelta::nanoseconds(999_999_900));
    assert_eq!(unix_seconds(max), 253_402_300_799.0);
}

fn box_set_with(id: Uuid, members: &[Uuid]) -> CatalogContainer {
    CatalogContainer {
        id,
        name: "Box".to_owned(),
        smart_list_id: None,
        owner_user_id: None,
        open_access: false,
        member_ids: members.to_vec(),
    }
}

/// A box set written this drain replaces its snapshot or joins it (seen
/// by every user read so far), drops its children and the membership
/// caches; a removed one leaves them all.
#[test]
fn a_written_box_set_patches_the_drain_snapshot() {
    let (old, new, user, member) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let mut cache = RefreshCache::new();
    cache.on_collection_written(box_set_with(old, &[]));
    assert!(cache.box_sets.is_none(), "an unread snapshot stays unread");
    cache.box_sets = Some(vec![box_set_with(old, &[])]);
    cache.visible_box_sets.insert(user, HashSet::from([old]));
    cache
        .collection_members
        .insert((user, 1), HashMap::from([(old, HashSet::new())]));

    cache.on_collection_written(box_set_with(old, &[member]));
    cache.on_collection_written(box_set_with(new, &[member]));

    let box_sets = cache.box_sets.as_ref().expect("snapshot");
    assert_eq!(box_sets.len(), 2);
    assert_eq!(box_sets[0].member_ids, vec![member]);
    assert_eq!(cache.visible_box_sets[&user], HashSet::from([old, new]));
    assert!(cache.collection_members.is_empty());

    cache.on_container_removed(new);
    assert_eq!(cache.box_sets.as_ref().expect("snapshot").len(), 1);
    assert_eq!(cache.visible_box_sets[&user], HashSet::from([old]));
}
