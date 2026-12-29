// SPDX-License-Identifier: AGPL-3.0-only
//
// Tests of the port of jellyfin-smartlists-plugin's `SmartListController` (v12.3.1.0),
// Copyright (c) jyourstone and the SmartLists contributors, AGPL-3.0. Upstream ships no tests of
// the controller's actions at this pin; the expected values are the controller's own strings
// and status codes.

use std::sync::Mutex;

use ferrofin_core::FerrofinUserManager;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage};
use ferrofin_traits::stubs::virtual_folders::DisabledVirtualFolderManager;
use rstest::rstest;

use super::super::model::SmartCollectionDto;
use super::super::store::SmartListFileSystem;
use super::*;

/// A plugin manager whose SmartLists plugin is enabled or not.
pub(crate) struct FakePlugins {
    pub(crate) enabled: bool,
}

#[async_trait]
impl PluginManager for FakePlugins {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(Some(PluginDescriptor {
            id,
            enabled: self.enabled,
            ..PluginDescriptor::default()
        }))
    }
    async fn enable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn disable_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn remove_plugin(&self, _id: Uuid) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn get_plugin_configuration(&self, _id: Uuid) -> Result<Vec<u8>, ServiceError> {
        Ok(b"{}".to_vec())
    }
    async fn set_plugin_configuration(
        &self,
        _id: Uuid,
        _config: Vec<u8>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn plugin_image(&self, _id: Uuid) -> Result<Option<PluginImage>, ServiceError> {
        Ok(None)
    }
    async fn get_repositories(&self) -> Result<Vec<RepositoryInfo>, ServiceError> {
        Ok(Vec::new())
    }
    async fn set_repositories(
        &self,
        _repositories: Vec<RepositoryInfo>,
    ) -> Result<(), ServiceError> {
        Ok(())
    }
    async fn list_packages(&self) -> Result<Vec<PackageInfo>, ServiceError> {
        Ok(Vec::new())
    }
}

/// A [`PlaylistWriter`] that records what it was asked, failing the
/// deletes when told to.
#[derive(Default)]
pub(super) struct FakeWriter {
    calls: Mutex<Vec<String>>,
    fail_deletes: bool,
}

impl FakeWriter {
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn record(&self, call: String) {
        self.calls.lock().expect("calls").push(call);
    }

