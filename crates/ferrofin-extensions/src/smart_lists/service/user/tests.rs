// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! `UserPageAccessTests` and `RequireUserPageAccessAttributeTests`
//! transliterated, then the user routes. Two attribute cases have no
//! counterpart: `UserApiController_IsBehindTheFilter` reflects over the
//! controller (here every user route calls the check, which the route tests
//! below pin), and `AllowAnonymousAction_IsSkipped` covers an attribute no
//! user route carries.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_model::updates::{PackageInfo, RepositoryInfo};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::plugins::{PluginDescriptor, PluginImage, PluginManager};
use ferrofin_traits::smart_lists_api::{SmartListsApi, SmartListsBody, SmartListsReply};
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::super::SmartListsConfig;
use super::super::super::model::{
    SmartCollectionDto, SmartListType, SmartPlaylistDto, UserPlaylistMapping,
};
use super::super::RefreshOperation;
use super::super::tests::{FakeWriter, Fixture, json_body};
use super::{
    FEATURE_DISABLED_PAGE, USER_PAGE, UserPageAccess, evaluate_access, is_user_in_playlist,
};

// ---- `UserPageAccessTests` ----

const USER_ID: Uuid = Uuid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
const OTHER_ID: Uuid = Uuid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
const ADMIN_ID: Uuid = Uuid::from_u128(0x3333_3333_3333_3333_3333_3333_3333_3333);

fn config(enabled: bool, allowed: &[String]) -> SmartListsConfig {
    SmartListsConfig {
        enable_user_page: enabled,
        allowed_user_page_users: Some(allowed.to_vec()),
        ..SmartListsConfig::default()
    }
}

fn d(id: Uuid) -> String {
    id.hyphenated().to_string()
}

#[test]
fn admin_is_allowed_whatever_the_config() {
    for config in [
        None,
        Some(config(false, &[])),
        Some(config(true, &[d(OTHER_ID)])),
        Some(config(false, &[d(OTHER_ID)])),
    ] {
        assert_eq!(
            evaluate_access(true, ADMIN_ID, config.as_ref()),
            UserPageAccess::Allowed
        );
    }
}

#[test]
fn non_admin_without_config_is_page_disabled() {
    assert_eq!(
        evaluate_access(false, USER_ID, None),
        UserPageAccess::PageDisabled
    );
}

#[test]
fn non_admin_page_disabled_is_page_disabled_even_when_in_allowed_list() {
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&config(false, &[]))),
        UserPageAccess::PageDisabled
    );
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&config(false, &[d(USER_ID)]))),
        UserPageAccess::PageDisabled
    );
}

#[test]
fn non_admin_page_enabled_no_allowed_list_is_allowed() {
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&config(true, &[]))),
        UserPageAccess::Allowed
    );
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&SmartListsConfig::default())),
        UserPageAccess::Allowed
    );
}

#[rstest]
#[case::d("D")]
#[case::n("N")]
fn non_admin_in_allowed_list_is_allowed_whatever_the_id_format(#[case] format: &str) {
    let text = |id: Uuid| {
        if format == "N" {
            id.simple().to_string()
        } else {
            d(id)
        }
    };
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&config(true, &[text(USER_ID)]))),
        UserPageAccess::Allowed
    );
    assert_eq!(
        evaluate_access(
            false,
            USER_ID,
            Some(&config(true, &[text(OTHER_ID), text(USER_ID)]))
        ),
        UserPageAccess::Allowed
    );
}

#[test]
fn non_admin_not_in_allowed_list_is_user_not_allowed() {
    assert_eq!(
        evaluate_access(false, USER_ID, Some(&config(true, &[d(OTHER_ID)]))),
        UserPageAccess::UserNotAllowed
    );
}

#[test]
fn unparseable_allowed_entries_still_restrict_the_list() {
    assert_eq!(
        evaluate_access(
            false,
            USER_ID,
            Some(&config(true, &["not-a-guid".to_owned()]))
        ),
        UserPageAccess::UserNotAllowed
    );
}

