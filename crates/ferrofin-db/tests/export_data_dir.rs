//! `ferrofin_db::export::export_data_dir`, the copy of a stopped data directory
//! that `ferrofin-server export-jellyfin` writes (gl-1548): the tree copied,
//! the database snapshot holding what the write-ahead log held, the source
//! left as it was, and a source that changes during the export refused.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ferrofin_db::export::{
    ArtRelocation, CarriedRows, ContainerFile, DatabaseEdits, DroppedObjects, DroppedTable,
    EXPORTED_DATABASE, FirstStartCounts, HistoryRewrite, IdentityLink, Layout, LeftOut,
    LibraryContainer, MirroredLiveTv, PathRewrite, RecordingRow, SeriesTimerRow, SourceDirs,
    TimerRow, export_data_dir,
};
use ferrofin_db::{Database, DbError};
use sqlx::ConnectOptions as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The build these tests export as, whose start each source records.
const BUILD: &str = "v0.0.0-test";

/// What makes a test database one this build's start left, which the export
/// requires (gl-1910): Ferrofin's migration table at this build's last
/// migration, and the record of a start of [`BUILD`].
fn started() -> [String; 4] {
    [
        "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY)".to_owned(),
        format!(
            "INSERT INTO _sqlx_migrations VALUES ({})",
            ferrofin_db::schema_head()
        ),
        r#"CREATE TABLE "FerrofinMeta" ("Key" TEXT PRIMARY KEY, "Value" TEXT NOT NULL)"#.to_owned(),
        format!(
            r#"INSERT INTO "FerrofinMeta" VALUES ('{}', '{BUILD}')"#,
            ferrofin_db::STARTED_KEY
        ),
    ]
}

/// Every file under `root`, relative to it, with its bytes.
fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                found.insert(path.strip_prefix(root).unwrap().to_owned(), bytes);
            }
        }
    }
    found
}

/// Writes a SQLite database to `database` (and its `-wal`) as a killed server
/// leaves it: three committed rows, all of them still in the write-ahead log.
async fn database_with_unfolded_log(scratch: &Path, database: &Path) {
    let live = scratch.join("live.db");
    let mut conn = SqliteConnectOptions::new()
        .filename(&live)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .pragma("wal_autocheckpoint", "0")
        .connect()
        .await
        .unwrap();
    // Ferrofin's own bookkeeping: a Ferrofin database this build started.
    for statement in started() {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::query("CREATE TABLE Items (Name TEXT NOT NULL)")
        .execute(&mut conn)
        .await
        .unwrap();
    for name in ["one", "two", "three"] {
        sqlx::query("INSERT INTO Items (Name) VALUES (?)")
            .bind(name)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    // Copied while the connection holds the log open, so the log is not folded in.
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    std::fs::copy(&live, database).unwrap();
    std::fs::copy(with_suffix(&live, "-wal"), with_suffix(database, "-wal")).unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    assert!(
        std::fs::metadata(with_suffix(database, "-wal"))
            .unwrap()
            .len()
            > 0
    );
}

/// A data directory in Jellyfin's layout, its database's commits in the log, a
/// stale `-shm` beside it, and some artwork and configuration.
async fn source(scratch: &Path) -> PathBuf {
    let source = scratch.join("source");
    database_with_unfolded_log(scratch, &source.join(EXPORTED_DATABASE)).await;
    std::fs::write(
        with_suffix(&source.join(EXPORTED_DATABASE), "-shm"),
        [7_u8; 64],
    )
    .unwrap();
    std::fs::create_dir_all(source.join("metadata/library/ab/ab12")).unwrap();
    std::fs::write(
        source.join("metadata/library/ab/ab12/poster.jpg"),
        b"jpeg bytes",
    )
    .unwrap();
    std::fs::create_dir_all(source.join("config")).unwrap();
    std::fs::write(source.join("config/system.json"), b"{}").unwrap();
    source
}

/// The `Name` of every row in the exported database's `Items`.
async fn exported_names(out: &Path) -> Vec<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(out.join(EXPORTED_DATABASE))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let names = sqlx::query_scalar("SELECT Name FROM Items ORDER BY rowid")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    names
}

#[tokio::test]
async fn the_export_copies_the_tree_and_folds_the_log_into_the_snapshot() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    // Jellyfin's pre-10.11 migration list, which Jellyfin 12.4 would read
    // again, and the copy Jellyfin 10.11 renamed it to, which it never reads.
    let listing = b"<MigrationOptions><Applied><ValueTupleOfGuidString><Item1>9b354818-94d5-4b68-ac49-e35cb85f9d84</Item1><Item2>CreateNetworkConfiguration</Item2></ValueTupleOfGuidString></Applied></MigrationOptions>";
    for name in ["migrations.xml", "migrations.xml.backup"] {
        std::fs::write(source.join("config").join(name), listing).unwrap();
    }
    let out = scratch.path().join("out");
    let before = files(&source);

    let summary = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(
        files(&source),
        before,
        "the source is left byte for byte as it was"
    );
    let copied = files(&out);
    assert_eq!(
        copied[Path::new("metadata/library/ab/ab12/poster.jpg")],
        b"jpeg bytes"
    );
    assert_eq!(copied[Path::new("config/system.json")], b"{}");
    assert!(!copied.contains_key(Path::new("config/migrations.xml")));
    assert!(copied.contains_key(Path::new("config/migrations.xml.backup")));
    // The database is the snapshot alone: none of the source's companion files.
    assert_eq!(
        copied
            .keys()
            .filter(|path| path.starts_with("data"))
            .collect::<Vec<_>>(),
        [Path::new(EXPORTED_DATABASE)]
    );
    assert_eq!(summary.files, 3);
    assert_eq!(summary.database, out.join(EXPORTED_DATABASE));
    // A native database has no Jellyfin history: it is given a fresh
    // install's (tests/export_history.rs checks its ids); Ferrofin's own
    // table goes.
    assert_eq!(summary.edits.history.recorded.len(), 105);
    assert_eq!(
        summary.edits,
        DatabaseEdits {
            history: HistoryRewrite {
                generation: None,
                recorded: summary.edits.history.recorded.clone(),
                left_to_run: Vec::new(),
            },
            dropped: DroppedObjects {
                tables: vec![
                    DroppedTable {
                        name: "FerrofinMeta".to_owned(),
                        rows: 1
                    },
                    DroppedTable {
                        name: "_sqlx_migrations".to_owned(),
                        rows: 1
                    },
                ],
                indexes: Vec::new(),
            },
            // It holds none of Jellyfin's tables.
            rebuilt: Vec::new(),
            paths: PathRewrite {
                moves: summary.edits.paths.moves.clone(),
                ..PathRewrite::default()
            },
            // (the moves themselves are checked below)
            carried: CarriedRows::default(),
            counts: FirstStartCounts::default(),
            art: ArtRelocation::default(),
            data: 0,
            stale_containers: Vec::new(),
        }
    );
    assert_eq!(summary.left_out.len(), 0);
    // The source's own directory moves to the layout's, for the paths written
    // into files.
    assert_eq!(
        summary
            .edits
            .paths
            .moved(&format!("{}/data/livetv/x.ts", source.display())),
        Some("/config/data/livetv/x.ts".to_owned())
    );
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[tokio::test]
async fn two_exports_of_one_source_hold_the_same_database() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let database = source.join(EXPORTED_DATABASE);
    let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &first,
        BUILD,
    )
    .await
    .unwrap();
    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &second,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(files(&first), files(&second));
}