    fn deleted(&self) -> Result<(), ServiceError> {
        if self.fail_deletes {
            Err(ServiceError::backend("playlist delete failed"))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl PlaylistWriter for FakeWriter {
    fn enqueue_refresh(
        &self,
        playlist: SmartPlaylistDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError> {
        self.record(format!("enqueue {operation:?} {}", playlist.common.name));
        Ok(())
    }

    async fn delete(&self, playlist: &SmartPlaylistDto) -> Result<(), ServiceError> {
        self.record(format!(
            "delete {} {}",
            playlist.common.user_id.as_deref().unwrap_or_default(),
            playlist.jellyfin_playlist_id.as_deref().unwrap_or_default()
        ));
        self.deleted()
    }

    async fn delete_all_jellyfin_playlists_for_users(
        &self,
        playlist: &mut SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        self.record(format!("delete all {}", playlist.common.name));
        self.deleted()?;
        // As the real writer: each deleted playlist's id is cleared.
        for mapping in playlist.user_playlists.iter_mut().flatten() {
            mapping.jellyfin_playlist_id = None;
        }
        playlist.jellyfin_playlist_id = None;
        Ok(())
    }

    async fn remove_smart_suffix_from_all_playlists(
        &self,
        playlist: &SmartPlaylistDto,
    ) -> Result<(), ServiceError> {
        self.record(format!("keep {}", playlist.common.name));
        Ok(())
    }
}

#[async_trait]
impl CollectionWriter for FakeWriter {
    fn enqueue_refresh(
        &self,
        collection: SmartCollectionDto,
        operation: RefreshOperation,
    ) -> Result<(), ServiceError> {
        self.record(format!(
            "enqueue collection {operation:?} {}",
            collection.common.name
        ));
        Ok(())
    }

    async fn delete(&self, collection: &mut SmartCollectionDto) -> Result<(), ServiceError> {
        self.record(format!(
            "delete collection {} {}",
            collection.common.name,
            collection
                .jellyfin_collection_id
                .as_deref()
                .unwrap_or_default()
        ));
        self.deleted()?;
        collection.jellyfin_collection_id = None;
        Ok(())
    }

    async fn remove_smart_suffix(
        &self,
        collection: &SmartCollectionDto,
    ) -> Result<(), ServiceError> {
        self.record(format!("keep collection {}", collection.common.name));
        Ok(())
    }
}

pub(super) struct Fixture {
    pub(super) service: SmartListsService,
    pub(super) store: Arc<SmartListStore>,
    pub(super) writer: Arc<FakeWriter>,
    pub(super) users: Arc<FerrofinUserManager>,
    pub(super) refresh: Arc<RefreshRuntime>,
    _harness: crate::smart_lists::factory::tests::Harness,
    _dir: tempfile::TempDir,
}

impl Fixture {
    pub(super) async fn new(enabled: bool) -> Self {
        Self::with_writer(enabled, FakeWriter::default()).await
    }

    async fn with_writer(enabled: bool, writer: FakeWriter) -> Self {
        Self::with_plugins(Arc::new(FakePlugins { enabled }), enabled, writer).await
    }

    /// The fixture over `plugins` (for a stored plugin configuration).
    pub(super) async fn with_plugins(
        plugins: Arc<dyn PluginManager>,
        enabled: bool,
        writer: FakeWriter,
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SmartListStore::new(
            SmartListFileSystem::new(dir.path()).expect("store folders"),
        ));
        let db = ferrofin_db::test_support::test_db().await;
        let users = Arc::new(FerrofinUserManager::new(db.clone()));
        let user_data = Arc::new(ferrofin_core::FerrofinUserDataManager::new(
            db.clone(),
            Arc::new(crate::tests::SpecialsWithinSeasons(false)),
        ));
        let lookup: Arc<dyn ferrofin_traits::persistence::ItemTypeLookup> =
            Arc::new(ferrofin_core::item_type_lookup::ItemTypeLookup::new());
        let library: Arc<dyn LibraryManager> =
            Arc::new(ferrofin_core::FerrofinLibraryManager::new(
                Arc::new(ferrofin_core::FerrofinItemRepository::new(
                    db.clone(),
                    lookup,
                )),
                Arc::new(ferrofin_core::FerrofinItemCountService::new(db.clone())),
                Arc::new(ferrofin_core::FerrofinItemPersistenceService::new(
                    db.clone(),
                )),
                Arc::new(ferrofin_core::FerrofinPeopleRepository::new(db.clone())),
            ));
        let writer = Arc::new(writer);
        let harness = crate::smart_lists::factory::tests::Harness::new().await;
        let (refresh, _, _) =
            crate::smart_lists::refresh::tests::runtime(&harness, &store, enabled);
        let refresh = Arc::new(refresh);
        let service = SmartListsService::new(
            plugins,
            Arc::clone(&store),
            Arc::clone(&users) as Arc<dyn UserManager>,
            user_data,
            library,
            Arc::new(DisabledVirtualFolderManager),
            Arc::clone(&writer) as Arc<dyn PlaylistWriter>,
            Arc::clone(&writer) as Arc<dyn CollectionWriter>,
            Arc::clone(&refresh),
        );
        Self {
            service,
            store,
            writer,
            users,
            refresh,
            _harness: harness,
            _dir: dir,
        }
    }

    /// A user called `name`, in `N` form.
    pub(super) async fn user(&self, name: &str) -> String {
        let user = self.users.create_user(name).await.expect("create user");
        playlists::normalize_user_id(&user.id)
    }

    /// Saves a playlist called `name` for `mappings` (`(user, Jellyfin
    /// playlist)`), returning its id.
    pub(super) fn save(&self, name: &str, mappings: &[(&str, Option<&str>)]) -> Uuid {
        let id = Uuid::new_v4();
        let mut playlist = SmartPlaylistDto::new(name);
        playlist.common.id = Some(id.to_string());
        playlist.user_playlists = Some(
            mappings
                .iter()
                .map(|(user, jellyfin)| UserPlaylistMapping {
                    user_id: (*user).to_owned(),
                    jellyfin_playlist_id: jellyfin.map(str::to_owned),
                })
                .collect(),
        );
        self.store.save_playlist(playlist).expect("save playlist");
        id
    }

    fn save_collection(&self, name: &str) -> Uuid {
        self.save_collection_with(name, None, None)
    }

    /// Saves a collection called `name` owned by `owner`, naming the box
    /// set `box_set`, returning its id.
    pub(super) fn save_collection_with(
        &self,
        name: &str,
        owner: Option<&str>,
        box_set: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut collection = SmartCollectionDto::new(name);
        collection.common.id = Some(id.to_string());
        collection.common.media_types = vec!["Movie".to_owned()];
        collection.common.user_id = owner.map(str::to_owned);
        collection.jellyfin_collection_id = box_set.map(str::to_owned);
        self.store
            .save_collection(collection)
            .expect("save collection");
        id
    }
}

/// A playlist body as the admin page sends it, for `users`.
fn playlist_body(name: &str, users: &[&str]) -> Value {
    json!({
        "Type": "Playlist",
        "Name": name,
        "MediaTypes": ["Movie"],
        "ExpressionSets": [],
        "UserPlaylists": users.iter().map(|u| json!({ "UserId": u })).collect::<Vec<_>>(),
    })
}

fn text(status: u16, message: &str) -> SmartListsReply {
    SmartListsReply::text(status, message)
}

pub(super) fn json_body(reply: &SmartListsReply) -> &Value {
    match &reply.body {
        SmartListsBody::Json(value) => value,
        other => panic!("not a JSON body: {other:?}"),
    }
}

#[tokio::test]
async fn a_disabled_plugin_answers_not_found_on_every_route() {
    let fixture = Fixture::new(false).await;
    let service = &fixture.service;
    let id = Uuid::new_v4().to_string();
    let outcomes = [
        service.ensure_enabled().await.err(),
        service.get_lists(None).await.err(),
        service.get_list(&id).await.err(),
        service.create_list(None, false, None).await.err(),
        service.update_list(&id, json!({}), false, None).await.err(),
        service.delete_list(&id, true).await.err(),
        service.fields().await.err(),
        service.users().await.err(),
        service.current_user(None).await.err(),
        service.libraries().await.err(),
        service.enable_list(&id).await.err(),
        service.disable_list(&id).await.err(),
        service.refresh_list(&id).await.err(),
        service.refresh_all().await.err(),
        service.refresh_direct().await.err(),
        service.refresh_status().await.err(),
        service.refresh_history().await.err(),
        service.ongoing_operations().await.err(),
        service.timer_status().await.err(),
        service.restart_timer().await.err(),
    ];
    for (route, outcome) in outcomes.into_iter().enumerate() {
        assert!(
            matches!(outcome, Some(ServiceError::NotFound(_))),
            "route {route}: {outcome:?}"
        );
    }
    assert_eq!(fixture.writer.calls(), Vec::<String>::new());
}

#[rstest]
#[case::not_a_guid("not-a-guid")]
#[case::too_short("1234")]
#[tokio::test]
async fn a_malformed_id_is_a_bad_request(#[case] id: &str) {
    let fixture = Fixture::new(true).await;
    let service = &fixture.service;
    let invalid = text(400, "Invalid list ID format");
    assert_eq!(service.get_list(id).await.expect("get"), invalid);
    assert_eq!(
        service.delete_list(id, true).await.expect("delete"),
        invalid
    );
    assert_eq!(service.enable_list(id).await.expect("enable"), invalid);
    assert_eq!(service.disable_list(id).await.expect("disable"), invalid);
    let body = playlist_body("Mine", &[Uuid::new_v4().simple().to_string().as_str()]);
    assert_eq!(
        service
            .update_list(id, body, false, None)
            .await
            .expect("update"),
        invalid
    );
}

#[tokio::test]
async fn an_unknown_list_is_not_found() {
    let fixture = Fixture::new(true).await;
    let service = &fixture.service;
    let id = Uuid::new_v4().to_string();
    // `GetSmartList` answers a bare `NotFound()`, the others a string.
    assert_eq!(
        service.get_list(&id).await.expect("get"),
        SmartListsReply::not_found()
    );
    let missing = text(404, "Smart list not found");
    assert_eq!(
        service.delete_list(&id, true).await.expect("delete"),
        missing
    );
    assert_eq!(service.enable_list(&id).await.expect("enable"), missing);
    assert_eq!(service.disable_list(&id).await.expect("disable"), missing);
    let body = playlist_body("Mine", &[Uuid::new_v4().simple().to_string().as_str()]);
    assert_eq!(
        service
            .update_list(&id, body, false, None)
            .await
            .expect("update"),
        missing
    );
}

#[tokio::test]
async fn a_create_without_a_body_is_a_validation_problem() {
    let fixture = Fixture::new(true).await;
    let reply = fixture
        .service
        .create_list(None, false, None)
        .await
        .expect("create");
    assert_eq!(
        reply,
        SmartListsReply::problem(
            400,
            SmartListsProblem::new("Validation Error", "List data is required")
        )
    );
}

#[tokio::test]
async fn a_body_the_converter_refuses_is_a_model_state_problem() {
    let fixture = Fixture::new(true).await;
    let service = &fixture.service;
    let create = service
        .create_list(Some(json!({ "Name": "No type" })), false, None)
        .await
        .expect("create");
    assert_eq!(create.status, 400);
    let SmartListsBody::Validation(errors) = create.body else {
        panic!("not a model state problem: {create:?}");
    };
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].0, "$");

    let id = Uuid::new_v4().to_string();
    let update = service
        .update_list(&id, json!({ "Name": "No type" }), false, None)
        .await
        .expect("update");
    let SmartListsBody::Validation(errors) = update.body else {
        panic!("not a model state problem: {update:?}");
    };
    assert_eq!(
        errors[1],
        ("list".to_owned(), "The list field is required.".to_owned())
    );
}

#[tokio::test]
async fn a_list_the_validator_refuses_is_a_validation_problem() {
    let fixture = Fixture::new(true).await;
    let body = playlist_body("", &[Uuid::new_v4().simple().to_string().as_str()]);
    let reply = fixture
        .service
        .create_list(Some(body), false, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    let SmartListsBody::Problem(problem) = reply.body else {
        panic!("not a problem: {reply:?}");
    };
    assert_eq!(problem.title.as_deref(), Some("Validation Error"));
    assert!(!problem.from_factory);
}

#[tokio::test]
async fn a_playlist_is_created_saved_and_enqueued() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let reply = fixture
        .service
        .create_list(
            Some(playlist_body("Favourites", &[ada.as_str()])),
            false,
            None,
        )
        .await
        .expect("create");
    assert_eq!(reply.status, 201);
    let body = json_body(&reply);
    let id = body["Id"].as_str().expect("id").to_owned();
    assert_eq!(reply.location, Some(format!("/Plugins/SmartLists/{id}")));
    assert_eq!(body["Type"], "Playlist");
    assert_eq!(body["UserPlaylists"], json!([{ "UserId": ada }]));
    assert!(
        body.get("UserId").is_none(),
        "the legacy members are cleared"
    );
    assert!(body["DateCreated"].is_string());
    assert_eq!(body["Order"], json!({ "SortOptions": [] }));

    let saved = fixture
        .store
        .get_playlist(parse_guid(&id).expect("guid"))
        .expect("saved");
    assert_eq!(saved.common.name, "Favourites");
    assert_eq!(fixture.writer.calls(), vec!["enqueue Create Favourites"]);
}

#[tokio::test]
async fn skip_refresh_and_a_disabled_list_are_not_enqueued() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let skipped = fixture
        .service
        .create_list(Some(playlist_body("Skipped", &[ada.as_str()])), true, None)
        .await
        .expect("create");
    assert_eq!(skipped.status, 201);
    let mut disabled = playlist_body("Disabled", &[ada.as_str()]);
    disabled["Enabled"] = json!(false);
    let disabled = fixture
        .service
        .create_list(Some(disabled), false, None)
        .await
        .expect("create");
    assert_eq!(disabled.status, 201);
    assert_eq!(fixture.writer.calls(), Vec::<String>::new());
}

