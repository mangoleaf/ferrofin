//! The same files on SQLite and on PostgreSQL: scanned, changed over HTTP and on
//! disk, deleted, put back and refreshed, they leave the same rows in every
//! table.
//!
//! The server is the real composition root, first over SQLite in memory and then
//! over PostgreSQL. Item and library ids come from paths, so the second life
//! gets the first one's directories, emptied. A stand-in for `ffprobe` answers
//! for each file; no provider is asked.
//!
//! What may differ is named: [`every_row`] reads the ids drawn at random (of a
//! person, a genre or other value, an image, a snapshot and a change) as what they
//! stand for, and a time of this run as the step it falls in; [`Server::keep`] does it
//! for the account and its token. [`Server::start`] takes out the row
//! `normalized_usernames_icu_v1` of `"FerrofinMeta"`, the mark of a repair that only
//! SQLite needs. Texts are compared byte for byte, JSON too.
//!
//! Skipped without a PostgreSQL server
//! ([`TEST_DATABASE_URL`](ferrofin_db::test_support::postgres::TEST_DATABASE_URL)).

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Utc};
use ferrofin_db::Database;
use ferrofin_db::sql;
use ferrofin_db::test_support::postgres::TestServer;
use ferrofin_db::test_support::rows::{Rows, differences, every_row};
use ferrofin_db::test_support::sqlite_test_db;
use ferrofin_server::config::Config;
use ferrofin_server::state::{WiredApp, build_app_state};
use ferrofin_traits::library::ScanTrigger;
use ferrofin_traits::providers::{MetadataRefreshMode, MetadataRefreshOptions};
use serde_json::{Value, json};
use tower::ServiceExt as _;

const CLIENT: &str = r#"MediaBrowser Client="scans", Device="test", DeviceId="scans", Version="1""#;

/// The libraries: name, content type and folder.
const LIBRARIES: [(&str, &str, &str); 5] = [
    ("Films", "movies", "films"),
    ("Shows", "tvshows", "shows"),
    ("Music", "music", "music"),
    ("Books", "books", "books"),
    ("Photos", "homevideos", "photos"),
];

/// When every file of the first scan was last changed.
const FILES_CHANGED: Duration = Duration::from_secs(1_600_000_000);

/// A 1×1 PNG.
const PNG: [u8; 69] = [
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8, 0xdf, 0xc0, 0x00,
    0x00, 0x04, 0x01, 0x01, 0x80, 0xc5, 0x2a, 0x18, 0x5d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e,
    0x44, 0xae, 0x42, 0x60, 0x82,
];

const AMELIE: &str = "films/Amélie (2001)/Amélie (2001).mkv";
const HEAT_4K: &str = "films/Heat (1995)/Heat (1995) - 4K.mkv";
const HEAT_HD: &str = "films/Heat (1995)/Heat (1995) - HD.mkv";
const EPISODE: &str = "shows/Été (2010)/Season 01/Été S01E01.mkv";
const TRACK: &str = "music/Zoë Tester/Émile/01 - Été.flac";

fn write(path: &Path, contents: impl AsRef<[u8]>, changed: SystemTime) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
    std::fs::write(path, contents).expect("a file");
    let file = std::fs::File::options().write(true).open(path);
    file.and_then(|file| file.set_modified(changed))
        .expect("the time of the change");
}

/// The time a step starts. The kernel dates a new file by its last clock tick, up to
/// 10 ms ago, so the step waits for the next tick before it makes one.
async fn begin_step() -> DateTime<Utc> {
    let start = Utc::now();
    tokio::time::sleep(Duration::from_millis(20)).await;
    start
}

fn first_change() -> SystemTime {
    SystemTime::UNIX_EPOCH + FILES_CHANGED
}