#[test]
fn no_identifiable_user_is_a_non_admin_on_no_list() {
    // The nil id is never an administrator, even if the flag says so.
    assert_eq!(
        evaluate_access(true, Uuid::nil(), Some(&config(true, &[]))),
        UserPageAccess::Allowed
    );
    assert_eq!(
        evaluate_access(true, Uuid::nil(), Some(&config(true, &[d(USER_ID)]))),
        UserPageAccess::UserNotAllowed
    );
    assert_eq!(
        evaluate_access(false, Uuid::nil(), Some(&config(false, &[]))),
        UserPageAccess::PageDisabled
    );
}

// ---- `IsUserInPlaylist` ----

#[test]
fn a_playlist_for_every_user_is_no_ones_own() {
    let mut playlist = SmartPlaylistDto::new("All");
    playlist.all_users = true;
    playlist.common.user_id = Some(d(USER_ID));
    assert!(!is_user_in_playlist(&playlist, USER_ID));
}

#[test]
fn a_mapping_or_the_legacy_user_makes_a_playlist_the_users() {
    let mut mapped = SmartPlaylistDto::new("Mapped");
    mapped.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: USER_ID.simple().to_string(),
        jellyfin_playlist_id: None,
    }]);
    assert!(is_user_in_playlist(&mapped, USER_ID));
    assert!(!is_user_in_playlist(&mapped, OTHER_ID));
    let mut legacy = SmartPlaylistDto::new("Legacy");
    legacy.common.user_id = Some(d(USER_ID));
    assert!(is_user_in_playlist(&legacy, USER_ID));
    legacy.common.user_id = Some(String::new());
    assert!(!is_user_in_playlist(&legacy, USER_ID));
}

// ---- `RequireUserPageAccessAttributeTests`, then the routes ----

/// A plugin manager whose stored SmartLists configuration is `config`, or
/// unreadable (`Plugin.Instance` null) for `None`.
struct ConfiguredPlugins {
    config: Option<Value>,
}