#[tokio::test]
async fn a_legacy_user_id_becomes_the_one_mapping() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let hyphenated = parse_guid(&ada).expect("guid").hyphenated().to_string();
    let body = json!({
        "Type": "Playlist",
        "Name": "Legacy",
        "MediaTypes": ["Movie"],
        "UserId": hyphenated,
    });
    let reply = fixture
        .service
        .create_list(Some(body), true, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 201, "{reply:?}");
    assert_eq!(
        json_body(&reply)["UserPlaylists"],
        json!([{ "UserId": ada }])
    );
}

#[rstest]
#[case::no_users(json!([]), "At least one playlist user is required")]
#[case::not_a_guid(json!([{ "UserId": "ada" }]), "All user IDs must be valid GUIDs")]
#[tokio::test]
async fn a_playlist_without_valid_users_is_refused(#[case] users: Value, #[case] detail: &str) {
    let fixture = Fixture::new(true).await;
    let mut body = playlist_body("Nobody's", &[]);
    body["UserPlaylists"] = users;
    let reply = fixture
        .service
        .create_list(Some(body), false, None)
        .await
        .expect("create");
    assert_eq!(
        reply,
        SmartListsReply::problem(400, SmartListsProblem::new("Validation Error", detail))
    );
    assert_eq!(fixture.store.read_all().playlists.len(), 0);
}

#[tokio::test]
async fn an_all_users_playlist_maps_every_user_by_name() {
    let fixture = Fixture::new(true).await;
    let zoe = fixture.user("zoe").await;
    let ada = fixture.user("Ada").await;
    let mut body = playlist_body("Everyone", &[]);
    body["AllUsers"] = json!(true);
    body["Public"] = json!(true);
    let reply = fixture
        .service
        .create_list(Some(body), true, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 201, "{reply:?}");
    let body = json_body(&reply);
    assert_eq!(
        body["UserPlaylists"],
        json!([{ "UserId": ada }, { "UserId": zoe }])
    );
    assert_eq!(body["Public"], false);
}

