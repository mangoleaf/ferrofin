//! The "Latest" rows of a library whose newest rows are copies of one film and
//! episodes of one show: PostgreSQL is asked for a few rows, then for more.

mod sql_statements;

use std::sync::Arc;

use chrono::{DateTime, TimeDelta};
use ferrofin_core::{
    FerrofinItemPersistenceService, FerrofinItemRepository, FerrofinUserManager, ItemTypeLookup,
};
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::test_support::{is_sqlite, test_db};
use ferrofin_db::{Database, sql};
use ferrofin_model::data::{BaseItemKind, CollectionType, MediaType};
use ferrofin_traits::library::UserManager as _;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::persistence::{ItemPersistenceService as _, ItemRepository as _};
use sql_statements::{record_statements, statements_of};
use uuid::Uuid;

const LIBRARIES: [Uuid; 2] = [Uuid::from_u128(1), Uuid::from_u128(2)];

/// 60 rows of `kind`, in both libraries in turn, all added at one moment: the
/// 20 with the lowest ids are things of their own, the other 40 one thing.
/// `first` and the number make the id.
fn rows(first: u128, kind: BaseItemKind) -> Vec<BaseItemEntity> {
    let row = |n: u8| BaseItemEntity {
        id: guid_to_db(Uuid::from_u128(first + u128::from(n))),
        type_: kind.stored_type_name().expect("a stored type").to_owned(),
        top_parent_id: Some(guid_to_db(LIBRARIES[usize::from(n % 2)])),
        media_type: Some("Video".to_owned()),
        series_name: (kind == BaseItemKind::Episode).then(|| format!("{:02}", n.min(20))),
        date_created: Some(DateTime::UNIX_EPOCH + TimeDelta::days(9000)),
        // What only an adult sees, but for one thing and the 40.
        inherited_parental_rating_value: Some(if n == 7 || n >= 20 { 0 } else { 18 }),
        ..BaseItemEntity::default()
    };
    (0..60).map(row).collect()
}

/// The numbers of the films and of the shows `user` gets, and how many rows
/// each statement that has a limit asked for.
async fn latest(
    db: &Database,
    user: &UserEntity,
    limit: Option<i32>,
) -> ([Vec<u128>; 2], Vec<i64>) {
    let repository = FerrofinItemRepository::new(db.clone(), Arc::new(ItemTypeLookup::new()));
    let query = InternalItemsQuery {
        user: Some(Arc::new(user.clone())),
        top_parent_ids: LIBRARIES.to_vec(),
        media_types: vec![MediaType::Video],
        is_played: Some(false),
        limit,
        ..InternalItemsQuery::default()
    };
    let mut answers = [Vec::new(), Vec::new()];
    let mut asked = Vec::new();
    let kinds = [
        (CollectionType::movies, BaseItemKind::Movie, 0x100),
        (CollectionType::tvshows, BaseItemKind::Episode, 0x200),
    ];
    for (answer, (of, kind, first)) in answers.iter_mut().zip(kinds) {
        let query = InternalItemsQuery {
            include_item_types: vec![kind],
            ..query.clone()
        };
        let (rows, statements) = statements_of(repository.get_latest_item_list(&query, of)).await;
        let number = |row: &BaseItemEntity| Uuid::parse_str(&row.id).expect("an id").as_u128();
        *answer = rows
            .expect("latest")
            .iter()
            .map(|row| number(row) - first)
            .collect();
        let limits = statements.iter().filter_map(|text| {
            let (_, limit) = text.rsplit_once(" LIMIT (SELECT ")?;
            limit.split_once(')')?.0.parse::<i64>().ok()
        });
        asked.extend(limits);
    }
    (answers, asked)
}

#[tokio::test]
async fn postgres_reads_on_when_the_first_rows_were_not_enough() {
    record_statements();
    let db = test_db().await;
    let store = FerrofinItemPersistenceService::new(db.clone());
    let films = rows(0x100, BaseItemKind::Movie);
    let episodes = rows(0x200, BaseItemKind::Episode);
    store.save_items(&films).await.expect("save the films");
    store
        .save_items(&episodes)
        .await
        .expect("save the episodes");
    for film in &films[20..] {
        sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = 'one' WHERE "Id" = ?1"#)
            .bind(&film.id)
            .execute(db.writer())
            .await
            .expect("make the film a copy");
    }
    let users = FerrofinUserManager::new(db.clone());
    let viewer = users.create_user("viewer").await.expect("a user");
    // Has played all but the fifth and the 40.
    let fan = users.create_user("fan").await.expect("a user");
    for (n, item) in films[..20].iter().chain(&episodes[..20]).enumerate() {
        if n % 20 != 5 {
            sql::query(
                r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                     "PlayCount", "PlaybackPositionTicks", "Played")
                   VALUES (?1, ?2, ?1, ?3, 1, 0, ?4)"#,
            )
            .bind(&item.id)
            .bind(&fan.id)
            .bind(false)
            .bind(true)
            .execute(db.writer())
            .await
            .expect("mark it played");
        }
    }
    // May see the seventh and the 40.
    let child = UserEntity {
        max_parental_rating_score: Some(6),
        ..users.create_user("child").await.expect("a user")
    };
    let postgres = |asked: &[i64]| {
        if is_sqlite(&db) {
            Vec::new()
        } else {
            asked.to_vec()
        }
    };

    // The newest of the 40 stands for them. 32 rows of each hold nothing else.
    for (user, second) in [(&viewer, 19), (&fan, 5), (&child, 7)] {
        let (both, asked) = latest(&db, user, Some(2)).await;
        assert_eq!(both, [[59, second], [59, second]], "{}", user.username);
        assert_eq!(asked, postgres(&[32, 128, 32, 128]), "{}", user.username);
    }
    let all: Vec<u128> = [59].into_iter().chain((0..20).rev()).collect();
    for (limit, count, asked) in [
        (-1, 0, [].as_slice()),
        (0, 0, &[]),
        (1, 1, &[16, 16]),
        (4, 4, &[64, 64]),
        (100, 21, &[1600, 1600]),
    ] {
        let ([films, shows], limits) = latest(&db, &viewer, Some(limit)).await;
        assert_eq!(films, all[..count], "limit {limit}");
        assert_eq!(shows, all[..count], "limit {limit}");
        assert_eq!(limits, postgres(asked), "limit {limit}");
    }
    let (both, limits) = latest(&db, &viewer, None).await;
    assert_eq!(both, [all.clone(), all]);
    assert!(limits.is_empty(), "no limit in the request: {limits:?}");
}
