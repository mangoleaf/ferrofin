//! Accounts, devices, preferences and libraries answer and leave the same rows
//! on PostgreSQL as on SQLite.
//!
//! A test makes the same calls on a new database of each and compares what they
//! answered and stored. Without a PostgreSQL server
//! ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL))
//! it is skipped. Only [`a_moved_row_keeps_its_place`] runs on the one database
//! the suite runs on.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;

use chrono::{DateTime, TimeDelta, Utc};
use ferrofin_core::auth_cache::AuthCache;
use ferrofin_core::external_identity_repository::FerrofinExternalIdentityStore;
use ferrofin_core::item_repository::FerrofinItemRepository;
use ferrofin_core::{
    FerrofinApiKeyManager, FerrofinChapterRepository, FerrofinDeviceManager,
    FerrofinDisplayPreferencesManager, FerrofinItemPersistenceService, FerrofinUserManager,
    FerrofinVirtualFolderManager, ItemTypeLookup,
};
use ferrofin_db::entities::base_items::{BaseItemEntity, ChapterEntity};
use ferrofin_db::entities::security::DeviceEntity;
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::rows::sorted_rows;
use ferrofin_db::test_support::{sqlite_test_db, test_db};
use ferrofin_db::{Database, sql};
use ferrofin_model::configuration::{LibraryOptions, MediaPathInfo, UserConfiguration};
use ferrofin_model::data::UnratedItem;
use ferrofin_model::dto::UserDto;
use ferrofin_model::entities::CollectionTypeOptions;
use ferrofin_model::entities_media::VirtualFolderInfo;
use ferrofin_model::users::{AccessSchedule, DynamicDayOfWeek, SyncPlayUserAccessType, UserPolicy};
use ferrofin_traits::configuration::DisplayPreferencesManager as _;
use ferrofin_traits::devices::{DeviceManager as _, DeviceQuery};
use ferrofin_traits::external_identities::{ExternalIdentityKey, ExternalIdentityStore as _};
use ferrofin_traits::library::{UserManager as _, VirtualFolderManager as _};
use ferrofin_traits::persistence::{ChapterRepository as _, ItemPersistenceService as _};
use ferrofin_traits::security::ApiKeyManager as _;
use serde_json::Value;
use uuid::Uuid;

