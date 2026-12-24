//! A bulk merge whose saves failed is finished by the next one.
//!
//! The core merge writes a group's links before it saves its videos, so a
//! group whose saves failed reads as merged already, which the Merge Versions
//! extension passes over. The extension and the core behind it run here as the
//! server wires them, over a database that refuses the saves.

use ferrofin_core::FerrofinItemPersistenceService;
use ferrofin_core::item_type_lookup::stored_type_name;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_server::config::Config;
use ferrofin_server::state::build_app_state;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::merge_versions::MergeVersionsManager;
use ferrofin_traits::persistence::ItemPersistenceService as _;
use uuid::Uuid;

/// The `DateLastSaved` of a video no merge has saved.
const NEVER: &str = "2000-01-01 00:00:00";

async fn merge(service: &dyn MergeVersionsManager, kind: BaseItemKind) -> Result<(), ServiceError> {
    match kind {
        BaseItemKind::Movie => service.merge_movies(None).await,
        _ => service.merge_episodes(None).await,
    }
}

/// Each video's `(PrimaryVersionId is set, saved since the seed)`.
async fn state_of(db: &Database, ids: &[Uuid]) -> Vec<(bool, bool)> {
    let mut states = Vec::new();
    for &id in ids {
        let (primary, saved): (Option<String>, String) = sql::query_as(
            r#"SELECT "PrimaryVersionId", "DateLastSaved" FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("row");
        states.push((primary.is_some(), saved != NEVER));
    }
    states
}

async fn run(db: &Database, sql: String) {
    sql::query(sql::AssertSqlSafe(sql))
        .execute(db.writer())
        .await
        .expect("statement");
}

/// Three copies of one title. The first run's saves fail, and with
/// `refused_link` so does the link of the last copy; the next run links and
/// saves every copy, and the one after that passes the group over.
async fn a_failed_merge_is_finished(kind: BaseItemKind, refused_link: bool) {
    let temp = tempfile::tempdir().expect("temp dir");
    for dir in ["config", "data", "cache"] {
        std::fs::create_dir_all(temp.path().join(dir)).expect("dir");
    }
    let config = Config::test_stub(temp.path());
    let db = Database::connect(&config.database_url())
        .await
        .expect("open db");
    db.run_migrations().await.expect("migrations");
    let ffmpeg = ferrofin_server::bootstrap::FfmpegPaths {
        encoder_app_path_display: None,
        ffmpeg: "ffmpeg".into(),
        ffprobe: "ffprobe".into(),
        capabilities: ferrofin_mediaencoding::FfmpegCapabilities::default(),
        chromaprint_muxer: false,
    };
    let (shutdown_tx, _shutdown_rx) = tokio::sync::oneshot::channel();
    let wired = build_app_state(&db, &config, &ffmpeg, None, shutdown_tx)
        .await
        .expect("wire app state");
    let service = wired.state.merge_versions.clone().expect("the extension");

    let ids = [0xa1, 0xa2, 0xa3].map(Uuid::from_u128);
    let persistence = FerrofinItemPersistenceService::new(db.clone());
    for (id, width) in ids.into_iter().zip([3840, 1920, 1280]) {
        persistence
            .save_items(&[BaseItemEntity {
                id: guid_to_db(id),
                type_: stored_type_name(kind).expect("type").to_owned(),
                name: Some("Title".to_owned()),
                parent_index_number: Some(1),
                index_number: Some(1),
                width: Some(width),
                ..BaseItemEntity::default()
            }])
            .await
            .expect("seed");
        persistence
            .save_provider_id(id, "Tmdb", "603")
            .await
            .expect("provider id");
    }
    run(
        &db,
        format!(r#"UPDATE "BaseItems" SET "DateLastSaved" = '{NEVER}'"#),
    )
    .await;
    let refuse = |column: &str, when: &str| {
        format!(
            r#"CREATE TRIGGER "refused{column}" BEFORE UPDATE OF "{column}" ON "BaseItems" {when}
               BEGIN SELECT RAISE(ABORT, 'disk full'); END"#
        )
    };
    run(&db, refuse("DateLastSaved", "")).await;
    if refused_link {
        let last = format!(r#"WHEN old."Id" = '{}'"#, guid_to_db(ids[2]));
        run(&db, refuse("PrimaryVersionId", &last)).await;
    }

    let failed = merge(service.as_ref(), kind).await;

    assert!(failed.is_err(), "{kind:?}: {failed:?}");
    assert_eq!(
        state_of(&db, &ids).await,
        [(false, false), (true, false), (!refused_link, false)],
        "{kind:?}"
    );

    run(&db, r#"DROP TRIGGER "refusedDateLastSaved""#.to_owned()).await;
    if refused_link {
        run(&db, r#"DROP TRIGGER "refusedPrimaryVersionId""#.to_owned()).await;
    }
    merge(service.as_ref(), kind).await.expect("the next run");

    assert_eq!(
        state_of(&db, &ids).await,
        [(false, true), (true, true), (true, true)],
        "{kind:?}"
    );

    run(
        &db,
        format!(r#"UPDATE "BaseItems" SET "DateLastSaved" = '{NEVER}'"#),
    )
    .await;
    merge(service.as_ref(), kind).await.expect("a later run");

    assert_eq!(
        state_of(&db, &ids).await,
        [(false, false), (true, false), (true, false)],
        "{kind:?}: a finished group is passed over"
    );
}

#[tokio::test]
async fn movies_whose_saves_failed_are_saved_by_the_next_run() {
    a_failed_merge_is_finished(BaseItemKind::Movie, false).await;
    a_failed_merge_is_finished(BaseItemKind::Movie, true).await;
}

#[tokio::test]
async fn episodes_whose_saves_failed_are_saved_by_the_next_run() {
    a_failed_merge_is_finished(BaseItemKind::Episode, false).await;
    a_failed_merge_is_finished(BaseItemKind::Episode, true).await;
}