#[tokio::test]
async fn an_invalid_regex_rule_is_refused_by_the_validator() {
    // `InputValidator.ValidateSmartList` compiles the pattern first, so the
    // controller's own regex pass never sees one that does not parse.
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let mut body = playlist_body("Regex", &[ada.as_str()]);
    body["ExpressionSets"] = json!([{ "Expressions": [
        { "MemberName": "Name", "Operator": "MatchRegex", "TargetValue": "(unclosed" }
    ] }]);
    let reply = fixture
        .service
        .create_list(Some(body), false, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    let SmartListsBody::Problem(problem) = &reply.body else {
        panic!("not a problem: {reply:?}");
    };
    assert_eq!(problem.title.as_deref(), Some("Validation Error"));
    assert!(
        problem
            .detail
            .as_deref()
            .is_some_and(|d| d.starts_with("Invalid regex pattern: ")),
        "{problem:?}"
    );
    assert_eq!(fixture.store.read_all().playlists.len(), 0);
}

/// A collection body as the admin page sends it.
fn collection_body(name: &str) -> Value {
    json!({ "Type": "Collection", "Name": name, "MediaTypes": ["Movie"], "ExpressionSets": [] })
}

fn problem(reply: &SmartListsReply) -> &SmartListsProblem {
    match &reply.body {
        SmartListsBody::Problem(problem) => problem,
        other => panic!("not a problem: {other:?}"),
    }
}

fn caller(user: &str) -> Uuid {
    Uuid::parse_str(user).expect("user id")
}

/// A created collection is owned by the signed-in caller, stored, and
/// queued for its first refresh.
#[tokio::test]
async fn a_created_collection_is_owned_by_the_caller_and_queued() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let reply = fixture
        .service
        .create_list(Some(collection_body("Box")), false, Some(caller(&ada)))
        .await
        .expect("create");
    assert_eq!(reply.status, 201, "{reply:?}");
    let body = json_body(&reply);
    assert_eq!(body["Type"], "Collection");
    assert_eq!(body["UserId"], ada.as_str());
    assert!(body["DateCreated"].is_string());
    let id = body["Id"].as_str().expect("id");
    assert_eq!(reply.location, Some(format!("/Plugins/SmartLists/{id}")));
    assert_eq!(fixture.store.read_all().collections.len(), 1);
    assert_eq!(
        fixture.writer.calls(),
        vec!["enqueue collection Create Box"]
    );

    // The body's owner wins over the caller's; a skipped refresh queues
    // nothing.
    let bob = fixture.user("bob").await;
    let mut body = collection_body("Other");
    body["UserId"] = json!(caller(&bob).to_string());
    let reply = fixture
        .service
        .create_list(Some(body), true, Some(caller(&ada)))
        .await
        .expect("create");
    assert_eq!(json_body(&reply)["UserId"], bob.as_str());
    assert_eq!(fixture.writer.calls().len(), 1);
}

/// Without an owner a collection is refused: a caller whose account is
/// gone is a `401`, none at all a `400`; the creator stands in for both.
#[tokio::test]
async fn a_collection_without_an_owner_is_refused() {
    let fixture = Fixture::new(true).await;
    let service = &fixture.service;
    let reply = service
        .create_list(Some(collection_body("Box")), false, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    assert_eq!(problem(&reply).detail.as_deref(), Some(OWNER_UNRESOLVABLE));

    let reply = service
        .create_list(Some(collection_body("Box")), false, Some(Uuid::new_v4()))
        .await
        .expect("create");
    assert_eq!(reply.status, 401);
    assert_eq!(
        problem(&reply).title.as_deref(),
        Some("Authentication Error")
    );
    assert_eq!(fixture.store.read_all().collections.len(), 0);

    let ada = fixture.user("ada").await;
    let mut body = collection_body("Box");
    body["CreatedByUserId"] = json!(ada.as_str());
    let reply = service
        .create_list(Some(body), false, None)
        .await
        .expect("create");
    assert_eq!(reply.status, 201);
    assert_eq!(json_body(&reply)["UserId"], ada.as_str());
}

/// A blank name, a name whose folder another collection takes and a bad
/// regex are refused before anything is stored.
#[tokio::test]
async fn a_collection_with_a_bad_name_or_rule_is_refused() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let service = &fixture.service;
    fixture.save_collection_with("Box", Some(&ada), None);
    let mut blank = collection_body("Blank");
    blank["Name"] = json!("  ");
    let reply = service
        .create_list(Some(blank), false, Some(caller(&ada)))
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    let reply = service
        .create_list(Some(collection_body("box")), false, Some(caller(&ada)))
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    assert!(
        problem(&reply)
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("already exists")),
        "{reply:?}"
    );
    let mut regex = collection_body("Regex");
    regex["ExpressionSets"] = json!([{ "Expressions": [
        { "MemberName": "Name", "Operator": "MatchRegex", "TargetValue": "(unclosed" }
    ] }]);
    let reply = service
        .create_list(Some(regex), false, Some(caller(&ada)))
        .await
        .expect("create");
    assert_eq!(reply.status, 400);
    assert_eq!(fixture.store.read_all().collections.len(), 1);
    assert_eq!(fixture.writer.calls(), Vec::<String>::new());
}

/// An update keeps the stored owner and box set and queues an edit; a
/// rename onto another collection's name is refused.
#[tokio::test]
async fn an_update_keeps_the_owner_and_box_set() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save_collection_with("Box", Some(&ada), Some("bbbb"));
    fixture.save_collection_with("Taken", Some(&ada), None);
    let reply = fixture
        .service
        .update_list(&id.to_string(), collection_body("Renamed"), false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 200, "{reply:?}");
    let stored = fixture.store.get_collection(id).expect("stored");
    assert_eq!(stored.common.name, "Renamed");
    assert_eq!(stored.common.user_id.as_deref(), Some(ada.as_str()));
    assert_eq!(stored.jellyfin_collection_id.as_deref(), Some("bbbb"));
    assert_eq!(
        fixture.writer.calls(),
        vec!["enqueue collection Edit Renamed"]
    );

    let reply = fixture
        .service
        .update_list(&id.to_string(), collection_body("TAKEN"), false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 400);
    assert_eq!(
        fixture.store.get_collection(id).expect("kept").common.name,
        "Renamed"
    );
}