#[tokio::test]
async fn a_native_database_is_exported_in_place_of_a_leftover_jellyfin_one() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    database_with_unfolded_log(scratch.path(), &source.join("ferrofin.db")).await;
    // An older database at Jellyfin's place, with a log of its own.
    std::fs::create_dir_all(source.join("data")).unwrap();
    std::fs::write(source.join(EXPORTED_DATABASE), b"not this one").unwrap();
    std::fs::write(
        with_suffix(&source.join(EXPORTED_DATABASE), "-wal"),
        b"nor this",
    )
    .unwrap();
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join("ferrofin.db"),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let copied = files(&out);
    assert!(!copied.contains_key(Path::new("ferrofin.db")));
    assert!(!copied.contains_key(&with_suffix(Path::new(EXPORTED_DATABASE), "-wal")));
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[tokio::test]
async fn a_source_that_changes_during_the_export_fails_it() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    // An output inside the source writes into the source: the digest taken
    // after the export finds the output's files there.
    let out = source.join("export");

    let error = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap_err();

    let DbError::ExportSourceChanged { changed } = error else {
        panic!("expected the source to be reported changed, got {error}");
    };
    assert!(changed.contains(&"export".to_owned()), "{changed:?}");
    assert!(
        changed.iter().all(|path| path.starts_with("export")),
        "{changed:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_data_directory_is_copied_and_its_target_left_alone() {
    let scratch = tempfile::tempdir().unwrap();
    let shared = scratch.path().join("shared");
    database_with_unfolded_log(scratch.path(), &shared.join("jellyfin.db")).await;
    let source = scratch.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::os::unix::fs::symlink("../shared", source.join("data")).unwrap();
    let before = files(&shared);
    // Beside the source: a copied link `../shared` would lead from here to the
    // same directory, and the snapshot would be written through it.
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let data = std::fs::symlink_metadata(out.join("data")).unwrap();
    assert!(data.is_dir(), "a real directory, not a link");
    assert_eq!(
        files(&shared),
        before,
        "the link's target is left as it was"
    );
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_database_is_read_where_sqlite_keeps_its_log() {
    let scratch = tempfile::tempdir().unwrap();
    let real = scratch.path().join("real");
    // SQLite keeps the log beside the real file, not beside the link.
    database_with_unfolded_log(scratch.path(), &real.join("ferrofin.db")).await;
    let source = scratch.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::os::unix::fs::symlink(real.join("ferrofin.db"), source.join("ferrofin.db")).unwrap();
    let before = files(&real);
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join("ferrofin.db"),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(files(&real), before);
    assert!(!out.join("ferrofin.db").exists());
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[tokio::test]
async fn a_missing_or_foreign_database_is_refused_before_anything_is_written() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    std::fs::create_dir_all(source.join("config")).unwrap();
    std::fs::write(source.join("config/system.json"), b"{}").unwrap();
    std::fs::write(source.join("ferrofin.db"), b"not a database at all").unwrap();
    let out = scratch.path().join("out");

    for database in [source.join("missing.db"), source.join("ferrofin.db")] {
        let error = export_data_dir(
            &SourceDirs::new(&source),
            &Layout::docker(),
            &database,
            &out,
            BUILD,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, DbError::Export { .. }), "{error}");
        assert!(!out.exists(), "nothing written for {}", database.display());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_snapshot_keeps_the_database_files_permissions() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let database = source.join(EXPORTED_DATABASE);
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let snapshot = std::fs::metadata(out.join(EXPORTED_DATABASE)).unwrap();
    assert_eq!(snapshot.permissions().mode() & 0o777, 0o600);
}

#[cfg(unix)]
#[tokio::test]
async fn a_read_only_database_is_exported_with_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let database = source.join(EXPORTED_DATABASE);
    for file in [database.clone(), with_suffix(&database, "-wal")] {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o400)).unwrap();
    }
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let snapshot = std::fs::metadata(out.join(EXPORTED_DATABASE)).unwrap();
    assert_eq!(snapshot.permissions().mode() & 0o777, 0o400);
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_database_linked_to_a_file_inside_the_source_is_not_copied_raw() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    database_with_unfolded_log(scratch.path(), &source.join("store/real.db")).await;
    std::os::unix::fs::symlink("store/real.db", source.join("ferrofin.db")).unwrap();
    let out = scratch.path().join("out");

    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join("ferrofin.db"),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let copied = files(&out);
    assert_eq!(
        copied.keys().collect::<Vec<_>>(),
        [Path::new(EXPORTED_DATABASE)],
        "the snapshot alone, not the database or its log"
    );
    assert_eq!(exported_names(&out).await, ["one", "two", "three"]);
}

#[cfg(unix)]
#[tokio::test]
async fn the_database_directory_keeps_its_mode_and_time_after_the_snapshot() {
    use std::os::unix::fs::PermissionsExt as _;
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let data = source.join("data");
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_hours(438_288);
    std::fs::File::open(&data)
        .unwrap()
        .set_modified(old)
        .unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = scratch.path().join("out");

    let exported = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await;

    let copy = std::fs::metadata(out.join("data"));
    // Writable again, so the temporary directory can be removed.
    for dir in [&data, &out.join("data")] {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
    }
    exported.unwrap();
    let copy = copy.unwrap();
    assert_eq!(copy.permissions().mode() & 0o777, 0o555);
    assert_eq!(copy.modified().unwrap(), old);
}

