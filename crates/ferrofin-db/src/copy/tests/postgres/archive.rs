//! The database of a backup of a server on PostgreSQL, and its restore.

use super::super::super::archive::restore;
use super::*;

/// The file a backup of `database` writes in `dir`, while its server runs.
async fn back_up(database: &TestDatabase, dir: &Path) -> PathBuf {
    let file = dir.join("snapshot.db");
    let db = database.open().await;
    db.backup_to(&file, BUILD).await.expect("back up");
    db.close().await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = file.metadata().expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "it holds password hashes and tokens");
    }
    file
}

/// A database on `server` that holds the rows of the file `source`.
async fn filled(server: &TestServer, source: &Path) -> TestDatabase {
    let database = server.create("").await;
    sqlite_to_postgres(source, &database.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    database
}

/// Every table that numbers its rows gives the next one a number after its last,
/// tried by taking the last row out and adding it again.
async fn assert_new_rows_come_last(settings: &PostgresSettings) {
    let mut conn = crate::postgres::connect_one(settings, "a test")
        .await
        .expect("connect");
    let numbered: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT quote_ident(t.relname), quote_ident(n.attname),
                (SELECT string_agg(quote_ident(a.attname), ', ') FROM pg_attribute AS a
                 WHERE a.attrelid = t.oid AND a.attnum > 0 AND NOT a.attisdropped
                   AND a.attidentity = '')
         FROM pg_class AS t JOIN pg_attribute AS n ON n.attrelid = t.oid AND n.attidentity <> ''
         WHERE t.relnamespace = 'public'::regnamespace AND t.relkind = 'r'",
    )
    .fetch_all(&mut conn)
    .await
    .expect("numbered tables");
    assert!(numbered.len() > 10, "{numbered:?}");
    // The rows that refer to the last one stay.
    Side::Postgres(&mut conn)
        .execute("SET session_replication_role = replica".to_owned())
        .await
        .expect("no foreign keys");
    for (table, number, columns) in numbered {
        let mut trying = conn.begin_with("BEGIN").await.expect("begin");
        let mut side = Side::Postgres(&mut trying);
        let last = side
            .number(format!("SELECT MAX({number})::bigint FROM {table}"))
            .await
            .expect(&table);
        side.execute(format!(
            "CREATE TEMP TABLE last ON COMMIT DROP AS SELECT * FROM {table} WHERE {number} = {last};
             DELETE FROM {table} WHERE {number} = {last}"
        ))
        .await
        .expect(&table);
        let next = side
            .number(format!(
                "INSERT INTO {table} ({columns}) SELECT {columns} FROM last
                 RETURNING {number}::bigint"
            ))
            .await
            .expect(&table);
        assert!(next > last, "{table} gives {next} after {last}");
    }
}

/// Changes and deletes rows, and adds some whose numbers are past the others.
const LATER: &str = r#"
    UPDATE "BaseItems" SET "Name" = 'renamed', "LUFS" = NULL;
    DELETE FROM "Users" WHERE "Id" LIKE '3 %';
    INSERT INTO "ActivityLogs" ("Name", "Type", "UserId", "DateCreated", "LogSeverity", "RowVersion")
    SELECT 'later', 'x', '', '', 0, 0 FROM generate_series(1, 5000)"#;

