//! Playlists and collections over the real router: the same requests leave the
//! same rows on PostgreSQL as on SQLite, and let the same users in.
//!
//! [`a_playlist_leaves_the_same_rows`] and [`a_collection_leaves_the_same_rows`]
//! make every request on a new database of each and are skipped without a
//! PostgreSQL server
//! ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL)).
//! The others run on the one database the suite runs on.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use chrono::{TimeZone as _, Utc};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::{file_db, rows::sorted_rows};
use ferrofin_db::{Database, sql};
use ferrofin_server::{config::Config, state::build_app_state};
use ferrofin_traits::persistence::ItemPersistenceService as _;
use ferrofin_traits::providers::ProviderManager;
use serde_json::{Value, json};
use tower::ServiceExt as _;
use uuid::Uuid;

const CLIENT: &str =
    r#"MediaBrowser Client="playlists", Device="test", DeviceId="playlists", Version="1""#;

/// The films of the one library with their rating and year, by their number:
/// [`film`] is a film's id.
const FILMS: [(&str, Option<&str>, i32); 4] = [
    ("Alpha", Some("PG"), 2003),
    ("Beta", Some("R"), 2001),
    ("Gamma", None, 2002),
    ("Delta", Some("G"), 2004),
];

/// Far longer than any request takes: one that waits for itself fails here.
const HUNG: Duration = Duration::from_secs(60);

/// A film with a file, which only a scan stores.
const SCANNED: &str = "Omega.mkv";

/// The step that deletes "Beta" ([`Lab::delete_film`]), in place of a path.
const BETA_FILM: &str = "the film Beta";

/// The id of `FILMS[n]`, the same in every database.
fn film(n: u128) -> Uuid {
    Uuid::from_u128(0xF11A_0000 + n)
}

/// A server over one database, with a library of [`FILMS`].
struct Lab {
    temp: tempfile::TempDir,
    db: Database,
    providers: Arc<dyn ProviderManager>,
    router: axum::Router,
    /// The administrator's id and token.
    admin: (Uuid, String),
}

fn config(temp: &tempfile::TempDir) -> Config {
    let config = Config {
        admin_user: "admin".to_owned(),
        ..Config::test_stub(temp.path())
    };
    std::fs::create_dir_all(&config.data_dir).expect("data folder");
    std::fs::create_dir_all(temp.path().join("config")).expect("config folder");
    config
}