/// Disabling through an update deletes the box set; a failed delete keeps
/// its id so it can be retried.
#[rstest]
#[case::deleted(false, None)]
#[case::kept(true, Some("bbbb"))]
#[tokio::test]
async fn disabling_a_collection_through_an_update_deletes_its_box_set(
    #[case] fail_deletes: bool,
    #[case] left: Option<&str>,
) {
    let writer = FakeWriter {
        fail_deletes,
        ..FakeWriter::default()
    };
    let fixture = Fixture::with_writer(true, writer).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save_collection_with("Box", Some(&ada), Some("bbbb"));
    let mut body = collection_body("Box");
    body["Enabled"] = json!(false);
    let reply = fixture
        .service
        .update_list(&id.to_string(), body, false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 200);
    assert_eq!(fixture.writer.calls(), vec!["delete collection Box bbbb"]);
    let stored = fixture.store.get_collection(id).expect("stored");
    assert!(!stored.common.enabled);
    assert_eq!(stored.jellyfin_collection_id.as_deref(), left);
}

/// An update of a collection that is gone, or whose owner and caller are
/// both gone, is refused.
#[tokio::test]
async fn an_update_without_a_collection_or_owner_is_refused() {
    let fixture = Fixture::new(true).await;
    let id = fixture.save_collection_with("Box", Some(&Uuid::new_v4().simple().to_string()), None);
    let reply = fixture
        .service
        .update_list(&id.to_string(), collection_body("Box"), false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 400);
    assert_eq!(problem(&reply).detail.as_deref(), Some(OWNER_UNRESOLVABLE));
}

/// Deleting a collection deletes or keeps its box set, then the list.
#[rstest]
#[case::delete_the_box_set(true, "delete collection Box bbbb")]
#[case::keep_it(false, "keep collection Box")]
#[tokio::test]
async fn a_delete_removes_the_collection(#[case] delete_jellyfin_list: bool, #[case] call: &str) {
    let fixture = Fixture::new(true).await;
    let id = fixture.save_collection_with("Box", None, Some("bbbb"));
    let reply = fixture
        .service
        .delete_list(&id.to_string(), delete_jellyfin_list)
        .await
        .expect("delete");
    assert_eq!(reply, SmartListsReply::no_content());
    assert!(fixture.store.get_collection(id).is_none());
    assert_eq!(fixture.writer.calls(), vec![call]);
}

/// A failed box set delete keeps the collection and is a `500`.
#[tokio::test]
async fn a_failed_box_set_delete_keeps_the_collection() {
    let writer = FakeWriter {
        fail_deletes: true,
        ..FakeWriter::default()
    };
    let fixture = Fixture::with_writer(true, writer).await;
    let id = fixture.save_collection_with("Box", None, Some("bbbb"));
    let reply = fixture
        .service
        .delete_list(&id.to_string(), true)
        .await
        .expect("delete");
    assert_eq!(reply, text(500, "Error deleting smart list"));
    assert!(fixture.store.get_collection(id).is_some());
    let reply = fixture
        .service
        .disable_list(&id.to_string())
        .await
        .expect("disable");
    assert_eq!(reply, text(500, "Error disabling smart list"));
}

/// Enabling a collection queues a refresh; disabling deletes its box set.
#[tokio::test]
async fn a_collection_is_enabled_and_disabled() {
    let fixture = Fixture::new(true).await;
    let id = fixture.save_collection_with("Box", None, Some("bbbb"));
    let reply = fixture
        .service
        .disable_list(&id.to_string())
        .await
        .expect("disable");
    assert_eq!(
        reply,
        SmartListsReply::ok(json!({ "message": "Smart collection 'Box' has been disabled" }))
    );
    let stored = fixture.store.get_collection(id).expect("stored");
    assert!(!stored.common.enabled);
    assert_eq!(stored.jellyfin_collection_id, None);
    let reply = fixture
        .service
        .enable_list(&id.to_string())
        .await
        .expect("enable");
    assert_eq!(
        reply,
        SmartListsReply::ok(json!({ "message": "Smart collection 'Box' has been enabled" }))
    );
    assert!(
        fixture
            .store
            .get_collection(id)
            .expect("stored")
            .common
            .enabled
    );
    assert_eq!(
        fixture.writer.calls(),
        vec![
            "delete collection Box bbbb",
            "enqueue collection Refresh Box"
        ]
    );
    // Reading one works.
    let read = fixture
        .service
        .get_list(&id.to_string())
        .await
        .expect("get");
    assert_eq!(json_body(&read)["Type"], "Collection");
}