/// Whatever the server and the archive came from, a backup, changes and a restore
/// give back every table as it was, and nothing of what was there in between.
#[rstest]
#[case::created_here(None)]
#[case::adopted_from_jellyfin(Some("10.11.8"))]
#[tokio::test]
async fn a_backup_restores_every_table(#[case] generation: Option<&str>) {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = match generation {
        None => native(dir.path(), &tables).await,
        Some(generation) => adopted(dir.path(), &tables, generation).await,
    };
    let database = filled(&server, &source).await;
    make_search_index(&database).await;
    alter_postgres(
        &database.settings,
        "CREATE TABLE theirs (a int); INSERT INTO theirs VALUES (1)",
    )
    .await;
    let before = database.table_hashes().await;
    let archived = back_up(&database, dir.path()).await;
    assert_eq!(
        differences(&source, &archived, &tables).await,
        Vec::<String>::new(),
        "the archive holds what a SQLite server's would"
    );

    alter_postgres(&database.settings, LATER).await;
    let changed = database.table_hashes().await;
    assert_ne!(changed, before);
    restore(&archived, &database.settings, Existing::Replace, BUILD)
        .await
        .expect("restore");
    assert_eq!(database.table_hashes().await, before);
    assert_new_rows_come_last(&database.settings).await;
    assert_search_index(&database.settings).await;

    // The other kind of install's rows, bookkeeping included, give way as well.
    let other = tempfile::tempdir().expect("tempdir");
    let source = match generation {
        None => adopted(other.path(), &tables, "12.2.0").await,
        Some(_) => native(other.path(), &tables).await,
    };
    let other = filled(&server, &source).await;
    restore(&archived, &other.settings, Existing::Replace, BUILD)
        .await
        .expect("restore over another install");
    let mut after = other.table_hashes().await;
    after.insert("theirs".to_owned(), before["theirs"].clone());
    // When each database was migrated.
    after.insert(
        "_sqlx_migrations".to_owned(),
        before["_sqlx_migrations"].clone(),
    );
    assert_eq!(after, before);
}

