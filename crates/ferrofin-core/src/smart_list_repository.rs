//! The statements behind the SmartLists extension: the batch reads its rule
//! operands are built from ([`crate::smart_list_catalog`]) and the reads and
//! writes of the playlists and box sets it keeps
//! (`collection_manager/smart_playlists.rs`, `smart_collections.rs`).
//!
//! Each runs through `ferrofin_db::sql`, so on SQLite and PostgreSQL alike; a
//! list of ids is read in padded `IN (…)` chunks, or as one JSON array, and
//! each read is pinned by an `EXPLAIN QUERY PLAN` test beside its caller.
//! Writes take the caller's writer transaction (`*_in`), so a save commits
//! once.

use std::collections::HashMap;

use ferrofin_db::entities::date_time_text::DateTimeText;
use ferrofin_db::store::guid_to_db;
use ferrofin_db::{Database, sql};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::smart_lists::{
    ProviderIdChange, SMART_LISTS_PROVIDER, SmartPlaylistCustomMetadata, SmartPlaylistSave,
};
use uuid::Uuid;

use crate::db_error::db_err;

// ---- The catalog's reads ----

/// The provider-id read: every provider row of a chunk of items, off the
/// table's `(ItemId, ProviderId)` key.
pub(crate) fn provider_ids_sql(ids: usize) -> String {
    let ph = ferrofin_db::numbered_placeholders(1..=ids);
    format!(
        r#"SELECT "ItemId", "ProviderId", "ProviderValue" FROM "BaseItemProviders"
           WHERE "ItemId" IN ({ph})"#
    )
}

/// The descendant read: the `AncestorIds` rows naming a chunk of ancestors,
/// each joined to its item by id for the type and virtual filter. `?1` is the
/// stored type name, `?2` is 1 to leave virtual items out, the ancestors
/// follow.
pub(crate) fn descendants_sql(ancestors: usize) -> String {
    let ph = ferrofin_db::numbered_placeholders(3..=ancestors + 2);
    format!(
        r#"SELECT a."ParentItemId", a."ItemId"
           FROM "AncestorIds" a
           CROSS JOIN "BaseItems" b ON b."Id" = a."ItemId"
           WHERE a."ParentItemId" IN ({ph})
             AND b."Type" = ?1
             AND (?2 = 0 OR b."IsVirtualItem" = 0)"#
    )
}

/// The container read: every box set or playlist (`?1`, its stored type
/// name), with a playlist's owner and open access from `FerrofinPlaylists`
/// (or, for one no boot has imported yet, its `Data`) and its `SmartLists`
/// provider id.
pub(crate) const CONTAINERS_SQL: &str = r#"SELECT bi."Id", bi."Name", bi."Data",
          p."PlaylistId" IS NOT NULL, p."OwnerUserId", p."OpenAccess", sl."ProviderValue"
   FROM "BaseItems" bi
   LEFT JOIN "FerrofinPlaylists" p ON p."PlaylistId" = bi."Id"
   LEFT JOIN "BaseItemProviders" sl ON sl."ItemId" = bi."Id" AND sl."ProviderId" = ?2
   WHERE bi."Type" = ?1"#;

/// The member read: the `LinkedChildren` of a chunk of containers, in each
/// container's order.
pub(crate) fn members_sql(parents: usize) -> String {
    let ph = ferrofin_db::numbered_placeholders(1..=parents);
    format!(
        r#"SELECT "ParentId", "ChildId" FROM "LinkedChildren"
           WHERE "ParentId" IN ({ph})
           ORDER BY "ParentId", "SortOrder""#
    )
}

/// A box set's or playlist's row as [`CONTAINERS_SQL`] reads it: id, name,
/// `Data`, whether it has an owner row, the owner, open access and the
/// `SmartLists` provider id.
pub(crate) type ContainerRow = (
    String,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<bool>,
    Option<String>,
);