/// Films with an NFO, extras, subtitles and versions, a series with and one
/// without season folders, tagged music with a playlist file, a book and photos.
fn write_media(root: &Path) {
    let nfo = |kind: &str, body: &str| {
        format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<{kind}>{body}</{kind}>\n")
    };
    let film = nfo(
        "movie",
        "<title>Le Fabuleux Destin d’Amélie</title><originaltitle>Amélie 東</originaltitle>\
         <year>2001</year><premiered>2001-04-25</premiered><mpaa>R</mpaa><rating>8.3</rating>\
         <plot>Text with 'quotes' &amp; \"more\".</plot><genre>Comédie</genre><genre>Drama</genre>\
         <studio>Ünïcode Films</studio><tag>paris</tag><uniqueid type=\"tmdb\">194</uniqueid>\
         <uniqueid type=\"imdb\" default=\"true\">tt0211915</uniqueid>\
         <actor><name>Zoë Tester</name><role>Amélie</role><order>0</order></actor>\
         <actor><name>Bob Example</name><role></role><order>1</order></actor>\
         <director>Ann Example</director>",
    );
    let show = nfo(
        "tvshow",
        "<title>Été</title><year>2010</year><genre>Drama</genre><studio>Ünïcode Films</studio>\
         <uniqueid type=\"tvdb\">55</uniqueid><status>Continuing</status>\
         <actor><name>Zoë Tester</name><role>Herself</role></actor>",
    );
    let episode = nfo(
        "episodedetails",
        "<title>Premier été</title><season>1</season><episode>1</episode><aired>2010-06-21</aired>\
         <plot>One.</plot><director>Ann Example</director>",
    );
    let opf = r#"<?xml version="1.0" encoding="utf-8"?>
        <package xmlns="http://www.idpf.org/2007/opf" version="2.0">
        <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"
          xmlns:opf="http://www.idpf.org/2007/opf"><dc:title>Café Noir</dc:title>
        <dc:creator opf:role="aut">Ann Example</dc:creator><dc:subject>Crime</dc:subject>
        <dc:publisher>Éditions</dc:publisher><dc:date>1999-01-02</dc:date></metadata></package>"#;
    for (path, contents) in [
        (AMELIE, &b"film"[..]),
        ("films/Amélie (2001)/movie.nfo", film.as_bytes()),
        ("films/Amélie (2001)/poster.png", &PNG),
        ("films/Amélie (2001)/Amélie (2001).en.srt", b"1\n"),
        ("films/Amélie (2001)/Amélie (2001)-trailer.mkv", b"trailer"),
        ("films/Amélie (2001)/extras/Making Of.mkv", b"extra"),
        (HEAT_4K, b"4k"),
        (HEAT_HD, b"hd"),
        ("films/Loose.mkv", b"loose"),
        ("films/Loose Too.mkv", b"loose"),
        ("shows/Été (2010)/tvshow.nfo", show.as_bytes()),
        ("shows/Été (2010)/Season 01/season01-poster.png", &PNG),
        (EPISODE, b"episode"),
        (
            "shows/Été (2010)/Season 01/Été S01E01.nfo",
            episode.as_bytes(),
        ),
        ("shows/Été (2010)/Season 01/Été S01E02-E03.mkv", b"episode"),
        ("shows/Été (2010)/Specials/Été S00E01.mkv", b"special"),
        ("shows/Flat/Flat S01E01.mkv", b"episode"),
        ("shows/Flat/Flat S02E01.mkv", b"episode"),
        (TRACK, b"track"),
        ("music/Zoë Tester/Émile/02 - Noon.flac", b"track"),
        ("music/Zoë Tester/Émile/cover.png", &PNG),
        ("music/Ann Example/First Light/01 - Dawn.flac", b"track"),
        (
            "music/Mix.m3u",
            "Ann Example/First Light/01 - Dawn.flac\nZoë Tester/Émile/02 - Noon.flac\n".as_bytes(),
        ),
        ("books/Café Noir/Café Noir.epub", b"book"),
        ("books/Café Noir/metadata.opf", opf.as_bytes()),
        ("photos/Trip 2019/IMG_1.png", &PNG),
        ("photos/Trip 2019/IMG_2.png", &PNG),
    ] {
        write(&root.join(path), contents, first_change());
    }
}