#[tokio::test]
async fn the_lists_filter_by_type_ignoring_case() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    fixture.save("Mine", &[(ada.as_str(), None)]);
    fixture.save_collection("Box");
    let names = |reply: SmartListsReply| -> Vec<String> {
        let mut names: Vec<String> = json_body(&reply)
            .as_array()
            .expect("array")
            .iter()
            .map(|l| l["Name"].as_str().expect("name").to_owned())
            .collect();
        names.sort();
        names
    };
    let service = &fixture.service;
    assert_eq!(
        names(service.get_lists(None).await.expect("all")),
        vec!["Box", "Mine"]
    );
    assert_eq!(
        names(
            service
                .get_lists(Some("playlist".to_owned()))
                .await
                .expect("playlists")
        ),
        vec!["Mine"]
    );
    assert_eq!(
        names(
            service
                .get_lists(Some("COLLECTION".to_owned()))
                .await
                .expect("collections")
        ),
        vec!["Box"]
    );
    assert_eq!(
        names(
            service
                .get_lists(Some("Other".to_owned()))
                .await
                .expect("other")
        ),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn an_update_deletes_a_removed_users_playlist_and_keeps_the_rest() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let bob = fixture.user("bob").await;
    let id = fixture.save(
        "Shared",
        &[(ada.as_str(), Some("aaaa")), (bob.as_str(), Some("bbbb"))],
    );
    let mut stored = fixture.store.get_playlist(id).expect("stored");
    let created = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("time");
    stored.common.date_created = Some(JsonDateTime::from_utc(created));
    stored.common.item_count = Some(7);
    stored.common.created_by_user_id = Some(ada.clone());
    fixture.store.save_playlist(stored).expect("save");

    let reply = fixture
        .service
        .update_list(
            &id.to_string(),
            playlist_body("Shared", &[ada.as_str()]),
            false,
            None,
        )
        .await
        .expect("update");
    assert_eq!(reply.status, 200, "{reply:?}");
    let body = json_body(&reply);
    assert_eq!(
        body["UserPlaylists"],
        json!([{ "UserId": ada, "JellyfinPlaylistId": "aaaa" }])
    );
    assert_eq!(body["ItemCount"], 7);
    assert_eq!(body["CreatedByUserId"], json!(ada));
    assert_eq!(
        body["DateCreated"],
        serde_json::to_value(JsonDateTime::from_utc(created)).expect("date")
    );
    assert_eq!(
        fixture.writer.calls(),
        vec![
            format!("delete {bob} bbbb"),
            "enqueue Edit Shared".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_failed_user_delete_does_not_fail_the_update() {
    let writer = FakeWriter {
        fail_deletes: true,
        ..FakeWriter::default()
    };
    let fixture = Fixture::with_writer(true, writer).await;
    let ada = fixture.user("ada").await;
    let bob = fixture.user("bob").await;
    let id = fixture.save(
        "Shared",
        &[(ada.as_str(), Some("aaaa")), (bob.as_str(), Some("bbbb"))],
    );
    let reply = fixture
        .service
        .update_list(
            &id.to_string(),
            playlist_body("Shared", &[ada.as_str()]),
            true,
            None,
        )
        .await
        .expect("update");
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn disabling_through_an_update_deletes_the_jellyfin_playlists() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save("Mine", &[(ada.as_str(), Some("aaaa"))]);
    let mut body = playlist_body("Mine", &[ada.as_str()]);
    body["Enabled"] = json!(false);
    let reply = fixture
        .service
        .update_list(&id.to_string(), body, false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 200);
    assert_eq!(json_body(&reply)["Enabled"], false);
    assert_eq!(fixture.writer.calls(), vec!["delete all Mine"]);
}

/// A playlist edited into a collection: its playlists go, it is stored as
/// a collection under the same id owned by the caller who has it, and its
/// first refresh is queued.
#[tokio::test]
async fn a_playlist_is_converted_to_a_collection() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let bob = fixture.user("bob").await;
    let id = fixture.save(
        "Mine",
        &[(ada.as_str(), Some("aaaa")), (bob.as_str(), None)],
    );
    let reply = fixture
        .service
        .update_list(
            &id.to_string(),
            collection_body("Mine"),
            false,
            Some(caller(&bob)),
        )
        .await
        .expect("update");
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(fixture.store.get_playlist(id).is_none());
    let stored = fixture.store.get_collection(id).expect("converted");
    assert_eq!(stored.common.user_id.as_deref(), Some(bob.as_str()));
    assert_eq!(
        fixture.writer.calls(),
        vec!["delete all Mine", "enqueue collection Create Mine"]
    );
}

/// A playlist whose owner cannot be found is not converted.
#[rstest]
#[case::nobody(
    None,
    "Cannot determine collection owner. The playlist has no associated users and you are not authenticated."
)]
#[case::not_a_guid(Some("someone"), "Collection owner is not a valid user ID.")]
#[case::gone(
    Some("0f8fad5bd9cb469fa16570867728950e"),
    "Collection owner user not found. The user may have been deleted. Please choose a valid owner."
)]
#[tokio::test]
async fn a_playlist_without_an_owner_is_not_converted(
    #[case] owner: Option<&str>,
    #[case] detail: &str,
) {
    let fixture = Fixture::new(true).await;
    let id = fixture.save("Mine", &[]);
    if let Some(owner) = owner {
        let mut playlist = fixture.store.get_playlist(id).expect("stored");
        playlist.common.user_id = Some(owner.to_owned());
        fixture.store.save_playlist(playlist).expect("save");
    }
    let reply = fixture
        .service
        .update_list(&id.to_string(), collection_body("Mine"), false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 400);
    assert_eq!(problem(&reply).title.as_deref(), Some("Conversion Error"));
    assert_eq!(problem(&reply).detail.as_deref(), Some(detail));
    assert!(
        fixture.store.get_playlist(id).is_some(),
        "nothing converted"
    );
    assert_eq!(fixture.writer.calls(), Vec::<String>::new());
}

/// A collection edited into a playlist: its box set goes, and it is
/// stored as a playlist for its owner, queued for its first refresh.
#[tokio::test]
async fn a_collection_is_converted_to_a_playlist() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save_collection_with("Box", Some(&ada), Some("bbbb"));
    let mut body = playlist_body("Box", &[]);
    body.as_object_mut()
        .expect("object")
        .remove("UserPlaylists");
    let reply = fixture
        .service
        .update_list(&id.to_string(), body, false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(fixture.store.get_collection(id).is_none());
    let stored = fixture.store.get_playlist(id).expect("converted");
    let mappings = stored.user_playlists.expect("mappings");
    assert_eq!(mappings.len(), 1);
    assert_eq!(mappings[0].user_id, ada);
    assert_eq!(
        fixture.writer.calls(),
        vec!["delete collection Box bbbb", "enqueue Create Box"]
    );
}

#[rstest]
#[case::delete_the_jellyfin_playlists(true, "delete all Mine")]
#[case::keep_them(false, "keep Mine")]
#[tokio::test]
async fn a_delete_removes_the_list(#[case] delete_jellyfin_list: bool, #[case] call: &str) {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save("Mine", &[(ada.as_str(), Some("aaaa"))]);
    let reply = fixture
        .service
        .delete_list(&id.to_string(), delete_jellyfin_list)
        .await
        .expect("delete");
    assert_eq!(reply, SmartListsReply::no_content());
    assert!(fixture.store.get_playlist(id).is_none());
    assert_eq!(fixture.writer.calls(), vec![call]);
}

#[tokio::test]
async fn a_failed_jellyfin_delete_keeps_the_list_and_is_a_server_error() {
    let writer = FakeWriter {
        fail_deletes: true,
        ..FakeWriter::default()
    };
    let fixture = Fixture::with_writer(true, writer).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save("Mine", &[(ada.as_str(), Some("aaaa"))]);
    let reply = fixture
        .service
        .delete_list(&id.to_string(), true)
        .await
        .expect("delete");
    assert_eq!(reply, text(500, "Error deleting smart list"));
    assert!(fixture.store.get_playlist(id).is_some());
}

