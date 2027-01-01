//! The statement for a folder's children returns them in no order, and
//! `get_folder_children` puts them in the one its `ORDER BY` gave them (gl-2340). That
//! clause is kept here as the oracle.

use super::*;
use crate::item_persistence_service::FerrofinItemPersistenceService;
use crate::library_structure_repository::link_child;
use crate::test_support::{
    seed_child_item, seed_folder_item, seed_folder_with_data, seed_user_with_defaults, test_db,
};
use crate::translate_query::build_folder_children_query;
use ferrofin_traits::persistence::ItemPersistenceService;

const ORDER: &str = r#" ORDER BY (p."Id" IS NULL), p.bucket,
    CASE WHEN p."Id" IS NOT NULL THEN +bi."SortName" END ASC, l.position ASC, bi.rowid"#;

/// Names whose order by bytes is not the one by letters, by letters without their case, or by
/// UTF-16 (there `～` comes after `😀`).
const SORT_NAMES: [Option<&str>; 16] = [
    Some("ab"),
    None,
    Some("Z"),
    Some("a b"),
    Some("😀"),
    Some("a"),
    Some("é"),
    Some(""),
    Some("～"),
    Some("a-b"),
    Some("A"),
    Some("e\u{301}"),
    Some("ß"),
    Some(" a"),
    Some("日本"),
    Some("a "),
];

const LIBRARY: Uuid = Uuid::from_u128(0x2340_0001);
/// The library's own folders, in the order it names them, not the one of their ids.
const FOLDERS: [Uuid; 2] = [Uuid::from_u128(0x2340_0003), Uuid::from_u128(0x2340_0002)];
const ELSEWHERE: Uuid = Uuid::from_u128(0x2340_0004);
const FILMS: usize = 480;

/// A library of three folders (itself and two of its own) with 120 films each, and 120 films
/// in a folder that isn't the library's. In each folder seven or eight films share a sort name.
/// Every third film is linked to the library, some of them twice.
async fn library() -> Database {
    let db = test_db().await;
    let data = serde_json::json!({ "PhysicalFolderIds": FOLDERS }).to_string();
    let kind = BaseItemKind::CollectionFolder;
    seed_folder_with_data(&db, LIBRARY, kind, "Library", &data, None).await;
    for folder in [FOLDERS[0], FOLDERS[1], ELSEWHERE] {
        seed_folder_item(&db, folder, BaseItemKind::Folder, "Folder", None).await;
    }
    // 7 and 480 have no factor in common: the films are stored in another order than their ids'.
    let film = |n: usize| Uuid::from_u128(0x2340_1000 + (n * 7 % FILMS) as u128);
    let parents = [LIBRARY, FOLDERS[0], FOLDERS[1], ELSEWHERE];
    let mut films = Vec::new();
    for n in 0..FILMS {
        let (id, parent) = (film(n), parents[n % 4]);
        let Some(sort_name) = SORT_NAMES[n / 4 % SORT_NAMES.len()] else {
            // `save_items` would give it a sort name.
            seed_child_item(&db, id, BaseItemKind::Movie, "Film", parent).await;
            continue;
        };
        films.push(BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
            name: Some("Film".to_owned()),
            sort_name: Some(sort_name.to_owned()),
            parent_id: Some(guid_to_db(parent)),
            ..Default::default()
        });
    }
    FerrofinItemPersistenceService::new(db.clone())
        .save_items(&films)
        .await
        .unwrap();
    // The links' order is neither the films' nor their ids'.
    for place in 0..200_u8 {
        let film = film(usize::from(place) * 77 % 160 * 3);
        link_child(&db, LIBRARY, place.into(), film).await;
    }
    db
}

#[tokio::test]
async fn the_children_come_in_the_order_the_statement_had() {
    let db = library().await;
    let user = Arc::new(seed_user_with_defaults(&db, Uuid::from_u128(0x2340_0009)).await);
    let repository = FerrofinItemRepository::new(
        db.clone(),
        Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
    );
    // With a user the linked films follow: the 40 that aren't in the library's folders.
    for (user, count) in [(None, 360), (Some(user), 400)] {
        let mut ordered = build_folder_children_query(LIBRARY, &FOLDERS, user.is_some());
        ordered.push(ORDER);
        let ordered = ordered
            .build_query_as::<FolderChildRow>()
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert!(ordered.iter().any(|row| row.item.sort_name.is_none()));
        let ordered: Vec<_> = ordered
            .into_iter()
            .map(|row| (row.item.id, row.linked))
            .collect();
        assert_eq!(ordered.len(), count);

        let query = InternalItemsQuery {
            parent_id: LIBRARY,
            user,
            ..Default::default()
        };
        let children: Vec<_> = repository
            .get_folder_children(&query)
            .await
            .unwrap()
            .into_iter()
            .map(|child| (child.item.id, child.linked))
            .collect();
        assert_eq!(children, ordered);
    }
}
