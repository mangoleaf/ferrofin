//! Batched storage reads for request-local item visibility evaluation.

use ferrofin_db::sql;
use ferrofin_db::{Database, entities::base_items::BaseItemEntity, store::guid_to_db};
use ferrofin_model::data::BaseItemKind;
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use crate::{db_error::db_err, item_type_lookup::stored_type_name};

/// The user's `Permissions` rows, from the cross-request policy cache ([`Database::user_policy`]).
pub(crate) async fn permissions(
    db: &Database,
    user_id: &str,
) -> Result<Vec<(i32, bool)>, ServiceError> {
    Ok(db
        .user_policy(user_id)
        .await
        .map_err(ServiceError::from)?
        .permissions
        .clone())
}

/// The user's `Preferences` rows, from the cross-request policy cache ([`Database::user_policy`]).
pub(crate) async fn preferences(
    db: &Database,
    user_id: &str,
) -> Result<Vec<(i32, String)>, ServiceError> {
    Ok(db
        .user_policy(user_id)
        .await
        .map_err(ServiceError::from)?
        .preferences
        .clone())
}

/// The rows of `ids` and every row reachable from them through `ParentId`, `OwnerId`,
/// `ChannelId`, `SeasonId` and `SeriesId`, in one statement: the visibility walk's
/// hierarchy, which took a read per level (gl-973).
pub(crate) async fn reachable(
    db: &Database,
    ids: &[Uuid],
) -> Result<Vec<BaseItemEntity>, ServiceError> {
    let ids: Vec<String> = ids.iter().map(|id| guid_to_db(*id)).collect();
    sql::query_as(REACHABLE_SQL)
        .bind(serde_json::to_string(&ids).map_err(ServiceError::backend_source)?)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// [`reachable`]'s rows with only the columns the visibility and rating checks read
/// ([`HierarchyRow`]), every other one at its default: what a check reads above the rows
/// it was handed (gl-2362). They are for those checks alone: never a row to save, to return
/// as an item or to read another column of.
pub(crate) async fn hierarchy(
    db: &Database,
    ids: &[Uuid],
) -> Result<Vec<BaseItemEntity>, ServiceError> {
    let ids: Vec<String> = ids.iter().map(|id| guid_to_db(*id)).collect();
    let rows: Vec<HierarchyRow> = sql::query_as(HIERARCHY_SQL)
        .bind(serde_json::to_string(&ids).map_err(ServiceError::backend_source)?)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
    Ok(rows.into_iter().map(BaseItemEntity::from).collect())
}

/// [`reachable`]'s statement: the walk is one recursive CTE over the primary key.
pub(crate) const REACHABLE_SQL: &str = r#"
    WITH RECURSIVE reach("Id") AS (
        SELECT value FROM json_each(?1)
        UNION
        SELECT ref.value FROM reach
        JOIN "BaseItems" b ON b."Id" = reach."Id"
        CROSS JOIN json_each(json_array(b."ParentId", b."OwnerId", b."ChannelId", b."SeasonId", b."SeriesId")) ref
        WHERE ref.value IS NOT NULL
    )
    SELECT * FROM "BaseItems" WHERE "Id" IN (SELECT "Id" FROM reach)"#;

/// [`hierarchy`]'s statement: [`REACHABLE_SQL`]'s walk and rows, [`HierarchyRow`]'s columns.
pub(crate) const HIERARCHY_SQL: &str = r#"
    WITH RECURSIVE reach("Id") AS (
        SELECT value FROM json_each(?1)
        UNION
        SELECT ref.value FROM reach
        JOIN "BaseItems" b ON b."Id" = reach."Id"
        CROSS JOIN json_each(json_array(b."ParentId", b."OwnerId", b."ChannelId", b."SeasonId", b."SeriesId")) ref
        WHERE ref.value IS NOT NULL
    )
    SELECT "Id", "Type", "IsFolder", "ParentId", "OwnerId", "ChannelId", "SeasonId", "SeriesId",
        "Path", "Data", "Tags", "CustomRating", "OfficialRating", "PreferredMetadataCountryCode"
    FROM "BaseItems" WHERE "Id" IN (SELECT "Id" FROM reach)"#;

/// A row of [`HIERARCHY_SQL`]: every column `item_visibility`'s checks read of a row, decoded
/// as [`BaseItemEntity`] decodes it. A check that comes to read another column of a row above
/// its items adds it here and to the statement, as the test
/// `the_checks_read_no_column_the_narrow_read_leaves_out` asks.
#[derive(sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
struct HierarchyRow {
    id: String,
    #[sqlx(rename = "Type")]
    type_: String,
    is_folder: bool,
    parent_id: Option<String>,
    owner_id: Option<String>,
    #[sqlx(try_from = "ferrofin_db::entities::unset::NonNilGuid")]
    channel_id: Option<String>,
    #[sqlx(try_from = "ferrofin_db::entities::unset::NonNilGuid")]
    season_id: Option<String>,
    #[sqlx(try_from = "ferrofin_db::entities::unset::NonNilGuid")]
    series_id: Option<String>,
    path: Option<String>,
    data: Option<String>,
    #[sqlx(try_from = "ferrofin_db::entities::unset::NonEmptyText")]
    tags: Option<String>,
    custom_rating: Option<String>,
    official_rating: Option<String>,
    preferred_metadata_country_code: Option<String>,
}

impl From<HierarchyRow> for BaseItemEntity {
    fn from(row: HierarchyRow) -> Self {
        Self {
            id: row.id,
            type_: row.type_,
            is_folder: row.is_folder,
            parent_id: row.parent_id,
            owner_id: row.owner_id,
            channel_id: row.channel_id,
            season_id: row.season_id,
            series_id: row.series_id,
            path: row.path,
            data: row.data,
            tags: row.tags,
            custom_rating: row.custom_rating,
            official_rating: row.official_rating,
            preferred_metadata_country_code: row.preferred_metadata_country_code,
            ..Self::default()
        }
    }
}

/// The library set's rows, in one read: the `CollectionFolder` rows, then the
/// `UserView` and playlists-folder rows an unscoped query's scope lists beside
/// them (`ferrofin_db::row_cache::LibrarySet::views`).
pub(crate) async fn libraries(
    db: &Database,
) -> Result<(Vec<BaseItemEntity>, Vec<BaseItemEntity>), ServiceError> {
    let library = stored_type_name(BaseItemKind::CollectionFolder).unwrap_or_default();
    let rows: Vec<BaseItemEntity> = sql::query_as(LIBRARIES_SQL)
        .bind(library)
        .bind(stored_type_name(BaseItemKind::UserView).unwrap_or_default())
        .bind(stored_type_name(BaseItemKind::PlaylistsFolder).unwrap_or_default())
        .bind(stored_type_name(BaseItemKind::ManualPlaylistsFolder).unwrap_or_default())
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
    Ok(rows.into_iter().partition(|row| row.type_ == library))
}

/// [`libraries`]' statement, by sort name as `ApplyOrder` orders the user root's children, those
/// of one name as they were added: an item in two libraries takes its rating country from the first.
const LIBRARIES_SQL: &str = r#"SELECT * FROM "BaseItems" WHERE "Type" IN (?1, ?2, ?3, ?4)
    ORDER BY "SortName", rowid"#;

/// The `Playlist` rows under `top_parents`, or every one when none are named:
/// the rows a listing's SQL can reach, from the `(Type, TopParentId)` index.
pub(crate) async fn playlists(
    db: &Database,
    top_parents: &[Uuid],
) -> Result<Vec<BaseItemEntity>, ServiceError> {
    playlists_statement(top_parents)
        .build_query_as()
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// [`playlists`]' statement.
fn playlists_statement(top_parents: &[Uuid]) -> sql::QueryBuilder<'static> {
    let mut query = sql::QueryBuilder::new(r#"SELECT * FROM "BaseItems" WHERE "Type" = "#);
    query.push_bind(stored_type_name(BaseItemKind::Playlist).unwrap_or_default());
    if !top_parents.is_empty() {
        query.push(r#" AND "TopParentId" IN ("#);
        let mut separated = query.separated(",");
        for id in ferrofin_db::padded_in_list(top_parents) {
            separated.push_bind(guid_to_db(*id));
        }
        separated.push_unseparated(")");
    }
    query
}

pub(crate) async fn linked_children(
    db: &Database,
    parent_ids: &[Uuid],
) -> Result<Vec<(String, String)>, ServiceError> {
    let mut pairs = Vec::new();
    for chunk in ferrofin_db::padded_in_chunks(parent_ids, db.backend().list_max()) {
        let mut query = sql::QueryBuilder::new(
            r#"SELECT "ParentId", "ChildId" FROM "LinkedChildren" WHERE "ParentId" IN ("#,
        );
        let mut separated = query.separated(",");
        for id in chunk {
            separated.push_bind(guid_to_db(*id));
        }
        separated.push_unseparated(")");
        pairs.extend(
            query
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .map_err(db_err)?,
        );
    }
    Ok(pairs)
}

/// The official ratings of a container's linked children that exist, in link
/// order (`SortOrder`) — only the column `UpdateRatingToItems` reads.
pub(crate) async fn member_ratings(
    db: &Database,
    parent_id: Uuid,
) -> Result<Vec<Option<String>>, ServiceError> {
    sql::query_scalar(
        r#"SELECT bi."OfficialRating" FROM "LinkedChildren" lc
           JOIN "BaseItems" bi ON bi."Id" = lc."ChildId"
           WHERE lc."ParentId" = ?1 ORDER BY lc."SortOrder""#,
    )
    .bind(guid_to_db(parent_id))
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

pub(crate) async fn playlist_access(
    db: &Database,
    user_id: &str,
    playlist_ids: &[Uuid],
) -> Result<Vec<(String, Option<String>, bool, bool)>, ServiceError> {
    let mut access = Vec::new();
    for chunk in ferrofin_db::padded_in_chunks(playlist_ids, db.backend().list_max()) {
        let mut query = sql::QueryBuilder::new(
            r#"SELECT p."PlaylistId", p."OwnerUserId", p."OpenAccess",
            EXISTS(SELECT 1 FROM "FerrofinPlaylistShares" s WHERE s."PlaylistId" = p."PlaylistId" AND s."UserId" = "#,
        );
        query
            .push_bind(user_id)
            .push(r#") FROM "FerrofinPlaylists" p WHERE p."PlaylistId" IN ("#);
        let mut separated = query.separated(",");
        for id in chunk {
            separated.push_bind(guid_to_db(*id));
        }
        separated.push_unseparated(")");
        access.extend(
            query
                .build_query_as()
                .fetch_all(db.pool())
                .await
                .map_err(db_err)?,
        );
    }
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{seed_child_item, seed_item, seed_named_item, test_db};

    /// The playlists a listing can reach come from a `(Type, TopParentId)` seek, or a
    /// `Type` seek without a scope: this read runs on mixed listings, and its cost must
    /// follow the playlists, never the library.
    #[tokio::test]
    async fn the_playlist_candidates_seek_their_type() {
        let db = test_db().await;
        // No scope, and every length a padded scope list takes (gl-1243).
        let scopes = std::iter::once(0)
            .chain((1..=ferrofin_db::PADDED_LIST_MAX.ilog2()).map(|k| 1_u128 << k));
        for top_parents in scopes.map(|n| (1..=n).map(Uuid::from_u128).collect::<Vec<_>>()) {
            let builder = playlists_statement(&top_parents);
            let (sql, args) = builder.build().into_parts();
            let sql = format!("EXPLAIN QUERY PLAN {}", sql.as_str());
            let plan: Vec<String> = sql::QueryBuilder::with_arguments(sql, args)
                .build()
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            let wanted = if top_parents.is_empty() {
                "(Type=?)"
            } else {
                "(Type=? AND TopParentId=?)"
            };
            assert!(
                plan.iter()
                    .any(|step| step.starts_with("SEARCH") && step.contains(wanted)),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.starts_with("SCAN")),
                "{plan:?}"
            );
        }
    }

    /// The library set is read in one `Type` seek, never a scan of `BaseItems`, and its rows
    /// are split into the libraries and the views and playlists folder.
    #[tokio::test]
    async fn the_library_set_is_one_type_seek() {
        let db = test_db().await;
        let [library, view, playlists, movie] = [0x111, 0x112, 0x113, 0x114].map(Uuid::from_u128);
        seed_item(&db, library, BaseItemKind::CollectionFolder).await;
        seed_item(&db, view, BaseItemKind::UserView).await;
        seed_item(&db, playlists, BaseItemKind::PlaylistsFolder).await;
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let (rows, views) = libraries(&db).await.unwrap();
        let ids = |rows: &[BaseItemEntity]| -> Vec<Uuid> {
            let mut ids: Vec<Uuid> = rows
                .iter()
                .filter_map(|r| Uuid::parse_str(&r.id).ok())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(&rows), [library]);
        assert_eq!(ids(&views), [view, playlists]);

        if ferrofin_db::test_support::is_sqlite(&db) {
            let plan: Vec<(i64, i64, i64, String)> = sql::query_as(sql::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {LIBRARIES_SQL}"
            )))
            .bind("a")
            .bind("b")
            .bind("c")
            .bind("d")
            .fetch_all(db.pool())
            .await
            .unwrap();
            let steps: Vec<&str> = plan.iter().map(|row| row.3.as_str()).collect();
            assert!(
                steps
                    .iter()
                    .any(|s| s.starts_with("SEARCH") && s.contains("(Type=?)")),
                "{steps:?}"
            );
            assert!(!steps.iter().any(|s| s.starts_with("SCAN")), "{steps:?}");
        }
    }

    /// The libraries come by name, those of one name as they were added, whichever row was
    /// written last.
    #[tokio::test]
    async fn the_library_set_comes_by_name() {
        let db = test_db().await;
        let [first, second, third] = [0x123, 0x122, 0x121].map(Uuid::from_u128);
        for id in [first, second, third] {
            seed_item(&db, id, BaseItemKind::CollectionFolder).await;
        }
        for (id, name) in [(third, "a"), (second, "b"), (first, "b")] {
            sql::query(r#"UPDATE "BaseItems" SET "SortName" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(name)
                .execute(db.writer())
                .await
                .expect("sort name");
        }

        let (rows, _) = libraries(&db).await.unwrap();

        let ids: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids, [third, first, second].map(guid_to_db));
    }

    /// The narrow read returns `reachable`'s rows with the checks' columns, each decoded as
    /// `BaseItemEntity` decodes it (a zero-GUID `ChannelId` and an empty `Tags` as none), and
    /// every other column at its default, by the same walk and plan (gl-2362).
    #[tokio::test]
    async fn hierarchy_returns_reachables_rows_with_the_checks_columns_alone() {
        let db = test_db().await;
        let [root, library, folder, movie, other] =
            [0x201, 0x202, 0x203, 0x204, 0x205].map(Uuid::from_u128);
        seed_named_item(&db, root, BaseItemKind::AggregateFolder, "Root").await;
        seed_child_item(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            "Library",
            root,
        )
        .await;
        seed_child_item(&db, folder, BaseItemKind::Folder, "Folder", library).await;
        seed_child_item(&db, movie, BaseItemKind::Movie, "Movie", folder).await;
        seed_child_item(&db, other, BaseItemKind::Movie, "Other", folder).await;
        // Every column the read carries, set on the folder; the "none" spellings on the library.
        sql::query(
            r#"UPDATE "BaseItems" SET "IsFolder" = ?2, "OwnerId" = ?3, "ChannelId" = ?4,
               "SeasonId" = ?5, "SeriesId" = ?6, "Path" = '/media/folder', "Data" = '{"A":1}',
               "Tags" = 'one|two', "CustomRating" = 'custom', "OfficialRating" = 'PG',
               "PreferredMetadataCountryCode" = 'CA', "Overview" = 'not read'
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(folder))
        .bind(true)
        .bind(guid_to_db(root))
        .bind(guid_to_db(library))
        .bind(guid_to_db(root))
        .bind(guid_to_db(library))
        .execute(db.writer())
        .await
        .expect("folder columns");
        sql::query(r#"UPDATE "BaseItems" SET "ChannelId" = ?2, "Tags" = '' WHERE "Id" = ?1"#)
            .bind(guid_to_db(library))
            .bind(ferrofin_db::entities::unset::NIL_GUID)
            .execute(db.writer())
            .await
            .expect("library columns");

        let by_id = |mut rows: Vec<BaseItemEntity>| {
            rows.sort_by(|a, b| a.id.cmp(&b.id));
            rows
        };
        let full = by_id(reachable(&db, &[movie]).await.unwrap());
        let narrow = by_id(hierarchy(&db, &[movie]).await.unwrap());
        assert_eq!(full.len(), 4, "the chain, not the sibling");
        let read: Vec<BaseItemEntity> = full
            .iter()
            .cloned()
            .map(|row| BaseItemEntity {
                id: row.id,
                type_: row.type_,
                is_folder: row.is_folder,
                parent_id: row.parent_id,
                owner_id: row.owner_id,
                channel_id: row.channel_id,
                season_id: row.season_id,
                series_id: row.series_id,
                path: row.path,
                data: row.data,
                tags: row.tags,
                custom_rating: row.custom_rating,
                official_rating: row.official_rating,
                preferred_metadata_country_code: row.preferred_metadata_country_code,
                ..BaseItemEntity::default()
            })
            .collect();
        assert_eq!(narrow, read);
        let stored = |id| narrow.iter().find(|row| row.id == guid_to_db(id)).unwrap();
        assert_eq!(stored(folder).tags.as_deref(), Some("one|two"));
        assert_eq!(stored(folder).series_id, Some(guid_to_db(library)));
        assert_eq!(stored(library).channel_id, None, "the zero GUID");
        assert_eq!(stored(library).tags, None, "the empty list");
        assert!(full.iter().all(|row| row.name.is_some()));
        assert!(narrow.iter().all(|row| row.name.is_none()));
        assert_eq!(stored(folder).overview, None);

        if ferrofin_db::test_support::is_sqlite(&db) {
            let mut plans = Vec::new();
            for statement in [HIERARCHY_SQL, REACHABLE_SQL] {
                let plan: Vec<(i64, i64, i64, String)> = sql::query_as(sql::AssertSqlSafe(
                    format!("EXPLAIN QUERY PLAN {statement}"),
                ))
                .bind(r#"["x"]"#)
                .fetch_all(db.pool())
                .await
                .unwrap();
                plans.push(plan.into_iter().map(|row| row.3).collect::<Vec<_>>());
            }
            assert_eq!(plans[0], plans[1], "the plan the other test pins");
        }
        // One walk in both: a reference added to one is added to the other.
        let walk = |statement: &'static str| {
            let (walk, _) = statement
                .rsplit_once("    SELECT ")
                .expect("the walk, its rows");
            walk
        };
        assert_eq!(walk(HIERARCHY_SQL), walk(REACHABLE_SQL));
        assert!(walk(REACHABLE_SQL).ends_with(")\n"), "{REACHABLE_SQL}");
    }

    /// The checks read no field of a row but those the narrow read carries (gl-2362): a rule
    /// that came to read another of a row above its items would read its default and decide
    /// on it. The three they write are the caller's items' own (`update_rating_scores`).
    /// shortcut: sees `.field` in `item_visibility.rs` alone, not a pattern or a helper of
    /// another module handed a row; give the rows above an item a type of their own if a
    /// check ever does either.
    #[test]
    fn the_checks_read_no_column_the_narrow_read_leaves_out() {
        /// Each field of `row` as `Debug` prints it. No value of these rows holds `", "`.
        fn fields(row: &BaseItemEntity) -> Vec<(String, String)> {
            let text = format!("{row:?}");
            let inner = text
                .strip_prefix("BaseItemEntity { ")
                .and_then(|text| text.strip_suffix(" }"))
                .expect("a struct");
            inner
                .split(", ")
                .map(|field| field.split_once(": ").expect("a field"))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect()
        }
        let set = || Some("x".to_owned());
        let narrow = BaseItemEntity::from(HierarchyRow {
            id: "x".into(),
            type_: "x".into(),
            is_folder: true,
            parent_id: set(),
            owner_id: set(),
            channel_id: set(),
            season_id: set(),
            series_id: set(),
            path: set(),
            data: set(),
            tags: set(),
            custom_rating: set(),
            official_rating: set(),
            preferred_metadata_country_code: set(),
        });
        let unset = fields(&BaseItemEntity::default());
        let carried: Vec<String> = fields(&narrow)
            .into_iter()
            .zip(&unset)
            .filter(|(read, unset)| read.1 != unset.1)
            .map(|(read, _)| read.0)
            .collect();
        assert_eq!(carried.len(), 14, "{carried:?}");
        assert!(unset.len() > carried.len());

        let written = [
            "unrated_type",
            "inherited_parental_rating_value",
            "inherited_parental_rating_sub_value",
        ];
        let source = include_str!("item_visibility.rs").replace("\r\n", "\n");
        let (checks, _) = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("the checks, then their tests");
        let code = checks
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim_start().starts_with("//"));
        let mut read_and_left_out = Vec::new();
        for (number, line) in code {
            for (name, _) in &unset {
                if carried.contains(name) || written.contains(&name.as_str()) {
                    continue;
                }
                let found = line.match_indices(&format!(".{name}")).any(|(at, hit)| {
                    let next = line[at + hit.len()..].chars().next();
                    !next.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '(')
                });
                if found {
                    read_and_left_out.push(format!("{name}: {}: {}", number + 1, line.trim()));
                }
            }
        }
        assert!(read_and_left_out.is_empty(), "{read_and_left_out:#?}");
    }

    /// One read returns the whole chain above an item, and reaches every row through the
    /// primary key: no scan of `BaseItems` (`EXPLAIN QUERY PLAN`).
    #[tokio::test]
    async fn reachable_returns_the_whole_chain_by_primary_key() {
        let db = test_db().await;
        let [root, library, folder, movie, other] =
            [0x101, 0x102, 0x103, 0x104, 0x105].map(Uuid::from_u128);
        seed_item(&db, root, BaseItemKind::AggregateFolder).await;
        seed_child_item(
            &db,
            library,
            BaseItemKind::CollectionFolder,
            "Library",
            root,
        )
        .await;
        seed_child_item(&db, folder, BaseItemKind::Folder, "Folder", library).await;
        seed_child_item(&db, movie, BaseItemKind::Movie, "Movie", folder).await;
        seed_child_item(&db, other, BaseItemKind::Movie, "Other", folder).await;
        let mut found: Vec<Uuid> = reachable(&db, &[movie])
            .await
            .unwrap()
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        found.sort();
        assert_eq!(
            found,
            vec![root, library, folder, movie],
            "the chain, not the sibling"
        );

        if ferrofin_db::test_support::is_sqlite(&db) {
            let plan: Vec<(i64, i64, i64, String)> = sql::query_as(sql::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {REACHABLE_SQL}"
            )))
            .bind(r#"["x"]"#)
            .fetch_all(db.pool())
            .await
            .unwrap();
            let steps: Vec<&str> = plan.iter().map(|row| row.3.as_str()).collect();
            assert!(
                !steps
                    .iter()
                    .any(|s| s.starts_with("SCAN b") || s.starts_with("SCAN BaseItems")),
                "{steps:?}"
            );
            assert!(
                steps
                    .iter()
                    .filter(|s| s.contains("USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)"))
                    .count()
                    >= 2,
                "the walk and the final read seek the primary key: {steps:?}"
            );
        }
    }
}