/// Every provider id of `ids`, by item.
pub(crate) async fn provider_ids(
    db: &Database,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, HashMap<String, String>>, ServiceError> {
    let mut out: HashMap<Uuid, HashMap<String, String>> = HashMap::new();
    for chunk in ferrofin_db::padded_in_chunks(ids, db.backend().list_max()) {
        let mut query = sql::query_as::<(String, String, String)>(sql::AssertSqlSafe(
            provider_ids_sql(chunk.len()),
        ));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (item, provider, value) in query.fetch_all(db.pool()).await.map_err(db_err)? {
            if let Ok(item) = Uuid::parse_str(&item) {
                out.entry(item).or_default().insert(provider, value);
            }
        }
    }
    Ok(out)
}

/// The `(ancestor, item)` pairs of the items of the stored type `type_name`
/// below each of `ancestors`, virtual ones left out when asked.
pub(crate) async fn descendant_pairs(
    db: &Database,
    ancestors: &[Uuid],
    type_name: &str,
    exclude_virtual: bool,
) -> Result<Vec<(Uuid, Uuid)>, ServiceError> {
    let mut pairs = Vec::new();
    for chunk in ferrofin_db::padded_in_chunks(ancestors, db.backend().list_max()) {
        let mut query =
            sql::query_as::<(String, String)>(sql::AssertSqlSafe(descendants_sql(chunk.len())))
                .bind(type_name)
                .bind(i64::from(exclude_virtual));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (ancestor, item) in query.fetch_all(db.pool()).await.map_err(db_err)? {
            if let (Ok(ancestor), Ok(item)) = (Uuid::parse_str(&ancestor), Uuid::parse_str(&item)) {
                pairs.push((ancestor, item));
            }
        }
    }
    Ok(pairs)
}

/// Every box set or playlist of the stored type `type_name`.
pub(crate) async fn container_rows(
    db: &Database,
    type_name: &str,
) -> Result<Vec<ContainerRow>, ServiceError> {
    sql::query_as::<ContainerRow>(CONTAINERS_SQL)
        .bind(type_name)
        .bind(SMART_LISTS_PROVIDER)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// The linked children of each of `containers`, in its order (repeats kept).
pub(crate) async fn container_members(
    db: &Database,
    containers: &[Uuid],
) -> Result<HashMap<Uuid, Vec<Uuid>>, ServiceError> {
    let mut members: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for chunk in ferrofin_db::padded_in_chunks(containers, db.backend().list_max()) {
        let mut query =
            sql::query_as::<(String, String)>(sql::AssertSqlSafe(members_sql(chunk.len())));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (parent, child) in query.fetch_all(db.pool()).await.map_err(db_err)? {
            if let (Ok(parent), Ok(child)) = (Uuid::parse_str(&parent), Uuid::parse_str(&child)) {
                members.entry(parent).or_default().push(child);
            }
        }
    }
    Ok(members)
}

// ---- The playlists and box sets SmartLists keeps ----

/// The playlists or box sets whose `SmartLists` provider id is `?2`,
/// case-blind (the ids are GUID strings, so `NOCASE`'s ASCII folding is
/// `OrdinalIgnoreCase`), of the stored type `?3`. The provider id is the
/// seek; the few rows it finds are checked for the value and the type by the
/// item's primary key.
pub(crate) const TETHERED_SQL: &str = r#"
    SELECT bp."ItemId" FROM "BaseItemProviders" bp
    JOIN "BaseItems" bi ON bi."Id" = bp."ItemId"
    WHERE bp."ProviderId" = ?1 AND bp."ProviderValue" = ?2 COLLATE NOCASE
      AND bi."Type" = ?3"#;

/// The records of the playlists named by the JSON array `?1`: the row, its
/// owner row and its `SmartLists` provider id (`?2`), each by primary key.
/// `+bi."Type"` keeps the type a check of the row read: on the type index
/// the planner would walk every playlist to find the few ids asked for.
pub(crate) const PLAYLIST_RECORDS_SQL: &str = r#"
    SELECT bi."Id", bi."Name", bi."IsLocked", p."PlaylistId", p."OwnerUserId", p."OpenAccess",
           (SELECT bp."ProviderValue" FROM "BaseItemProviders" bp
            WHERE bp."ItemId" = bi."Id" AND bp."ProviderId" = ?2)
    FROM "BaseItems" bi
    LEFT JOIN "FerrofinPlaylists" p ON p."PlaylistId" = bi."Id"
    WHERE bi."Id" IN (SELECT "value" FROM json_each(?1)) AND +bi."Type" = ?3"#;

/// The records of the box sets named by the JSON array `?1`: the row and its
/// `SmartLists` provider id (`?2`), each by primary key. `+bi."Type"` keeps
/// the type a check of the row read, as in [`PLAYLIST_RECORDS_SQL`].
pub(crate) const BOX_SET_RECORDS_SQL: &str = r#"
    SELECT bi."Id", bi."Name", bi."IsLocked",
           (SELECT bp."ProviderValue" FROM "BaseItemProviders" bp
            WHERE bp."ItemId" = bi."Id" AND bp."ProviderId" = ?2)
    FROM "BaseItems" bi
    WHERE bi."Id" IN (SELECT "value" FROM json_each(?1)) AND +bi."Type" = ?3"#;

/// Every playlist and box set with a `SmartLists` provider id (`?1`; `?2`
/// and `?3` the two stored type names): the id, type, name, creation date,
/// a playlist's owner and the tether. The provider id is the seek, as in
/// [`TETHERED_SQL`].
pub(crate) const TETHERED_CONTAINERS_SQL: &str = r#"
    SELECT bi."Id", bi."Type", bi."Name", bi."DateCreated", p."OwnerUserId", bp."ProviderValue"
    FROM "BaseItemProviders" bp
    JOIN "BaseItems" bi ON bi."Id" = bp."ItemId"
    LEFT JOIN "FerrofinPlaylists" p ON p."PlaylistId" = bi."Id"
    WHERE bp."ProviderId" = ?1 AND bi."Type" IN (?2, ?3)"#;

/// Removes an item's provider id (`?1` the item, `?2` the provider), any
/// spelling of the key, by the primary key.
pub(crate) const REMOVE_PROVIDER_SQL: &str = r#"
    DELETE FROM "BaseItemProviders" WHERE "ItemId" = ?1 AND "ProviderId" = ?2 COLLATE NOCASE"#;

/// One row of [`PLAYLIST_RECORDS_SQL`]: id, name, lock, the owner row's id
/// (none before the playlist's import), owner, open access and the tether.
pub(crate) type PlaylistRecordRow = (
    String,
    Option<String>,
    bool,
    Option<String>,
    Option<String>,
    Option<bool>,
    Option<String>,
);

/// One row of [`BOX_SET_RECORDS_SQL`]: id, name, lock and the tether.
pub(crate) type BoxSetRecordRow = (String, Option<String>, bool, Option<String>);

/// One row of [`TETHERED_CONTAINERS_SQL`].
pub(crate) type TetheredContainerRow = (
    String,
    String,
    Option<String>,
    DateTimeText,
    Option<String>,
    Option<String>,
);

/// `ids` as the JSON array of stored ids a records read binds.
fn json_ids(ids: &[Uuid]) -> Result<String, ServiceError> {
    serde_json::to_string(&ids.iter().map(|id| guid_to_db(*id)).collect::<Vec<_>>())
        .map_err(|e| ServiceError::Backend(format!("serialize item ids: {e}")))
}

/// The items of the stored type `type_name` tethered to `smart_list_id`.
pub(crate) async fn tethered_ids(
    db: &Database,
    smart_list_id: &str,
    type_name: &str,
) -> Result<Vec<Uuid>, ServiceError> {
    let ids: Vec<String> = sql::query_scalar::<String>(TETHERED_SQL)
        .bind(SMART_LISTS_PROVIDER)
        .bind(smart_list_id)
        .bind(type_name)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)?;
    Ok(ids
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect())
}

/// [`PLAYLIST_RECORDS_SQL`] over `ids`.
pub(crate) async fn playlist_record_rows(
    db: &Database,
    ids: &[Uuid],
    playlist_type: &str,
) -> Result<Vec<PlaylistRecordRow>, ServiceError> {
    sql::query_as::<PlaylistRecordRow>(PLAYLIST_RECORDS_SQL)
        .bind(json_ids(ids)?)
        .bind(SMART_LISTS_PROVIDER)
        .bind(playlist_type)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// [`BOX_SET_RECORDS_SQL`] over `ids`.
pub(crate) async fn box_set_record_rows(
    db: &Database,
    ids: &[Uuid],
    box_set_type: &str,
) -> Result<Vec<BoxSetRecordRow>, ServiceError> {
    sql::query_as::<BoxSetRecordRow>(BOX_SET_RECORDS_SQL)
        .bind(json_ids(ids)?)
        .bind(SMART_LISTS_PROVIDER)
        .bind(box_set_type)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// [`TETHERED_CONTAINERS_SQL`].
pub(crate) async fn tethered_container_rows(
    db: &Database,
    playlist_type: &str,
    box_set_type: &str,
) -> Result<Vec<TetheredContainerRow>, ServiceError> {
    sql::query_as::<TetheredContainerRow>(TETHERED_CONTAINERS_SQL)
        .bind(SMART_LISTS_PROVIDER)
        .bind(playlist_type)
        .bind(box_set_type)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// `values` as the pipe-joined column the item mapper stores.
fn joined(values: &[String]) -> String {
    values.join("|")
}

/// The aggregate and custom metadata columns a SmartLists save writes.
pub(crate) struct MetadataColumns<'a> {
    /// `RunTimeTicks`.
    pub(crate) run_time_ticks: Option<i64>,
    /// `Genres`.
    pub(crate) genres: &'a Option<Vec<String>>,
    /// `Studios`.
    pub(crate) studios: &'a Option<Vec<String>>,
    /// `ForcedSortName`, `Overview` and `Tags`.
    pub(crate) custom: &'a Option<SmartPlaylistCustomMetadata>,
}

impl<'a> From<&'a SmartPlaylistSave> for MetadataColumns<'a> {
    fn from(save: &'a SmartPlaylistSave) -> Self {
        Self {
            run_time_ticks: save.run_time_ticks,
            genres: &save.genres,
            studios: &save.studios,
            custom: &save.custom,
        }
    }
}

/// The aggregate and custom metadata columns of a save, on the caller's
/// writer transaction.
pub(crate) async fn write_metadata_columns_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    save: MetadataColumns<'_>,
) -> Result<(), ServiceError> {
    if let Some(ticks) = save.run_time_ticks {
        sql::query(r#"UPDATE "BaseItems" SET "RunTimeTicks" = ?2 WHERE "Id" = ?1"#)
            .bind(id_db)
            .bind(ticks)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    if let Some(genres) = save.genres {
        sql::query(r#"UPDATE "BaseItems" SET "Genres" = ?2 WHERE "Id" = ?1"#)
            .bind(id_db)
            .bind(joined(genres))
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    if let Some(studios) = save.studios {
        sql::query(r#"UPDATE "BaseItems" SET "Studios" = ?2 WHERE "Id" = ?1"#)
            .bind(id_db)
            .bind(joined(studios))
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    if let Some(custom) = save.custom {
        sql::query(
            r#"UPDATE "BaseItems" SET "ForcedSortName" = ?2, "Overview" = ?3 WHERE "Id" = ?1"#,
        )
        .bind(id_db)
        .bind(custom.sort_title.as_deref())
        .bind(custom.overview.as_deref())
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
        if let Some(tags) = &custom.tags {
            sql::query(r#"UPDATE "BaseItems" SET "Tags" = ?2 WHERE "Id" = ?1"#)
                .bind(id_db)
                .bind(joined(tags))
                .execute(&mut *conn)
                .await
                .map_err(db_err)?;
        }
    }
    Ok(())
}

/// Removes the item's `provider` id, any spelling of the key.
pub(crate) async fn remove_provider_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    provider: &str,
) -> Result<(), ServiceError> {
    sql::query(REMOVE_PROVIDER_SQL)
        .bind(id_db)
        .bind(provider)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// The `SmartLists` provider id change of a save, on the caller's writer
/// transaction.
pub(crate) async fn write_provider_change_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    change: &ProviderIdChange,
) -> Result<(), ServiceError> {
    match change {
        ProviderIdChange::Keep => {}
        ProviderIdChange::Set(value) => {
            remove_provider_in(conn, id_db, SMART_LISTS_PROVIDER).await?;
            sql::query(
                r#"INSERT INTO "BaseItemProviders" ("ItemId", "ProviderId", "ProviderValue")
               VALUES (?1, ?2, ?3)"#,
            )
            .bind(id_db)
            .bind(SMART_LISTS_PROVIDER)
            .bind(value.as_str())
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        }
        ProviderIdChange::Remove => {
            remove_provider_in(conn, id_db, SMART_LISTS_PROVIDER).await?;
        }
    }
    Ok(())
}

/// The item's stored name, `""` for none.
pub(crate) async fn item_name_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
) -> Result<String, ServiceError> {
    Ok(
        sql::query_scalar::<Option<String>>(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(id_db)
            .fetch_one(&mut *conn)
            .await
            .map_err(db_err)?
            .unwrap_or_default(),
    )
}

/// Sets the playlist's owner in its owner row.
pub(crate) async fn set_playlist_owner_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    owner: Uuid,
) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "FerrofinPlaylists" SET "OwnerUserId" = ?2 WHERE "PlaylistId" = ?1"#)
        .bind(id_db)
        .bind(guid_to_db(owner))
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Sets the playlist's open access in its owner row.
pub(crate) async fn set_playlist_open_access_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    open_access: bool,
) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "FerrofinPlaylists" SET "OpenAccess" = ?2 WHERE "PlaylistId" = ?1"#)
        .bind(id_db)
        .bind(open_access)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Sets the item's `IsLocked`.
pub(crate) async fn set_locked_in(
    conn: &mut sql::Conn<'_>,
    id_db: &str,
    is_locked: bool,
) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = ?2 WHERE "Id" = ?1"#)
        .bind(id_db)
        .bind(is_locked)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

// ---- What the tests of the callers seed and read ----

/// Rows the SmartLists tests seed and read, which no repository write or
/// read of the server makes in this shape.
#[cfg(test)]
pub(crate) mod test_rows {
    use ferrofin_db::store::guid_to_db;
    use ferrofin_db::{Database, sql};
    use uuid::Uuid;

    /// Links `child` into `parent` at `order` (a manual entry).
    pub(crate) async fn link(db: &Database, parent: Uuid, order: i64, child: Uuid) {
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               VALUES (?1, ?2, ?3, 0)"#,
        )
        .bind(guid_to_db(parent))
        .bind(order)
        .bind(guid_to_db(child))
        .execute(db.pool())
        .await
        .expect("link");
    }

    /// A person row.
    pub(crate) async fn person(db: &Database, id: &str, name: &str, kind: &str) {
        sql::query(r#"INSERT INTO "Peoples" ("Id", "Name", "PersonType") VALUES (?1, ?2, ?3)"#)
            .bind(id)
            .bind(name)
            .bind(kind)
            .execute(db.pool())
            .await
            .expect("person");
    }

    /// Credits `person` on `item` with `role`, at `order`.
    pub(crate) async fn credit(db: &Database, item: Uuid, person: &str, role: &str, order: i64) {
        sql::query(
            r#"INSERT INTO "PeopleBaseItemMap" ("ItemId", "PeopleId", "Role", "ListOrder", "SortOrder")
               VALUES (?1, ?2, ?3, ?4, ?4)"#,
        )
        .bind(guid_to_db(item))
        .bind(person)
        .bind(role)
        .bind(order)
        .execute(db.pool())
        .await
        .expect("credit");
    }

    /// One media stream of `item`.
    pub(crate) struct Stream<'a> {
        /// `StreamIndex`.
        pub(crate) index: i64,
        /// The `StreamType` discriminant.
        pub(crate) kind: i64,
        /// `Language`.
        pub(crate) language: Option<&'a str>,
        /// `Height`.
        pub(crate) height: Option<i64>,
        /// `IsDefault`.
        pub(crate) is_default: bool,
        /// `AspectRatio`.
        pub(crate) aspect_ratio: Option<&'a str>,
    }

    /// Saves `stream` for `item`.
    pub(crate) async fn stream(db: &Database, item: Uuid, stream: &Stream<'_>) {
        sql::query(
            r#"INSERT INTO "MediaStreamInfos"
                 ("ItemId", "StreamIndex", "IsDefault", "IsExternal", "IsForced", "StreamType",
                  "Language", "Height", "AspectRatio")
               VALUES (?1, ?2, ?3, 0, 0, ?4, ?5, ?6, ?7)"#,
        )
        .bind(guid_to_db(item))
        .bind(stream.index)
        .bind(stream.is_default)
        .bind(stream.kind)
        .bind(stream.language)
        .bind(stream.height)
        .bind(stream.aspect_ratio)
        .execute(db.pool())
        .await
        .expect("stream");
    }

    /// The owner row of `playlist`, open to everyone.
    pub(crate) async fn open_playlist_owner(db: &Database, playlist: Uuid, owner: Uuid) {
        sql::query(
            r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess") VALUES (?1, ?2, ?3)"#,
        )
        .bind(guid_to_db(playlist))
        .bind(guid_to_db(owner))
        .bind(true)
        .execute(db.pool())
        .await
        .expect("owner row");
    }

    /// The item's `column` as text.
    pub(crate) async fn column(db: &Database, id: Uuid, column: &str) -> Option<String> {
        sql::query_scalar::<Option<String>>(sql::AssertSqlSafe(format!(
            r#"SELECT CAST("{column}" AS TEXT) FROM "BaseItems" WHERE "Id" = ?1"#
        )))
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("column")
    }

    /// The item's `provider` id.
    pub(crate) async fn provider_value(db: &Database, id: Uuid, provider: &str) -> Option<String> {
        sql::query_scalar::<String>(
            r#"SELECT "ProviderValue" FROM "BaseItemProviders" WHERE "ItemId" = ?1 AND "ProviderId" = ?2"#,
        )
        .bind(guid_to_db(id))
        .bind(provider)
        .fetch_optional(db.pool())
        .await
        .expect("provider id")
    }
}