#[async_trait]
impl PluginManager for ConfiguredPlugins {
    async fn list_plugins(&self) -> Result<Vec<PluginDescriptor>, ServiceError> {
        Ok(Vec::new())
    }
    async fn get_plugin(&self, id: Uuid) -> Result<Option<PluginDescriptor>, ServiceError> {
        Ok(Some(PluginDescriptor {
            id,
            enabled: true,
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
        match &self.config {
            Some(config) => Ok(serde_json::to_vec(config).expect("json")),
            None => Err(ServiceError::backend("no configuration")),
        }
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

async fn fixture_with(config: Option<Value>) -> Fixture {
    Fixture::with_plugins(
        Arc::new(ConfiguredPlugins { config }),
        true,
        FakeWriter::default(),
    )
    .await
}

/// The page enabled for everyone.
async fn open_fixture() -> Fixture {
    fixture_with(Some(json!({}))).await
}

fn uuid(id: &str) -> Uuid {
    Uuid::parse_str(id).expect("a user id")
}

/// Sets `user`'s administrator and collection-management flags.
async fn grant(fixture: &Fixture, user: &str, admin: bool, collections: bool) {
    let entity = fixture
        .users
        .get_user_by_id(uuid(user))
        .await
        .expect("lookup")
        .expect("the user");
    let mut policy = fixture
        .users
        .get_user_dto(&entity, None)
        .await
        .expect("a DTO")
        .policy
        .expect("a policy");
    policy.is_administrator = admin;
    policy.enable_collection_management = collections;
    fixture
        .users
        .update_policy(uuid(user), &policy)
        .await
        .expect("saved");
}

fn message(status: u16, text: &str) -> SmartListsReply {
    SmartListsReply::json(status, json!({ "message": text }))
}

fn error(status: u16, text: &str) -> SmartListsReply {
    SmartListsReply::json(status, json!({ "error": text }))
}

const DISABLED: &str = "The user page is currently disabled by an administrator. Please contact your administrator for access to SmartLists.";

#[tokio::test]
async fn admin_passes_through() {
    let fixture = fixture_with(None).await;
    let admin = fixture.user("admin").await;
    grant(&fixture, &admin, true, false).await;
    let reply = fixture
        .service
        .user_fields(Some(uuid(&admin)))
        .await
        .expect("reply");
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn no_user_is_unauthorized() {
    let fixture = open_fixture().await;
    for caller in [None, Some(Uuid::nil())] {
        assert_eq!(
            fixture.service.user_fields(caller).await.expect("reply"),
            message(
                401,
                "User not authenticated. Please log in to access SmartLists."
            )
        );
    }
}

#[tokio::test]
async fn non_admin_when_page_disabled_is_forbidden_with_the_disabled_message() {
    let fixture = fixture_with(None).await;
    let user = fixture.user("user").await;
    assert_eq!(
        fixture
            .service
            .user_fields(Some(uuid(&user)))
            .await
            .expect("reply"),
        message(403, DISABLED)
    );
    let off = fixture_with(Some(json!({ "EnableUserPage": false }))).await;
    let user = off.user("user").await;
    assert_eq!(
        off.service
            .user_lists(Some(uuid(&user)))
            .await
            .expect("reply"),
        message(403, DISABLED)
    );
}

/// A stored configuration that does not bind (the plugin manager stores
/// any JSON) closes the page rather than reading as the defaults, which
/// would open it to everyone.
#[tokio::test]
async fn an_unreadable_configuration_keeps_the_page_closed() {
    for stored in [
        json!({ "EnableUserPage": false, "DefaultAutoRefresh": "Sometimes" }),
        json!({ "EnableUserPage": false, "PlaylistNamePrefix": null }),
        json!({ "DefaultAutoRefresh": "Sometimes" }),
    ] {
        let fixture = fixture_with(Some(stored)).await;
        let user = fixture.user("user").await;
        assert_eq!(
            fixture
                .service
                .user_lists(Some(uuid(&user)))
                .await
                .expect("reply"),
            message(403, DISABLED)
        );
    }
}

#[tokio::test]
async fn a_user_off_the_allowed_list_is_forbidden() {
    let fixture = fixture_with(Some(
        json!({ "AllowedUserPageUsers": [OTHER_ID.to_string()] }),
    ))
    .await;
    let user = fixture.user("user").await;
    assert_eq!(
        fixture
            .service
            .user_capabilities(Some(uuid(&user)))
            .await
            .expect("reply"),
        message(
            403,
            "You do not have permission to access the SmartLists user page. Please contact your administrator for access."
        )
    );
}

#[tokio::test]
async fn the_page_is_served_or_the_disabled_page() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let reply = fixture
        .service
        .user_page(Some(uuid(&user)))
        .await
        .expect("reply");
    assert_eq!(reply, SmartListsReply::content("text/html", USER_PAGE));
    assert!(USER_PAGE.contains("<html"));
    let closed = fixture_with(None).await;
    let user = closed.user("user").await;
    for caller in [Some(uuid(&user)), None] {
        assert_eq!(
            closed.service.user_page(caller).await.expect("reply"),
            SmartListsReply::content("text/html; charset=utf-8", FEATURE_DISABLED_PAGE)
        );
    }
    assert!(FEATURE_DISABLED_PAGE.ends_with("</html>"));
}

#[tokio::test]
async fn a_disabled_plugin_answers_not_found_on_every_user_route() {
    let fixture = Fixture::new(false).await;
    let service = &fixture.service;
    let caller = Some(Uuid::new_v4());
    let id = Uuid::new_v4().to_string();
    let outcomes = [
        service.user_page(caller).await.err(),
        service.user_lists(caller).await.err(),
        service.user_get_list(caller, &id).await.err(),
        service.user_create_list(caller, None).await.err(),
        service.user_create_playlist(caller, json!({})).await.err(),
        service.user_fields(caller).await.err(),
        service.user_capabilities(caller).await.err(),
        service.user_refresh_all(caller).await.err(),
        service.user_enable_list(caller, &id).await.err(),
        service.user_disable_list(caller, &id).await.err(),
        service.user_update_list(caller, &id, json!({})).await.err(),
        service.user_delete_list(caller, &id, true).await.err(),
        service.user_refresh_list(caller, &id).await.err(),
    ];
    for outcome in outcomes {
        assert!(
            matches!(outcome, Some(ServiceError::NotFound(_))),
            "{outcome:?}"
        );
    }
}

#[tokio::test]
async fn a_user_lists_their_playlists_and_collections() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    fixture.save("Mine", &[(&user, None)]);
    fixture.save("Theirs", &[(&other, None)]);
    let mut legacy = SmartPlaylistDto::new("Legacy");
    legacy.common.id = Some(Uuid::new_v4().to_string());
    legacy.common.user_id = Some(user.clone());
    fixture.store.save_playlist(legacy).expect("save");
    let mut everyone = SmartPlaylistDto::new("Everyone");
    everyone.common.id = Some(Uuid::new_v4().to_string());
    everyone.all_users = true;
    everyone.user_playlists = Some(vec![UserPlaylistMapping {
        user_id: user.clone(),
        jellyfin_playlist_id: None,
    }]);
    fixture.store.save_playlist(everyone).expect("save");
    fixture.save_collection_with("Owned", Some(&user), None);
    fixture.save_collection_with("Foreign", Some(&other), None);
    let reply = fixture
        .service
        .user_lists(Some(uuid(&user)))
        .await
        .expect("reply");
    let mut names: Vec<&str> = json_body(&reply)
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row["Name"].as_str().expect("a name"))
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Legacy", "Mine", "Owned"]);
}

#[tokio::test]
async fn getting_a_list_checks_the_id_and_the_owner() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    let mine = fixture.save("Mine", &[(&user, None)]);
    let theirs = fixture.save("Theirs", &[(&other, None)]);
    let owned = fixture.save_collection_with("Owned", Some(&user), None);
    let foreign = fixture.save_collection_with("Foreign", Some(&other), None);
    let service = &fixture.service;
    assert_eq!(
        service.user_get_list(caller, "nope").await.expect("reply"),
        message(400, "Invalid list ID format")
    );
    assert_eq!(
        service
            .user_get_list(caller, &Uuid::new_v4().to_string())
            .await
            .expect("reply"),
        message(404, "Smart list not found")
    );
    for id in [theirs, foreign] {
        assert_eq!(
            service
                .user_get_list(caller, &id.to_string())
                .await
                .expect("reply"),
            SmartListsReply::forbid()
        );
    }
    for (id, name) in [(mine, "Mine"), (owned, "Owned")] {
        let reply = service
            .user_get_list(caller, &id.to_string())
            .await
            .expect("reply");
        assert_eq!(json_body(&reply)["Name"], name);
    }
}

#[tokio::test]
async fn a_created_playlist_belongs_to_the_caller_whatever_the_body_says() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let body = json!({
        "Type": "Playlist",
        "Id": "not-kept",
        "Name": "Mine",
        "MediaTypes": ["Movie"],
        "AllUsers": true,
        "UserId": other,
        "FileName": "elsewhere.json",
    });
    let reply = fixture
        .service
        .user_create_list(Some(uuid(&user)), Some(body))
        .await
        .expect("reply");
    assert_eq!(reply.status, 201);
    let created = json_body(&reply);
    let id = created["Id"].as_str().expect("an id");
    assert_ne!(id, "not-kept");
    assert_eq!(
        reply.location.as_deref(),
        Some(format!("/Plugins/SmartLists/User/{id}").as_str())
    );
    assert_eq!(created["AllUsers"], false);
    // The store moves the legacy `UserId` into the mapping (`PlaylistStore.SaveAsync`).
    assert_eq!(created.get("UserId"), None);
    assert_eq!(created["UserPlaylists"], json!([{ "UserId": user }]));
    assert_eq!(created["Order"], json!({ "SortOptions": [] }));
    assert!(created["DateCreated"].is_string());
    let stored = fixture.store.get_playlist(uuid(id)).expect("stored");
    assert_ne!(stored.common.file_name.as_deref(), Some("elsewhere.json"));
    let entries = fixture.refresh.queue.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].operation, RefreshOperation::Create);
    assert_eq!(entries[0].user_id.as_deref(), Some(user.as_str()));
}