#[tokio::test]
async fn enable_and_disable_save_the_flag_and_answer_a_message() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let id = fixture.save("Mine", &[(ada.as_str(), Some("aaaa"))]);
    let disabled = fixture
        .service
        .disable_list(&id.to_string())
        .await
        .expect("disable");
    assert_eq!(
        disabled,
        SmartListsReply::ok(json!({ "message": "Smart playlist 'Mine' has been disabled" }))
    );
    assert!(
        !fixture
            .store
            .get_playlist(id)
            .expect("stored")
            .common
            .enabled
    );
    let enabled = fixture
        .service
        .enable_list(&id.to_string())
        .await
        .expect("enable");
    assert_eq!(
        enabled,
        SmartListsReply::ok(json!({ "message": "Smart playlist 'Mine' has been enabled" }))
    );
    assert!(
        fixture
            .store
            .get_playlist(id)
            .expect("stored")
            .common
            .enabled
    );
    assert_eq!(
        fixture.writer.calls(),
        vec!["delete all Mine", "enqueue Refresh Mine"]
    );
}

/// Disabling a playlist saves it without the ids of the playlists it
/// deleted, by the disable route and by an edit that turns it off alike.
#[tokio::test]
async fn disabling_saves_the_list_without_the_deleted_playlists_ids() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let mapping_ids = |id: Uuid| -> Vec<Option<String>> {
        let stored = fixture.store.get_playlist(id).expect("stored");
        let mut ids: Vec<_> = stored
            .user_playlists
            .iter()
            .flatten()
            .map(|m| m.jellyfin_playlist_id.clone())
            .collect();
        ids.push(stored.jellyfin_playlist_id);
        ids
    };

    let id = fixture.save("Mine", &[(ada.as_str(), Some("aaaa"))]);
    fixture
        .service
        .disable_list(&id.to_string())
        .await
        .expect("disable");
    assert_eq!(mapping_ids(id), vec![None, None]);

    let id = fixture.save("Edited", &[(ada.as_str(), Some("bbbb"))]);
    let mut body = playlist_body("Edited", &[ada.as_str()]);
    body["Enabled"] = json!(false);
    let reply = fixture
        .service
        .update_list(&id.to_string(), body, false, None)
        .await
        .expect("update");
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(mapping_ids(id), vec![None, None]);
}

#[tokio::test]
async fn the_users_are_listed_by_name_with_n_form_ids() {
    let fixture = Fixture::new(true).await;
    let zoe = fixture.user("zoe").await;
    let ada = fixture.user("Ada").await;
    let reply = fixture.service.users().await.expect("users");
    assert_eq!(
        json_body(&reply),
        &json!([{ "Id": ada, "Name": "Ada" }, { "Id": zoe, "Name": "zoe" }])
    );
}

#[tokio::test]
async fn the_current_user_needs_a_signed_in_user() {
    let fixture = Fixture::new(true).await;
    let ada = fixture.user("ada").await;
    let service = &fixture.service;
    assert_eq!(
        service.current_user(None).await.expect("api key"),
        text(400, "Unable to determine current user")
    );
    assert_eq!(
        service
            .current_user(Some(Uuid::nil()))
            .await
            .expect("empty"),
        text(400, "Unable to determine current user")
    );
    assert_eq!(
        service
            .current_user(Some(Uuid::new_v4()))
            .await
            .expect("unknown"),
        text(404, "Current user not found")
    );
    let found = service.current_user(parse_guid(&ada)).await.expect("known");
    assert_eq!(
        found,
        SmartListsReply::ok(json!({ "Id": ada, "Name": "ada" }))
    );
}

#[tokio::test]
async fn the_fields_document_is_the_registrys() {
    let fixture = Fixture::new(true).await;
    assert_eq!(
        fixture.service.fields().await.expect("fields"),
        SmartListsReply::ok(fields::available_fields_for_api())
    );
}

#[tokio::test]
async fn no_libraries_is_an_empty_list() {
    let fixture = Fixture::new(true).await;
    assert_eq!(
        fixture.service.libraries().await.expect("libraries"),
        SmartListsReply::ok(json!([]))
    );
}

#[test]
fn the_libraries_are_ordered_by_name_a_nameless_one_first() {
    let folder =
        |name: Option<&str>, id: &str, kind: Option<CollectionTypeOptions>| VirtualFolderInfo {
            name: name.map(str::to_owned),
            item_id: Some(id.to_owned()),
            collection_type: kind,
            ..VirtualFolderInfo::default()
        };
    let rows = library_rows(vec![
        folder(Some("music"), "3", Some(CollectionTypeOptions::music)),
        folder(Some("Movies"), "2", Some(CollectionTypeOptions::movies)),
        folder(None, "1", None),
    ])
    .expect("rows");
    assert_eq!(
        rows,
        json!([
            { "Id": "1" },
            { "Id": "2", "Name": "Movies", "CollectionType": "movies" },
            { "Id": "3", "Name": "music", "CollectionType": "music" },
        ])
    );
}

#[test]
fn the_user_rows_skip_users_without_an_id() {
    let id = Uuid::new_v4();
    let rows = user_rows([
        ("", "ghost"),
        ("00000000-0000-0000-0000-000000000000", "empty"),
        (&*id.hyphenated().to_string(), "ada"),
    ]);
    assert_eq!(
        rows,
        json!([{ "Id": id.simple().to_string(), "Name": "ada" }])
    );
}

#[test]
fn nulls_are_left_out_at_every_depth() {
    assert_eq!(
        without_nulls(json!({ "A": null, "B": [{ "C": null, "D": 1 }], "E": { "F": null } })),
        json!({ "B": [{ "D": 1 }], "E": {} })
    );
}

#[test]
fn a_missing_order_gets_an_empty_sort_list() {
    let mut list = SmartListCommon::new(SmartListType::Playlist, "Mine");
    default_order(&mut list);
    assert_eq!(
        list.order,
        Some(OrderDto {
            name: None,
            sort_options: Some(Vec::new())
        })
    );
    list.order = Some(OrderDto {
        name: Some("Name Ascending".to_owned()),
        sort_options: None,
    });
    default_order(&mut list);
    assert_eq!(list.order.and_then(|o| o.sort_options), Some(Vec::new()));
}

// ---- The refresh routes ----