/// Of a restore that fails, or whose connection is cut, nothing is seen: neither a
/// row nor a number, though the archive's numbers are far lower. The next restore
/// succeeds.
#[rstest]
#[case::cut_off(
    PAUSE,
    r#"DROP TRIGGER pause ON "Users""#,
    "the copy failed at table Users"
)]
#[case::found_wrong_at_the_end(
    r#"CREATE FUNCTION change() RETURNS trigger LANGUAGE plpgsql AS $$
       BEGIN NEW."Username" := upper(NEW."Username"); RETURN NEW; END $$;
       CREATE TRIGGER change BEFORE INSERT ON "Users" FOR EACH ROW EXECUTE FUNCTION change();"#,
    r#"DROP TRIGGER change ON "Users""#,
    "the copy does not equal its source and was not kept: Users"
)]
#[tokio::test]
async fn a_restore_that_fails_changes_nothing(
    #[case] obstacle: &str,
    #[case] remove: &str,
    #[case] reason: &str,
) {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let database = filled(&server, &native(dir.path(), &tables).await).await;
    alter_postgres(&database.settings, LATER).await;
    // One user, and so few rows elsewhere that every number starts over.
    let small = dir.path().join("small.db");
    let db = Database::connect(&format!("sqlite://{}", small.display()))
        .await
        .expect("create");
    db.run_migrations().await.expect("migrate");
    db.close().await;
    start_on(
        &small,
        r#"INSERT INTO "ActivityLogs" ("Name", "Type", "UserId", "DateCreated", "LogSeverity", "RowVersion")
           VALUES ('only', 'x', '', '', 0, 0);"#,
    )
    .await;
    alter(&small, &user_statement()).await;
    let before = database.table_hashes().await;

    alter_postgres(&database.settings, obstacle).await;
    let mut pause = hold(&database.settings).await;
    let (restored, ()) = tokio::join!(
        restore(&small, &database.settings, Existing::Replace, BUILD),
        async {
            if obstacle != PAUSE {
                return;
            }
            paused(&mut pause).await;
            let ended = Side::Postgres(&mut pause)
                .number(format!(
                    "SELECT COUNT(pg_terminate_backend(pid)) FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = '{APPLICATION}'"
                ))
                .await
                .expect("terminate");
            assert_eq!(ended, 1);
        }
    );
    let error = message(restored);
    assert!(error.starts_with(reason), "{error}");
    pause.close().await.expect("release");
    alter_postgres(&database.settings, remove).await;
    assert_eq!(database.table_hashes().await, before);
    assert_new_rows_come_last(&database.settings).await;

    restore(&small, &database.settings, Existing::Replace, BUILD)
        .await
        .expect("the next restore");
    assert_eq!(
        number(&database.settings, r#"SELECT COUNT(*) FROM "ActivityLogs""#).await,
        1
    );
}

/// Right after a copy or a restore PostgreSQL has statistics on Ferrofin's tables,
/// and on no other. When it cannot collect them, the rows are there all the same.
#[tokio::test]
async fn the_filled_tables_have_statistics() {
    const WITHOUT: &str = "SELECT COUNT(*) FROM pg_class
        WHERE relnamespace = 'public'::regnamespace AND relkind = 'r' AND reltuples < 0
        AND relname <> '_sqlx_migrations'";
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let database = filled(&server, &source).await;
    let settings = &database.settings;
    assert_eq!(number(settings, WITHOUT).await, 0);
    let users = r#"SELECT reltuples::bigint - (SELECT COUNT(*) FROM "Users") FROM pg_class
                   WHERE oid = '"Users"'::regclass"#;
    assert_eq!(number(settings, users).await, 0);

    alter_postgres(settings, "CREATE TABLE theirs (a int)").await;
    restore(&source, settings, Existing::Replace, BUILD)
        .await
        .expect("restore");
    assert_eq!(number(settings, WITHOUT).await, 1, "theirs");

    // Another program is next in line for a table, and gets it before the
    // statistics.
    alter_postgres(settings, PAUSE).await;
    let mut pause = hold(settings).await;
    let mut other = crate::postgres::connect_one(settings, "a test")
        .await
        .expect("connect");
    let (restored, ()) = tokio::join!(
        restore(&source, settings, Existing::Replace, BUILD),
        async {
            paused(&mut pause).await;
            let mut waiting = Side::Postgres(&mut other);
            let lock = waiting.execute(
                r#"BEGIN; LOCK TABLE "AccessSchedules" IN SHARE UPDATE EXCLUSIVE MODE"#.to_owned(),
            );
            tokio::join!(lock, async {
                let queued = r#"SELECT COUNT(*) FROM pg_locks WHERE NOT granted
                    AND mode = 'ShareUpdateExclusiveLock'
                    AND relation = '"AccessSchedules"'::regclass"#;
                let mut watch = Side::Postgres(&mut pause);
                while watch.number(queued.to_owned()).await.expect("locks") == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                pause.close().await.expect("release");
            })
            .0
            .expect("lock");
        }
    );
    restored.expect("the restore is done");
    let accounts = r#"SELECT COUNT(*) FROM "Users""#;
    assert!(number(settings, accounts).await > 0);
    assert!(number(settings, WITHOUT).await > 1, "no statistics");
}

/// Adds one user to a SQLite file.
fn user_statement() -> String {
    // Every column that must have a value; the rest does not matter here.
    let columns = [
        "Id",
        "Username",
        "NormalizedUsername",
        "AuthenticationProviderId",
        "PasswordResetProviderId",
    ];
    let numbers = [
        "MustUpdatePassword",
        "InvalidLoginAttemptCount",
        "MaxActiveSessions",
        "SubtitleMode",
        "PlayDefaultAudioTrack",
        "DisplayMissingEpisodes",
        "DisplayCollectionsView",
        "EnableLocalPassword",
        "HidePlayedInLatest",
        "RememberAudioSelections",
        "RememberSubtitleSelections",
        "EnableNextEpisodeAutoPlay",
        "EnableAutoLogin",
        "EnableUserPreferenceAccess",
        "InternalId",
        "SyncPlayAccess",
        "RowVersion",
    ];
    let names: Vec<String> = columns
        .iter()
        .chain(&numbers)
        .map(|name| quoted(name))
        .collect();
    format!(
        r#"INSERT INTO "Users" ({}) VALUES ({}{})"#,
        names.join(", "),
        "'one'".to_owned() + &", 'one'".repeat(columns.len() - 1),
        ", 0".repeat(numbers.len())
    )
}

/// An archive that PostgreSQL does not take is refused with its reason, and the
/// rows that are there stay.
#[rstest]
#[case::no_start(
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'started_by'"#,
    "the backup records no start of Ferrofin that got through its start-time conversions. \
     Restore it on a server that runs on SQLite"
)]
#[case::a_release_before_postgresql(
    r#"UPDATE "FerrofinMeta" SET "Value" = 'v1.6.2' WHERE "Key" = 'started_by'"#,
    "it comes from Ferrofin v1.6.2, and PostgreSQL takes only what 1.7.0 or a later release left"
)]
#[case::a_newer_release(
    "UPDATE _sqlx_migrations SET version = 9999 WHERE version = (SELECT MAX(version) FROM _sqlx_migrations)",
    "the database was migrated by a newer Ferrofin release (migration 9999"
)]
#[case::without_a_repair_marker(
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'rating_levels_v122'"#,
    "lacks the proof that it did: MigrateRatingLevels (rating_levels_v122)"
)]
#[case::not_ferrofins("DROP TABLE _sqlx_migrations", "is not a Ferrofin database")]
#[case::nul_character(
    r#"UPDATE "BaseItems" SET "Name" = 'a' || char(0) WHERE rowid = 1000"#,
    "table BaseItems, column Name: text with a NUL character"
)]
#[tokio::test]
async fn an_archive_that_cannot_be_restored_is_refused(#[case] damage: &str, #[case] reason: &str) {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = adopted(dir.path(), &tables, "10.11.8").await;
    let database = filled(&server, &source).await;
    let before = database.table_hashes().await;
    alter(&source, damage).await;
    let error = message(restore(&source, &database.settings, Existing::Replace, BUILD).await);
    assert!(
        error.starts_with("the copy is refused: ") && error.contains(reason),
        "{error}"
    );
    assert_eq!(database.table_hashes().await, before);
}