/// Stands in for `ffprobe`: a tagged track for each music file, a video with
/// chapters and three streams for any other.
fn write_probe(at: &Path) {
    let track = |title: &str, number: u32, album: &str, artist: &str| {
        json!({
            "streams": [{"index": 0, "codec_type": "audio", "codec_name": "flac", "channels": 2,
                "sample_rate": "44100"}],
            "format": {"format_name": "flac", "duration": "300.5", "size": "5", "bit_rate": "900000",
                "tags": {"title": title, "track": number.to_string(), "album": album,
                    "artist": artist, "album_artist": artist, "genre": "Ambient;Élan",
                    "date": "1999"}}
        })
    };
    let video = json!({
        "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080,
                "avg_frame_rate": "24000/1001", "level": 41, "pix_fmt": "yuv420p"},
            {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 6,
                "tags": {"language": "fre", "title": "Français"}},
            {"index": 2, "codec_type": "subtitle", "codec_name": "subrip",
                "disposition": {"forced": 1}, "tags": {"language": "eng"}}
        ],
        "chapters": [
            {"id": 0, "start_time": "0.0", "end_time": "30.0", "tags": {"title": "Début"}},
            {"id": 1, "start_time": "30.0", "end_time": "60.0", "tags": {"title": "Fin"}}
        ],
        "format": {"format_name": "matroska,webm", "duration": "60.04", "size": "5",
            "bit_rate": "1000"}
    });
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n\
         *'01 - Été'*) echo '{}' ;;\n*'02 - Noon'*) echo '{}' ;;\n*'01 - Dawn'*) echo '{}' ;;\n\
         *) echo '{video}' ;;\nesac\n",
        track("Été", 1, "Émile", "Zoë Tester"),
        track("Noon", 2, "Émile", "Zoë Tester"),
        track("Dawn", 1, "First Light", "Ann Example"),
    );
    write(at, script, first_change());
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o755)).expect("executable");
}