#[tokio::test]
async fn creating_a_list_refuses_what_upstream_refuses() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let caller = Some(uuid(&user));
    let service = &fixture.service;
    assert_eq!(
        service.user_create_list(caller, None).await.expect("reply"),
        error(400, "List data is required")
    );
    let unbound = service
        .user_create_list(caller, Some(json!({ "Name": 5 })))
        .await
        .expect("reply");
    assert_eq!(unbound.status, 400);
    assert!(matches!(unbound.body, SmartListsBody::Validation(_)));
    assert_eq!(
        service
            .user_create_list(
                Some(Uuid::new_v4()),
                Some(json!({ "Name": "Ghost", "MediaTypes": ["Movie"] }))
            )
            .await
            .expect("reply"),
        error(400, "User not found")
    );
    assert_eq!(
        service
            .user_create_list(
                caller,
                Some(json!({ "Type": "Collection", "Name": "Box", "MediaTypes": ["Movie"] }))
            )
            .await
            .expect("reply"),
        error(403, "You do not have permission to create collections")
    );
    let blank = service
        .user_create_list(caller, Some(json!({ "Name": "", "MediaTypes": ["Movie"] })))
        .await
        .expect("reply");
    assert_eq!(blank.status, 400);
    assert_eq!(fixture.refresh.queue.queue_count(), 0);
}