/// An archive of an earlier release that runs on PostgreSQL is brought to this
/// one's migrations first. (Until there is one, it is made here.)
#[tokio::test]
async fn an_archive_of_an_earlier_release_is_migrated() {
    let Some((server, dir, _, _)) = setup().await else {
        return;
    };
    let file = dir.path().join("earlier.db");
    let last = crate::schema_head();
    let earlier: Vec<_> = crate::database::MIGRATOR
        .iter()
        .filter(|migration| migration.version < last)
        .cloned()
        .collect();
    crate::init_sqlite();
    let mut conn = SqliteConnectOptions::new()
        .filename(&file)
        .create_if_missing(true)
        .foreign_keys(false)
        .connect()
        .await
        .expect("create");
    sqlx::migrate::Migrator::with_migrations(earlier)
        .run(&mut conn)
        .await
        .expect("the earlier release's migrations");
    conn.close().await.expect("close");
    start_on(&file, &format!("{};", user_statement())).await;
    alter(
        &file,
        r#"UPDATE "FerrofinMeta" SET "Value" = 'v1.7.0' WHERE "Key" = 'started_by'"#,
    )
    .await;

    let database = server.create("").await;
    restore(&file, &database.settings, Existing::Refuse, "v1.8.0")
        .await
        .expect("restore");
    let users = r#"SELECT COUNT(*) FROM "Users""#;
    assert_eq!(number(&database.settings, users).await, 1);
    let migrated = number(
        &database.settings,
        "SELECT MAX(version)::bigint FROM _sqlx_migrations",
    );
    assert_eq!(migrated.await, last);
}

