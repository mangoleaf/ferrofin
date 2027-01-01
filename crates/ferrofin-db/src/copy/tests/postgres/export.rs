//! The export of an install on PostgreSQL ([`crate::export`]), whose rows the copy
//! brings: what it writes is the export of the same rows in a SQLite file, and what
//! stops it is an export's refusal.

use rstest::rstest;

use super::*;
use crate::export::{
    EXPORTED_DATABASE, ExportSummary, Layout, SourceDirs, export_data_dir,
    export_postgres_data_dir, refuse_unsafe, refuse_unsafe_postgres,
};

/// Every column, key and index of a SQLite database's tables, by table: what
/// Jellyfin's Entity Framework relies on.
const SHAPES: &str = r#"
    SELECT t.name, c.cid || ' ' || c.name || ' ' || upper(c.type) || ' ' || c."notnull" || ' '
        || ifnull(c.dflt_value, '-') || ' ' || c.pk || ' ' || (t.sql LIKE '%AUTOINCREMENT%')
    FROM sqlite_master AS t JOIN pragma_table_info(t.name) AS c WHERE t.type = 'table'
    UNION ALL
    SELECT t.name, i.name || ' ' || i."unique" || ' ' || c.seqno || ' ' || ifnull(c.name, '-')
    FROM sqlite_master AS t JOIN pragma_index_list(t.name) AS i JOIN pragma_index_info(i.name) AS c
    WHERE t.type = 'table'
    UNION ALL
    SELECT t.name, f."from" || ' ' || f."table" || ' ' || f."to" || ' ' || f.on_delete
    FROM sqlite_master AS t JOIN pragma_foreign_key_list(t.name) AS f WHERE t.type = 'table'
    ORDER BY 1, 2"#;

/// The tables of the SQLite file `path`, as [`SHAPES`] reads them.
async fn shapes(path: &Path) -> Vec<(String, String)> {
    let mut conn = write(path).await;
    Side::Sqlite(&mut conn)
        .pairs(SHAPES.to_owned())
        .await
        .expect("shapes")
}

/// A data directory with one file besides the database, in `dir`.
fn data_dir(dir: &Path) -> SourceDirs {
    let data = dir.join("source");
    std::fs::create_dir_all(data.join("metadata")).expect("create");
    std::fs::write(data.join("metadata/poster.jpg"), b"jpeg").expect("write");
    SourceDirs::new(&data)
}

/// The SQLite file `from` with rows only in the tables whose values an export reads
/// as they are: [`fill`]'s are no paths, timers or items.
async fn plain(from: &Path) {
    alter(
        from,
        r#"PRAGMA foreign_keys = OFF;
        DELETE FROM "FerrofinLiveTvTimers"; DELETE FROM "FerrofinLiveTvSeriesTimers""#,
    )
    .await;
}

/// The files `one` and `two` hold the same tables, in the same shapes, and rows.
async fn assert_same(one: &Path, two: &Path, tables: &[Table]) {
    assert_eq!(shapes(one).await, shapes(two).await);
    let exported: Vec<Table> = {
        let there = shapes(one).await;
        tables
            .iter()
            .filter(|table| there.iter().any(|(name, _)| *name == table.name))
            .cloned()
            .collect()
    };
    assert!(exported.len() > 20, "Jellyfin's tables: {}", exported.len());
    assert_eq!(differences(one, two, &exported).await, Vec::<String>::new());
}