#[tokio::test]
async fn a_user_with_the_permission_creates_a_collection_they_own() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    grant(&fixture, &user, false, true).await;
    let caller = Some(uuid(&user));
    let reply = fixture
        .service
        .user_create_list(
            caller,
            Some(json!({
                "Type": "Collection",
                "Name": "Box",
                "MediaTypes": ["Movie"],
                "MaxPlayTimeMinutes": 30,
            })),
        )
        .await
        .expect("reply");
    assert_eq!(reply.status, 201);
    let created = json_body(&reply);
    assert_eq!(created["Type"], "Collection");
    assert_eq!(created["UserId"], user.as_str());
    let id = uuid(created["Id"].as_str().expect("an id"));
    let stored = fixture.store.get_collection(id).expect("a collection");
    assert_eq!(
        stored.common.max_play_time_minutes,
        SmartCollectionDto::new("").common.max_play_time_minutes
    );
    {
        let entries = fixture.refresh.queue.entries();
        assert_eq!(entries[0].list_type, SmartListType::Collection);
        assert_eq!(entries[0].user_id.as_deref(), Some(user.as_str()));
    }
    // A second one of the same name collides.
    let again = fixture
        .service
        .user_create_list(
            caller,
            Some(json!({ "Type": "Collection", "Name": "box", "MediaTypes": ["Movie"] })),
        )
        .await
        .expect("reply");
    assert_eq!(again.status, 400);
    assert!(matches!(again.body, SmartListsBody::Problem(_)));
}

#[tokio::test]
async fn the_simple_form_creates_a_playlist() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let caller = Some(uuid(&user));
    let reply = fixture
        .service
        .user_create_playlist(
            caller,
            json!({
                "name": "Simple",
                "mediaTypes": ["Movie"],
                "rules": [
                    { "rules": [{ "field": "Name", "operator": "Contains", "value": "a" }] },
                    { "rules": [] },
                    { "rules": [{ "field": "IsPlayed", "operator": "Equal" }] },
                ],
            }),
        )
        .await
        .expect("reply");
    assert_eq!(reply.status, 201);
    let created = json_body(&reply);
    assert_eq!(created["Enabled"], true);
    assert_eq!(created["MaxItems"], 0);
    assert_eq!(created["MaxPlayTimeMinutes"], 0);
    assert_eq!(created["Public"], false);
    assert_eq!(created["UserPlaylists"], json!([{ "UserId": user }]));
    let sets = created["ExpressionSets"].as_array().expect("sets");
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[1]["Expressions"][0]["TargetValue"], "");
    assert_eq!(fixture.refresh.queue.queue_count(), 1);
}

#[rstest]
#[case::no_name(json!({ "MediaTypes": ["Movie"] }), "Name")]
#[case::null_media(json!({ "Name": "x", "MediaTypes": null }), "MediaTypes")]
#[case::no_field(json!({ "Name": "x", "MediaTypes": ["Movie"], "Rules": [{ "Rules": [{ "Operator": "Equal" }] }] }), "Rules[0].Rules[0].Field")]
#[case::not_an_object(json!([]), "$")]
#[tokio::test]
async fn the_simple_form_binds_as_mvc_does(#[case] body: Value, #[case] key: &str) {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let reply = fixture
        .service
        .user_create_playlist(Some(uuid(&user)), body)
        .await
        .expect("reply");
    assert_eq!(reply.status, 400);
    let SmartListsBody::Validation(errors) = reply.body else {
        panic!("not model state: {reply:?}");
    };
    assert!(errors.iter().any(|(k, _)| k == key), "{errors:?}");
}