/// A server that ran at `/data`, its metadata directory outside the data
/// directory and its cache inside it, exports in the layout of Jellyfin's
/// docker image (gl-1557): its metadata directory becomes the output's
/// `metadata`, the cache and the data directory's own stale `metadata` are
/// left out, every stored path under a directory of the source is rewritten
/// onto `/config`, a library's and the root's locations in `Data` included
/// (gl-1924), and every one of those resolves in the output.
#[tokio::test]
async fn the_export_is_in_the_docker_layout_and_every_stored_path_resolves_in_it() {
    let scratch = tempfile::tempdir().unwrap();
    let meta = scratch.path().join("meta");
    let image = format!("{}/library/ab/poster.jpg", meta.display());
    let statements = [
        r#"CREATE TABLE "BaseItems" ("Type" TEXT NOT NULL, "Path" TEXT, "Data" TEXT)"#.to_owned(),
        r#"CREATE TABLE "BaseItemImageInfos" ("Path" TEXT NOT NULL)"#.to_owned(),
        r#"CREATE TABLE "ImageInfos" ("Path" TEXT)"#.to_owned(),
        r#"INSERT INTO "BaseItems" VALUES
           ('MediaBrowser.Controller.Entities.AggregateFolder', '/data/root',
            '{"PhysicalLocationsList":["/data/root","/media/movies"]}'),
           ('MediaBrowser.Controller.Entities.UserRootFolder', '/data/root/default', NULL),
           ('MediaBrowser.Controller.Entities.CollectionFolder', '/data/root/default/Movies',
            '{"PhysicalLocationsList":["/data/root/default/Movies","/media/movies"]}'),
           ('MediaBrowser.Controller.Entities.Person', '%MetadataPath%/People/A/Actor', NULL),
           ('MediaBrowser.Controller.Entities.Movies.Movie', '/media/movies/a.mkv', NULL)"#
            .to_owned(),
        format!(r#"INSERT INTO "BaseItemImageInfos" VALUES ('{image}')"#),
        r#"INSERT INTO "ImageInfos" VALUES ('/data/config/users/a/profile.png')"#.to_owned(),
    ]
    .into_iter()
    .chain(started())
    .collect::<Vec<_>>();
    let source = source_with_database(
        scratch.path(),
        &statements.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
    for (root, file) in [
        (&source, "root/default/Movies/movies.mblink"),
        (&source, "config/users/a/profile.png"),
        (&source, "cache/images/resized.jpg"),
        (&source, "metadata/stale.jpg"),
        (&meta, "library/ab/poster.jpg"),
        (&meta, "People/A/Actor/folder.jpg"),
    ] {
        let file = root.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"bytes").unwrap();
    }
    let dirs = SourceDirs {
        metadata: meta.clone(),
        not_needed: vec![source.join("cache"), source.join("log")],
        ..SourceDirs::new(&source)
    };
    let (out, before) = (scratch.path().join("out"), files(&source));

    let docker = Layout::docker();
    let summary = export_data_dir(&dirs, &docker, &source.join(EXPORTED_DATABASE), &out, BUILD)
        .await
        .unwrap();

    assert_eq!(files(&source), before, "the source is left as it was");
    let copied = files(&out);
    for kept in [
        "root/default/Movies/movies.mblink",
        "config/users/a/profile.png",
        "metadata/library/ab/poster.jpg",
        "metadata/People/A/Actor/folder.jpg",
    ] {
        assert!(copied.contains_key(Path::new(kept)), "{kept}");
    }
    assert!(
        !copied
            .keys()
            .any(|path| path.starts_with("cache") || path.ends_with("stale.jpg"))
    );
    assert_eq!(
        summary.left_out,
        [
            (PathBuf::from("metadata"), LeftOut::NotUsed),
            (PathBuf::from("cache"), LeftOut::NotNeeded)
        ]
    );
    assert_eq!(summary.edits.paths.stored, ["/data"]);
    assert_eq!(summary.edits.paths.ran_at.as_deref(), Some("/data"));
    assert_eq!(summary.edits.paths.rewritten, 7);
    let stored = exported_paths(&out).await;
    for path in [
        "/config/metadata/library/ab/poster.jpg",
        "/config/root/default/Movies",
    ] {
        assert!(stored.contains(&path.to_owned()), "{path}");
    }
    for path in &stored {
        let source_dirs = [source.as_path(), meta.as_path(), Path::new("/data")];
        assert!(
            !source_dirs
                .iter()
                .any(|dir| Path::new(path).starts_with(dir)),
            "{path}"
        );
        let Some(inside) = path.strip_prefix("/config/") else {
            assert!(
                path.starts_with("%MetadataPath%/") || path.starts_with("/media/"),
                "{path}"
            );
            continue;
        };
        assert!(out.join(inside).exists(), "{path} resolves in the output");
    }
}

/// Every path the exported database under `out` stores in `BaseItems`,
/// `BaseItemImageInfos` and `ImageInfos`, and every string value of an
/// item's `Data`.
async fn exported_paths(out: &Path) -> Vec<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(out.join(EXPORTED_DATABASE))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let stored = sqlx::query_scalar(
        r#"SELECT "Path" FROM "BaseItems" WHERE "Path" IS NOT NULL
           UNION ALL SELECT "Path" FROM "BaseItemImageInfos"
           UNION ALL SELECT "Path" FROM "ImageInfos"
           UNION ALL SELECT j.value FROM "BaseItems", json_tree("Data") AS j
                     WHERE "Data" IS NOT NULL AND j.type = 'text'"#,
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    stored
}

/// The items of [`the_art_earlier_builds_saved_moves_into_jellyfins_layout`]:
/// a genre, a music album, a movie, one whose name is taken, one whose two
/// images share a file, and one whose image is in the genre's folder.
const GENRE: &str = "11111111-2222-4333-8444-555555555555";
const ALBUM: &str = "AAAAAAAA-0000-4000-8000-000000000001";
const MOVIE: &str = "BBBBBBBB-0000-4000-8000-000000000002";
const TAKEN: &str = "CCCCCCCC-0000-4000-8000-000000000003";
const SHARED: &str = "DDDDDDDD-0000-4000-8000-000000000004";
const OTHER: &str = "EEEEEEEE-0000-4000-8000-000000000005";

/// `name` in `id`'s own art folder, relative to the library folder:
/// `{idN[..2]}/{idN}/name`.
fn own(id: &str, name: &str) -> String {
    let simple = id.replace('-', "").to_ascii_lowercase();
    format!("{}/{simple}/{name}", &simple[..2])
}

/// A source whose database stores `images` (item, type, path relative to its
/// library folder or absolute) for the items above, each such file under the
/// library folder holding its path, with `extra` files there besides.
async fn source_with_images(
    scratch: &Path,
    images: &[(&str, i32, String)],
    extra: &[(String, &str)],
) -> PathBuf {
    let library = scratch.join("source/metadata/library");
    let mut statements = started().to_vec();
    statements.extend([
        r#"CREATE TABLE "BaseItems" ("Id" TEXT PRIMARY KEY, "Type" TEXT NOT NULL, "Path" TEXT)"#
            .to_owned(),
        r#"CREATE TABLE "BaseItemImageInfos" ("ItemId" TEXT NOT NULL,
           "ImageType" INTEGER NOT NULL, "Path" TEXT NOT NULL)"#
            .to_owned(),
    ]);
    for (id, kind) in [
        (GENRE, "Genre"),
        (ALBUM, "Audio.MusicAlbum"),
        (MOVIE, "Movies.Movie"),
        (TAKEN, "Movies.Movie"),
        (SHARED, "Folder"),
        (OTHER, "Genre"),
    ] {
        statements.push(format!(
            r#"INSERT INTO "BaseItems" VALUES ('{id}', 'MediaBrowser.Controller.Entities.{kind}', NULL)"#
        ));
    }
    let mut files: Vec<(String, &str)> = extra.to_vec();
    for (id, image_type, path) in images {
        let stored = if path.starts_with('/') {
            path.clone()
        } else {
            files.push((path.clone(), path));
            format!("{}/{path}", library.display())
        };
        statements.push(format!(
            r#"INSERT INTO "BaseItemImageInfos" VALUES ('{id}', {image_type}, '{stored}')"#
        ));
    }
    let source = source_with_database(
        scratch,
        &statements.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .await;
    for (path, bytes) in files {
        let file = library.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }
    source
}

/// An image row of [`source_with_images`]: item, type, path.
type ImageRow = (&'static str, i32, String);

/// The image rows and the other files of [`source_with_images`] for the
/// tests of the art earlier builds saved.
fn earlier_art() -> ([ImageRow; 12], [(String, &'static str); 2]) {
    let lower = ALBUM.to_ascii_lowercase();
    let images = [
        (GENRE, 0, format!("{GENRE}/primary.png")),
        (ALBUM, 0, format!("{lower}/primary.JPEG")),
        (ALBUM, 6, format!("{ALBUM}/disc.png")),
        (MOVIE, 0, "/media/movies/m/poster.jpg".to_owned()),
        (MOVIE, 2, format!("{MOVIE}/backdrop.jpg")),
        (MOVIE, 2, format!("{MOVIE}/backdrop2.jpg")),
        (MOVIE, 5, format!("{MOVIE}/thumb.jpg")),
        (TAKEN, 0, format!("{TAKEN}/primary.jpg")),
        (TAKEN, 0, own(TAKEN, "poster.jpg")),
        (SHARED, 0, format!("{SHARED}/primary.jpg")),
        (SHARED, 5, format!("{SHARED}/primary.jpg")),
        (OTHER, 0, format!("{GENRE}/primary.png")),
    ];
    let extra = [
        (own(MOVIE, "landscape.jpg"), "a file no row names"),
        (format!("{MOVIE}/stray.jpg"), "no row names it either"),
    ];
    (images, extra)
}

/// The `{xx}` and `{xx}/{idN}` folders made for `id`'s art from `like`,
/// relative to the output.
fn made_folders(id: &str, like: &str) -> [(PathBuf, PathBuf); 2] {
    let lib = |path: &str| PathBuf::from(format!("metadata/library/{path}"));
    let own = own(id, "");
    let own = own.trim_end_matches('/');
    [(lib(&own[..2]), lib(like)), (lib(own), lib(like))]
}

/// The art earlier builds saved in an item's `{ID}` or `{id}` folder is moved
/// in the output into the item's own folder under the name Jellyfin's save
/// gives it, and its rows follow (gl-1916): a file no row names is replaced
/// there, a file two rows name is copied for the one and moved for the other,
/// and a folder left empty goes. A name a stored image has keeps the row
/// where it is, and so do a row in another item's folder, one outside the
/// library and a file no row names. The source is left byte for byte.
#[tokio::test]
async fn the_art_earlier_builds_saved_moves_into_jellyfins_layout() {
    let scratch = tempfile::tempdir().unwrap();
    let lower = ALBUM.to_ascii_lowercase();
    let (images, extra) = earlier_art();
    let source = source_with_images(scratch.path(), &images, &extra).await;
    let (out, before) = (scratch.path().join("out"), files(&source));

    let summary = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(files(&source), before, "the source is left as it was");
    let at = |path: &str| format!("/config/metadata/library/{path}");
    let lib = |path: &str| PathBuf::from(format!("metadata/library/{path}"));
    // The rows that move, by their index in `images`, with where to.
    let moved = [
        (0, own(GENRE, "poster.png")),
        (1, own(ALBUM, "folder.jpg")),
        (2, own(ALBUM, "cdart.png")),
        (4, own(MOVIE, "backdrop.jpg")),
        (5, own(MOVIE, "backdrop1.jpg")),
        (6, own(MOVIE, "landscape.jpg")),
        (9, own(SHARED, "poster.jpg")),
        (10, own(SHARED, "landscape.jpg")),
    ];
    assert_eq!(
        summary.edits.art,
        ArtRelocation {
            moved: moved
                .iter()
                .map(|(row, to)| (at(&images[*row].2), at(to)))
                .collect(),
            kept: vec![at(&images[7].2)],
            made: [
                made_folders(GENRE, GENRE),
                made_folders(ALBUM, &lower),
                made_folders(SHARED, SHARED)
            ]
            .concat(),
            removed: [lower.as_str(), ALBUM, SHARED].map(&lib).into(),
        }
    );
    let copied = files(&out);
    let file = |path: &str| copied.get(Path::new(&format!("metadata/library/{path}")));
    for (row, to) in &moved {
        let from = &images[*row].2;
        assert_eq!(file(to).map(Vec::as_slice), Some(from.as_bytes()), "{to}");
        // The genre's file stays for the row of another item that names it.
        assert_eq!(file(from).is_some(), *row == 0, "{from}");
    }
    for left in [&images[7].2, &images[8].2, &extra[1].0] {
        assert!(file(left).is_some(), "{left}");
    }
    for gone in [ALBUM, lower.as_str(), SHARED] {
        assert!(!out.join("metadata/library").join(gone).exists(), "{gone}");
    }
    let expected: Vec<String> = images
        .iter()
        .enumerate()
        .map(
            |(index, (_, _, path))| match moved.iter().find(|(row, _)| *row == index) {
                Some((_, to)) => at(to),
                None if path.starts_with('/') => path.clone(),
                None => at(path),
            },
        )
        .collect();
    assert_eq!(exported_image_paths(&out).await, expected);
}

/// A folder the art's move makes takes the mode of the one the art came from,
/// as every folder of the copy takes its source's, the one the move then
/// removes included, and a second export of the source is the same as the
/// first (gl-1916).
#[tokio::test]
async fn the_folders_the_art_moves_into_are_finished_and_two_exports_agree() {
    let scratch = tempfile::tempdir().unwrap();
    let (images, extra) = earlier_art();
    let source = source_with_images(scratch.path(), &images, &extra).await;
    let lower = ALBUM.to_ascii_lowercase();
    #[cfg(unix)]
    for like in [GENRE, lower.as_str()] {
        use std::os::unix::fs::PermissionsExt as _;
        let like = source.join("metadata/library").join(like);
        std::fs::set_permissions(like, std::fs::Permissions::from_mode(0o750)).unwrap();
    }
    let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));
    for out in [&first, &second] {
        export_data_dir(
            &SourceDirs::new(&source),
            &Layout::docker(),
            &source.join(EXPORTED_DATABASE),
            out,
            BUILD,
        )
        .await
        .unwrap();
    }

    assert_eq!(files(&first), files(&second));
    #[cfg(unix)]
    for (made, _) in [made_folders(GENRE, GENRE), made_folders(ALBUM, &lower)].concat() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(first.join(&made))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o750, "{}", made.display());
    }
}