/// The export of a database on PostgreSQL is the one of the same rows in the
/// SQLite file they came from, tables' shapes included. For a database adopted
/// from Jellyfin that says that the way through PostgreSQL, whose tables
/// Ferrofin's migrations made, leaves no trace.
#[rstest]
#[case::native(None)]
#[case::adopted_from_10_11(Some("10.11.8"))]
#[case::adopted_from_12(Some("12.2.0"))]
#[tokio::test]
async fn it_is_the_export_of_the_same_rows_in_a_file(#[case] generation: Option<&str>) {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = match generation {
        None => native(dir.path(), &tables).await,
        Some(generation) => adopted(dir.path(), &tables, generation).await,
    };
    plain(&source).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    make_search_index(&target).await;
    let dirs = data_dir(dir.path());
    let database = dirs.program_data.join("ferrofin.db");
    std::fs::copy(&source, &database).expect("copy");
    let (from_file, from_postgres) = (dir.path().join("file"), dir.path().join("postgres"));
    refuse_unsafe(&dirs, &Layout::docker(), &database, &from_file)
        .await
        .expect("nothing against it");
    let file: ExportSummary =
        export_data_dir(&dirs, &Layout::docker(), &database, &from_file, BUILD)
            .await
            .expect("export the file");

    // The file is still there, and another database's by now.
    alter(
        &database,
        r#"UPDATE "Users" SET "Username" = "Username" || 'stale'"#,
    )
    .await;
    let dirs = SourceDirs {
        not_needed_files: vec![database],
        ..dirs
    };
    let preflight = refuse_unsafe_postgres(
        &dirs,
        &Layout::docker(),
        &target.settings,
        &from_postgres,
        BUILD,
    )
    .await
    .expect("nothing against it");
    let size = number(
        &target.settings,
        "SELECT pg_database_size(current_database())",
    )
    .await
    .unsigned_abs();
    let counted: u64 = preflight.classes.iter().map(|(_, bytes)| bytes).sum();
    // PostgreSQL may have grown a little in between, by its own bookkeeping.
    assert!(
        (size / 10 * 9..=size).contains(&(preflight.needed - counted)),
        "{preflight:?}, and the database has {size}"
    );
    assert!(preflight.needed >= 2 * (size / 10 * 9), "both copies");
    assert!(
        preflight.classes.contains(&("everything else", 0)),
        "the unused file is not copied: {preflight:?}"
    );
    let postgres = export_postgres_data_dir(
        &dirs,
        &Layout::docker(),
        &target.settings,
        &from_postgres,
        BUILD,
    )
    .await
    .expect("export PostgreSQL");

    let exported = from_postgres.join(EXPORTED_DATABASE);
    assert_same(&from_file.join(EXPORTED_DATABASE), &exported, &tables).await;
    assert_eq!(file.edits.history, postgres.edits.history);
    assert_eq!(file.files, postgres.files);
    assert_eq!(
        (
            file.edits.rebuilt.is_empty(),
            postgres.edits.rebuilt.is_empty()
        ),
        (generation.is_some(), false),
        "only an adopted file's tables are Jellyfin's own"
    );
    let beside: Vec<_> = std::fs::read_dir(exported.parent().expect("a directory"))
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(beside, ["jellyfin.db"], "the temporary copy is gone");
}

/// What stops the copy stops the export before it writes anything, and in an
/// export's words.
#[rstest]
#[case::other_build(
    r#"UPDATE "FerrofinMeta" SET "Value" = 'v9' WHERE "Key" = 'started_by'"#,
    "another Ferrofin build (v9) last started on the database"
)]
#[case::never_started(
    r#"DELETE FROM "FerrofinMeta" WHERE "Key" = 'started_by'"#,
    "the database records no start of this Ferrofin release"
)]
#[case::not_ferrofins(r#"DROP TABLE "_sqlx_migrations""#, "is not a Ferrofin database")]
#[tokio::test]
async fn a_database_this_build_did_not_start_on_is_refused(
    #[case] damage: &str,
    #[case] reason: &str,
) {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    alter_postgres(&target.settings, damage).await;
    let (dirs, out) = (data_dir(dir.path()), dir.path().join("out"));
    let error = message(
        refuse_unsafe_postgres(&dirs, &Layout::docker(), &target.settings, &out, BUILD).await,
    );
    assert!(
        error.starts_with("the export is refused: ") && error.contains(reason),
        "{error}"
    );
    assert!(!out.exists());
}

/// A server on the database stops the export before it begins, and one that starts
/// after that check stops it later: nothing of the database is left behind.
#[tokio::test]
async fn a_server_on_the_database_stops_it() {
    let Some((_server, dir, tables, target)) = setup().await else {
        return;
    };
    let source = native(dir.path(), &tables).await;
    plain(&source).await;
    sqlite_to_postgres(&source, &target.settings, BUILD)
        .await
        .expect("to PostgreSQL");
    let (dirs, out) = (data_dir(dir.path()), dir.path().join("out"));
    let running = target.connect().await;
    let refused = "the export is refused: a Ferrofin server is running on the PostgreSQL database";
    let error = message(
        refuse_unsafe_postgres(&dirs, &Layout::docker(), &target.settings, &out, BUILD).await,
    );
    assert!(error.starts_with(refused), "{error}");
    assert!(!out.exists());
    stop(running, &target.settings).await;

    refuse_unsafe_postgres(&dirs, &Layout::docker(), &target.settings, &out, BUILD)
        .await
        .expect("nothing against it");
    let running = target.connect().await;
    let error = message(
        export_postgres_data_dir(&dirs, &Layout::docker(), &target.settings, &out, BUILD).await,
    );
    assert!(error.starts_with(refused), "{error}");
    assert_eq!(
        std::fs::read_dir(out.join("data")).expect("list").count(),
        0
    );
    stop(running, &target.settings).await;
}