#[rstest]
#[case::no_types(json!({ "Name": "x", "MediaTypes": [] }), "At least one media type must be selected")]
#[case::too_many(json!({ "Name": "x", "MediaTypes": vec!["Movie"; 51] }), "Cannot select more than 50 media types")]
// `ValidateName` runs first, so a blank name never reaches "Playlist name is required".
#[case::blank(json!({ "Name": "  ", "MediaTypes": ["Movie"] }), "List name cannot be empty")]
#[tokio::test]
async fn the_simple_form_refuses_what_upstream_refuses(#[case] body: Value, #[case] text: &str) {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    assert_eq!(
        fixture
            .service
            .user_create_playlist(Some(uuid(&user)), body)
            .await
            .expect("reply"),
        error(400, text)
    );
    assert_eq!(
        fixture
            .service
            .user_create_playlist(
                Some(Uuid::new_v4()),
                json!({ "Name": "x", "MediaTypes": ["Movie"] })
            )
            .await
            .expect("reply"),
        error(400, "User not found")
    );
}

#[tokio::test]
async fn capabilities_follow_the_collection_permission() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let caller = Some(uuid(&user));
    let capabilities = |reply: SmartListsReply| json_body(&reply).clone();
    assert_eq!(
        capabilities(
            fixture
                .service
                .user_capabilities(caller)
                .await
                .expect("reply")
        ),
        json!({ "CanCreatePlaylists": true, "CanCreateCollections": false })
    );
    grant(&fixture, &user, false, true).await;
    assert_eq!(
        capabilities(
            fixture
                .service
                .user_capabilities(caller)
                .await
                .expect("reply")
        ),
        json!({ "CanCreatePlaylists": true, "CanCreateCollections": true })
    );
    grant(&fixture, &user, true, false).await;
    assert_eq!(
        capabilities(
            fixture
                .service
                .user_capabilities(caller)
                .await
                .expect("reply")
        ),
        json!({ "CanCreatePlaylists": true, "CanCreateCollections": true })
    );
}

#[tokio::test]
async fn refreshing_every_list_queues_the_callers() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    assert_eq!(
        fixture
            .service
            .user_refresh_all(caller)
            .await
            .expect("reply"),
        SmartListsReply::ok(json!({ "message": "No lists found for the current user." }))
    );
    fixture.save("Mine", &[(&user, None)]);
    fixture.save("Theirs", &[(&other, None)]);
    fixture.save_collection_with("Owned", Some(&user), None);
    assert_eq!(
        fixture
            .service
            .user_refresh_all(caller)
            .await
            .expect("reply"),
        SmartListsReply::ok(json!({
            "message": "Queued 2 list(s) for refresh. They will be processed in the background.",
            "queuedCount": 2,
        }))
    );
    let entries = fixture.refresh.queue.entries();
    assert!(
        entries
            .iter()
            .all(|e| e.operation == RefreshOperation::Refresh
                && e.user_id.as_deref() == Some(user.as_str()))
    );
}

#[tokio::test]
async fn list_actions_check_the_owner_and_the_permission() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    let theirs = fixture.save("Theirs", &[(&other, None)]).to_string();
    let owned = fixture
        .save_collection_with("Owned", Some(&user), None)
        .to_string();
    let service = &fixture.service;
    for action in 0..3 {
        let run = |id: String| async move {
            match action {
                0 => service.user_enable_list(caller, &id).await,
                1 => service.user_disable_list(caller, &id).await,
                _ => service.user_refresh_list(caller, &id).await,
            }
            .expect("reply")
        };
        assert_eq!(
            run("bad".to_owned()).await,
            message(400, "Invalid list ID format")
        );
        assert_eq!(
            run(Uuid::new_v4().to_string()).await,
            message(404, "Smart list not found")
        );
        assert_eq!(run(theirs.clone()).await, SmartListsReply::forbid());
        assert_eq!(
            run(owned.clone()).await,
            message(
                403,
                "You do not have permission to manage collections. Contact your administrator to grant the 'Allow this user to manage collections' permission."
            )
        );
    }
}