/// Tables of one database: what was read, and its rows.
type Tables = Vec<(&'static str, Vec<BTreeMap<String, String>>)>;

/// `calls` returns the same from a new database of each kind.
async fn assert_same<T: Debug + PartialEq>(calls: impl AsyncFn(Database) -> T) {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let sqlite = calls(sqlite_test_db().await).await;
    let postgres = calls(server.migrated().await.open().await).await;
    assert_eq!(sqlite, postgres, "SQLite, PostgreSQL");
}

/// The rows each of `selects` reads, without what differs from run to run: the
/// numbers the database gives rows, a password's hash, `user`'s id, and a time the
/// server stamped since `start`. A table without rows fails: it compares nothing.
async fn rows(db: &Database, selects: &[&'static str], user: Uuid, start: DateTime<Utc>) -> Tables {
    let quoted = |at| format!("{:?}", datetime_to_db(at));
    // A file's time may be cut to the second.
    let (first, last) = (quoted(start - TimeDelta::seconds(2)), quoted(Utc::now()));
    let mut tables = Vec::new();
    for select in selects {
        let mut rows = sorted_rows(db, select).await;
        assert!(!rows.is_empty(), "{select} is empty");
        for row in &mut rows {
            row.retain(|name, value| {
                name != "DisplayPreferencesId" && (name != "Id" || value.starts_with('"'))
            });
            for (name, value) in row {
                if name.contains("Date") && first <= *value && *value <= last {
                    "now".clone_into(value);
                } else if name == "Password" && *value != "NULL" {
                    "hash".clone_into(value);
                } else {
                    *value = value
                        .replace(&guid_to_db(user), "USER")
                        .replace(&user.to_string(), "user");
                }
            }
        }
        rows.sort_unstable();
        tables.push((*select, rows));
    }
    tables
}

async fn create_user(users: &FerrofinUserManager, name: &str) -> Uuid {
    let user = users.create_user(name).await.expect("create");
    Uuid::parse_str(&user.id).expect("user id")
}

/// The account as a client reads it.
async fn user_dto(users: &FerrofinUserManager, user: Uuid) -> UserDto {
    let entity = users.get_user_by_id(user).await.expect("read");
    let dto = users.get_user_dto(&entity.expect("user"), None).await;
    dto.expect("dto")
}

async fn policy(users: &FerrofinUserManager, user: Uuid) -> UserPolicy {
    user_dto(users, user).await.policy.expect("policy")
}

fn schedule(user_id: Uuid, day_of_week: DynamicDayOfWeek, start_hour: f64) -> AccessSchedule {
    AccessSchedule {
        id: 0,
        user_id,
        day_of_week,
        start_hour,
        end_hour: start_hour + 1.5,
    }
}

/// Every permission is read as it was saved, whether it is the only one set or
/// the only one not set.
#[tokio::test]
async fn each_permission_reads_as_it_was_saved() {
    const TABLES: [&str; 2] = [r#"SELECT * FROM "Users""#, r#"SELECT * FROM "Permissions""#];
    assert_same(async |db| {
        let users = FerrofinUserManager::new(db.clone());
        let user = create_user(&users, "erin").await;
        let start = Utc::now();
        let policy_json = serde_json::to_value(policy(&users, user).await).expect("json");
        let fields = policy_json.as_object().expect("object");
        let flags: Vec<String> = fields
            .iter()
            .filter(|(_, value)| value.is_boolean())
            .map(|(name, _)| name.clone())
            .collect();
        // `PermissionKind`'s 24 and `EnableUserPreferenceAccess`, a column of `Users`.
        assert_eq!(flags.len(), 25, "{flags:?}");
        let mut stored = Vec::new();
        for on in [true, false] {
            for flag in &flags {
                let mut sent = policy_json.clone();
                for name in &flags {
                    sent[name] = Value::Bool((name == flag) == on);
                }
                let sent: UserPolicy = serde_json::from_value(sent).expect("policy");
                users.update_policy(user, &sent).await.expect("save");
                assert_eq!(policy(&users, user).await, sent, "{flag} is {on}");
                stored.push(rows(&db, &TABLES, user, start).await);
            }
        }
        (policy_json, stored)
    })
    .await;
}

/// Which names are one account, and which account a name finds.
#[tokio::test]
async fn the_same_names_are_the_same_account() {
    const NAMES: [&str; 22] = [
        "alice",
        "ALICE",
        "éva",
        "ÉVA",
        "e\u{301}va",
        "i",
        "I",
        "İ",
        "ı",
        "straße",
        "STRASSE",
        "STRAßE",
        "ß",
        "ẞ",
        "s",
        "ſ",
        "σ",
        "ς",
        "Σ",
        "ǆ",
        "ǅ",
        "東京",
    ];
    assert_same(async |db| {
        let users = FerrofinUserManager::new(db);
        let mut seen = Vec::new();
        for name in NAMES {
            seen.push(match users.create_user(name).await {
                Ok(user) => format!("{name} is new as {}", user.normalized_username),
                Err(refused) => format!("{name}: {refused}"),
            });
        }
        for name in NAMES {
            let found = users.get_user_by_name(name).await.expect("find");
            seen.push(format!(
                "{name} finds {:?}",
                found.map(|user| user.username)
            ));
        }
        let alice = users.get_user_by_name("alice").await.expect("find");
        let alice = Uuid::parse_str(&alice.expect("alice").id).expect("id");
        for name in NAMES {
            let renamed = users.rename_user(alice, "alice", name).await;
            seen.push(format!("alice to {name}: {renamed:?}"));
            if renamed.is_ok() {
                let back = users.rename_user(alice, name, "alice").await;
                seen.push(format!("and back: {back:?}"));
            }
        }
        let listed = users.get_users().await.expect("list");
        seen.extend(listed.into_iter().map(|user| user.username));
        seen
    })
    .await;
}

/// What an account's calls store, in every table of it, and the policy, the
/// configuration and the lists a client then reads.
#[tokio::test]
async fn an_accounts_calls_store_the_same_rows() {
    const TABLES: [&str; 12] = [
        r#"SELECT * FROM "Users""#,
        r#"SELECT * FROM "Permissions""#,
        r#"SELECT * FROM "Preferences""#,
        r#"SELECT * FROM "AccessSchedules""#,
        r#"SELECT * FROM "Devices""#,
        r#"SELECT * FROM "DeviceOptions""#,
        r#"SELECT "Name", "DateCreated", "DateLastActivity" FROM "ApiKeys""#,
        r#"SELECT * FROM "DisplayPreferences""#,
        r#"SELECT * FROM "HomeSection""#,
        r#"SELECT * FROM "ItemDisplayPreferences""#,
        r#"SELECT * FROM "CustomItemDisplayPreferences""#,
        r#"SELECT * FROM "FerrofinExternalIdentities""#,
    ];
    assert_same(async |db| {
        let start = Utc::now();
        let users = FerrofinUserManager::new(db.clone());
        let user = create_user(&users, "Zoë").await;
        sign_in_and_out(&db, &users, user).await;
        let read = save_policy_and_configuration(&users, user).await;
        save_display_preferences(&db, user).await;
        for issuer in ["https://idp.example", "https://Z.example"] {
            FerrofinExternalIdentityStore::new(db.clone())
                .link(
                    user,
                    ExternalIdentityKey {
                        provider_id: "Ferrofin.Oidc",
                        issuer,
                        subject: "Zoë",
                    },
                    Some("hash"),
                )
                .await
                .expect("link");
        }
        let listed = lists(&db, user).await;
        (read, listed, rows(&db, &TABLES, user, start).await)
    })
    .await;
}

/// The lists an account's calls answer, without what differs from run to run:
/// four in their order, which by a language's rules would be another than by
/// bytes, and the custom preferences, which are a map.
async fn lists(db: &Database, user: Uuid) -> [Vec<String>; 5] {
    // PostgreSQL writes a changed row at the end of its table.
    for first in [
        r#"UPDATE "Devices" SET "IsActive" = "IsActive" WHERE "AccessToken" = 'kept'"#,
        r#"UPDATE "ApiKeys" SET "Name" = "Name" WHERE "Name" = 'sonarr'"#,
        r#"UPDATE "FerrofinExternalIdentities" SET "Subject" = "Subject"
           WHERE "Issuer" = 'https://idp.example'"#,
    ] {
        let moved = sql::query(first).execute(db.writer()).await.expect(first);
        assert_eq!(moved.rows_affected(), 1, "{first}");
    }
    let devices = FerrofinDeviceManager::new(db.clone());
    let of_user = devices.get_devices_for_user(Some(user)).await;
    let query = DeviceQuery {
        user_id: Some(user),
        ..DeviceQuery::default()
    };
    let rows = devices.get_devices(&query).await;
    let keys = FerrofinApiKeyManager::new(db.clone()).get_api_keys().await;
    let links = FerrofinExternalIdentityStore::new(db.clone())
        .list_for_user("Ferrofin.Oidc", user)
        .await;
    let custom = FerrofinDisplayPreferencesManager::new(db.clone())
        .list_custom_item_display_preferences(user, Uuid::from_u128(0xA1), "emby")
        .await;
    let devices = of_user.expect("devices").items.into_iter().map(|mut d| {
        assert_eq!(d.last_user_id.take(), Some(user));
        format!("{d:?}")
    });
    let rows = rows.expect("device rows").items.into_iter().map(|mut row| {
        assert_eq!(std::mem::take(&mut row.user_id), guid_to_db(user));
        // SQLite uses a deleted one's number again.
        row.id = 0;
        format!("{row:?}")
    });
    let keys = keys.expect("keys").into_iter();
    let links = links.expect("links").into_iter();
    let mut custom: Vec<_> = custom.expect("custom").into_iter().collect();
    custom.sort_unstable();
    let lists = [
        devices.collect(),
        rows.collect(),
        keys.map(|key| format!("{:?} {:?}", key.app_name, key.device_name))
            .collect(),
        links
            .map(|link| format!("{} {} {:?}", link.issuer, link.subject, link.avatar_hash))
            .collect(),
        custom
            .into_iter()
            .map(|entry| format!("{entry:?}"))
            .collect::<Vec<_>>(),
    ];
    let lengths = lists.each_ref().map(Vec::len);
    assert_eq!(lengths, [2; 5], "{lists:?}");
    lists
}

/// A password, a wrong one, three devices of which one signs out, and two API keys.
async fn sign_in_and_out(db: &Database, users: &FerrofinUserManager, user: Uuid) {
    users.change_password(user, "pässword").await.expect("set");
    let signed_in = users
        .authenticate_user("ZOË", "pässword", "127.0.0.1", true)
        .await
        .expect("sign in");
    assert_eq!(signed_in.expect("signed in").username, "Zoë");
    let refused = users
        .authenticate_user("Zoë", "PÄSSWORD", "127.0.0.1", true)
        .await
        .expect("answered");
    assert_eq!(refused, None);

    let devices = FerrofinDeviceManager::new(db.clone());
    for token in ["kept", "signed-out", "Zoë"] {
        let device = devices
            .create_device(&DeviceEntity {
                id: 0,
                access_token: token.to_owned(),
                app_name: "Web".to_owned(),
                app_version: "1.0".to_owned(),
                date_created: DateTime::UNIX_EPOCH,
                date_last_activity: DateTime::UNIX_EPOCH,
                date_modified: DateTime::UNIX_EPOCH,
                device_id: format!("device {token}"),
                device_name: "Firefox".to_owned(),
                is_active: true,
                user_id: guid_to_db(user),
            })
            .await
            .expect("device");
        devices
            .update_device_options(&device.device_id, Some("TV"))
            .await
            .expect("options");
        if token == "signed-out" {
            devices.delete_device(&device).await.expect("sign out");
        }
    }
    for name in ["sonarr", "Unmanic"] {
        FerrofinApiKeyManager::new(db.clone())
            .create_api_key(name)
            .await
            .expect("key");
    }
}

/// Saves every field of the policy that is not a flag, and the configuration.
/// Returns both as a client then reads them.
async fn save_policy_and_configuration(
    users: &FerrofinUserManager,
    user: Uuid,
) -> Vec<(UserPolicy, Option<UserConfiguration>)> {
    let mut read = Vec::new();
    // The second save replaces the first.
    for (max_parental_rating, login_attempts_before_lockout) in [(None, -1), (Some(12), 7)] {
        let policy = UserPolicy {
            is_administrator: true,
            max_parental_rating,
            max_parental_sub_rating: max_parental_rating.map(|rating| rating + 1),
            blocked_tags: vec!["göre".to_owned(), "a|b".to_owned()],
            allowed_tags: vec!["Ärzte".to_owned()],
            access_schedules: vec![
                schedule(user, DynamicDayOfWeek::Weekend, 8.25),
                schedule(user, DynamicDayOfWeek::Monday, 6.0),
            ],
            block_unrated_items: vec![UnratedItem::Series, UnratedItem::Movie],
            enable_content_deletion_from_folders: vec!["folder".to_owned()],
            enabled_devices: vec!["device kept".to_owned()],
            enabled_channels: vec![Uuid::from_u128(0xC1)],
            enabled_folders: vec![Uuid::from_u128(0xF1), Uuid::from_u128(0xF2)],
            invalid_login_attempt_count: 2,
            login_attempts_before_lockout,
            max_active_sessions: 4,
            remote_client_bitrate_limit: i32::MAX,
            authentication_provider_id: "sign-in".to_owned(),
            password_reset_provider_id: "reset".to_owned(),
            sync_play_access: SyncPlayUserAccessType::JoinGroups,
            ..policy(users, user).await
        };
        users.update_policy(user, &policy).await.expect("policy");
        let configuration = UserConfiguration {
            audio_language_preference: Some("fra".to_owned()),
            latest_items_excludes: vec![Uuid::from_u128(0xF3)],
            hide_played_in_latest: max_parental_rating.is_some(),
            ..UserConfiguration::default()
        };
        users
            .update_configuration(user, &configuration)
            .await
            .expect("configuration");

        let dto = user_dto(users, user).await;
        let mut policy = dto.policy.expect("policy");
        for schedule in &mut policy.access_schedules {
            assert_eq!(schedule.user_id, user);
            // The database numbers them, and SQLite uses a deleted one's again.
            (schedule.id, schedule.user_id) = (0, Uuid::nil());
        }
        read.push((policy, dto.configuration));
    }
    read
}

async fn save_display_preferences(db: &Database, user: Uuid) {
    let preferences = FerrofinDisplayPreferencesManager::new(db.clone());
    let item = Uuid::from_u128(0xA1);
    let mut shown = preferences
        .get_display_preferences(user, item, "emby")
        .await
        .expect("read");
    shown.show_sidebar = true;
    shown.show_backdrop = false;
    shown.index_by = Some(2);
    shown.tv_home = Some("smart".to_owned());
    preferences
        .update_display_preferences(&shown)
        .await
        .expect("save");
    preferences
        .set_home_sections(shown.id, &[(0, 3), (1, 0)])
        .await
        .expect("sections");
    let mut sorted = preferences
        .get_item_display_preferences(user, item, "emby")
        .await
        .expect("read");
    sorted.remember_sorting = true;
    "DateCreated".clone_into(&mut sorted.sort_by);
    preferences
        .update_item_display_preferences(&sorted)
        .await
        .expect("save");
    let custom = HashMap::from([
        ("skipForwardLength".to_owned(), Some("30000".to_owned())),
        ("landing-é".to_owned(), None),
    ]);
    preferences
        .set_custom_item_display_preferences(user, item, "emby", &custom)
        .await
        .expect("custom");
}

/// The schedules are read in the order they were added, and two chapters of one
/// start in the order of the file, also when PostgreSQL holds the first row last.
#[tokio::test]
async fn a_moved_row_keeps_its_place() {
    let db = test_db().await;
    let users = FerrofinUserManager::new(db.clone());
    let user = create_user(&users, "erin").await;
    let days = [
        DynamicDayOfWeek::Friday,
        DynamicDayOfWeek::Monday,
        DynamicDayOfWeek::Weekend,
    ];
    let sent = UserPolicy {
        access_schedules: days.map(|day| schedule(user, day, 6.0)).to_vec(),
        ..policy(&users, user).await
    };
    users.update_policy(user, &sent).await.expect("save");

    let item = Uuid::from_u128(0xB1);
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&[BaseItemEntity {
            id: guid_to_db(item),
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            ..BaseItemEntity::default()
        }])
        .await
        .expect("item");
    let chapters = FerrofinChapterRepository::new(db.clone());
    let chapter = |name: &str, start_position_ticks| ChapterEntity {
        item_id: String::new(),
        chapter_index: 0,
        image_date_modified: None,
        image_path: None,
        name: Some(name.to_owned()),
        start_position_ticks,
    };
    chapters
        .save_chapters(
            item,
            &[chapter("a", 5), chapter("b", 5), chapter("first", 0)],
        )
        .await
        .expect("chapters");

    // PostgreSQL writes a changed row at the end of its table.
    let other = create_user(&users, "other").await;
    for (owner, index) in [(other, 9), (user, 0)] {
        let moved =
            sql::query(r#"UPDATE "AccessSchedules" SET "UserId" = ?1 WHERE "DayOfWeek" = 5"#)
                .bind(guid_to_db(owner))
                .execute(db.writer())
                .await
                .expect("schedule");
        assert_eq!(moved.rows_affected(), 1);
        let moved = sql::query(r#"UPDATE "Chapters" SET "ChapterIndex" = ?1 WHERE "Name" = 'a'"#)
            .bind(index)
            .execute(db.writer())
            .await
            .expect("chapter");
        assert_eq!(moved.rows_affected(), 1);
    }

    // A new manager: the first one does not see the statements above.
    let read = policy(&FerrofinUserManager::new(db), user).await;
    let read = read.access_schedules.into_iter().map(|s| s.day_of_week);
    assert_eq!(read.collect::<Vec<_>>(), days);
    let one = chapters.get_chapters(item).await.expect("chapters");
    let mut many = chapters
        .get_chapters_batch(&[item])
        .await
        .expect("chapters");
    assert_eq!(many.remove(&item), Some(one.clone()));
    let names: Vec<_> = one.into_iter().filter_map(|chapter| chapter.name).collect();
    assert_eq!(names, ["first", "a", "b"]);
}

/// Adding, renaming and removing a library, and a path of one, store the same
/// rows, move the same preferences and list the same libraries.
#[tokio::test]
async fn a_librarys_calls_store_the_same_rows() {
    let home = tempfile::tempdir().expect("tempdir");
    // Ids follow from paths, so both databases use the same ones.
    let root = home.path().join("server");
    assert_same(async |db| {
        let stored = library_calls(&db, &root).await;
        std::fs::remove_dir_all(&root).expect("clear");
        stored
    })
    .await;
}

async fn library_calls(db: &Database, root: &Path) -> Vec<(Vec<VirtualFolderInfo>, Tables)> {
    const TABLES: [&str; 4] = [
        r#"SELECT * FROM "BaseItems""#,
        r#"SELECT * FROM "AncestorIds""#,
        r#"SELECT * FROM "Preferences""#,
        r#"SELECT * FROM "Permissions""#,
    ];
    let start = Utc::now();
    let media = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir_all(&path).expect("media folder");
        MediaPathInfo {
            path: path.to_string_lossy().into_owned(),
        }
    };
    let options = |path: MediaPathInfo| LibraryOptions {
        path_infos: vec![path],
        ..LibraryOptions::default()
    };
    let libraries = FerrofinVirtualFolderManager::new(root.join("default"))
        .with_item_store(Arc::new(FerrofinItemPersistenceService::new(db.clone())))
        .with_items(Arc::new(FerrofinItemRepository::new(
            db.clone(),
            Arc::new(ItemTypeLookup::new()),
        )))
        .with_user_preferences(db.clone(), Arc::new(AuthCache::default()));
    let users = FerrofinUserManager::new(db.clone());
    let user = create_user(&users, "erin").await;

    let mut seen = Vec::new();
    libraries
        .add_virtual_folder(
            "Movies",
            Some(CollectionTypeOptions::movies),
            &options(media("movies")),
        )
        .await
        .expect("add");
    libraries
        .add_virtual_folder(
            "Séries",
            Some(CollectionTypeOptions::tvshows),
            &options(media("shows")),
        )
        .await
        .expect("add");
    let listed = libraries.get_virtual_folders().await.expect("list");
    let mut enabled_folders: Vec<_> = listed
        .iter()
        .map(|library| Uuid::parse_str(library.item_id.as_deref().expect("id")).expect("id"))
        .collect();
    enabled_folders.sort_unstable();
    let limited = UserPolicy {
        enable_all_folders: false,
        enabled_folders,
        ..policy(&users, user).await
    };
    users.update_policy(user, &limited).await.expect("policy");
    seen.push((listed, rows(db, &TABLES, user, start).await));

    let more = media("more movies");
    libraries
        .add_media_path("Movies", &more)
        .await
        .expect("add path");
    let listed = libraries.get_virtual_folders().await.expect("list");
    seen.push((listed, rows(db, &TABLES, user, start).await));

    libraries
        .rename_virtual_folder("Movies", "Films")
        .await
        .expect("rename");
    let listed = libraries.get_virtual_folders().await.expect("list");
    seen.push((listed, rows(db, &TABLES, user, start).await));

    libraries
        .remove_media_path("Films", &more.path)
        .await
        .expect("remove path");
    libraries
        .remove_virtual_folder("Séries")
        .await
        .expect("remove");
    let listed = libraries.get_virtual_folders().await.expect("list");
    seen.push((listed, rows(db, &TABLES, user, start).await));
    seen
}