/// A server over `db`, its administrator signed in, and what every table held
/// after each step.
struct Server {
    root: PathBuf,
    db: Database,
    wired: WiredApp,
    token: String,
    user: String,
    /// When each step started.
    steps: Vec<DateTime<Utc>>,
    taken: Vec<(&'static str, Rows)>,
}

impl Server {
    async fn start(root: &Path, db: Database) -> Self {
        let steps = vec![begin_step().await];
        write_media(root);
        let config = Config::test_stub(&root.join("server"));
        for dir in [&config.data_dir, &config.config_dir, &config.cache_dir] {
            std::fs::create_dir_all(dir).expect("the server's directories");
        }
        let ffprobe = root.join("server/ffprobe");
        write_probe(&ffprobe);
        let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
            encoder_app_path_display: None,
            ffmpeg: root.join("server/no-ffmpeg"),
            ffprobe,
            capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
            chromaprint_muxer: false,
        };
        let (shutdown, _) = tokio::sync::oneshot::channel();
        let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown)
            .await
            .expect("wire app state");
        ferrofin_server::seed::seed_default_admin(wired.state.users.as_ref(), &config)
            .await
            .expect("seed admin");
        // The mark of a repair a new PostgreSQL database has nothing for.
        sql::query(r#"DELETE FROM "FerrofinMeta" WHERE "Key" = ?1"#)
            .bind(ferrofin_db::repair_markers::NORMALIZED_USERNAMES)
            .execute(db.writer())
            .await
            .expect("take out the mark");
        let mut server = Self {
            root: root.to_owned(),
            db,
            wired,
            token: String::new(),
            user: String::new(),
            steps,
            taken: Vec::new(),
        };
        let signed_in = server
            .call(
                "POST",
                "/Users/AuthenticateByName",
                Some(json!({"Username": "admin", "Pw": ""})),
            )
            .await;
        let text = |value: &Value| value.as_str().expect("text").to_owned();
        server.token = text(&signed_in["AccessToken"]);
        server.user = text(&signed_in["User"]["Id"]);
        // No fetcher: nothing is asked of a provider, or drawn from a video.
        let types: Vec<Value> = [
            "Movie",
            "Series",
            "Season",
            "Episode",
            "MusicAlbum",
            "MusicArtist",
            "Audio",
            "Book",
            "Photo",
            "PhotoAlbum",
            "Video",
            "BoxSet",
        ]
        .iter()
        .map(|kind| json!({"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}))
        .collect();
        for (name, kind, folder) in LIBRARIES {
            let path = root.join(folder);
            let options = json!({"LibraryOptions": {"EnablePhotos": true, "TypeOptions": types,
                "EnableRealtimeMonitor": false, "PathInfos": [{"Path": path}]}});
            let uri = format!(
                "/Library/VirtualFolders?name={name}&collectionType={kind}&refreshLibrary=false"
            );
            server.call("POST", &uri, Some(options)).await;
        }
        server
    }

    /// Sends a request that has to succeed; its answer.
    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> Value {
        let auth = format!(r#"{CLIENT}, Token="{}""#, self.token);
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |json| Body::from(json.to_string())))
            .expect("request");
        let answer = ferrofin_api::create_router(self.wired.state.clone())
            .oneshot(request)
            .await
            .expect("answer");
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .expect("body");
        assert!(
            matches!(status, StatusCode::OK | StatusCode::NO_CONTENT),
            "{method} {uri}: {status} {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    /// The id of the item at `path`.
    async fn id(&self, path: &str) -> String {
        let path = self.root.join(path);
        let found: String = sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Path" = ?1"#)
            .bind(path.to_string_lossy().into_owned())
            .fetch_one(self.db.pool())
            .await
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        found.replace('-', "").to_lowercase()
    }

    async fn scan(&self) {
        let library = &self.wired.state.library;
        let ended = library.run_library_scan(ScanTrigger::Api, None).await;
        assert!(ended.expect("scan"), "the scan ran to its end");
    }

    /// Keeps the rows of every table as they are `after` this step, with a
    /// word for what the server draws at random: the account and its token.
    async fn keep(&mut self, after: &'static str) {
        let dashed = uuid::Uuid::parse_str(&self.user).expect("an id");
        let drawn = [
            (dashed.to_string().to_uppercase(), "{USER}"),
            (dashed.to_string(), "{user}"),
            (self.user.clone(), "{user, no dashes}"),
            (self.token.clone(), "{token}"),
        ];
        let mut rows = every_row(&self.db, &self.steps).await;
        for rows in rows.values_mut() {
            for value in rows.iter_mut().flat_map(|row| row.values_mut()) {
                for (id, word) in &drawn {
                    *value = value.replace(id, word);
                }
            }
            rows.sort_unstable();
        }
        self.taken.push((after, rows));
        self.steps.push(begin_step().await);
    }

    /// Edits, watch state, merged versions, a collection and a playlist, as a
    /// client makes them.
    async fn edit_over_http(&self) {
        let user = &self.user;
        let [film, episode, track, loose, other] = [
            self.id(AMELIE).await,
            self.id(EPISODE).await,
            self.id(TRACK).await,
            self.id("films/Loose.mkv").await,
            self.id("films/Loose Too.mkv").await,
        ];
        let mut edited = self
            .call("GET", &format!("/Items/{film}?userId={user}"), None)
            .await;
        edited["Overview"] = json!("Édité.");
        edited["Tags"] = json!(["edited", "Ünïcode"]);
        edited["Genres"] = json!(["Comedy", "drama"]);
        edited["CommunityRating"] = json!(6.25);
        edited["People"] = json!([{"Name": "Bob Example", "Type": "Actor", "Role": "Guest"}]);
        edited["LockedFields"] = json!(["Overview"]);
        self.call("POST", &format!("/Items/{film}"), Some(edited))
            .await;
        for id in [&film, &episode, &track] {
            let uri = format!("/UserPlayedItems/{id}?userId={user}");
            self.call("POST", &uri, None).await;
        }
        let uri = format!("/UserFavoriteItems/{film}?userId={user}");
        self.call("POST", &uri, None).await;
        let uri = format!("/Videos/MergeVersions?ids={loose},{other}");
        self.call("POST", &uri, None).await;
        let uri = format!("/Collections?name=Set&ids={film},{loose}");
        self.call("POST", &uri, None).await;
        // The scan of the first collection's new library ends before the playlist
        // brings a genre: the end of a scan fills in the rows of new ones.
        self.settle().await;
        let list = json!({"Name": "Liste é", "Ids": [track, film, episode], "UserId": user});
        self.call("POST", "/Playlists", Some(list)).await;
        self.settle().await;
    }

    /// Waits for what an edit leaves to run behind it: the queued refreshes,
    /// and the scan the first collection's new library gets.
    async fn settle(&self) {
        let recorded =
            r#"SELECT COUNT(*) FROM "FerrofinMeta" WHERE "Key" LIKE 'library_scanned_by:%'"#;
        // Half a minute; it takes less than a second.
        for _ in 0..600 {
            let folders = self.call("GET", "/Library/VirtualFolders", None).await;
            let folders = folders.as_array().expect("the libraries");
            let idle = folders.iter().all(|one| one["RefreshStatus"] == "Idle");
            let scanned: i64 = sql::query_scalar(recorded)
                .fetch_one(self.db.pool())
                .await
                .expect("count");
            if idle
                && usize::try_from(scanned) == Ok(folders.len())
                && !self
                    .wired
                    .state
                    .providers
                    .is_processing_refresh_queue()
                    .await
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the server never went idle");
    }

    /// An NFO rewritten, a file grown, others added, renamed and removed.
    fn change_files(&self) {
        let now = SystemTime::now();
        let at = |path: &str| self.root.join(path);
        // Read again only when it is newer than the row's save by more than a minute.
        let show = at("shows/Été (2010)/tvshow.nfo");
        let text = std::fs::read_to_string(&show).expect("the NFO");
        let text = text.replace(
            "<genre>Drama</genre>",
            "<genre>Mystère</genre><tag>new</tag>",
        );
        write(&show, text, now + Duration::from_secs(600));
        write(&at(EPISODE), "a longer episode", now);
        write(&at("shows/Été (2010)/Season 01/Été S01E04.mkv"), "new", now);
        write(&at("films/Neu (2005)/Neu (2005).mkv"), "new", now);
        write(&at("films/Neu (2005)/poster.png"), PNG, now);
        std::fs::rename(at("shows/Flat"), at("shows/Flat Renamed")).expect("rename");
        std::fs::remove_file(at(HEAT_HD)).expect("remove a version");
        std::fs::remove_dir_all(at("music/Ann Example/First Light")).expect("remove an album");
        std::fs::remove_file(at("photos/Trip 2019/IMG_2.png")).expect("remove a photo");
        write(
            &at("music/Mix.m3u"),
            "Zoë Tester/Émile/01 - Été.flac\n",
            now,
        );
    }

    /// The library's life, from the first scan to the removal of a library.
    async fn live(mut self) -> Vec<(&'static str, Rows)> {
        self.keep("the server's start").await;
        self.scan().await;
        self.keep("the first scan").await;
        self.scan().await;
        self.keep("a scan of the same files").await;
        // A collection's file keeps the time it was made in whole seconds.
        let second = 1_001 - u64::from(Utc::now().timestamp_subsec_millis() % 1_000);
        tokio::time::sleep(Duration::from_millis(second)).await;
        self.edit_over_http().await;
        self.keep("the edits").await;
        self.scan().await;
        self.keep("a scan after the edits").await;
        self.change_files();
        self.scan().await;
        self.keep("a scan of changed files").await;

        for path in [AMELIE, "shows/Été (2010)", TRACK] {
            let uri = format!("/Items/{}", self.id(path).await);
            self.call("DELETE", &uri, None).await;
            assert!(!self.root.join(path).exists(), "{path} is still there");
        }
        self.keep("three deletions").await;
        write_media(&self.root);
        self.scan().await;
        self.keep("a scan of files that came back").await;

        let library = &self.wired.state.library;
        let films = self.id("films").await.parse().expect("an id");
        let folder = library.get_item_by_id(films).await.expect("read");
        let folder = folder.expect("the films' folder");
        let options = MetadataRefreshOptions {
            metadata_refresh_mode: MetadataRefreshMode::FullRefresh,
            image_refresh_mode: MetadataRefreshMode::FullRefresh,
            replace_all_metadata: true,
            replace_all_images: true,
            ..MetadataRefreshOptions::default()
        };
        let refreshed = library.refresh_full_item(&folder, &options).await;
        assert!(refreshed.expect("refresh"), "the refresh ran to its end");
        self.keep("a refresh that replaces everything").await;

        let uri = "/Library/VirtualFolders?name=Shows&refreshLibrary=false";
        self.call("DELETE", uri, None).await;
        self.scan().await;
        self.keep("a library's removal").await;
        for task in self.wired.background {
            task.abort();
        }
        self.taken
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_library_scanned_edited_and_deleted_leaves_the_same_rows() {
    let Some(server) = TestServer::from_env() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("a directory");
    let root = tmp.path().join("life");
    let mut lives = Vec::new();
    for db in [sqlite_test_db().await, server.migrated().await.open().await] {
        lives.push(Server::start(&root, db).await.live().await);
        std::fs::remove_dir_all(&root).expect("empty the directory");
    }
    let [sqlite, postgres] = &lives[..] else {
        unreachable!("two databases");
    };
    let rows = |step: &str, table: &str| {
        let taken = sqlite.iter().find(|(after, _)| *after == step);
        &taken.expect("the step").1[table]
    };
    for table in [
        "ActivityLogs",
        "AncestorIds",
        "BaseItemImageInfos",
        "BaseItemProviders",
        "Chapters",
        "ItemValuesMap",
        "LinkedChildren",
        "MediaStreamInfos",
        "PeopleBaseItemMap",
        "UserData",
    ] {
        let rows = rows("a scan after the edits", table);
        assert!(!rows.is_empty(), "{table} has nothing to compare");
    }
    let items = rows("a scan after the edits", "BaseItems");
    for kind in [
        ".Movie",
        ".Series",
        ".Season",
        ".Episode",
        ".MusicArtist",
        ".MusicAlbum",
        ".Audio",
        ".Book",
        ".Photo",
        ".PhotoAlbum",
        ".Playlist",
        ".BoxSet",
    ] {
        let kind = format!("{kind}\"");
        assert!(
            items.iter().any(|row| row["Type"].ends_with(&kind)),
            "no {kind}"
        );
    }
    for column in ["ExtraType", "OwnerId", "PrimaryVersionId"] {
        let set = items.iter().filter(|row| row[column] != "NULL").count();
        assert!(set >= 2, "{set} items have {column}");
    }
    let list = |row: &&BTreeMap<String, String>| row["Path"].ends_with("Mix.m3u\"");
    let list = &items.iter().find(list).expect("the playlist file")["Id"];
    let members = rows("a scan after the edits", "LinkedChildren").iter();
    let members = members.filter(|row| row["ParentId"] == *list).count();
    assert_eq!(members, 2, "the playlist file's tracks");
    let detached = |step: &str| {
        let data = rows(step, "UserData").iter();
        data.filter(|row| row["RetentionDate"] != "NULL").count()
    };
    assert!(detached("three deletions") > 0);
    let back = "a scan of files that came back";
    let watched: BTreeSet<&String> = rows(back, "UserData")
        .iter()
        .map(|row| &row["ItemId"])
        .collect();
    assert_eq!((detached(back), watched.len()), (0, 3), "given back");
    let snapshots = rows(back, "FerrofinUserDataRetentionSnapshots");
    assert_eq!(snapshots.len(), 0, "{snapshots:?}");

    let mut found = Vec::new();
    for ((after, sqlite), (_, postgres)) in sqlite.iter().zip(postgres) {
        let differ = differences(sqlite, postgres);
        if !differ.is_empty() {
            found.push(format!("after {after}:\n{}", differ.join("\n")));
        }
    }
    assert!(
        found.is_empty(),
        "SQLite is not PostgreSQL {}",
        found.join("\n")
    );
}