#[tokio::test]
async fn a_user_enables_disables_and_refreshes_their_playlist() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let caller = Some(uuid(&user));
    let id = fixture.save("Mine", &[(&user, None)]).to_string();
    let service = &fixture.service;
    assert_eq!(
        service.user_disable_list(caller, &id).await.expect("reply"),
        message(200, "Smart playlist 'Mine' has been disabled")
    );
    assert_eq!(fixture.writer.calls(), ["delete all Mine"]);
    assert_eq!(
        service.user_refresh_list(caller, &id).await.expect("reply"),
        message(
            400,
            "Cannot refresh disabled playlist 'Mine'. Please enable the playlist first."
        )
    );
    assert_eq!(
        service.user_enable_list(caller, &id).await.expect("reply"),
        message(200, "Smart playlist 'Mine' has been enabled")
    );
    assert!(
        fixture
            .store
            .get_playlist(uuid(&id))
            .expect("stored")
            .common
            .enabled
    );
    assert_eq!(
        service.user_refresh_list(caller, &id).await.expect("reply"),
        message(200, "Playlist 'Mine' refresh has been queued")
    );
    let entries = fixture.refresh.queue.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].user_id.as_deref(), Some(user.as_str()));
}

#[tokio::test]
async fn a_user_with_the_permission_manages_their_collection() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    grant(&fixture, &user, false, true).await;
    let caller = Some(uuid(&user));
    let id = fixture
        .save_collection_with("Owned", Some(&user), Some("box"))
        .to_string();
    let service = &fixture.service;
    assert_eq!(
        service.user_disable_list(caller, &id).await.expect("reply"),
        message(200, "Smart collection 'Owned' has been disabled")
    );
    assert_eq!(fixture.writer.calls(), ["delete collection Owned box"]);
    assert_eq!(
        service.user_refresh_list(caller, &id).await.expect("reply"),
        message(
            400,
            "Cannot refresh disabled collection 'Owned'. Please enable the collection first."
        )
    );
    assert_eq!(
        service.user_enable_list(caller, &id).await.expect("reply"),
        message(200, "Smart collection 'Owned' has been enabled")
    );
    assert_eq!(
        service.user_refresh_list(caller, &id).await.expect("reply"),
        message(200, "Collection 'Owned' refresh has been queued")
    );
    assert_eq!(
        service
            .user_delete_list(caller, &id, true)
            .await
            .expect("reply"),
        SmartListsReply::no_content()
    );
    assert!(fixture.store.get_collection(uuid(&id)).is_none());
}

#[tokio::test]
async fn deleting_checks_the_owner() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    let mine = fixture.save("Mine", &[(&user, None)]).to_string();
    let theirs = fixture.save("Theirs", &[(&other, None)]).to_string();
    let service = &fixture.service;
    assert_eq!(
        service
            .user_delete_list(caller, "bad", true)
            .await
            .expect("reply"),
        message(400, "Invalid list ID format")
    );
    assert_eq!(
        service
            .user_delete_list(caller, &theirs, true)
            .await
            .expect("reply"),
        SmartListsReply::forbid()
    );
    assert_eq!(
        service
            .user_delete_list(caller, &mine, false)
            .await
            .expect("reply"),
        SmartListsReply::no_content()
    );
    assert_eq!(fixture.writer.calls(), ["keep Mine"]);
    assert!(fixture.store.get_playlist(uuid(&mine)).is_none());
}