/// Without permission to replace anything, only a database that holds nothing is
/// filled: a new one, or one that a start migrated.
#[tokio::test]
async fn a_restore_into_an_empty_database_refuses_any_other() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    let database = filled(&server, &source).await;
    let archived = back_up(&database, dir.path()).await;
    let before = database.table_hashes().await;
    let refuse = async |settings: &PostgresSettings| {
        restore(&archived, settings, Existing::Refuse, BUILD).await
    };
    let error = message(refuse(&database.settings).await);
    assert!(
        error.starts_with("the copy is refused: the target database is not empty: "),
        "{error}"
    );
    assert_eq!(database.table_hashes().await, before);

    for empty in [server.create("").await, server.migrated().await] {
        refuse(&empty.settings).await.expect("restore");
        let mut after = empty.table_hashes().await;
        after.insert(
            "_sqlx_migrations".to_owned(),
            before["_sqlx_migrations"].clone(),
        );
        assert_eq!(after, before);
    }

    let mut missing = server.settings.clone();
    missing.name = "ferrofin_no_such_database".to_owned();
    let error = message(refuse(&missing).await);
    assert!(error.contains("database.name"), "{error}");
}

/// The restarted server's own old connections get time to end. A server that keeps
/// its connections stops the restore, which changes nothing.
#[tokio::test]
async fn a_restore_waits_for_a_server_that_stops_and_refuses_one_that_does_not() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let database = filled(&server, &native(dir.path(), &tables).await).await;
    let archived = back_up(&database, dir.path()).await;
    let before = database.table_hashes().await;

    let running = database.connect().await;
    let (restored, ()) = tokio::join!(
        restore(&archived, &database.settings, Existing::Replace, BUILD),
        async {
            tokio::time::sleep(SERVERS_END / 4).await;
            running.close().await;
        }
    );
    restored.expect("the server stopped in time");

    let running = database.connect().await;
    let started = tokio::time::Instant::now();
    let error = message(restore(&archived, &database.settings, Existing::Replace, BUILD).await);
    assert!(
        error.starts_with("the copy is refused: a Ferrofin server is running on"),
        "{error}"
    );
    assert!(started.elapsed() >= SERVERS_END);
    // That server goes on.
    sqlx::query(r#"UPDATE "Users" SET "Username" = "Username""#)
        .execute(&running.write)
        .await
        .expect("write");
    running.close().await;
    assert_eq!(database.table_hashes().await, before);
}

/// The archive holds one moment of the database, though the server goes on writing,
/// and no write waits for the backup.
#[tokio::test]
async fn a_backup_holds_one_moment_while_writes_go_on() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let database = filled(&server, &native(dir.path(), &tables).await).await;
    let writer = crate::postgres::connect_one(&database.settings, "a test");
    let mut writer = writer.await.expect("connect");
    let db = database.open().await;
    let done = std::cell::Cell::new(false);
    let rounds = std::cell::Cell::new(0_i64);
    let writing = async {
        while !done.get() {
            let round = rounds.get() + 1;
            // The first table that is read and the last one.
            sqlx::raw_sql(AssertSqlSafe(format!(
                r#"BEGIN;
                   UPDATE "ActivityLogs" SET "Name" = '{round}';
                   UPDATE "UserData" SET "PlayCount" = {round};
                   COMMIT"#
            )))
            .execute(&mut writer)
            .await
            .expect("write");
            rounds.set(round);
        }
    };
    let backing_up = async {
        // How many rounds ended while each backup went on after its moment.
        let mut meanwhile = Vec::new();
        for at in 0..5 {
            let file = dir.path().join(format!("{at}.db"));
            // The first moment is after a round.
            while rounds.get() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            db.backup_to(&file, BUILD).await.expect("back up");
            let after = rounds.get();
            let mut conn = write(&file).await;
            let [log, data]: [i64; 2] = sqlx::query_scalar(
                r#"SELECT DISTINCT CAST("Name" AS INTEGER) FROM "ActivityLogs"
                   UNION ALL SELECT DISTINCT "PlayCount" FROM "UserData""#,
            )
            .fetch_all(&mut conn)
            .await
            .expect("read")
            .try_into()
            .expect("one round in each table");
            assert_eq!(log, data, "rows of two moments");
            meanwhile.push(after - log);
        }
        done.set(true);
        meanwhile
    };
    let ((), meanwhile) = tokio::join!(writing, backing_up);
    assert!(meanwhile.iter().any(|rounds| *rounds > 1), "{meanwhile:?}");
}

