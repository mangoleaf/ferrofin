//! A page's total and played counts come from one statement.

mod sql_statements;

use std::collections::HashMap;

use ferrofin_core::{
    FerrofinItemCountService, FerrofinItemPersistenceService, FerrofinUserManager,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::test_db;
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::library::UserManager as _;
use ferrofin_traits::persistence::{
    ItemCountService as _, ItemPersistenceService as _, PlayedAndTotal,
};
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

#[tokio::test]
async fn a_pages_total_and_played_counts_are_one_statement() {
    record_statements();
    let db = test_db().await;
    let store = FerrofinItemPersistenceService::new(db.clone());
    let [series, season, playlist, first, second] = [1, 2, 3, 4, 5].map(Uuid::from_u128);
    let row = |id, kind: BaseItemKind, parent: Option<Uuid>| BaseItemEntity {
        id: guid_to_db(id),
        type_: kind.stored_type_name().expect("a stored type").to_owned(),
        parent_id: parent.map(guid_to_db),
        season_id: (kind == BaseItemKind::Episode).then(|| guid_to_db(season)),
        is_folder: kind != BaseItemKind::Episode,
        ..BaseItemEntity::default()
    };
    store
        .save_items(&[
            row(series, BaseItemKind::Series, None),
            row(season, BaseItemKind::Season, Some(series)),
            row(playlist, BaseItemKind::Playlist, None),
            row(first, BaseItemKind::Episode, Some(season)),
            row(second, BaseItemKind::Episode, Some(season)),
        ])
        .await
        .expect("save items");
    for episode in [first, second] {
        store
            .set_ancestors(episode, &[season, series])
            .await
            .expect("ancestors");
    }
    sql::query(
        r#"INSERT INTO "LinkedChildren" ("ParentId", "ChildId", "ChildType", "SortOrder") VALUES (?1, ?2, 0, 0)"#,
    )
    .bind(guid_to_db(playlist))
    .bind(guid_to_db(first))
    .execute(db.writer())
    .await
    .expect("link");

    let users = FerrofinUserManager::new(db.clone());
    let user = users.create_user("viewer").await.expect("user");
    let counts = FerrofinItemCountService::new(db);
    let page = [series, season, playlist];
    let (folders, statements) =
        statements_of(counts.get_played_and_total_count_batch(&page, &user)).await;
    let total = |total| PlayedAndTotal { played: 0, total };
    assert_eq!(
        folders.expect("played counts"),
        HashMap::from([(series, total(2)), (season, total(2)), (playlist, total(1))])
    );
    let counting = statements.iter().filter(|s| s.contains("COUNT("));
    assert_eq!(counting.count(), 1, "{statements:#?}");
}