#[tokio::test]
async fn an_edit_keeps_the_owner_and_the_users() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    let id = fixture.save("Mine", &[(&user, Some("jf"))]).to_string();
    let reply = fixture
        .service
        .user_update_list(
            caller,
            &id,
            json!({
                "Type": "Playlist",
                "Name": "Renamed",
                "MediaTypes": ["Movie"],
                "AllUsers": true,
                "UserPlaylists": [{ "UserId": other }],
            }),
        )
        .await
        .expect("reply");
    assert_eq!(reply.status, 200, "{reply:?}");
    let saved = fixture.store.get_playlist(uuid(&id)).expect("stored");
    assert_eq!(saved.common.name, "Renamed");
    assert!(!saved.all_users);
    assert_eq!(
        saved.user_playlists,
        Some(vec![UserPlaylistMapping {
            user_id: user.clone(),
            jellyfin_playlist_id: Some("jf".to_owned()),
        }])
    );
    assert_eq!(fixture.refresh.queue.queue_count(), 1);
    let theirs = fixture.save("Theirs", &[(&other, None)]).to_string();
    assert_eq!(
        fixture
            .service
            .user_update_list(
                caller,
                &theirs,
                json!({ "Type": "Playlist", "Name": "x", "MediaTypes": ["Movie"] })
            )
            .await
            .expect("reply"),
        SmartListsReply::forbid()
    );
    assert_eq!(
        fixture
            .service
            .user_update_list(caller, "bad", json!({ "Type": "Playlist", "Name": "x" }))
            .await
            .expect("reply"),
        message(400, "Invalid list ID format")
    );
    assert_eq!(
        fixture
            .service
            .user_update_list(
                caller,
                &Uuid::new_v4().to_string(),
                json!({ "Type": "Playlist", "Name": "x", "MediaTypes": ["Movie"] })
            )
            .await
            .expect("reply"),
        message(404, "Smart list not found")
    );
}

#[tokio::test]
async fn converting_a_playlist_needs_the_permission() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let caller = Some(uuid(&user));
    let id = fixture.save("Mine", &[(&user, None)]).to_string();
    let body = json!({ "Type": "Collection", "Name": "Mine", "MediaTypes": ["Movie"] });
    assert_eq!(
        fixture
            .service
            .user_update_list(caller, &id, body.clone())
            .await
            .expect("reply"),
        message(
            403,
            "You do not have permission to create collections. Contact your administrator to grant the 'Allow this user to manage collections' permission."
        )
    );
    grant(&fixture, &user, false, true).await;
    let reply = fixture
        .service
        .user_update_list(caller, &id, body)
        .await
        .expect("reply");
    assert_eq!(reply.status, 200, "{reply:?}");
    assert!(fixture.store.get_playlist(uuid(&id)).is_none());
    let collection = fixture.store.get_collection(uuid(&id)).expect("converted");
    assert_eq!(collection.common.user_id.as_deref(), Some(user.as_str()));
    assert_eq!(fixture.writer.calls(), ["delete all Mine"]);
    // And back again.
    let reply = fixture
        .service
        .user_update_list(
            caller,
            &id,
            json!({ "Type": "Playlist", "Name": "Mine", "MediaTypes": ["Movie"] }),
        )
        .await
        .expect("reply");
    assert_eq!(reply.status, 200, "{reply:?}");
    let playlist = fixture
        .store
        .get_playlist(uuid(&id))
        .expect("converted back");
    assert_eq!(
        playlist.user_playlists,
        Some(vec![UserPlaylistMapping {
            user_id: user.clone(),
            jellyfin_playlist_id: None,
        }])
    );
    assert!(fixture.store.get_collection(uuid(&id)).is_none());
}

#[tokio::test]
async fn a_collection_edit_keeps_its_owner_and_checks_a_rename() {
    let fixture = open_fixture().await;
    let user = fixture.user("user").await;
    let other = fixture.user("other").await;
    let caller = Some(uuid(&user));
    let id = fixture
        .save_collection_with("Owned", Some(&user), None)
        .to_string();
    fixture.save_collection_with("Taken", Some(&other), None);
    let edit = |name: &str| json!({ "Type": "Collection", "Name": name, "MediaTypes": ["Movie"], "UserId": other });
    assert_eq!(
        fixture
            .service
            .user_update_list(caller, &id, edit("Owned"))
            .await
            .expect("reply")
            .status,
        403
    );
    grant(&fixture, &user, false, true).await;
    let renamed = fixture
        .service
        .user_update_list(caller, &id, edit("taken"))
        .await
        .expect("reply");
    assert!(
        matches!(renamed.body, SmartListsBody::Problem(_)),
        "{renamed:?}"
    );
    let reply = fixture
        .service
        .user_update_list(caller, &id, edit("OWNED"))
        .await
        .expect("reply");
    assert_eq!(reply.status, 200, "{reply:?}");
    let saved = fixture.store.get_collection(uuid(&id)).expect("stored");
    assert_eq!(saved.common.name, "OWNED");
    assert_eq!(saved.common.user_id.as_deref(), Some(user.as_str()));
    assert_eq!(fixture.refresh.queue.queue_count(), 1);
}