/// A server whose start did not get through every conversion can be backed up, and
/// the archive restored: it says so only of the repairs that run on SQLite alone.
/// The conversion that failed is still to do in it, by its own marker.
#[tokio::test]
async fn a_backup_after_a_failed_conversion_keeps_it_to_do() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let database = filled(&server, &native(dir.path(), &tables).await).await;
    alter_postgres(
        &database.settings,
        r#"INSERT INTO "FerrofinMeta" VALUES ('another_conversion', '1');
           DELETE FROM "FerrofinMeta" WHERE "Key" = 'started_by'"#,
    )
    .await;
    let archived = back_up(&database, dir.path()).await;
    let meta = r#"SELECT "Key", "Value" FROM "FerrofinMeta" ORDER BY 1"#;
    let mut conn = write(&archived).await;
    let mut held = Side::Sqlite(&mut conn)
        .pairs(meta.to_owned())
        .await
        .expect("meta");
    conn.close().await.expect("close");
    let started = (crate::STARTED_KEY.to_owned(), BUILD.to_owned());
    held.retain(|row| *row != started);

    let mut conn = crate::postgres::connect_one(&database.settings, "a test")
        .await
        .expect("connect");
    let live = Side::Postgres(&mut conn).pairs(meta.to_owned()).await;
    assert_eq!(live.expect("meta"), held, "nothing else is added or marked");
    restore(&archived, &database.settings, Existing::Replace, BUILD)
        .await
        .expect("restore");
}

/// A newer release that migrated the database beside this server stops its backups,
/// which would leave out what they do not know. A closed handle makes none.
#[tokio::test]
async fn a_database_of_a_newer_release_is_not_backed_up() {
    let Some((server, dir, tables, _)) = setup().await else {
        return;
    };
    let database = filled(&server, &native(dir.path(), &tables).await).await;
    let db = database.open().await;
    alter_postgres(
        &database.settings,
        "INSERT INTO _sqlx_migrations SELECT 9999, description, installed_on, success, checksum, \
         execution_time FROM _sqlx_migrations LIMIT 1",
    )
    .await;
    let file = dir.path().join("snapshot.db");
    let error = message(db.backup_to(&file, BUILD).await);
    assert!(
        error.contains("migrated by a newer Ferrofin release"),
        "{error}"
    );
    db.close().await;
    assert!(db.backup_to(&file, BUILD).await.is_err());
}

/// A backup or a vacuum that runs when the server stops is waited for: its
/// connection would stop the restore after a restart.
#[tokio::test]
async fn closing_waits_for_the_maintenance_turn() {
    let Some((server, ..)) = setup().await else {
        return;
    };
    let database = server.migrated().await;
    let db = database.open().await;
    let turn = db.try_maintenance_turn().expect("free");
    let closing = db.close();
    tokio::pin!(closing);
    let short = Duration::from_millis(300);
    assert!(tokio::time::timeout(short, &mut closing).await.is_err());
    drop(turn);
    closing.await;
}

/// What a backup needs room for: every table with its indexes and its long values.
#[tokio::test]
async fn the_size_counts_indexes_and_long_values() {
    let Some((server, ..)) = setup().await else {
        return;
    };
    let database = server.migrated().await;
    let db = database.open().await;
    let empty = db.postgres_table_bytes().await.expect("size");
    assert!(empty > 0);
    alter_postgres(
        &database.settings,
        "CREATE TABLE theirs (a text PRIMARY KEY);
         ALTER TABLE theirs ALTER a SET STORAGE EXTERNAL;
         CREATE TABLE long (a text); ALTER TABLE long ALTER a SET STORAGE EXTERNAL;
         INSERT INTO long VALUES (repeat('x', 1000000))",
    )
    .await;
    let grown = db.postgres_table_bytes().await.expect("size") - empty;
    assert!(grown > 1_000_000, "{grown}");
    let sqlite = Database::connect_in_memory().await.expect("open");
    assert_eq!(sqlite.postgres_table_bytes().await.expect("size"), 0);
}