/// `{id}/refresh` refuses a malformed id, a missing list and a disabled
/// one, each recorded in the refresh status; an enabled list is queued.
#[tokio::test]
async fn a_single_refresh_is_queued_or_refused_and_recorded() {
    let fixture = Fixture::new(true).await;
    let service = &fixture.service;
    let status = &fixture.refresh.status;
    assert_eq!(
        service.refresh_list("nope").await.expect("refresh"),
        text(400, "Invalid list ID format")
    );
    let entry = status.list_history("nope").expect("recorded");
    assert_eq!(entry.list_name, "List (nope)");
    assert_eq!(
        entry.error_message.as_deref(),
        Some("Invalid list ID format")
    );

    let missing = Uuid::new_v4().to_string();
    assert_eq!(
        service.refresh_list(&missing).await.expect("refresh"),
        text(404, "Smart list not found")
    );
    assert!(status.list_history(&missing).is_some_and(|h| !h.success));

    let user = fixture.user("ana").await;
    let id = fixture.save("Mine", &[(&user, None)]);
    let mut stored = fixture.store.get_playlist(id).expect("stored");
    stored.common.enabled = false;
    fixture.store.save_playlist(stored).expect("save");
    let refused = service
        .refresh_list(&id.to_string())
        .await
        .expect("refresh");
    assert_eq!(refused.status, 400);
    assert_eq!(
        json_body(&refused)["message"],
        "Cannot refresh disabled playlist 'Mine'. Please enable the playlist first."
    );
    assert_eq!(
        status
            .list_history(&id.to_string())
            .and_then(|h| h.error_message),
        Some("Cannot refresh disabled list".to_owned())
    );

    let mut stored = fixture.store.get_playlist(id).expect("stored");
    stored.common.enabled = true;
    fixture.store.save_playlist(stored).expect("save");
    let queued = service
        .refresh_list(&id.to_string())
        .await
        .expect("refresh");
    assert_eq!(queued.status, 200);
    assert_eq!(
        json_body(&queued)["message"],
        "Playlist refresh has been queued. It will be processed in the background."
    );
    assert_eq!(fixture.refresh.queue.queue_count(), 1);
}

/// A collection is queued too; the queue refuses it while collections are
/// an open item.
#[tokio::test]
async fn a_single_collection_refresh_is_queued() {
    let fixture = Fixture::new(true).await;
    let id = fixture.save_collection("Box");
    let reply = fixture
        .service
        .refresh_list(&id.to_string())
        .await
        .expect("refresh");
    assert_eq!(
        json_body(&reply)["message"],
        "Collection refresh has been queued. It will be processed in the background."
    );
    assert_eq!(fixture.refresh.queue.queue_count(), 1);
}

/// `refresh` queues every playlist, `refresh-direct` every list.
#[tokio::test]
async fn refresh_all_queues_every_list() {
    let fixture = Fixture::new(true).await;
    let user = fixture.user("ana").await;
    fixture.save("One", &[(&user, None)]);
    fixture.save_collection("Box");
    let all = fixture.service.refresh_all().await.expect("refresh");
    assert_eq!(
        json_body(&all)["message"],
        "Enqueued 1 playlists for refresh. They will be processed in the background."
    );
    let direct = fixture.service.refresh_direct().await.expect("refresh");
    assert_eq!(
        json_body(&direct)["message"],
        "Enqueued all lists for refresh. They will be processed in the background."
    );
    // The playlist was already waiting.
    assert_eq!(fixture.refresh.queue.queue_count(), 2);
}

/// The status routes answer the status service's state.
#[tokio::test]
async fn the_status_routes_answer_the_refresh_status() {
    let fixture = Fixture::new(true).await;
    let status = &fixture.refresh.status;
    status.record_refused("a", "A", SmartListType::Playlist, "boom");
    status.start_operation(
        "b",
        "B",
        SmartListType::Playlist,
        crate::smart_lists::model::RefreshTriggerType::Scheduled,
        3,
    );
    let all = fixture.service.refresh_status().await.expect("status");
    let body = json_body(&all);
    assert_eq!(body["ongoingOperations"][0]["listId"], "b");
    assert_eq!(body["ongoingOperations"][0]["triggerType"], "Scheduled");
    assert_eq!(body["history"][0]["errorMessage"], "boom");
    assert_eq!(body["statistics"]["failedRefreshes"], 1);
    assert_eq!(body["statistics"]["ongoingOperationsCount"], 1);
    let history = fixture.service.refresh_history().await.expect("history");
    assert_eq!(json_body(&history).as_array().map(Vec::len), Some(1));
    let ongoing = fixture.service.ongoing_operations().await.expect("ongoing");
    assert_eq!(json_body(&ongoing)[0]["totalItems"], 3);
}

/// The timer routes: stopped until started, running after a restart.
#[tokio::test]
async fn the_timer_routes_report_and_restart_the_timer() {
    let fixture = Fixture::new(true).await;
    let stopped = fixture.service.timer_status().await.expect("status");
    let body = json_body(&stopped);
    assert_eq!(body["isRunning"], false);
    assert!(body.get("nextScheduledCheck").is_none());
    assert!(body["currentTime"].is_string());
    let restarted = fixture.service.restart_timer().await.expect("restart");
    let body = json_body(&restarted);
    assert_eq!(body["message"], "Schedule timer restarted successfully");
    assert_eq!(body["isRunning"], true);
    assert!(
        body["nextScheduledCheck"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z'))
    );
    assert!(body.get("currentTime").is_none());
    fixture.refresh.auto.stop();
}

/// A delete waits for the refresh under way.
#[tokio::test]
async fn a_delete_waits_for_the_processing_lock() {
    let fixture = Arc::new(Fixture::new(true).await);
    let user = fixture.user("ana").await;
    let id = fixture.save("Mine", &[(&user, None)]);
    let held = fixture.refresh.queue.acquire_processing_lock().await;
    let deleting = {
        let fixture = Arc::clone(&fixture);
        tokio::spawn(async move { fixture.service.delete_list(&id.to_string(), true).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!deleting.is_finished(), "deleted under the lock");
    assert!(fixture.store.get_playlist(id).is_some());
    drop(held);
    let reply = deleting.await.expect("join").expect("delete");
    assert_eq!(reply.status, 204);
    assert!(fixture.store.get_playlist(id).is_none());
}