impl Lab {
    /// On the database the suite runs on.
    async fn new() -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = file_db(&config(&temp).database_path()).await;
        Self::over(temp, db).await
    }

    async fn over(temp: tempfile::TempDir, db: Database) -> Self {
        let config = config(&temp);
        let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (shutdown, _) = tokio::sync::oneshot::channel();
        let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown)
            .await
            .expect("wire the server");
        ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
            .await
            .expect("seed the administrator");
        let mut lab = Self {
            temp,
            db,
            providers: wired.state.providers.clone(),
            router: ferrofin_api::create_router(wired.state),
            admin: (Uuid::nil(), String::new()),
        };
        lab.admin = lab.sign_in("admin").await;
        let library = lab.add_library().await;
        let items = lab.items();
        // With no file, so that no scan takes them away.
        for (n, (name, rating, year)) in (0..).zip(FILMS) {
            let row = BaseItemEntity {
                id: guid_to_db(film(n)),
                type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
                name: Some(name.to_owned()),
                sort_name: Some(name.to_lowercase()),
                media_type: Some("Video".to_owned()),
                official_rating: rating.map(str::to_owned),
                premiere_date: Some(Utc.with_ymd_and_hms(year, 1, 2, 0, 0, 0).unwrap()),
                parent_id: Some(guid_to_db(library)),
                top_parent_id: Some(guid_to_db(library)),
                ..BaseItemEntity::default()
            };
            items.save_items(&[row]).await.expect("save a film");
            items
                .set_ancestors(film(n), &[library])
                .await
                .expect("place a film");
        }
        lab
    }

    /// Makes the library "Films" and returns its id.
    async fn add_library(&self) -> Uuid {
        let media = self.temp.path().join("films");
        std::fs::create_dir_all(&media).expect("media folder");
        std::fs::write(media.join(SCANNED), b"").expect("a film's file");
        let options = json!({"LibraryOptions": {
            "PathInfos": [{"Path": media}], "EnableRealtimeMonitor": false, "TypeOptions": [],
        }});
        self.ok(
            Method::POST,
            "/Library/VirtualFolders?name=Films&refreshLibrary=false",
            options,
        )
        .await;
        let folders = self
            .ok(Method::GET, "/Library/VirtualFolders", Value::Null)
            .await;
        let id = folders[0]["ItemId"].as_str().expect("the library's id");
        id.parse().expect("a GUID")
    }

    async fn call(
        &self,
        token: &str,
        method: Method,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(path).header(
            header::AUTHORIZATION,
            format!(r#"{CLIENT}, Token="{token}""#),
        );
        let body = if body.is_null() {
            Body::empty()
        } else {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        };
        let request = request.body(body).expect("a request");
        let answer = self.router.clone().oneshot(request);
        let answer = tokio::time::timeout(HUNG, answer).await;
        let response = answer.expect("hung").expect("answer");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn items(&self) -> ferrofin_core::FerrofinItemPersistenceService {
        ferrofin_core::FerrofinItemPersistenceService::new(self.db.clone())
    }

    /// Deletes `FILMS[n]` on the store: no request deletes an item with no file.
    async fn delete_film(&self, n: u128) {
        let deleted = self.items().delete_items(&[film(n)]).await;
        assert_eq!(deleted.expect("delete a film"), [film(n)]);
    }

    /// Waits until no refresh and no scan runs: a change queues them, and they
    /// go on after its answer.
    async fn settle(&self) {
        for _ in 0..600 {
            let folders = self
                .ok(Method::GET, "/Library/VirtualFolders", Value::Null)
                .await;
            let mut folders = folders.as_array().expect("libraries").iter();
            if folders.all(|folder| folder["RefreshStatus"] == "Idle")
                && !self.providers.is_processing_refresh_queue().await
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("a refresh or a scan never ended");
    }

    /// Waits for the scan of every library that the first collection queues:
    /// until it starts, nothing tells that it is due.
    async fn scanned(&self) {
        for _ in 0..600 {
            let stored: i64 =
                sql::query_scalar(r#"SELECT count(*) FROM "BaseItems" WHERE "Path" = ?1"#)
                    .bind(self.temp.path().join("films").join(SCANNED).to_str())
                    .fetch_one(self.db.pool())
                    .await
                    .expect("count");
            if stored > 0 {
                return self.settle().await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the first collection's scan never stored {SCANNED}");
    }

    /// The administrator's request, which has to succeed.
    async fn ok(&self, method: Method, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(&self.admin.1, method, path, &body).await;
        assert!(status.is_success(), "{path}: {status} {answer}");
        answer
    }

    /// Signs `name` in: their id and a token. They have no password, since
    /// hashing one takes seconds here.
    async fn sign_in(&self, name: &str) -> (Uuid, String) {
        let login = json!({"Username": name, "Pw": ""});
        let (status, session) = self
            .call("", Method::POST, "/Users/AuthenticateByName", &login)
            .await;
        assert_eq!(status, StatusCode::OK, "{session}");
        let id = session["User"]["Id"].as_str().expect("an id");
        let token = session["AccessToken"].as_str().expect("a token");
        (id.parse().expect("a GUID"), token.to_owned())
    }

    /// Creates the user `name` and signs them in.
    async fn user(&self, name: &str) -> (Uuid, String) {
        self.ok(Method::POST, "/Users/New", json!({"Name": name}))
            .await;
        self.sign_in(name).await
    }

    /// The names of `list`'s entries as they are stored, in order.
    async fn entries(&self, list: &str) -> String {
        let names: Vec<String> = sql::query_scalar(
            r#"SELECT bi."Name" FROM "LinkedChildren" lc
               JOIN "BaseItems" bi ON bi."Id" = lc."ChildId"
               WHERE lc."ParentId" = ?1 ORDER BY lc."SortOrder""#,
        )
        .bind(guid_to_db(list.parse().expect("a GUID")))
        .fetch_all(self.db.pool())
        .await
        .expect("entries");
        names.join(" ")
    }

    /// Every row stored of playlists and collections, and every film left, but
    /// not the times and what only a refresh derives.
    async fn stored(&self) -> String {
        let mut stored = Vec::new();
        for select in [
            r#"SELECT "Id", "Type", "Name", "SortName", "ForcedSortName", "CleanName", "Path",
                      "ParentId", "TopParentId", "PresentationUniqueKey", "MediaType", "IsFolder",
                      "IsLocked", "OfficialRating", "InheritedParentalRatingValue",
                      "InheritedParentalRatingSubValue", "Data"
               FROM "BaseItems" WHERE "Type" IN (
                 'MediaBrowser.Controller.Playlists.Playlist',
                 'MediaBrowser.Controller.Entities.Movies.BoxSet',
                 'MediaBrowser.Controller.Entities.Movies.Movie')"#,
            r#"SELECT a."ItemId", a."ParentItemId" FROM "AncestorIds" a
               JOIN "BaseItems" bi ON bi."Id" = a."ItemId" WHERE bi."Type" IN (
                 'MediaBrowser.Controller.Playlists.Playlist',
                 'MediaBrowser.Controller.Entities.Movies.BoxSet')"#,
            r#"SELECT * FROM "LinkedChildren""#,
            r#"SELECT * FROM "FerrofinPlaylists""#,
            r#"SELECT * FROM "FerrofinPlaylistShares""#,
        ] {
            stored.push(select.to_owned());
            let rows = sorted_rows(&self.db, select).await;
            stored.extend(rows.iter().map(|row| format!("{row:?}")));
        }
        stored.join("\n")
    }
}

/// `requests` leave and answer the same on a new database of each kind: the
/// steps they return, each the request and a line per answer and row. Ids that
/// are drawn or made from the server's folder are written as the names returned
/// for them, a library's as its path.
async fn assert_same(requests: impl AsyncFn(&Lab) -> (Vec<String>, Vec<(Uuid, &'static str)>)) {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let mut seen = Vec::new();
    for on_postgres in [false, true] {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = if on_postgres {
            server.migrated().await.open().await
        } else {
            // Not `file_db`, which is the database the suite runs on.
            let db = Database::connect(&config(&temp).database_url()).await;
            let db = db.expect("open SQLite");
            db.run_migrations().await.expect("migrate SQLite");
            db
        };
        let lab = Lab::over(temp, db).await;
        let (steps, mut names) = requests(&lab).await;
        names.push((lab.admin.0, "ADMIN"));
        let mut names: Vec<_> = names
            .iter()
            .map(|(id, name)| (*id, (*name).to_owned()))
            .collect();
        let folders: Vec<(String, String)> =
            sql::query_as(r#"SELECT "Id", "Path" FROM "BaseItems" WHERE "Path" IS NOT NULL"#)
                .fetch_all(lab.db.pool())
                .await
                .expect("folders");
        names.extend(
            folders
                .into_iter()
                .map(|(id, path)| (id.parse().expect("a GUID"), path)),
        );
        let folder = lab.temp.path().to_string_lossy().into_owned();
        let steps: Vec<Vec<String>> = steps
            .into_iter()
            .map(|mut step| {
                for (id, name) in &names {
                    // Told apart, so that one database's spelling is not the other's.
                    step = step.replace(&guid_to_db(*id), &format!("{name}^"));
                    step = step.replace(&id.to_string(), &format!("{name}-"));
                    step = step.replace(&id.simple().to_string(), name);
                }
                let step = step.replace(&folder, "FOLDER");
                // The rows came sorted by the ids that the names replace.
                let mut lines: Vec<String> = step.lines().map(str::to_owned).collect();
                lines[1..].sort_unstable();
                lines
            })
            .collect();
        seen.push(steps);
    }
    assert_eq!(seen[0].len(), seen[1].len());
    for (sqlite, postgres) in seen[0].iter().zip(&seen[1]) {
        let step = &sqlite[0];
        for (sqlite, postgres) in sqlite.iter().zip(postgres) {
            assert_eq!(sqlite, postgres, "SQLite, PostgreSQL after {step}");
        }
        assert_eq!(sqlite.len(), postgres.len(), "{step}");
    }
}

/// A playlist is made, filled, reordered, renamed, shared, emptied and deleted.
/// A film is in it more than once, and one of its films is deleted.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one list of requests")]
async fn a_playlist_leaves_the_same_rows() {
    let [alpha, gamma, delta] = [0, 2, 3].map(|n| film(n).simple());
    assert_same(async |lab| {
        let (reader, _) = lab.user("reader").await;
        let (editor, _) = lab.user("editor").await;
        let (guest, _) = lab.user("guest").await;
        let made = json!({"Name": "The Évening", "IsPublic": false, "Ids": [film(0), film(1), film(0)], "Users": [
            {"UserId": reader, "CanEdit": false}, {"UserId": editor, "CanEdit": true},
            {"UserId": reader, "CanEdit": true}, {"UserId": guest, "CanEdit": false},
        ]});
        let made = lab.ok(Method::POST, "/Playlists", made).await;
        let list = made["Id"].as_str().expect("an id");
        let at = format!("/Playlists/{list}");
        let mut seen = Vec::new();
        for (method, path, body, entries) in [
            (Method::GET, at.clone(), Value::Null, "Alpha Beta Alpha"),
            (
                Method::POST,
                format!("{at}/Items?ids={gamma},{alpha}&position=1"),
                Value::Null,
                "Alpha Gamma Alpha Beta Alpha",
            ),
            (
                Method::POST,
                format!("{at}/Items?ids={delta},{}", Uuid::from_u128(1)),
                Value::Null,
                "Alpha Gamma Alpha Beta Alpha Delta",
            ),
            // The first of a repeated film's entries moves.
            (
                Method::POST,
                format!("{at}/Items/{alpha}/Move/3"),
                Value::Null,
                "Gamma Alpha Beta Alpha Alpha Delta",
            ),
            (
                Method::POST,
                format!("{at}/Items/{delta}/Move/0"),
                Value::Null,
                "Delta Gamma Alpha Beta Alpha Alpha",
            ),
            (
                Method::POST,
                at.clone(),
                json!({"Name": "An Æon"}),
                "Delta Gamma Alpha Beta Alpha Alpha",
            ),
            // Granted again, a share is the last of them.
            (
                Method::POST,
                format!("{at}/Users/{reader}"),
                json!({"CanEdit": false}),
                "Delta Gamma Alpha Beta Alpha Alpha",
            ),
            (
                Method::DELETE,
                format!("{at}/Users/{editor}"),
                Value::Null,
                "Delta Gamma Alpha Beta Alpha Alpha",
            ),
            (
                Method::DELETE,
                BETA_FILM.to_owned(),
                Value::Null,
                "Delta Gamma Alpha Alpha Alpha",
            ),
            (
                Method::DELETE,
                format!("{at}/Items?entryIds={gamma}"),
                Value::Null,
                "Delta Alpha Alpha Alpha",
            ),
            (
                Method::POST,
                at.clone(),
                json!({"Ids": [film(3), film(1), film(3), film(2)], "IsPublic": true, "Users": [
                    {"UserId": editor, "CanEdit": true}, {"UserId": guest, "CanEdit": true}]}),
                "Delta Delta Gamma",
            ),
            (
                Method::DELETE,
                format!("{at}/Items?entryIds={delta},{gamma}"),
                Value::Null,
                "",
            ),
        ] {
            let step = format!("{method} {path} {body}");
            if path == BETA_FILM {
                lab.delete_film(1).await;
            } else {
                lab.ok(method, &path, body).await;
            }
            lab.settle().await;
            assert_eq!(lab.entries(list).await, entries, "{step}");
            let playlist = lab.ok(Method::GET, &at, Value::Null).await;
            let items = lab
                .ok(Method::GET, &format!("{at}/Items"), Value::Null)
                .await;
            let items: Vec<_> = items["Items"]
                .as_array()
                .expect("items")
                .iter()
                .map(|item| format!("{} {}", item["Name"], item["PlaylistItemId"]))
                .collect();
            let stored = lab.stored().await;
            seen.push(format!("{step}\n{playlist}\n{items:?}\n{stored}"));
        }
        let row = r#"Playlists.Playlist\""#;
        assert!(lab.stored().await.contains(row));
        lab.ok(Method::DELETE, &format!("/Items/{list}"), Value::Null)
            .await;
        let stored = lab.stored().await;
        assert!(!stored.contains(row), "{stored}");
        seen.push(format!("the playlist deleted\n{stored}"));
        let list = list.parse().expect("a GUID");
        let names = [(list, "LIST"), (reader, "READER"), (editor, "EDITOR"), (guest, "GUEST")];
        (seen, names.to_vec())
    })
    .await;
}

/// A collection is made, filled, renamed, put in another order and deleted. A
/// film is added to it twice, and one of its films is deleted. A second one of
/// the same name is another collection.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one list of requests")]
async fn a_collection_leaves_the_same_rows() {
    let [alpha, beta, gamma, delta] = [0, 1, 2, 3].map(|n| film(n).simple());
    assert_same(async |lab| {
        let mut sets = Vec::new();
        for ids in [format!("{gamma},{alpha}"), format!("{delta}")] {
            let made = format!("/Collections?name=The%20S%C3%A9t&ids={ids}");
            let made = lab.ok(Method::POST, &made, Value::Null).await;
            sets.push(made["Id"].as_str().expect("an id").to_owned());
        }
        assert_ne!(sets[0], sets[1]);
        lab.scanned().await;
        let set = &sets[0];
        let at = format!("/Collections/{set}/Items?ids=");
        let edited = async |name: &str, order: &str| {
            let path = format!("/Items/{set}?userId={}", lab.admin.0);
            let mut item = lab.ok(Method::GET, &path, Value::Null).await;
            item["Name"] = json!(name);
            item["DisplayOrder"] = json!(order);
            item
        };
        let mut seen = Vec::new();
        for (method, path, edit, entries, listed) in [
            // By date until another order is chosen.
            (
                Method::POST,
                format!("{at}{alpha},{beta}"),
                None,
                "Gamma Alpha Beta",
                "Beta Gamma Alpha",
            ),
            (
                Method::POST,
                format!("/Items/{set}"),
                Some(("Åter", "Default")),
                "Gamma Alpha Beta",
                "Gamma Alpha Beta",
            ),
            (
                Method::DELETE,
                format!("{at}{gamma}"),
                None,
                "Alpha Beta",
                "Alpha Beta",
            ),
            (
                Method::POST,
                format!("{at}{gamma},{alpha},{delta}"),
                None,
                "Alpha Beta Gamma Delta",
                "Alpha Beta Gamma Delta",
            ),
            (
                Method::DELETE,
                BETA_FILM.to_owned(),
                None,
                "Alpha Gamma Delta",
                "Alpha Gamma Delta",
            ),
            (
                Method::POST,
                format!("/Items/{set}"),
                Some(("Åter", "SortName")),
                "Alpha Gamma Delta",
                "Alpha Delta Gamma",
            ),
        ] {
            let step = format!("{method} {path}");
            let body = match edit {
                Some((name, order)) => edited(name, order).await,
                None => Value::Null,
            };
            if path == BETA_FILM {
                lab.delete_film(1).await;
            } else {
                lab.ok(method, &path, body).await;
            }
            lab.settle().await;
            assert_eq!(lab.entries(set).await, entries, "{step}");
            let names = async |path: String| {
                let list = lab.ok(Method::GET, &path, Value::Null).await;
                let list = list["Items"].as_array().expect("items").clone();
                let names: Vec<_> = list
                    .iter()
                    .filter_map(|item| item["Name"].as_str())
                    .collect();
                names.join(" ")
            };
            let shown = names(format!("/Items?parentId={set}")).await;
            assert_eq!(shown, listed, "{step}");
            let of_delta = names(format!("/Items/{delta}/Collections")).await;
            let stored = lab.stored().await;
            seen.push(format!("{step}\n{shown}\n{of_delta}\n{stored}"));
        }
        let row = r#"Movies.BoxSet\""#;
        assert!(lab.stored().await.contains(row));
        for set in &sets {
            lab.ok(Method::DELETE, &format!("/Items/{set}"), Value::Null)
                .await;
        }
        let stored = lab.stored().await;
        assert!(!stored.contains(row), "{stored}");
        seen.push(format!("the collections deleted\n{stored}"));
        let ids = sets.iter().map(|set| set.parse().expect("a GUID"));
        (seen, ids.zip(["SET", "OTHER SET"]).collect())
    })
    .await;
}

/// What each caller may do with a playlist: its owner, a user it is shared
/// with, one who may edit it, any other user and an administrator, while it is
/// private, once it is public, and after the shares changed hands. A refused
/// change changes nothing.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "one list of requests")]
async fn a_playlist_lets_in_who_it_is_shared_with() {
    const NOTHING: &str = "404 404 404 404 404 404 404 404 404 404";
    const READ: &str = "200 200 403 200 403 403 403 403 403 403";
    /// A public playlist's reader has no share to be told of.
    const READ_PUBLIC: &str = "200 200 403 404 403 403 403 403 403 403";
    const EDIT: &str = "200 200 403 200 204 204 204 204 403 204";
    const ALL: &str = "200 200 200 200 204 204 204 204 204 204";

    let lab = Lab::new().await;
    let mut users = Vec::new();
    for name in ["owner", "reader", "editor", "other", "guest"] {
        users.push(lab.user(name).await);
    }
    let guest = users.pop().expect("the guest").0;
    users.push(lab.admin.clone());
    let [owner, reader, editor, other] = [0, 1, 2, 3].map(|n: usize| users[n].clone());

    let made = json!({"Name": "Shared", "IsPublic": false, "Ids": [film(0), film(1)], "Users": [
        {"UserId": reader.0, "CanEdit": false}, {"UserId": editor.0, "CanEdit": true},
    ]});
    let (status, made) = lab.call(&owner.1, Method::POST, "/Playlists", &made).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let list = made["Id"].as_str().expect("an id");
    let at = format!("/Playlists/{list}");
    let id: Uuid = list.parse().expect("a GUID");

    // The playlist's name, whether it is shared with the guest, its entries.
    let stored = async || {
        let name = sql::query_scalar::<String>(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(lab.db.pool())
            .await
            .expect("the name");
        let playlist = lab
            .items()
            .playlist_ownership(id)
            .await
            .expect("the shares");
        let shares = playlist.expect("a playlist").shares;
        let with_guest = shares.iter().any(|share| share.user_id == guest);
        format!("{name}, {with_guest}: {}", lab.entries(list).await)
    };
    // Each caller's answers to the requests below, and what their changes
    // leave: all of it when they may, else nothing.
    let answers = async || {
        let mut answers = Vec::new();
        for (user, token) in &users {
            // For the caller to take away: only who may edit gets that far.
            let share = json!({"CanEdit": false});
            let path = format!("{at}/Users/{guest}");
            let (status, _) = lab.call(&owner.1, Method::POST, &path, &share).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let mut codes = Vec::new();
            let gamma = film(2).simple();
            for (method, path, body, changed) in [
                (Method::GET, at.clone(), Value::Null, None),
                (Method::GET, format!("{at}/Items"), Value::Null, None),
                (Method::GET, format!("{at}/Users"), Value::Null, None),
                (Method::GET, format!("{at}/Users/{user}"), Value::Null, None),
                (
                    Method::POST,
                    at.clone(),
                    json!({"Name": user}),
                    Some("true: Alpha Beta"),
                ),
                (
                    Method::POST,
                    format!("{at}/Items?ids={gamma}"),
                    Value::Null,
                    Some("true: Alpha Beta Gamma"),
                ),
                (
                    Method::POST,
                    format!("{at}/Items/{gamma}/Move/0"),
                    Value::Null,
                    Some("true: Gamma Alpha Beta"),
                ),
                (
                    Method::DELETE,
                    format!("{at}/Items?entryIds={gamma}"),
                    Value::Null,
                    Some("true: Alpha Beta"),
                ),
                (
                    Method::POST,
                    format!("{at}/Users/{guest}"),
                    share.clone(),
                    Some("true: Alpha Beta"),
                ),
                (
                    Method::DELETE,
                    format!("{at}/Users/{guest}"),
                    Value::Null,
                    Some("false: Alpha Beta"),
                ),
            ] {
                let step = format!("{method} {path} as {user}");
                let before = stored().await;
                let (status, _) = lab.call(token, method, &path, &body).await;
                lab.settle().await;
                let expected = match changed {
                    Some(changed) if status.is_success() => format!("{user}, {changed}"),
                    _ => before,
                };
                assert_eq!(stored().await, expected, "{step}: {status}");
                codes.push(status.as_str().to_owned());
            }
            let lists = format!("/Items?userId={user}&recursive=true&includeItemTypes=Playlist");
            let (_, lists) = lab.call(token, Method::GET, &lists, &Value::Null).await;
            assert_eq!(
                lists["Items"][0]["Id"] == list,
                codes[0] == "200",
                "{lists}"
            );
            answers.push(codes.join(" "));
        }
        answers
    };
    let change = async |method: Method, path: String, body: Value| {
        let (status, answer) = lab.call(&owner.1, method, &path, &body).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{path}: {answer}");
    };

    // The owner, the reader, the editor, the other user, the administrator.
    assert_eq!(answers().await, [ALL, READ, EDIT, NOTHING, NOTHING]);
    change(Method::POST, at.clone(), json!({"IsPublic": true})).await;
    assert_eq!(answers().await, [ALL, READ, EDIT, READ_PUBLIC, READ_PUBLIC]);
    change(Method::POST, at.clone(), json!({"IsPublic": false})).await;
    let share = |user: Uuid| format!("{at}/Users/{user}");
    change(Method::POST, share(reader.0), json!({"CanEdit": true})).await;
    change(Method::DELETE, share(editor.0), Value::Null).await;
    change(Method::POST, share(other.0), json!({"CanEdit": false})).await;
    assert_eq!(answers().await, [ALL, EDIT, NOTHING, READ, NOTHING]);

    // The owner deletes it, and an administrator who sees it.
    let delete = async |(_, token): &(Uuid, String)| {
        let path = format!("/Items/{list}");
        lab.call(token, Method::DELETE, &path, &Value::Null).await.0
    };
    for (user, code) in users[1..].iter().zip([401, 404, 401, 404]) {
        assert_eq!(delete(user).await, code);
    }
    change(Method::POST, at.clone(), json!({"IsPublic": true})).await;
    assert_eq!(delete(&editor).await, 401);
    assert_eq!(delete(&lab.admin).await, 204);
    assert_eq!(delete(&owner).await, 404);
}

/// Two collections of one name keep their places on the pages of a film's
/// collections when the film leaves the first and comes back between the pages.
#[tokio::test]
async fn collections_of_one_name_keep_their_places() {
    let lab = Lab::new().await;
    let alpha = film(0).simple();
    let mut made = Vec::new();
    for _ in 0..2 {
        let path = format!("/Collections?name=Set&ids={alpha}");
        made.push(lab.ok(Method::POST, &path, Value::Null).await["Id"].clone());
    }
    lab.scanned().await;
    let page = async |start: usize| {
        let path = format!("/Items/{alpha}/Collections?startIndex={start}&limit=1");
        lab.ok(Method::GET, &path, Value::Null).await["Items"][0]["Id"].clone()
    };
    let first = page(0).await;
    let path = format!(
        "/Collections/{}/Items?ids={alpha}",
        first.as_str().expect("an id")
    );
    lab.ok(Method::DELETE, &path, Value::Null).await;
    lab.ok(Method::POST, &path, Value::Null).await;
    let mut pages = [first, page(1).await];
    pages.sort_by_key(ToString::to_string);
    made.sort_by_key(ToString::to_string);
    assert_eq!(pages.as_slice(), made);
}