/// The image paths the exported database under `out` stores, in row order.
async fn exported_image_paths(out: &Path) -> Vec<String> {
    let mut conn = SqliteConnectOptions::new()
        .filename(out.join(EXPORTED_DATABASE))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let stored = sqlx::query_scalar(r#"SELECT "Path" FROM "BaseItemImageInfos" ORDER BY rowid"#)
        .fetch_all(&mut conn)
        .await
        .unwrap();
    sqlx::Connection::close(conn).await.unwrap();
    stored
}

/// A configuration directory kept outside the data directory is copied to
/// the output's `config`, without a `migrations.xml` Jellyfin would read again,
/// and the data directory's own `config` is left out (gl-1557).
#[tokio::test]
async fn a_configuration_directory_kept_elsewhere_is_copied_without_its_migration_list() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let etc = scratch.path().join("etc");
    std::fs::create_dir_all(etc.join("users/a")).unwrap();
    std::fs::write(etc.join("system.json"), b"{\"ServerName\": \"elsewhere\"}").unwrap();
    std::fs::write(etc.join("users/a/profile.png"), b"png").unwrap();
    std::fs::write(etc.join("migrations.xml"), b"<MigrationOptions />").unwrap();
    let dirs = SourceDirs {
        config: etc.clone(),
        ..SourceDirs::new(&source)
    };
    let out = scratch.path().join("out");

    let summary = export_data_dir(
        &dirs,
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let copied = files(&out);
    assert_eq!(
        copied[Path::new("config/system.json")],
        b"{\"ServerName\": \"elsewhere\"}"
    );
    assert_eq!(copied[Path::new("config/users/a/profile.png")], b"png");
    assert!(!copied.contains_key(Path::new("config/migrations.xml")));
    assert_eq!(
        summary.left_out,
        [(PathBuf::from("config"), LeftOut::NotUsed)]
    );
    assert!(etc.join("migrations.xml").exists(), "the source keeps it");
}

/// The files `not_needed_files` names are left out of every tree copied, the
/// data directory's and a configuration directory kept elsewhere, and the
/// source keeps them (gl-1949).
#[tokio::test]
async fn files_not_needed_are_left_out_of_every_tree_copied() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let etc = scratch.path().join("etc");
    std::fs::create_dir_all(etc.join("users/named")).unwrap();
    for file in ["system.json", "system_id", "users/named/network.json"] {
        std::fs::write(etc.join(file), file).unwrap();
    }
    std::fs::write(source.join("task_results.json"), b"{}").unwrap();
    // Of the same name, elsewhere: copied.
    std::fs::write(source.join("metadata/system.json"), b"metadata's").unwrap();
    let dirs = SourceDirs {
        config: etc.clone(),
        not_needed_files: vec![
            etc.join("system.json"),
            etc.join("users/named/network.json"),
            etc.join("users/named/encoding.json"),
            source.join("task_results.json"),
        ],
        ..SourceDirs::new(&source)
    };
    let (out, before) = (scratch.path().join("out"), files(&etc));

    export_data_dir(
        &dirs,
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    let copied = files(&out);
    for left_out in [
        "config/system.json",
        "config/users/named/network.json",
        "task_results.json",
    ] {
        assert!(!copied.contains_key(Path::new(left_out)), "{left_out}");
    }
    assert_eq!(copied[Path::new("config/system_id")], b"system_id");
    assert_eq!(copied[Path::new("metadata/system.json")], b"metadata's");
    assert_eq!(files(&etc), before, "the source keeps them");
    assert!(source.join("task_results.json").exists());
}

/// A database with `statements` run on it, at `data/jellyfin.db` of a new
/// source under `scratch`.
async fn source_with_database(scratch: &Path, statements: &[&str]) -> PathBuf {
    let source = scratch.join("source");
    let database = source.join(EXPORTED_DATABASE);
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let mut conn = SqliteConnectOptions::new()
        .filename(&database)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for statement in statements {
        sqlx::query(sqlx::AssertSqlSafe(*statement))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::Connection::close(conn).await.unwrap();
    source
}

/// The refusal reason of an export of `source`, which must leave the source as
/// it found it.
async fn refusal(source: &Path, out: &Path) -> String {
    let before = files(source);
    let result = export_data_dir(
        &SourceDirs::new(source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        out,
        BUILD,
    )
    .await;
    assert_eq!(files(source), before, "the source is left as it was");
    match result {
        Err(ferrofin_db::DbError::ExportRefused { reason }) => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A database the export cannot vouch for is refused, with the cause named,
/// from the staged copy: not Ferrofin's, inconsistent, or adopted from a
/// Jellyfin release Ferrofin does not know.
#[tokio::test]
async fn a_database_the_export_cannot_vouch_for_is_refused() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source_with_database(scratch.path(), &["CREATE TABLE Items (Name TEXT)"]).await;
    let reason = refusal(&source, &scratch.path().join("out")).await;
    assert!(reason.contains("not a Ferrofin database"), "{reason}");

    let scratch = tempfile::tempdir().unwrap();
    let source = source_with_database(
        scratch.path(),
        &[
            "PRAGMA foreign_keys = OFF",
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY)",
            "CREATE TABLE Users (Id TEXT PRIMARY KEY)",
            "CREATE TABLE Devices (UserId TEXT REFERENCES Users(Id))",
            "INSERT INTO Devices (UserId) VALUES ('gone')",
        ],
    )
    .await;
    let reason = refusal(&source, &scratch.path().join("out")).await;
    assert!(reason.contains("foreign-key check"), "{reason}");
    assert!(reason.contains("Devices"), "{reason}");

    let scratch = tempfile::tempdir().unwrap();
    let source = source_with_database(
        scratch.path(),
        &started()
            .iter()
            .map(String::as_str)
            .chain([
                r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT PRIMARY KEY, "ProductVersion" TEXT)"#,
                r#"INSERT INTO "__EFMigrationsHistory" VALUES ('20991231000000_FromTheFuture', '99.0')"#,
            ])
            .collect::<Vec<_>>(),
    )
    .await;
    let reason = refusal(&source, &scratch.path().join("out")).await;
    assert!(reason.contains("matches no Jellyfin release"), "{reason}");
}

/// A database this version's start has not left is refused, with the step to
/// take, and the source left as it was (gl-1910): one an earlier release last
/// started, one a newer release migrated, and one at this build's last
/// migration that records no start, or the start of another build.
#[tokio::test]
async fn a_database_this_version_has_not_started_is_refused() {
    let head = ferrofin_db::schema_head();
    let meta = r#"CREATE TABLE "FerrofinMeta" ("Key" TEXT PRIMARY KEY, "Value" TEXT NOT NULL)"#;
    let mark = |value: &str| {
        format!(
            r#"INSERT INTO "FerrofinMeta" VALUES ('{}', '{value}')"#,
            ferrofin_db::STARTED_KEY
        )
    };
    // The migration head, then the record: `None` no `FerrofinMeta`, `""` the
    // table without the key, anything else the build it names.
    let cases = [
        (head - 1, None, "an earlier Ferrofin release last started"),
        (head + 1, None, "migrated by a newer Ferrofin release"),
        (
            head,
            None,
            "records no start of this Ferrofin release (v0.0.0-test)",
        ),
        (
            head,
            Some(""),
            "records no start of this Ferrofin release (v0.0.0-test)",
        ),
        (
            head,
            Some("v0.0.0-other"),
            "another Ferrofin build (v0.0.0-other) last started on the database, not this one (v0.0.0-test)",
        ),
    ];
    for (version, recorded, expected) in cases {
        let mut statements = vec![
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY)".to_owned(),
            format!("INSERT INTO _sqlx_migrations VALUES ({version})"),
        ];
        if let Some(recorded) = recorded {
            statements.push(meta.to_owned());
            if !recorded.is_empty() {
                statements.push(mark(recorded));
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let source = source_with_database(
            scratch.path(),
            &statements.iter().map(String::as_str).collect::<Vec<_>>(),
        )
        .await;
        let reason = refusal(&source, &scratch.path().join("out")).await;
        assert!(reason.contains(expected), "{expected}: {reason}");
        let newer = expected.contains("newer");
        assert_eq!(
            reason.contains("start this release on the data directory once"),
            !newer,
            "{reason}"
        );
    }
}

/// A database damaged anywhere (its header, a middle page, a truncated end)
/// is refused as damaged, or as failing its integrity check, never with a raw
/// database error.
#[tokio::test]
async fn a_damaged_database_is_refused() {
    for damage in ["header", "middle", "truncated"] {
        let scratch = tempfile::tempdir().unwrap();
        let source = source_with_database(
            scratch.path(),
            &[
                "PRAGMA page_size = 4096",
                "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY)",
                "CREATE TABLE Items (Name TEXT)",
                "CREATE INDEX IX_Items_Name ON Items (Name)",
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) \
                 INSERT INTO Items SELECT printf('item %d', i) FROM n",
            ],
        )
        .await;
        let database = source.join(EXPORTED_DATABASE);
        let mut bytes = std::fs::read(&database).unwrap();
        match damage {
            // Past the magic, which the export checks before anything else.
            "header" => bytes[16..100].fill(0x5a),
            "middle" => {
                let middle = bytes.len() / 2;
                bytes[middle..middle + 4096].fill(0x5a);
            }
            _ => bytes.truncate(bytes.len() / 2),
        }
        std::fs::write(&database, bytes).unwrap();
        let reason = refusal(&source, &scratch.path().join("out")).await;
        assert!(
            reason.contains("damaged") || reason.contains("integrity check"),
            "{damage}: {reason}"
        );
    }
}

/// A write-ahead log damaged before its end, with commits after the damage,
/// is refused: SQLite would fold it in only up to the damage and drop them.
#[tokio::test]
async fn a_log_damaged_before_its_end_is_refused() {
    let scratch = tempfile::tempdir().unwrap();
    let source = source(scratch.path()).await;
    let log = with_suffix(&source.join(EXPORTED_DATABASE), "-wal");
    let mut bytes = std::fs::read(&log).unwrap();
    let page_size = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let frames = (bytes.len() - 32) / (24 + page_size);
    assert!(frames > 2, "the fixture's log has {frames} frames");
    // A byte of the first frame's page: every later frame is of the same log.
    bytes[32 + 24 + 100] ^= 0xff;
    std::fs::write(&log, bytes).unwrap();
    let reason = refusal(&source, &scratch.path().join("out")).await;
    assert!(
        reason.contains("write-ahead log is damaged at frame 1"),
        "{reason}"
    );
}

/// A Ferrofin database at `database` whose items are a playlist and a box set
/// in the data directory (one by a token path, one by an absolute path under
/// `source`, as Ferrofin stores those it makes), and box sets, a playlist and a
/// movie in `media`. Ferrofin still had to write the file of five of them.
async fn database_with_containers(database: &Path, source: &Path, media: &Path) {
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let mut conn = SqliteConnectOptions::new()
        .filename(database)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    for statement in started().into_iter().chain([
        r#"CREATE TABLE "BaseItems" ("Id" TEXT NOT NULL, "Type" TEXT NOT NULL, "Path" TEXT)"#
            .to_owned(),
        r#"CREATE TABLE "FerrofinStaleContainerFiles" ("ItemId" TEXT NOT NULL, "Change" TEXT NOT NULL)"#
            .to_owned(),
        format!(
            r#"INSERT INTO "BaseItems" VALUES
               ('MIX', 'MediaBrowser.Controller.Playlists.Playlist', '%AppDataPath%/playlists/Mix'),
               ('SAGA', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{source}/data/collections/Saga [boxset]'),
               ('ODD', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{source}/data/collections/Odd'),
               ('OLD', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{source}/data/collections/Old'),
               ('OLDER', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '%AppDataPath%/collections/Older'),
               ('HEIST', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{media}/Heist [boxset]'),
               ('TOLD', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{media}/Told [boxset]'),
               ('BARE', 'MediaBrowser.Controller.Entities.Movies.BoxSet', '{media}/Bare [boxset]'),
               ('GONE', 'MediaBrowser.Controller.Playlists.Playlist', '{media}/Gone [playlist]'),
               ('MOVIE', 'MediaBrowser.Controller.Entities.Movies.Movie', '{media}/Heist [boxset]/Heist.mkv')"#,
            media = media.display(),
            source = source.display()
        ),
        r#"INSERT INTO "FerrofinStaleContainerFiles" VALUES
           ('MIX', 'a'), ('OLD', 'b'), ('OLDER', 'c'), ('HEIST', 'd'), ('BARE', 'e')"#
            .to_owned(),
    ]) {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&mut conn)
            .await
            .unwrap();
    }
    sqlx::Connection::close(conn).await.unwrap();
}

/// What each file [`write_container_files`] writes holds.
const CONTAINER_XML: &[u8] = b"<Item><Shares><Share><UserId>a</UserId></Share></Shares></Item>";

/// The files of [`database_with_containers`]' playlists and box sets, and some
/// of those names elsewhere.
fn write_container_files(source: &Path, media: &Path) {
    for file in [
        "data/playlists/Mix/playlist.xml",
        "data/collections/Saga [boxset]/collection.xml",
        "data/collections/Saga [boxset]/poster.jpg",
        "data/collections/Odd/collection.xml",
        "data/collections/Old/collection.xml",
        "data/collections/Older/collection.xml",
        "data/playlists/Mix/extra/playlist.xml",
        "metadata/library/ab/playlist.xml",
    ] {
        let path = source.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, CONTAINER_XML).unwrap();
    }
    for folder in ["Heist [boxset]", "Told [boxset]", "Bare [boxset]"] {
        std::fs::create_dir_all(media.join(folder)).unwrap();
    }
    for folder in ["Heist [boxset]", "Told [boxset]"] {
        std::fs::write(media.join(folder).join("collection.xml"), CONTAINER_XML).unwrap();
    }
}

/// The `playlist.xml` of a playlist in Jellyfin's playlists folder and the
/// `collection.xml` of a `[boxset]` folder in its collections folder are left
/// out (gl-1903): each may hold what Jellyfin last wrote, which its metadata
/// refresh would merge back over the changes made since. Their folders stay,
/// and so do a `collection.xml` whose folder only that file makes a box set,
/// and files of those names elsewhere; one Ferrofin still had to write is
/// emptied in the copy (gl-2318). The playlists and box sets in media
/// libraries keep theirs, and are listed.
#[tokio::test]
async fn playlist_and_collection_files_in_the_data_directory_are_left_out() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let media = scratch.path().join("media");
    database_with_containers(&source.join(EXPORTED_DATABASE), &source, &media).await;
    write_container_files(&source, &media);
    let out = scratch.path().join("out");
    let before = files(&source);

    let summary = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &source.join(EXPORTED_DATABASE),
        &out,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(files(&source), before, "the source is left as it was");
    let copied = files(&out);
    for left_out in [
        "data/playlists/Mix/playlist.xml",
        "data/collections/Saga [boxset]/collection.xml",
    ] {
        assert!(!copied.contains_key(Path::new(left_out)), "{left_out}");
    }
    for kept in [
        "data/collections/Saga [boxset]/poster.jpg",
        "data/collections/Odd/collection.xml",
        "data/playlists/Mix/extra/playlist.xml",
        "metadata/library/ab/playlist.xml",
    ] {
        assert!(copied.contains_key(Path::new(kept)), "{kept}");
    }
    assert!(out.join("data/playlists/Mix").is_dir(), "the folder stays");
    let read = |file: &str| std::fs::read(out.join(file)).unwrap();
    assert_eq!(read("data/collections/Odd/collection.xml"), CONTAINER_XML);
    for emptied in [
        "data/collections/Old/collection.xml",
        "data/collections/Older/collection.xml",
    ] {
        let text = String::from_utf8(read(emptied)).unwrap();
        assert!(text.ends_with("<Item />\n"), "{emptied}: {text}");
        let dated = |dir: &Path| {
            let file = std::fs::metadata(dir.join(emptied)).unwrap();
            file.modified().unwrap()
        };
        assert_eq!(dated(&out), dated(&source), "{emptied} keeps its date");
    }
    assert_eq!(
        summary.container_files,
        [
            ("data/collections/Odd/collection.xml", ContainerFile::Kept),
            (
                "data/collections/Old/collection.xml",
                ContainerFile::Emptied
            ),
            (
                "data/collections/Older/collection.xml",
                ContainerFile::Emptied
            ),
            (
                "data/collections/Saga [boxset]/collection.xml",
                ContainerFile::LeftOut
            ),
            ("data/playlists/Mix/playlist.xml", ContainerFile::LeftOut),
        ]
        .map(|(path, what)| (PathBuf::from(path), what))
    );
    assert_eq!(
        summary.library_containers,
        [
            LibraryContainer {
                kind: "playlist",
                file: media.join("Gone [playlist]/playlist.xml"),
                found: false,
                stale: false,
            },
            LibraryContainer {
                kind: "collection",
                file: media.join("Heist [boxset]/collection.xml"),
                found: true,
                stale: true,
            },
            LibraryContainer {
                kind: "collection",
                file: media.join("Told [boxset]/collection.xml"),
                found: true,
                stale: false,
            },
        ]
    );
    assert!(
        media.join("Heist [boxset]/collection.xml").is_file(),
        "media is never written"
    );
}

/// A migrated Ferrofin database holding Live TV (a tuner, a guide, a timer
/// that recorded, a series timer, a channel and a programme item with a
/// user's favourite) and an LDAP-Auth link: the export reads what Jellyfin
/// keeps in files before it drops Ferrofin's tables, keeps the items Jellyfin
/// reads with the favourite on them (gl-1556), writes the channel's `Data` in
/// Jellyfin's shape (gl-1630), and leaves the source byte for byte as it was;
/// a second export writes the same database.
#[tokio::test]
async fn live_tv_and_identity_rows_are_carried_and_the_items_kept() {
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("source");
    let database = source.join(EXPORTED_DATABASE);
    let user = "5386A6F7-707F-47CC-8E9E-6756292CDAFF";
    live_tv_database(&database, user).await;
    let before = files(&source);
    let out = scratch.path().join("out");

    let summary = export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &out,
        BUILD,
    )
    .await
    .unwrap();

    assert_eq!(
        files(&source),
        before,
        "the source is left byte for byte as it was"
    );
    assert_live_tv_carried(&summary.edits.carried, user);
    let mut conn = SqliteConnectOptions::new()
        .filename(out.join(EXPORTED_DATABASE))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let kept: Vec<(String, i64)> = sqlx::query_as(
        r#"SELECT b."Type", COALESCE(MAX(u."IsFavorite"), 0) FROM "BaseItems" b
           LEFT JOIN "UserData" u ON u."ItemId" = b."Id"
           WHERE b."Type" LIKE 'MediaBrowser.Controller.LiveTv.%' GROUP BY b."Type" ORDER BY 1"#,
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        kept,
        [
            ("MediaBrowser.Controller.LiveTv.LiveTvChannel".to_owned(), 1),
            ("MediaBrowser.Controller.LiveTv.LiveTvProgram".to_owned(), 0),
        ],
        "the channel and the programme are kept, the favourite with them"
    );
    // The channel's Data in the shape Jellyfin 12.4 serialises it (gl-1630);
    // the programme's kind keeps none.
    assert_eq!(summary.edits.data, 1);
    let channel: Option<String> = sqlx::query_scalar(
        r#"SELECT "Data" FROM "BaseItems"
           WHERE "Type" = 'MediaBrowser.Controller.LiveTv.LiveTvChannel'"#,
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(
        channel.as_deref(),
        Some(
            r#"{"ChannelType":"TV","IsHD":false,"IsShortcut":false,"Width":0,"Height":0,"DateLastSaved":"0001-01-01T00:00:00.0000000Z","RemoteTrailers":[]}"#
        )
    );
    let left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name GLOB 'Ferrofin*'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(left, 0);
    // A second export of the source writes the same database (gl-1630).
    let again = scratch.path().join("again");
    export_data_dir(
        &SourceDirs::new(&source),
        &Layout::docker(),
        &database,
        &again,
        BUILD,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(out.join(EXPORTED_DATABASE)).unwrap(),
        std::fs::read(again.join(EXPORTED_DATABASE)).unwrap()
    );
}

/// A migrated Ferrofin database at `database` holding Live TV and an LDAP-Auth
/// link for `user`: [`live_tv_and_identity_rows_are_carried_and_the_items_kept`]'s.
async fn live_tv_database(database: &Path, user: &str) {
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = Database::connect(&format!("sqlite://{}", database.display()))
        .await
        .unwrap();
    let channel = "714EE2D0-C390-F438-28ED-AFC33B39CC9A";
    for statement in [
        r#"INSERT INTO "Users" ("Id", "AuthenticationProviderId", "DisplayCollectionsView",
            "DisplayMissingEpisodes", "EnableAutoLogin", "EnableLocalPassword",
            "EnableNextEpisodeAutoPlay", "EnableUserPreferenceAccess", "HidePlayedInLatest",
            "InternalId", "InvalidLoginAttemptCount", "MaxActiveSessions", "MustUpdatePassword",
            "PasswordResetProviderId", "PlayDefaultAudioTrack", "RememberAudioSelections",
            "RememberSubtitleSelections", "RowVersion", "SubtitleMode", "SyncPlayAccess",
            "Username", "NormalizedUsername")
           VALUES (?1, 'auth', 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 'reset', 1, 1, 1, 0, 0, 0,
                   'ann', 'ANN')"#,
        r#"INSERT INTO "BaseItems" ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked",
            "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem", "Name")
           VALUES (?2, 'MediaBrowser.Controller.LiveTv.LiveTvChannel', 0, 0, 0, 0, 0, 0, 0, 'Test News'),
                  ('9086A3A8-7441-6453-6DCB-4C74BF66B4C3', 'MediaBrowser.Controller.LiveTv.LiveTvProgram',
                   0, 0, 0, 0, 0, 1, 0, 'Quiz Night')"#,
        r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite", "PlayCount",
            "PlaybackPositionTicks", "Played") VALUES (?2, ?1, 'key', 1, 0, 0, 0)"#,
        r#"INSERT INTO "FerrofinLiveTvTunerHosts" ("Id", "Url", "Type", "Data")
           VALUES ('t', 'http://tuner.lan/a.m3u', 'm3u', '{"Id":"t","Url":"http://tuner.lan/a.m3u"}')"#,
        r#"INSERT INTO "FerrofinLiveTvListingProviders" ("Id", "Type", "Path", "Data")
           VALUES ('g', 'xmltv', '/srv/guide.xml', '{"Id":"g","Path":"/srv/guide.xml"}')"#,
        r#"INSERT INTO "FerrofinLiveTvTimers" ("Id", "ChannelId", "StartDate", "Status", "Data", "IsManual")
           VALUES ('timer', ?2, '2026-11-22 20:00:00', 'Completed', '{"ExternalId":"x"}', 1)"#,
        r#"INSERT INTO "FerrofinLiveTvRecordings" ("Id", "ChannelId", "TimerId", "StartDate",
            "Status", "Path", "EpisodeTitle", "SeasonNumber", "IsKids")
           VALUES ('rec', ?2, 'timer', '2026-11-22 20:00:00', 'Completed', '/srv/rec.ts', 'Round 1', 1, 1)"#,
        r#"INSERT INTO "FerrofinLiveTvSeriesTimers" ("Id", "Data", "ExternalId", "SeriesId")
           VALUES ('series', '{"Name":"Quiz Night"}', 'ext', 'quiz')"#,
        r#"INSERT INTO "FerrofinExternalIdentities" ("UserId", "ProviderId", "Subject", "AvatarHash",
            "DateCreated")
           VALUES (?1, 'Jellyfin.Plugin.LDAP_Auth.LdapAuthenticationProviderPlugin', 'ann', 'h1',
                   '2026-11-21 00:00:00')"#,
    ] {
        // Literal test ids only, no binds: a statement takes the ones it names.
        let statement = statement
            .replace("?1", &format!("'{user}'"))
            .replace("?2", &format!("'{channel}'"));
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(db.sqlite_pool().expect("SQLite"))
            .await
            .unwrap();
    }
    db.record_started(BUILD).await.unwrap();
    db.close().await;
}

/// Fails unless `carried` is what [`live_tv_database`] stored for `user`.
fn assert_live_tv_carried(carried: &CarriedRows, user: &str) {
    assert_eq!(
        *carried,
        CarriedRows {
            tuner_hosts: vec![r#"{"Id":"t","Url":"http://tuner.lan/a.m3u"}"#.to_owned()],
            listing_providers: vec![r#"{"Id":"g","Path":"/srv/guide.xml"}"#.to_owned()],
            timers: vec![TimerRow {
                id: "timer".to_owned(),
                data: r#"{"ExternalId":"x"}"#.to_owned(),
                is_manual: true,
                recording: Some(RecordingRow {
                    status: "Completed".to_owned(),
                    path: Some("/srv/rec.ts".to_owned()),
                    episode_title: Some("Round 1".to_owned()),
                    season_number: Some(1),
                    is_kids: true,
                    ..RecordingRow::default()
                }),
            }],
            series_timers: vec![SeriesTimerRow {
                data: r#"{"Name":"Quiz Night"}"#.to_owned(),
                external_id: "ext".to_owned(),
                series_id: Some("quiz".to_owned()),
            }],
            identity_links: vec![IdentityLink {
                provider_id: "Jellyfin.Plugin.LDAP_Auth.LdapAuthenticationProviderPlugin"
                    .to_owned(),
                user_id: user.to_owned(),
                subject: "ann".to_owned(),
                avatar_hash: Some("h1".to_owned()),
            }],
            mirrored: MirroredLiveTv {
                channels: 1,
                programs: 1,
                favorite_channels: 1,
            },
        }
    );
}
