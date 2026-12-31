//! [`FerrofinItemPersistenceService`] — the concrete [`ItemPersistenceService`].
//!
//! Port of `ItemPersistenceService`. Writes `BaseItems` rows and deletes items.
//! In C# this service maps a domain `BaseItem` onto the entity via
//! `BaseItemMapper` and then saves; here the trait already receives mapped
//! [`BaseItemEntity`] rows (per the persistence-trait port rules), so
//! [`save_items`](FerrofinItemPersistenceService::save_items) is a full-column
//! upsert. Child-collection writes (images, streams, people, item-values) have
//! their own repositories/services; the image write is provided here to satisfy
//! the trait, delegating the row layout to `BaseItemImageInfos`.
//!
//! The `IServerApplicationHost` constructor dependency only supplies path
//! normalization in C# and is not needed to persist already-mapped rows, so it
//! is not taken here.

use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::date_time_text::DateTimeText;
use ferrofin_db::sql;
use ferrofin_db::store::{datetime_to_db, guid_to_db, opt_datetime_to_db};
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;
use ferrofin_traits::options::ItemImageInfo;
use ferrofin_traits::persistence::{
    FolderAggregate, ItemChildLink, ItemPathRow, ItemPersistenceService, ItemRekey, ItemUserWeight,
    LibraryLocations, LocalVersionGroup, PathlessSeasonRow, PlaylistMember, ScannedPlaylist,
    StoredImageMetadata, StoredItemLinks, VersionPromotion,
};
use std::collections::{HashMap, HashSet};

/// Compare the values the image save actually persists, including the database's
/// 100 ns timestamp precision. A provider returning identical artwork is a no-op.
/// The row's path is compared expanded ([`same_image_path`]).
fn image_row_matches(
    row: &ferrofin_db::entities::base_items::BaseItemImageInfoEntity,
    image: &ItemImageInfo,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> bool {
    row.image_type == image_type_to_disc(image.image_type)
        && same_image_path(row, image, virtual_paths)
        && row.width == i64::from(image.width)
        && row.height == i64::from(image.height)
        && row.blurhash.as_deref() == image.blur_hash.as_deref().map(str::as_bytes)
        && row.date_modified.map(datetime_to_db).as_deref()
            == Some(datetime_to_db(image.date_modified).as_str())
}

/// Whether `row` names `image`'s file: its path as stored, or expanded as
/// every read expands it, is the one saved. An adopted row's `%MetadataPath%`
/// form is so updated in place and keeps that form, as a save keeps an item's
/// (`stored_virtual_path`).
fn same_image_path(
    row: &ferrofin_db::entities::base_items::BaseItemImageInfoEntity,
    image: &ItemImageInfo,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> bool {
    row.path == image.path || virtual_paths.expand_cow(&row.path) == image.path
}

use ferrofin_model::data::BaseItemKind;

use crate::collection_manager::INSERT_ENTRIES_SQL;
use crate::db_error::db_err;
use crate::item_repository::image_type_to_disc;
use crate::item_type_lookup::{MUSIC_GENRE_TYPES, stored_type_name};
use crate::missing_entries_repository::{self as missing_entries, MissingEntry};
use crate::text_util::get_clean_value;
use crate::translate_query::PLACEHOLDER_ID;

/// Rows per partition for the one-shot startup repairs — upstream's
/// `const int Limit = 10000` in every 12.0 `Refresh*` migration routine
/// (`RefreshCleanNamesAndValues`, `RefreshForcedSortNames`). Each partition is
/// read under the write lock with one keyset query and its rewrites committed in
/// that transaction, so that no save of another server lands between the two; the
/// size bounds both the memory a pass holds and the length of any single write
/// lock. `adoption_repairs::harmonize_conflicting_user_data` reuses it
/// as its partition size in conflict groups (upstream batches 500).
pub(crate) const REPAIR_PARTITION: i64 = 10_000;

/// The `(stored, re-derived)` clean value
/// [`FerrofinItemPersistenceService::repair_diacritic_folds`] rewrites: `stored`
/// is what builds before gl-1908 derived from `source`, and the derivation now
/// gives another. An ASCII source derives the same either way.
fn refolded_clean_value(source: Option<&str>, stored: Option<&str>) -> Option<(String, String)> {
    let source = source.filter(|source| !source.is_ascii())?;
    let previous = ferrofin_util::string_extensions::get_clean_value_nfd(source);
    let want = get_clean_value(source);
    (stored == Some(previous.as_str()) && want != previous).then_some((previous, want))
}

/// The rows of `select`, each with what `derive` makes of it, and the write
/// transaction they were read in. `None`, and no lock taken, when there are none.
///
/// Derived before the lock is taken: a romanised sort name takes some 2 ms, so a
/// [`REPAIR_PARTITION`] of them would keep another server's saves waiting for
/// 20 s and more. Then read again under the lock, where only a row that differs
/// in any column of `select` is derived anew.
async fn derived_rows<'q, Row, Derived>(
    db: &Database,
    select: impl Fn() -> sql::QueryAs<'q, Row>,
    derive: impl Fn(&Row) -> Derived,
) -> Result<Option<(sql::Tx<'static>, Vec<(Row, Derived)>)>, ServiceError>
where
    Row: sql::FromAnyRow + Eq + std::hash::Hash + Send + Unpin,
{
    let rows = select().fetch_all(db.pool()).await.map_err(db_err)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut known: HashMap<Row, Derived> = HashMap::with_capacity(rows.len());
    for row in rows {
        let derived = derive(&row);
        known.insert(row, derived);
    }
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    let rows = select().fetch_all(&mut *tx).await.map_err(db_err)?;
    let derived = rows.into_iter().map(|row| {
        let derived = known.remove(&row).unwrap_or_else(|| derive(&row));
        (row, derived)
    });
    Ok(Some((tx, derived.collect())))
}

/// The `(stored, re-derived)` sort name a repair rewrites: `stored` is what the
/// earlier builds' `derivation` gave for the row's non-ASCII `ForcedSortName`
/// (when set) or `Name`, and the row's sort name derivation
/// ([`crate::kinds::fallback_sort_name`]) now gives another. An ASCII source
/// derives the same either way.
fn rederived_sort_name(
    row: &BaseItemEntity,
    stored: Option<&str>,
    derivation: fn(&str) -> String,
) -> Option<(String, String)> {
    let source = row
        .forced_sort_name
        .as_deref()
        .filter(|forced| !forced.is_empty())
        .or(row.name.as_deref())
        .filter(|source| !source.is_ascii())?;
    let previous = derivation(source);
    if stored != Some(previous.as_str()) {
        return None;
    }
    let want = crate::kinds::fallback_sort_name(row)?;
    (want != previous).then_some((previous, want))
}

/// One `Season` row as `recompute_season_keys` reads it:
/// `(Id, SeriesId, IndexNumber, PresentationUniqueKey)`.
type SeasonKeyRow = (String, Option<String>, Option<i64>, Option<String>);

/// The `BaseItems` columns upstream writes a value for on every row the item has none of, which
/// an `INSERT` that bypasses the upsert lists beside its own: `BaseItemMapper.Map` (v12.4
/// `BaseItemMapper.cs:306-414`) writes every column on every save, so an item with no channel,
/// lists, size or media type stores the property's default ([`unset_values!`]). `UnratedType`
/// depends on the kind, so each insert binds it ([`unrated_type_name`]). The upsert derives the
/// same values in [`columns_of`]; rows read the zero GUID and the empty lists back as `None`
/// (`ferrofin_db::entities::unset`).
macro_rules! unset_columns {
    () => {
        r#""ChannelId","Genres","Studios","Tags","ProductionLocations","Width","Height","MediaType""#
    };
}

/// [`unset_columns!`]'s values: the zero GUID, the four joined empty lists, `0` twice and
/// `MediaType.Unknown`.
macro_rules! unset_values {
    () => {
        "'00000000-0000-0000-0000-000000000000','','','','',0,0,'Unknown'"
    };
}

/// [`unset_columns!`]'s values copied from a stored row, each column's default where the row
/// has none.
macro_rules! unset_copied {
    () => {
        r#"coalesce(nullif("ChannelId",''),'00000000-0000-0000-0000-000000000000'),
           coalesce("Genres",''),coalesce("Studios",''),coalesce("Tags",''),
           coalesce("ProductionLocations",''),coalesce("Width",0),coalesce("Height",0),
           coalesce(nullif("MediaType",''),'Unknown')"#
    };
}

pub(crate) use {unset_columns, unset_values};

/// Test-only: the columns of `BaseItems` row `id` that hold NULL among [`unset_columns!`] and
/// `UnratedType`, which every writer fills (gl-1580).
#[cfg(test)]
pub(crate) async fn null_mapper_columns(db: &Database, id: Uuid) -> Vec<&'static str> {
    const COLUMNS: [&str; 9] = [
        "ChannelId",
        "Genres",
        "Studios",
        "Tags",
        "ProductionLocations",
        "Width",
        "Height",
        "MediaType",
        "UnratedType",
    ];
    let mut nulls = Vec::new();
    for column in COLUMNS {
        let sql = format!(r#"SELECT "{column}" IS NULL FROM "BaseItems" WHERE "Id" = ?1"#);
        let null: bool = sql::query_scalar(sql::AssertSqlSafe(sql))
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("the row exists");
        if null {
            nulls.push(column);
        }
    }
    nulls
}

/// The `UnratedType` upstream stores for a `kind` with no channel: `GetBlockUnratedType()`
/// (`BaseItemMapper.cs:411`), the table [`crate::kinds::unrated_item`] ports.
pub(crate) fn unrated_type_name(kind: BaseItemKind) -> String {
    crate::kinds::unrated_item(kind, false)
        .json_name()
        .into_owned()
}

/// Maps an `ItemValues.Type` discriminant to the stored `BaseItems.Type` name of
/// its browsable by-name item, or [`None`] for value types with no browse tab
/// (tags — handled elsewhere).
///
/// Genre (2) is the one that needs a companion: Jellyfin keeps a **separate**
/// `MusicGenre` item for the same value when the owner is a music item — one
/// `ItemValueType`, two browses — and `/MusicGenres` selects on that row type
/// alone. See [`music_genre_row`], which builds its row.
fn by_name_kind(value_type: i32) -> Option<BaseItemKind> {
    match value_type {
        0 | 1 => Some(BaseItemKind::MusicArtist),
        2 => Some(BaseItemKind::Genre),
        3 => Some(BaseItemKind::Studio),
        _ => None,
    }
}

/// The `ItemValues.Type` discriminant whose value space a by-name kind lives in
/// — the inverse of [`by_name_kind`]. `MusicGenre` is deliberately absent: it
/// shares `Genre`'s value space, so its row takes a derived id instead of the
/// (already claimed) `ItemValueId`. See [`music_genre_row`].
fn by_name_value_type(kind: BaseItemKind) -> Option<i32> {
    match kind {
        BaseItemKind::MusicArtist => Some(1),
        BaseItemKind::Genre => Some(2),
        BaseItemKind::Studio => Some(3),
        _ => None,
    }
}

/// The stored CLR type name of the row [`by_name_kind`] names.
fn by_name_type_name(value_type: i32) -> Option<&'static str> {
    match value_type {
        // Every artist name — AlbumArtist (1) and performer Artist (0) alike —
        // materializes a browsable MusicArtist item, as the artists validator
        // makes one for each of `GetAllArtistNames()`; the insert is guarded by
        // type and clean name, so a name that is both has one row. The track's
        // `ArtistItems` link to these items by clean name.
        0 | 1 => stored_type_name(BaseItemKind::MusicArtist),
        2 => stored_type_name(BaseItemKind::Genre),
        3 => stored_type_name(BaseItemKind::Studio),
        _ => None,
    }
}

/// The columns an `ItemValues` insert writes, in bind order.
const ITEM_VALUE_COLUMNS: &str = r#""ItemValueId","CleanValue","Type","Value""#;

/// One by-name `BaseItems` row as [`by_name_insert_sql`] binds it: `Id`,
/// `Type`, `Name`, `CleanName`, `SortName`, `PresentationUniqueKey`, `Path`.
type ByNameRow<'a> = (
    String,
    &'static str,
    &'a str,
    &'a str,
    String,
    Option<String>,
    Option<String>,
);

/// The stored `ItemValues` rows (`Type`, `Value`, `ItemValueId`) among `count`
/// `(Type, Value)` pairs, each sought on `IX_ItemValues_Type_Value`.
fn item_value_ids_sql(count: usize) -> String {
    format!(
        r#"SELECT "Type", "Value", "ItemValueId" FROM "ItemValues"
           WHERE ("Type", "Value") IN (VALUES {})"#,
        ferrofin_db::values_rows(count, 2)
    )
}

/// A by-name `BaseItems` insert of `count` [`ByNameRow`]s, each written only
/// when no stored row of its type holds its clean name.
///
/// `SortName` persisted, not derived on read — see `people_repository`.
/// Without it the Genres/Studios tabs (which sort on it) come back unsorted
/// and `nameStartsWith` matches nothing. `PresentationUniqueKey` too: a
/// by-name row's key is `{Type}-{Name}` (see `kinds::presentation_unique_key`),
/// and this insert bypasses `upsert_item`, so without it the column stays NULL
/// where Jellyfin writes `Genre-Action` — 23,186 such rows on a real library.
/// A real 10.11.8 leaves the column NULL for exactly ONE kind —
/// `LiveTvProgram` — and the column is what `GetItemValues` groups on.
///
/// The existence guard is by **type and name**, and by id: a genre, music
/// genre, studio or by-name artist's id derives from its name's path, so a row
/// stored under it with
/// another clean name (one an older version spelled differently) must not fail
/// the insert. A `MusicArtist` the scanner resolved from an artist DIRECTORY
/// already carries that `CleanName` under its path-derived id, and
/// `item_repository::push_by_name_join` joins `agg.cval = bi."CleanName"`, so a
/// second row here would list every artist TWICE on /Artists. An adopted
/// Jellyfin database's by-name rows carry Jellyfin's ids, and must not get a
/// duplicate laid beside each row either. The guard reads the rows stored
/// before the statement, so the rows of one statement must differ in type or
/// clean name (see [`write_item_values`]).
///
/// `IsFolder` is 0, as in `ensure_by_name_item`: the row has no parent, so even
/// a `MusicArtist` is `IsAccessedByName` (`MusicArtist.cs:30-33`,
/// `IsFolder => !IsAccessedByName`).
fn by_name_insert_sql(count: usize) -> String {
    // `DateCreated` is set as `CreateItemByName` sets it
    // (`LibraryManager.cs:1374-1381`), but at the scan's time: the scan
    // makes no directory to take it from (gl-2235).
    // Its `DateModified` is not stored: the validator's refresh of the new row
    // restats its path, a directory, which has none (D2), and the post-scan
    // pass that ports that refresh stamps the rest.
    format!(
        r#"INSERT INTO "BaseItems"
           ("Id","Type","Name","CleanName","SortName","PresentationUniqueKey","UnratedType",
            "DateCreated","Path","IsFolder","IsInMixedFolder",
            "IsLocked","IsMovie","IsRepeat","IsSeries","IsVirtualItem",{columns})
           SELECT v.column1, v.column2, v.column3, v.column4, v.column5, v.column6, v.column7,
                  v.column8, v.column9, 0, 0, 0, 0, 0, 0, 0, {values}
           FROM (VALUES {rows}) AS v
           WHERE NOT EXISTS (
               SELECT 1 FROM "BaseItems" b
               WHERE b."Type" = v.column2 AND b."CleanName" = v.column4)
             AND NOT EXISTS (SELECT 1 FROM "BaseItems" b WHERE b."Id" = v.column1)"#,
        columns = unset_columns!(),
        values = unset_values!(),
        rows = ferrofin_db::values_rows(count, BY_NAME_INSERT_BINDS)
    )
}

/// The values each row of [`by_name_insert_sql`] binds.
const BY_NAME_INSERT_BINDS: usize = 9;

/// The `ItemValueId` of each of `values` (`(Type, Value, CleanValue)`, distinct
/// by type and value), keyed by type and value, creating the rows not stored
/// yet: an insert in power-of-two runs, then one read per 128 values (gl-1282).
async fn item_value_ids(
    tx: &mut sql::Tx<'_>,
    values: &[(i32, &str, String)],
) -> Result<HashMap<(i32, String), String>, ServiceError> {
    // Get-or-create the (Type, Value) rows (unique index on Type+Value).
    let columns = ITEM_VALUE_COLUMNS.split(',').count();
    for chunk in ferrofin_db::power_of_two_chunks(values, ferrofin_db::BATCH_BIND_CHUNK / columns) {
        let sql = format!(
            r#"INSERT OR IGNORE INTO "ItemValues" ({ITEM_VALUE_COLUMNS}) VALUES {}"#,
            ferrofin_db::values_rows(chunk.len(), columns)
        );
        let mut query = sql::query(sql::AssertSqlSafe(sql));
        for (type_, value, clean) in chunk {
            query = query
                .bind(guid_to_db(Uuid::new_v4()))
                .bind(clean)
                .bind(type_)
                .bind(*value);
        }
        query.execute(&mut **tx).await.map_err(db_err)?;
    }
    // Two binds a pair, so half a padded list's length per read (gl-1071).
    let mut ids = HashMap::with_capacity(values.len());
    for binds in values
        .chunks(ferrofin_db::PADDED_LIST_MAX / 2)
        .map(ferrofin_db::padded_in_list)
    {
        let mut query = sql::query_as::<(i32, String, String)>(sql::AssertSqlSafe(
            item_value_ids_sql(binds.len()),
        ));
        for (type_, value, _) in binds {
            query = query.bind(type_).bind(*value);
        }
        for (type_, value, id) in query.fetch_all(&mut **tx).await.map_err(db_err)? {
            ids.insert((type_, value), id);
        }
    }
    Ok(ids)
}

/// Stores the id an item has at a provider, over the one it had there.
const PROVIDER_ID_UPSERT_SQL: &str = r#"INSERT INTO "BaseItemProviders"
    ("ItemId", "ProviderId", "ProviderValue") VALUES (?1, ?2, ?3)
    ON CONFLICT ("ItemId", "ProviderId") DO UPDATE SET "ProviderValue" = excluded."ProviderValue""#;

/// Replaces `item_id`'s external-id rows (`BaseItemProviders`) with `ids`, in
/// `tx`. Blank keys and values are not ids (the C# `SetProviderId` drops them).
async fn write_provider_ids(
    tx: &mut sql::Tx<'_>,
    item_id: Uuid,
    ids: &[(String, String)],
) -> Result<(), ServiceError> {
    let id = guid_to_db(item_id);
    sql::query(r#"DELETE FROM "BaseItemProviders" WHERE "ItemId" = ?1"#)
        .bind(&id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    for (provider, value) in ids {
        if provider.trim().is_empty() || value.trim().is_empty() {
            continue;
        }
        sql::query(PROVIDER_ID_UPSERT_SQL)
            .bind(&id)
            .bind(provider)
            .bind(value)
            .execute(&mut **tx)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Replaces `item_id`'s `ItemValues` links with `values`, inside `tx`: the
/// body of [`ItemPersistenceService::save_item_values`], shared with its
/// batched form.
///
/// A few statements per item, not four per value (gl-1282): the owner's
/// type, the links' delete, the values' get-or-create ([`item_value_ids`]),
/// the links and the by-name rows, each step for every value at once, as
/// upstream's `SaveItems` resolves a save's values with one read.
async fn write_item_values(
    tx: &mut sql::Tx<'_>,
    item_id: Uuid,
    values: &[(i32, String)],
    identity: Option<&crate::item_type_lookup::ByNameIdentity>,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<(), ServiceError> {
    let id = guid_to_db(item_id);
    // Whether this item's genres are *music* genres, which get their own
    // by-name row (see `music_genre_row`). One `SELECT` on the primary key,
    // on a write path that already runs several statements per item.
    let owner_type: Option<String> =
        sql::query_scalar(r#"SELECT "Type" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_err)?;
    let owner_is_music = owner_type.is_some_and(|t| MUSIC_GENRE_TYPES.contains(&t.as_str()));
    // Rewrite this item's links; the shared ItemValues rows are kept.
    sql::query(r#"DELETE FROM "ItemValuesMap" WHERE "ItemId" = ?1"#)
        .bind(&id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    // Each (Type, Value) once, in order: a repeat adds no link and no row.
    let mut seen = HashSet::new();
    let values: Vec<(i32, &str, String)> = values
        .iter()
        .filter(|(type_, value)| !value.is_empty() && seen.insert((*type_, value.as_str())))
        .map(|(type_, value)| (*type_, value.as_str(), get_clean_value(value)))
        .collect();
    let value_ids = item_value_ids(tx, &values).await?;
    let mut links: Vec<&String> = Vec::with_capacity(values.len());
    let mut by_name: Vec<ByNameRow> = Vec::new();
    let mut named = HashSet::new();
    for (type_, value, clean) in &values {
        let value_id = value_ids
            .get(&(*type_, (*value).to_owned()))
            .ok_or_else(|| db_err(sqlx::Error::RowNotFound))?;
        links.push(value_id);
        // Materialize the browsable by-name item (genre/studio), so the
        // Genres/Studios tabs list it, the /Genres/{name} lookup resolves it,
        // and a `GenreIds=<id>` filter (which resolves the id →
        // BaseItems.CleanName) matches. Faithful to Jellyfin, where
        // genres, studios and by-name artists are BaseItems with the id
        // `GetItemByNameId<T>` derives from their path (`identity`, gl-1597,
        // gl-1624); a row when no identity is wired borrows the shared value
        // id. A row already stored keeps its id, whatever it is (the insert's
        // guard is by type and clean name), and the DTO's links find the row
        // by type and name (`item_repository::by_name_ids_by_clean_name`,
        // `FindArtists`).
        // A music item's genre materializes ONLY as a `MusicGenre` row.
        // Upstream keeps the two disjoint — `LibraryManager.GetMusicGenre`
        // for audio, `GetGenre` otherwise — so a real 10.11.8 library has
        // `Ambient` as a MusicGenre and nothing else; writing a `Genre` row
        // too returns the name twice from `/Search/Hints` and lists a
        // phantom entry on the Genres tab.
        let row = if owner_is_music && *type_ == i32::from(ferrofin_db::enums::ItemValueType::Genre)
        {
            music_genre_row(value, clean, identity, virtual_paths)
        } else {
            by_name_type_name(*type_).map(|type_name| {
                let row_id = by_name_kind(*type_)
                    .and_then(|kind| identity.and_then(|ids| ids.id(kind, value)))
                    .map_or_else(|| value_id.clone(), guid_to_db);
                let key = by_name_kind(*type_).map(|kind| {
                    crate::kinds::presentation_unique_key(
                        kind,
                        Uuid::parse_str(&row_id).unwrap_or_default(),
                        Some(value),
                        None,
                        None,
                        None,
                    )
                });
                (
                    row_id,
                    type_name,
                    *value,
                    clean.as_str(),
                    ferrofin_util::sort_name::create_sort_name(value),
                    key,
                    by_name_kind(*type_)
                        .and_then(|kind| stored_by_name_path(kind, value, identity, virtual_paths)),
                )
            })
        };
        // One at a time, a later value of the same type and clean name found
        // the row an earlier one wrote; one statement's guard would not.
        if let Some(row) = row
            && named.insert((row.1, row.3))
        {
            by_name.push(row);
        }
    }
    for chunk in ferrofin_db::power_of_two_chunks(&links, ferrofin_db::BATCH_BIND_CHUNK / 2) {
        let sql = format!(
            r#"INSERT OR IGNORE INTO "ItemValuesMap" ("ItemValueId","ItemId") VALUES {}"#,
            ferrofin_db::values_rows(chunk.len(), 2)
        );
        let mut query = sql::query(sql::AssertSqlSafe(sql));
        for value_id in chunk {
            query = query.bind(*value_id).bind(&id);
        }
        query.execute(&mut **tx).await.map_err(db_err)?;
    }
    let now = datetime_to_db(chrono::Utc::now());
    for chunk in ferrofin_db::power_of_two_chunks(
        &by_name,
        ferrofin_db::BATCH_BIND_CHUNK / BY_NAME_INSERT_BINDS,
    ) {
        let mut query = sql::query(sql::AssertSqlSafe(by_name_insert_sql(chunk.len())));
        for (row_id, type_name, name, clean, sort_name, key, path) in chunk {
            let kind = crate::item_type_lookup::kind_from_type_name(type_name)
                .unwrap_or(BaseItemKind::Folder);
            query = query
                .bind(row_id)
                .bind(*type_name)
                .bind(*name)
                .bind(*clean)
                .bind(sort_name)
                .bind(key)
                .bind(unrated_type_name(kind))
                .bind(&now)
                .bind(path);
        }
        query.execute(&mut **tx).await.map_err(db_err)?;
    }
    Ok(())
}

/// The browsable `MusicGenre` row for a genre carried by a music item, which
/// [`by_name_insert_sql`] writes if the database does not already have one
/// under that name.
///
/// Jellyfin keeps `Genre` and `MusicGenre` as two separate items over the one
/// `ItemValueType`, and `GetMusicGenres` selects on the row type alone
/// (`BaseItemRepository.cs:221`), so without this row `/MusicGenres` is empty.
/// Its id is the one Jellyfin derives from its path (`identity`, gl-1597);
/// with no identity wired, one derived from the bare name.
///
/// The existence check is by **type and name**, not by id: an adopted database
/// already has Jellyfin's `MusicGenre` rows under Jellyfin's ids, and a scan
/// must not lay a second row beside each of them. Its `PresentationUniqueKey`
/// is the `{Type}-{Name}` key the other by-name rows take: a real 10.11.8
/// scanner row reads back as `MusicGenre-Ambient`.
fn music_genre_row<'a>(
    value: &'a str,
    clean: &'a str,
    identity: Option<&crate::item_type_lookup::ByNameIdentity>,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Option<ByNameRow<'a>> {
    let type_name = stored_type_name(BaseItemKind::MusicGenre)?;
    let id = identity
        .and_then(|ids| ids.id(BaseItemKind::MusicGenre, value))
        .or_else(|| crate::item_type_lookup::derive_item_id(BaseItemKind::MusicGenre, value))?;
    Some((
        guid_to_db(id),
        type_name,
        value,
        clean,
        ferrofin_util::sort_name::create_sort_name(value),
        Some(crate::kinds::presentation_unique_key(
            BaseItemKind::MusicGenre,
            id,
            Some(value),
            None,
            None,
            None,
        )),
        stored_by_name_path(BaseItemKind::MusicGenre, value, identity, virtual_paths),
    ))
}

/// The `Path` a by-name row is stored with, or none where the ids are not Jellyfin's.
fn stored_by_name_path(
    kind: BaseItemKind,
    name: &str,
    identity: Option<&crate::item_type_lookup::ByNameIdentity>,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Option<String> {
    Some(virtual_paths.reverse(&identity?.path(kind, name)?))
}

/// Inserts a minimal `BaseItems` row of the given folder-ish kind and returns
/// the persisted row. Only the schema-required columns and the ones every save
/// derives or stamps (keys, names, dates) are set; richer metadata is populated
/// by later refreshes (mirrors how the C# path creates a stub item then
/// refreshes it). Box sets and playlists are created through
/// [`insert_named_item_in`] with their path in the same transaction; this is
/// the tests' shortcut for a path-less row.
#[cfg(test)]
pub(crate) async fn insert_named_item(
    db: &Database,
    id: Uuid,
    kind: BaseItemKind,
    name: &str,
    is_folder: bool,
    container: Option<Uuid>,
    is_locked: bool,
) -> Result<BaseItemEntity, ServiceError> {
    let mut conn = db.writer().acquire().await.map_err(db_err)?;
    insert_named_item_in(&mut conn, id, kind, name, is_folder, container, is_locked).await?;
    drop(conn);
    sql::query_as::<BaseItemEntity>(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .map_err(db_err)
}

/// `insert_named_item`'s insert on a connection the caller holds, normally
/// a writer transaction that commits the rest of the item with it.
/// `is_locked` stamps the `IsLocked` column, the way `CreateCollectionAsync`
/// sets `IsLocked = options.IsLocked`; callers that create an always-unlocked
/// row (playlists, the auto-provisioned folders) pass `false`.
pub(crate) async fn insert_named_item_in(
    conn: &mut sql::Conn<'_>,
    id: Uuid,
    kind: BaseItemKind,
    name: &str,
    is_folder: bool,
    container: Option<Uuid>,
    is_locked: bool,
) -> Result<(), ServiceError> {
    let type_name = stored_type_name(kind)
        .ok_or_else(|| ServiceError::backend(format!("no stored type name for {kind:?}")))?;
    sql::query(
        // `SortName` persisted, not derived on read. jellyfin-web's Collections
        // and Playlists tabs both send `SortBy=SortName`; with the column NULL
        // they came back in creation order while each DTO still carried a
        // correctly COMPUTED SortName, which is what made this hard to see.
        // `ParentId`/`TopParentId` are what make the item reachable: a query
        // that names no scope is confined to the user's libraries (C#
        // `AddUserToQuery`), so a row with neither is invisible to every user
        // browse. Upstream never creates one — a playlist lands in the
        // `ManualPlaylistsFolder` and a collection in the auto-provisioned
        // "Collections" library — and neither should this.
        // `PresentationUniqueKey` is `BaseItem.CreatePresentationUniqueKey()` —
        // the row's own id in the `N` form — and it is LOAD-BEARING here, not
        // decorative: this row carries a `TopParentId`, so it is inside the
        // recursive user universe, and that universe is queried with
        // `GROUP BY PresentationUniqueKey` whenever a user asks for no
        // particular kind. A keyless row shares the NULL group with every other
        // keyless row (upstream's only ones are guide airings), so it would
        // vanish from the user's own home query behind whichever row the group
        // happened to elect.
        // `CleanName` is what `searchTerm` and the search hints match
        // (`BaseItemMapper.cs:279` derives it on every save); without it a
        // new box set or playlist is never found by name.
        // The dates are `Folder.AddChild`'s: `DateCreated` from the folder
        // `CreatePlaylist`/`CreateCollectionAsync` just made (this instant),
        // else `DateTime.UtcNow`. `DateLastSaved` is stamped on create too, by
        // the first save after it (`UpdateItemsAsync`: the playlist's
        // `ForceSave` refresh, the box set's member add or queued refresh).
        // That save restats the item's path (`MetadataService.cs:244-249`), a
        // folder's directory, which has no `DateModified` (D2), so a folder's
        // is NULL, not `AddChild`'s (gl-1586). Undated, the row sorted
        // anywhere by date added and never matched `minDateLastSaved`.
        concat!(
            r#"INSERT INTO "BaseItems"
           ("Id", "Type", "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
            "IsRepeat", "IsSeries", "IsVirtualItem", "Name", "SortName",
            "PresentationUniqueKey", "ParentId", "TopParentId", "CleanName",
            "DateCreated", "DateModified", "DateLastSaved", "UnratedType", "#,
            unset_columns!(),
            r#")
           VALUES (?1, ?2, ?3, 0, ?10, 0, 0, 0, 0, ?4, ?5, ?7, ?6, ?6, ?8, ?9,
                   CASE WHEN ?3 THEN NULL ELSE ?9 END, ?9, ?11, "#,
            unset_values!(),
            ")"
        ),
    )
    .bind(guid_to_db(id))
    .bind(type_name)
    .bind(is_folder)
    .bind(name)
    .bind(crate::kinds::saved_sort_name(kind, name, None))
    .bind(container.map(guid_to_db))
    .bind(crate::kinds::presentation_unique_key(
        kind,
        id,
        Some(name),
        None,
        None,
        None,
    ))
    .bind(crate::text_util::get_clean_value(name))
    .bind(datetime_to_db(chrono::Utc::now()))
    .bind(is_locked)
    .bind(unrated_type_name(kind))
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Renames the `insert_named_item` row `id` of `kind`, on a connection the
/// caller holds, the way a save after the C# `Name` setter does: `Name`, the
/// `CleanName` the save derives (`BaseItemMapper.cs:279`), which is what a
/// search by name matches, and the `SortName` the setter makes it re-derive
/// (`BaseItem.cs:200-209`), from the stored sort title when one is set, else
/// from the new name ([`crate::kinds::saved_sort_name`]).
pub(crate) async fn rename_named_item_in(
    conn: &mut sql::Conn<'_>,
    id: Uuid,
    kind: BaseItemKind,
    name: &str,
) -> Result<(), ServiceError> {
    let forced: Option<String> =
        sql::query_scalar(r#"SELECT "ForcedSortName" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(&mut *conn)
            .await
            .map_err(db_err)?;
    sql::query(
        r#"UPDATE "BaseItems" SET "Name" = ?2, "CleanName" = ?3, "SortName" = ?4
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(name)
    .bind(get_clean_value(name))
    .bind(crate::kinds::saved_sort_name(kind, name, forced.as_deref()))
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Saves what a playlist add stamps on the playlist beside its entries: the
/// `MediaType` column (`Playlist.MediaType => PlaylistMediaType`, saved by
/// the create's `SetMediaType`) and `DateLastMediaAdded`
/// (`AddToPlaylistInternal`). `None` leaves a column as it is.
pub(crate) async fn stamp_playlist_in(
    conn: &mut sql::Conn<'_>,
    playlist: Uuid,
    media_type: Option<&str>,
    media_added: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), ServiceError> {
    sql::query(
        r#"UPDATE "BaseItems" SET "MediaType" = COALESCE(?2, "MediaType"),
               "DateLastMediaAdded" = COALESCE(?3, "DateLastMediaAdded")
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(playlist))
    .bind(media_type)
    .bind(opt_datetime_to_db(media_added))
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Stores `path` as item `id`'s `Path`, on a connection the caller holds.
pub(crate) async fn set_item_path_in(
    conn: &mut sql::Conn<'_>,
    id: Uuid,
    path: &str,
) -> Result<(), sqlx::Error> {
    sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(path)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Stores `ids` as item `id`'s provider ids (`TrySetProviderId` for each),
/// on a connection the caller holds.
pub(crate) async fn set_provider_ids_in(
    conn: &mut sql::Conn<'_>,
    id: Uuid,
    ids: &[(String, String)],
) -> Result<(), ServiceError> {
    for (provider, value) in ids {
        sql::query(PROVIDER_ID_UPSERT_SQL)
            .bind(guid_to_db(id))
            .bind(provider)
            .bind(value)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// The id of the container row stored at `path`, or `None`.
///
/// **Matched by exact path**, the way `CollectionManager.EnsureLibraryFolder`
/// does (`FindFolders(path)`), and never by type: `CollectionFolder` is the type
/// of *every* library, so a type match would file collections into whichever one
/// sorted first. Two spellings are accepted because Jellyfin writes the literal
/// `%AppDataPath%` token, as every save does now, where an earlier Ferrofin
/// wrote the resolved path — both are
/// equalities, not patterns, so a user library that happens to be called
/// `collections` cannot be mistaken for this.
pub(crate) async fn container_at(db: &Database, path: &str) -> Result<Option<Uuid>, ServiceError> {
    let leaf = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let jellyfin_form = format!("{JELLYFIN_DATA_PATH_TOKEN}/{leaf}");
    let existing: Option<String> = sql::query_scalar(
        r#"SELECT "Id" FROM "BaseItems" WHERE "Path" IN (?1, ?2) ORDER BY "Id" LIMIT 1"#,
    )
    .bind(path)
    .bind(&jellyfin_form)
    .fetch_optional(db.pool())
    .await
    .map_err(db_err)?;
    existing
        .map(|id| {
            Uuid::parse_str(&id).map_err(|e| {
                ServiceError::backend(format!("container row {id} has an unusable id: {e}"))
            })
        })
        .transpose()
}

/// The `kind` row stored under the id `path` derives, moved to `path` (stored
/// as `stored_path`, its `ReverseVirtualPath` form), or `None`: the container
/// a lookup by path misses once the data directory moved.
///
/// The Jellyfin derivation keys a data-directory container on its
/// program-data-relative path (`data\collections`), so the id survives the
/// move where the stored absolute `Path` does not. Upstream's library follows
/// the move through its shortcut, stored as `%AppDataPath%/collections` and
/// expanded on read (v12.2 LibraryManager.cs:1636,4162). Only the row under the
/// derived id is moved, and only if it is a `kind`: an adopted Jellyfin library
/// under another id is never touched. Under the legacy lowercase derivation
/// the id comes from the absolute path, so a moved row is not found here.
pub(crate) async fn moved_container(
    db: &Database,
    kind: BaseItemKind,
    path: &str,
    stored_path: &str,
    mode: &crate::item_type_lookup::IdDerivation,
) -> Result<Option<Uuid>, ServiceError> {
    let Some(id) = crate::item_type_lookup::derive_item_id_with(mode, kind, path) else {
        return Ok(None);
    };
    let Some(row) = container_row(db, id).await? else {
        return Ok(None);
    };
    if crate::item_type_lookup::kind_from_type_name(&row.type_) != Some(kind) {
        return Ok(None);
    }
    set_container_path(db.writer(), id, stored_path).await?;
    db.invalidate_libraries(); // the container may be a library row
    tracing::info!(item_id = %id, from = row.path.as_deref().unwrap_or_default(), path,
        "moved a container to the data directory");
    Ok(Some(id))
}

/// The full `BaseItems` row for a container id, or `None`.
///
/// Lives here rather than in the manager that wants it because SQL belongs
/// behind the persistence boundary (`crates/ferrofin-db/tests/sql_boundary.rs`).
pub(crate) async fn container_row(
    db: &Database,
    id: Uuid,
) -> Result<Option<BaseItemEntity>, ServiceError> {
    sql::query_as::<BaseItemEntity>(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_optional(db.pool())
        .await
        .map_err(db_err)
}

/// Whether a `BaseItems` row with this id exists.
pub(crate) async fn row_exists(db: &Database, id: Uuid) -> Result<bool, ServiceError> {
    let found: Option<String> =
        sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_optional(db.pool())
            .await
            .map_err(db_err)?;
    Ok(found.is_some())
}

/// The playlists folder as `PlaylistManager.GetPlaylistsFolder` finds it
/// (v12.2 PlaylistManager.cs:566-572): the first child of type
/// `PlaylistsFolder` of the aggregate root (`RootFolder.Children`), else of
/// the user root (`GetUserRootFolder().Children`), wherever it is stored.
/// Children come in row order, as the repository loads them by `ParentId`.
///
/// # Errors
/// Returns [`ServiceError`] if the query fails or the row's id is unusable.
pub(crate) async fn playlists_folder_by_type(
    db: &Database,
    aggregate: Option<Uuid>,
    user_root: Option<Uuid>,
) -> Result<Option<Uuid>, ServiceError> {
    let Some(type_name) = stored_type_name(BaseItemKind::PlaylistsFolder) else {
        return Ok(None);
    };
    for parent in [aggregate, user_root].into_iter().flatten() {
        let found: Option<String> = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "ParentId" = ?1 AND "Type" = ?2
               ORDER BY rowid LIMIT 1"#,
        )
        .bind(guid_to_db(parent))
        .bind(type_name)
        .fetch_optional(db.pool())
        .await
        .map_err(db_err)?;
        if let Some(id) = found {
            return Uuid::parse_str(&id).map(Some).map_err(|e| {
                ServiceError::backend(format!("playlists folder {id} has an unusable id: {e}"))
            });
        }
    }
    Ok(None)
}

/// After a committed write to item rows: keeps the library set the visibility check caches
/// (`ferrofin_db::row_cache`) current. Writing a row that is, or becomes, one the set holds drops
/// it.
fn note_written(db: &Database, ids: &[String], in_set: bool) {
    if in_set {
        db.invalidate_libraries();
    } else {
        db.note_items_written(ids.iter().map(String::as_str));
    }
}

/// Whether `item` is a row of a kind the library set holds: a library (`CollectionFolder`), a
/// view or the playlists folder.
fn in_library_set(item: &BaseItemEntity) -> bool {
    [
        BaseItemKind::CollectionFolder,
        BaseItemKind::UserView,
        BaseItemKind::PlaylistsFolder,
        BaseItemKind::ManualPlaylistsFolder,
    ]
    .into_iter()
    .any(|kind| Some(item.type_.as_str()) == crate::item_type_lookup::stored_type_name(kind))
}

/// Inserts one of the two root folders (`AggregateFolder`/`UserRootFolder`) —
/// a parentless, top-parentless folder row at a fixed path.
///
/// Port of the row `LibraryManager.CreateRootFolder()` persists: `Name`,
/// `SortName` and `CleanName` all the directory's own name, `Path` the
/// directory, `PresentationUniqueKey` the id in simple form, and `Data`
/// [`ROOT_FOLDER_DATA`]. The NOT NULL flag columns are spelled out because the
/// pinned 10.11.8 schema gives them no defaults.
pub(crate) async fn insert_root_folder(
    db: &Database,
    id: Uuid,
    kind: BaseItemKind,
    name: &str,
    path: &str,
) -> Result<(), ServiceError> {
    let type_name = stored_type_name(kind)
        .ok_or_else(|| ServiceError::backend(format!("no stored type name for {kind:?}")))?;
    sql::query(concat!(
        r#"INSERT OR IGNORE INTO "BaseItems"
             ("Id", "Type", "Name", "SortName", "CleanName", "Path",
              "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
              "IsRepeat", "IsSeries", "IsVirtualItem",
              "PresentationUniqueKey", "DateCreated", "UnratedType", "Data", "#,
        unset_columns!(),
        r#")
           VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0, 0, 0, 0, 0, 0, ?7, ?8, ?9, ?10, "#,
        unset_values!(),
        ")"
    ))
    .bind(guid_to_db(id))
    .bind(type_name)
    .bind(name)
    .bind(ferrofin_util::sort_name::create_sort_name(name))
    .bind(name.to_lowercase())
    .bind(path)
    .bind(id.as_simple().to_string())
    .bind(ferrofin_db::store::datetime_to_db(chrono::Utc::now()))
    .bind(unrated_type_name(kind))
    .bind(ROOT_FOLDER_DATA)
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// A root folder's `Data`: `IsRoot`, which upstream reads only from the blob.
/// `GenericFolderResolver` sets it on a root it resolves afresh, and
/// `CreateRootFolder` loads a stored root without it, so a root stored with no
/// `Data` stays `IsRoot` false under Jellyfin (gl-1629).
const ROOT_FOLDER_DATA: &str = r#"{"IsRoot":true}"#;

/// Gives root folder `id` [`ROOT_FOLDER_DATA`] when its row has no `Data`, as
/// [`insert_root_folder`] wrote it before gl-1629. Idempotent: a row with
/// `Data` (an adopted Jellyfin root's own blob) is left alone.
pub(crate) async fn fill_root_folder_data(db: &Database, id: Uuid) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1 AND "Data" IS NULL"#)
        .bind(guid_to_db(id))
        .bind(ROOT_FOLDER_DATA)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Moves a container row onto a different id (and stored type), carrying
/// everything that points at it.
///
/// Insert-then-repoint-then-delete, in that order: `BaseItems` children and
/// `AncestorIds` rows are re-aimed while both rows exist, so the final `DELETE`
/// cascades over nothing. Rewriting the primary key in place would silently
/// orphan every child instead — `BaseItems` is the target of ten
/// `ON DELETE CASCADE` foreign keys.
pub(crate) async fn rekey_container(
    db: &Database,
    legacy: Uuid,
    correct: Uuid,
    kind: BaseItemKind,
) -> Result<(), ServiceError> {
    let type_name = stored_type_name(kind)
        .ok_or_else(|| ServiceError::backend(format!("no stored type name for {kind:?}")))?;
    let (legacy_db, correct_db) = (guid_to_db(legacy), guid_to_db(correct));
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    sql::query(concat!(
        r#"INSERT INTO "BaseItems"
             ("Id", "Type", "Name", "SortName", "CleanName", "Path",
              "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
              "IsRepeat", "IsSeries", "IsVirtualItem",
              "ParentId", "TopParentId", "PresentationUniqueKey", "DateCreated", "UnratedType", "#,
        unset_columns!(),
        r#")
           SELECT ?2, ?3, "Name", "SortName", "CleanName", "Path",
                  "IsFolder", "IsInMixedFolder", "IsLocked", "IsMovie",
                  "IsRepeat", "IsSeries", "IsVirtualItem",
                  "ParentId", ?2, ?4, "DateCreated", ?5, "#,
        unset_copied!(),
        r#"
             FROM "BaseItems" WHERE "Id" = ?1"#
    ))
    .bind(&legacy_db)
    .bind(&correct_db)
    .bind(type_name)
    .bind(correct.as_simple().to_string())
    .bind(unrated_type_name(kind))
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    for sql in [
        r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "ParentId" = ?1"#,
        r#"UPDATE "BaseItems" SET "TopParentId" = ?2 WHERE "TopParentId" = ?1"#,
        r#"UPDATE OR IGNORE "AncestorIds" SET "ParentItemId" = ?2 WHERE "ParentItemId" = ?1"#,
        r#"UPDATE OR IGNORE "AncestorIds" SET "ItemId" = ?2 WHERE "ItemId" = ?1"#,
    ] {
        sql::query(sql)
            .bind(&legacy_db)
            .bind(&correct_db)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    // Last, once nothing points at it any more, so the ON DELETE CASCADE has
    // nothing left to take with it.
    move_user_data(&mut tx, &legacy_db, &correct_db).await?;
    sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(&legacy_db)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    tx.commit().await.map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// Parents a plug-in folder to the `AggregateFolder` and makes it its own top
/// parent — `LibraryManager.CreateRootFolder`'s
/// `folder.ParentId = rootFolder.Id`.
///
/// Scoped to the two states a Ferrofin server can have produced (parentless, or
/// hung off the `UserRootFolder`), so a row deliberately parented elsewhere is
/// never moved.
pub(crate) async fn reparent_virtual_child(
    db: &Database,
    id: Uuid,
    aggregate: Uuid,
    user_root: Uuid,
) -> Result<(), ServiceError> {
    sql::query(
        r#"UPDATE "BaseItems" SET "ParentId" = ?2, "TopParentId" = ?1
           WHERE "Id" = ?1 AND ("ParentId" IS NULL OR "ParentId" = ?3)"#,
    )
    .bind(guid_to_db(id))
    .bind(guid_to_db(aggregate))
    .bind(guid_to_db(user_root))
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// Stores row `id`, when it is a `from`, as a `to`, keeping its id: for a
/// container whose id is not derived from its type (one an earlier Ferrofin
/// saved under an id of its own), so retyping it orphans nothing. A row of
/// any other type is left alone.
///
/// Returns whether the row is a `to` afterwards.
pub(crate) async fn retype_container(
    db: &Database,
    id: Uuid,
    from: BaseItemKind,
    to: BaseItemKind,
) -> Result<bool, ServiceError> {
    let name = |kind: BaseItemKind| {
        stored_type_name(kind)
            .ok_or_else(|| ServiceError::backend(format!("no stored type name for {kind:?}")))
    };
    let (from, to) = (name(from)?, name(to)?);
    sql::query(r#"UPDATE "BaseItems" SET "Type" = ?3 WHERE "Id" = ?1 AND "Type" = ?2"#)
        .bind(guid_to_db(id))
        .bind(from)
        .bind(to)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    let stored: Option<String> =
        sql::query_scalar(r#"SELECT "Type" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_optional(db.pool())
            .await
            .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(stored.as_deref() == Some(to))
}

/// Saves a plug-in folder at `path`, under `parent` (the `AggregateFolder`)
/// and as its own top parent, created and modified as `dates` says (its
/// directory's times) and saved `saved`: the row
/// `LibraryManager.CreateRootFolder` writes when the one stored under the
/// folder's id is at another path, as it is once the data directory moved
/// (v12.2 LibraryManager.cs:1132-1144).
///
/// Those columns only, where upstream saves a new folder object over the row:
/// the row keeps its name, its images and whatever else was set on it, and
/// its playlists stay where they are. The one more it takes from the new
/// object is its `DateLastRefreshed`, never set, so the next validation gives
/// the folder its first refresh again (gl-1625).
pub(crate) async fn repath_virtual_child(
    db: &Database,
    id: Uuid,
    path: &str,
    parent: Uuid,
    dates: (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>),
    saved: chrono::DateTime<chrono::Utc>,
) -> Result<(), ServiceError> {
    let (created, modified) = dates;
    sql::query(
        r#"UPDATE "BaseItems"
           SET "Path" = ?2, "ParentId" = ?3, "TopParentId" = ?1,
               "DateCreated" = ?4, "DateModified" = ?5, "DateLastSaved" = ?6,
               "DateLastRefreshed" = NULL
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(path)
    .bind(guid_to_db(parent))
    .bind(ferrofin_db::store::datetime_to_db(created))
    .bind(ferrofin_db::store::datetime_to_db(modified))
    .bind(ferrofin_db::store::datetime_to_db(saved))
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// Stores `path` as root folder `id`'s `Path`: `CreateRootFolder`'s
/// "Resetting root folder path" for a program data directory that moved
/// (v12.2 LibraryManager.cs:1109-1113).
pub(crate) async fn repath_root_folder(
    db: &Database,
    id: Uuid,
    path: &str,
) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(path)
        .execute(db.writer())
        .await
        .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// The literal Jellyfin writes into `BaseItems.Path` in place of the data
/// directory (`%AppDataPath%/collections`), which an earlier Ferrofin stored
/// resolved.
const JELLYFIN_DATA_PATH_TOKEN: &str = "%AppDataPath%";

/// Stamps a provisioned container with its directory and makes it its own top
/// parent, the shape Jellyfin's `%AppDataPath%/collections` row has.
async fn set_container_path<'e>(
    conn: impl sql::Executor<'e>,
    id: Uuid,
    path: &str,
) -> Result<(), ServiceError> {
    sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2, "TopParentId" = ?1 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(path)
        .execute(conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// The id of the `BaseItems` row of the type bound as `?1` whose `CleanName` is
/// `?2`. Of several artists, the one `CreateItemByName<MusicArtist>` takes
/// (`LibraryManager.cs:1351-1361`, v12.4): one with a parent folder before one
/// accessed by name alone (no `ParentId`), then by `SortName`. Upstream looks
/// up the other kinds by id, so it has no order for them: the oldest row wins.
/// `EXPLAIN QUERY PLAN` pinned by `the_closing_pass_selections_seek_by_type`.
const BY_NAME_ID_SQL: &str = r#"SELECT "Id" FROM "BaseItems" WHERE "Type" = ?1 AND "CleanName" = ?2
   ORDER BY CASE WHEN "Type" = 'MediaBrowser.Controller.Entities.Audio.MusicArtist'
                 THEN "ParentId" IS NULL END,
            CASE WHEN "Type" = 'MediaBrowser.Controller.Entities.Audio.MusicArtist'
                 THEN "SortName" END,
            rowid LIMIT 1"#;

/// The stored id of the `type_name` by-name row whose `CleanName` is `clean`
/// ([`BY_NAME_ID_SQL`]). An existing row wins, whatever id it carries:
/// Jellyfin's own on an adopted database, or the one a scan materialized
/// (gl-1597, gl-1624).
async fn existing_by_name_id<'e>(
    conn: impl sql::Executor<'e>,
    type_name: &str,
    clean: &str,
) -> Result<Option<String>, ServiceError> {
    sql::query_scalar(BY_NAME_ID_SQL)
        .bind(type_name)
        .bind(clean)
        .fetch_optional(conn)
        .await
        .map_err(db_err)
}

/// Puts the orphans an older Ferrofin created into `container`.
///
/// Only rows with **neither** a parent nor a top parent are touched: those can
/// only have come from `insert_named_item` before it linked anything. A row
/// adopted from Jellyfin already sits somewhere real and is left alone.
pub(crate) async fn adopt_orphans(
    db: &Database,
    kind: BaseItemKind,
    container: Uuid,
) -> Result<(), ServiceError> {
    let Some(type_name) = stored_type_name(kind) else {
        return Ok(());
    };
    sql::query(
        r#"UPDATE "BaseItems" SET "ParentId" = ?2, "TopParentId" = ?2
           WHERE "Type" = ?1 AND "ParentId" IS NULL AND "TopParentId" IS NULL
             AND "Id" <> ?2"#,
    )
    .bind(type_name)
    .bind(guid_to_db(container))
    .execute(db.writer())
    .await
    .map_err(db_err)?;
    db.invalidate_libraries();
    Ok(())
}

/// Adds the ancestors missing from the Playlists folder `folder` and from every
/// playlist directly under it: each row's `ParentId` chain up to the root, as
/// upstream's save of any item writes `GetAncestorIds()`
/// (`ItemPersistenceService.cs:321-323`). Earlier builds wrote neither the
/// folder's (the root) nor an API-made playlist's (the folder and the root).
///
/// Run on every boot, not once: a playlist the previous version makes during a
/// rolling update has none either. Only missing rows are added
/// (`INSERT OR IGNORE`, with links to rows that do not exist skipped), so a
/// second run adds nothing. Playlists a library scan found sit under their
/// library folders, not here, and keep the ancestors the scan gave them.
pub(crate) async fn add_playlist_ancestors(
    db: &Database,
    folder: Uuid,
) -> Result<u64, ServiceError> {
    let Some(playlist) = stored_type_name(BaseItemKind::Playlist) else {
        return Ok(0);
    };
    let added = sql::query(
        r#"WITH RECURSIVE "chain"("ItemId", "ParentItemId") AS (
               SELECT "Id", "ParentId" FROM "BaseItems"
                WHERE ("Id" = ?1 OR ("ParentId" = ?1 AND "Type" = ?2))
                  AND "ParentId" IS NOT NULL
               UNION
               SELECT c."ItemId", p."ParentId" FROM "chain" c
                 JOIN "BaseItems" p ON p."Id" = c."ParentItemId"
                WHERE p."ParentId" IS NOT NULL)
           INSERT OR IGNORE INTO "AncestorIds" ("ItemId", "ParentItemId")
           SELECT "ItemId", "ParentItemId" FROM "chain"
            WHERE "ParentItemId" IN (SELECT "Id" FROM "BaseItems")"#,
    )
    .bind(guid_to_db(folder))
    .bind(playlist)
    .execute(db.writer())
    .await
    .map_err(db_err)?
    .rows_affected();
    Ok(added)
}

/// The concrete item-persistence service.
#[derive(Clone)]
pub struct FerrofinItemPersistenceService {
    db: Database,
    /// The debounced `LibraryChanged` push. Set by the composition root.
    ///
    /// The hook lives HERE and not only on `LibraryManager` because that is
    /// where Jellyfin's `ItemUpdated` fires from — `BaseItem.UpdateToRepositoryAsync`,
    /// i.e. the repository save, which every writer funnels through. Hooking
    /// only the library manager's own `update_items` caught API metadata edits
    /// and missed provider, view and media-source writes entirely.
    ///
    /// A `OnceLock` rather than a constructor argument: this service is built
    /// long before the event bus the notifier publishes on exists.
    changed: std::sync::OnceLock<Arc<crate::library_changed_notifier::LibraryChangedNotifier>>,
    /// What stores an owned video's parental score when its owner's ratings
    /// are copied onto it: the rule every other save stores it by. Set by
    /// the composition root
    /// ([`FerrofinItemPersistenceService::set_rating_scorer`]); unset, the
    /// copy leaves the stored scores alone.
    rating_scorer: std::sync::OnceLock<Arc<dyn ferrofin_traits::providers::ParentalRatingScorer>>,
    /// The server's directories, for keeping an adopted row's stored
    /// `%MetadataPath%`/`%AppDataPath%` path on a save
    /// ([`FerrofinItemPersistenceService::with_virtual_paths`]).
    virtual_paths: crate::virtual_paths::VirtualPathExpander,
    /// How by-name `Genre`, `MusicGenre` and `Studio` rows take their ids
    /// ([`FerrofinItemPersistenceService::with_by_name_identity`]).
    by_name_identity: Option<crate::item_type_lookup::ByNameIdentity>,
    /// The playlist manager's entry-edit lock
    /// ([`Self::playlist_entry_edits`]), held by the writers of a playlist's
    /// entries outside it: the scan's playlist sync, an item deletion and a
    /// re-key ([`ItemPersistenceService::rekey_items`]), and the
    /// linked-children service's reroute. One landing between an edit's read
    /// and its rewrite would lose the scan's members or the reroute, or fail
    /// the rewrite on a deleted or folded member. Taken before the writer, as
    /// the manager takes it.
    playlist_entry_edits: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for FerrofinItemPersistenceService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinItemPersistenceService")
            .finish_non_exhaustive()
    }
}

impl FerrofinItemPersistenceService {
    /// Creates the service over the given database. Without
    /// [`Self::with_virtual_paths`] a save writes every path as given, so a
    /// save of an adopted row read back expanded rewrites its stored token:
    /// the composition root wires the expander, and the other constructions
    /// only create rows or delete them.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            changed: std::sync::OnceLock::new(),
            rating_scorer: std::sync::OnceLock::new(),
            virtual_paths: crate::virtual_paths::VirtualPathExpander::identity(),
            by_name_identity: None,
            playlist_entry_edits: Arc::default(),
        }
    }

    /// Installs how by-name `Genre`, `MusicGenre`, `Studio` and `MusicArtist`
    /// rows take their ids: Jellyfin's, derived from the kind and the name's
    /// metadata path (gl-1597, gl-1624). Called once by the composition root;
    /// with none (no call, or a pre-parity database's [`None`]) a genre,
    /// studio or artist row borrows its `ItemValues` id and a music genre's
    /// derives from the bare name.
    #[must_use]
    pub fn with_by_name_identity(
        mut self,
        identity: Option<crate::item_type_lookup::ByNameIdentity>,
    ) -> Self {
        self.by_name_identity = identity;
        self
    }

    /// The lock the playlist manager holds across an entry edit's read and
    /// rewrite, which this service's playlist sync, deletion and re-key also
    /// take. The composition root hands it to the playlist manager and the
    /// linked-children service.
    #[must_use]
    pub fn playlist_entry_edits(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.playlist_entry_edits)
    }

    /// Installs the server's [`VirtualPathExpander`], so a save keeps the
    /// `%MetadataPath%`/`%AppDataPath%` form an adopted row stores while the
    /// saved path is still its expansion (`Self::upsert_item`). Called once
    /// by the composition root; without it every save writes the path it is
    /// given.
    ///
    /// [`VirtualPathExpander`]: crate::virtual_paths::VirtualPathExpander
    #[must_use]
    pub fn with_virtual_paths(
        mut self,
        virtual_paths: crate::virtual_paths::VirtualPathExpander,
    ) -> Self {
        self.virtual_paths = virtual_paths;
        self
    }

    /// What a by-path read seeks for `paths`: each one's stored form, as
    /// `TranslateQuery` seeks `GetPathToSave(filter.Path)`, and the resolved
    /// form too where they differ, for a row an earlier build saved resolved
    /// and has not saved since (gl-1581).
    fn path_keys(&self, paths: &[String]) -> Vec<String> {
        paths
            .iter()
            .flat_map(|path| {
                let stored = self.virtual_paths.reverse(path);
                let resolved = (stored != *path).then(|| path.clone());
                std::iter::once(stored).chain(resolved)
            })
            .collect()
    }

    /// [`ItemPersistenceService::items_in_scope`] with the separators
    /// `is_separator` names ([`path_prefix_range`]), so that the Windows
    /// reads are tested on every host.
    async fn items_in_scope_with(
        &self,
        top_parent_ids: &[Uuid],
        roots: &[String],
        is_separator: fn(char) -> bool,
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        if top_parent_ids.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let libraries: Vec<String> = top_parent_ids.iter().copied().map(guid_to_db).collect();
        let mut out = Vec::new();
        // Three binds per root, after the libraries'.
        let per_chunk = (ferrofin_db::BATCH_BIND_CHUNK.saturating_sub(libraries.len()) / 3).max(1);
        for chunk in self.path_keys(roots).chunks(per_chunk) {
            for sql in [
                items_under_roots_sql(libraries.len(), chunk.len()),
                pathless_children_sql(libraries.len(), chunk.len()),
                owned_extra_items_sql(libraries.len(), chunk.len()),
            ] {
                let mut query = sql::query_as::<PathRow>(sql::AssertSqlSafe(sql.as_str()));
                for library in &libraries {
                    query = query.bind(library);
                }
                for root in chunk {
                    let (exact, from, to) = path_prefix_range(root, is_separator);
                    query = query.bind(exact).bind(from).bind(to);
                }
                out.extend(self.path_rows(query.fetch_all(self.db.pool()).await.map_err(db_err)?));
            }
        }
        // Overlapping roots match a row more than once.
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|row| seen.insert(row.id));
        Ok(Some(out))
    }

    /// [`PathRow`]s as [`ItemPathRow`]s, each `Path` expanded (`RestorePath`):
    /// the scan matches them against the paths it lists. A row whose id does
    /// not parse is no item the scan can act on.
    fn path_rows(&self, rows: Vec<PathRow>) -> impl Iterator<Item = ItemPathRow> + '_ {
        rows.into_iter()
            .filter_map(|(id, item_type, mut path, parent, extra_type)| {
                self.virtual_paths.expand_in_place(&mut path);
                Some(ItemPathRow {
                    id: Uuid::parse_str(&id).ok()?,
                    item_type,
                    path,
                    parent_id: parent.as_deref().and_then(|p| Uuid::parse_str(p).ok()),
                    extra_type,
                })
            })
    }

    /// Attaches the scorer that stores the parental score of the rows the
    /// owned-video and extras copies write
    /// ([`ItemPersistenceService::copy_metadata_to_owned_videos`],
    /// [`ItemPersistenceService::copy_owner_metadata_to_extras`]). The first
    /// call wins.
    pub fn set_rating_scorer(
        &self,
        scorer: Arc<dyn ferrofin_traits::providers::ParentalRatingScorer>,
    ) {
        let _ = self.rating_scorer.set(scorer);
    }

    /// Attaches the `LibraryChanged` notifier so every item save announces
    /// itself. Scans are not announced through here — they save with
    /// [`save_scanned_items`](ItemPersistenceService::save_scanned_items)
    /// and report what they added, saved and removed to the same notifier
    /// at scan end, once their user data is reattached.
    /// Later calls are ignored — which notifier a save announces on is a
    /// wiring decision, not a runtime one.
    pub fn set_change_notifier(
        &self,
        notifier: Arc<crate::library_changed_notifier::LibraryChangedNotifier>,
    ) {
        let _ = self.changed.set(notifier);
    }

    /// Whether the one-shot pass recorded under `key` in `FerrofinMeta` has
    /// already run on this database.
    async fn repair_done(&self, key: &str) -> Result<bool, ServiceError> {
        let done = self.db.meta_get(key).await?;
        Ok(done.as_deref() == Some("1"))
    }

    /// Records the one-shot pass under `key` as complete.
    async fn mark_repair_done(&self, key: &str) -> Result<(), ServiceError> {
        Ok(self.db.meta_set(key, "1").await?)
    }

    /// One-shot startup pass — the port of Jellyfin 12.0's
    /// `RefreshCleanNamesAndValues` migration routine
    /// (`Jellyfin.Server/Migrations/Routines/20260610120000_RefreshCleanNamesAndValues.cs`).
    ///
    /// Rewrites `BaseItems.CleanName` from `Name` (rows with a non-empty
    /// name, `Id` order) and then `ItemValues.CleanValue` from `Value`
    /// (non-empty values, `ItemValueId` order) with [`get_clean_value`], in
    /// partitions of `REPAIR_PARTITION` rows, writing only the rows whose
    /// stored column disagrees — exactly the routine's loop, with each
    /// partition's updates committed as one transaction where EF's
    /// `SaveChangesAsync` runs per partition upstream. A whitespace-only source
    /// stores the empty string, as upstream's `IsNullOrWhiteSpace ?
    /// string.Empty : GetCleanValue()` does.
    ///
    /// Completion is recorded in `FerrofinMeta` under `clean_values_v12` so
    /// later boots skip the pass. The key is new on purpose: the earlier marker
    /// (`clean_values_keep_punctuation_v1`) recorded the 10.11.8 rule — fold
    /// and lower-case, punctuation kept — and must not suppress this one.
    ///
    /// Why once per database: 12.0's `GetCleanValue` replaces punctuation with
    /// spaces, and the query translator now computes that form, so every
    /// stored `'h. jon benjamin'` would miss a lookup for `'h jon benjamin'`
    /// until rewritten. A database Jellyfin 12.x wrote is in that form
    /// already, and is skipped unread (below).
    ///
    /// Upstream runs the routine on an upgrade only: a fresh install records
    /// every routine without `RunMigrationOnSetup`, this one among them, as
    /// applied without running it (`JellyfinMigrationService`).
    /// So an adopted database whose history records it is left as Jellyfin
    /// left it, and a native database, a fresh install of its own, keeps the
    /// `PLACEHOLDER` row's `CleanName` NULL as a fresh Jellyfin does (gl-1585).
    /// An adopted database with an adoption record, upgraded from before the
    /// routine, gets every row, the placeholder included, as Jellyfin's
    /// upgrade does.
    ///
    /// Returns the number of rows rewritten (names + values).
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a read or a partition's write fails.
    /// The marker is only written after the last partition, so a failed boot
    /// resumes the whole pass next time; every step is idempotent.
    pub async fn repair_clean_values(&self) -> Result<u64, ServiceError> {
        const META_KEY: &str = "clean_values_v12";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        let repaired = if self
            .db
            .jellyfin_migration_applied("20260610120000_RefreshCleanNamesAndValues")
            .await?
        {
            0
        } else {
            // No adoption record: a native database (a fresh install of its own,
            // whose placeholder Jellyfin leaves NULL), or a 10.11 adoption by a
            // Ferrofin before 1.2 that wrote none. That one's own Jellyfin
            // history, which adoption leaves untouched, lacks the routine, so
            // Jellyfin fills the placeholder on a return.
            let no_adoption_record = self.db.adoption_state().await?.is_none();
            self.refresh_clean_names(no_adoption_record).await?
                + self.refresh_clean_values().await?
        };
        self.mark_repair_done(META_KEY).await?;
        Ok(repaired)
    }

    /// `RefreshCleanNamesAsync`: `BaseItems.CleanName` from `Name`, for every
    /// row with a non-empty name, in `Id` order, but the `PLACEHOLDER` row when
    /// `skip_placeholder`. Returns the rows rewritten.
    async fn refresh_clean_names(&self, skip_placeholder: bool) -> Result<u64, ServiceError> {
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            let rows: Vec<(String, String, Option<String>)> = sql::query_as(
                r#"SELECT "Id", "Name", "CleanName" FROM "BaseItems"
                   WHERE "Name" IS NOT NULL AND "Name" <> '' AND "Id" > ?1
                     AND NOT (?3 AND "Id" = ?4)
                   ORDER BY "Id" LIMIT ?2"#,
            )
            .bind(&last_id)
            .bind(REPAIR_PARTITION)
            .bind(skip_placeholder)
            .bind(PLACEHOLDER_ID)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some((tail, _, _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for (id, name, stored) in &rows {
                let want = if name.trim().is_empty() {
                    String::new()
                } else {
                    get_clean_value(name)
                };
                if stored.as_deref() == Some(want.as_str()) {
                    continue;
                }
                sql::query(r#"UPDATE "BaseItems" SET "CleanName" = ?2 WHERE "Id" = ?1"#)
                    .bind(id)
                    .bind(&want)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                repaired += 1;
            }
            tx.commit().await.map_err(db_err)?;
            tracing::debug!(
                through = %last_id,
                repaired,
                "clean-name repair partition committed"
            );
            if !full_partition {
                break;
            }
        }
        Ok(repaired)
    }

    /// `RefreshCleanValuesAsync`: `ItemValues.CleanValue` from `Value`, for
    /// every row with a non-empty value, in `ItemValueId` order. Returns the
    /// rows rewritten.
    async fn refresh_clean_values(&self) -> Result<u64, ServiceError> {
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            let rows: Vec<(String, String, String)> = sql::query_as(
                r#"SELECT "ItemValueId", "Value", "CleanValue" FROM "ItemValues"
                   WHERE "Value" <> '' AND "ItemValueId" > ?1
                   ORDER BY "ItemValueId" LIMIT ?2"#,
            )
            .bind(&last_id)
            .bind(REPAIR_PARTITION)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some((tail, _, _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for (id, value, stored) in &rows {
                let want = if value.trim().is_empty() {
                    String::new()
                } else {
                    get_clean_value(value)
                };
                if *stored == want {
                    continue;
                }
                sql::query(r#"UPDATE "ItemValues" SET "CleanValue" = ?2 WHERE "ItemValueId" = ?1"#)
                    .bind(id)
                    .bind(&want)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                repaired += 1;
            }
            tx.commit().await.map_err(db_err)?;
            tracing::debug!(
                through = %last_id,
                repaired,
                "clean-value repair partition committed"
            );
            if !full_partition {
                break;
            }
        }
        Ok(repaired)
    }

    /// One-shot startup pass — the port of Jellyfin 12.0's
    /// `RefreshForcedSortNames` migration routine
    /// (`Jellyfin.Server/Migrations/Routines/20260722120000_RefreshForcedSortNames.cs`).
    ///
    /// For every `BaseItems` row with a non-empty `ForcedSortName` (`Id`
    /// order, partitions of `REPAIR_PARTITION`) recomputes `SortName` as
    /// `GetSortName(ForcedSortName, Type != Person)` —
    /// [`crate::kinds::forced_sort_name_for`] — and writes it only when it
    /// differs from the stored value. 10.11.8 derived a forced sort name with
    /// `ModifySortChunks(ForcedSortName).ToLowerInvariant()`, keeping the
    /// article and the punctuation; 12.0 runs it through the full cleaning
    /// pipeline so a forced `"The Spider-Man: Homecoming"` sorts next to the
    /// auto-generated key (jellyfin#17388). A `Person` row keeps its override
    /// verbatim apart from `TrimStart()`.
    ///
    /// Completion is recorded in `FerrofinMeta` under `forced_sort_names_v12`.
    /// Returns the number of rows rewritten.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a read or a partition's write fails; the
    /// marker is written only after the last partition, so the pass resumes on
    /// the next boot.
    pub async fn repair_forced_sort_names(&self) -> Result<u64, ServiceError> {
        const META_KEY: &str = "forced_sort_names_v12";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            let select = || {
                sql::query_as::<(String, String, String, Option<String>)>(
                    r#"SELECT "Id", "Type", "ForcedSortName", "SortName" FROM "BaseItems"
                   WHERE "ForcedSortName" IS NOT NULL AND "ForcedSortName" <> '' AND "Id" > ?1
                   ORDER BY "Id" LIMIT ?2"#,
                )
                .bind(&last_id)
                .bind(REPAIR_PARTITION)
            };
            let found = derived_rows(&self.db, select, |(_, type_name, forced, _)| {
                // Upstream: `enableAlphaNumericSorting = Type != typeof(Person)`
                // — every other type, known to Ferrofin or not, takes the
                // alphanumeric branch.
                match crate::item_type_lookup::kind_from_type_name(type_name) {
                    Some(kind) => crate::kinds::forced_sort_name_for(kind, forced),
                    None => ferrofin_util::sort_name::forced_sort_key(forced),
                }
            })
            .await?;
            let Some((mut tx, rows)) = found else {
                break;
            };
            let Some(((tail, ..), _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for ((id, _, _, stored), want) in &rows {
                if stored.as_deref() == Some(want.as_str()) {
                    continue;
                }
                tracing::debug!(
                    item_id = %id,
                    old = ?stored,
                    new = %want,
                    "forced sort name recomputed"
                );
                sql::query(r#"UPDATE "BaseItems" SET "SortName" = ?2 WHERE "Id" = ?1"#)
                    .bind(id)
                    .bind(want)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                repaired += 1;
            }
            tx.commit().await.map_err(db_err)?;
            if !full_partition {
                break;
            }
        }
        self.mark_repair_done(META_KEY).await?;
        Ok(repaired)
    }

    /// One-shot startup pass that moves the sort keys earlier builds stored
    /// for non-Latin names onto upstream's `ModifySortChunks`, which romanises
    /// what is still not ASCII after the diacritic fold and pads every Unicode
    /// digit run: `Café 東京` sorted as `cafe 東京` and now sorts as
    /// `cafe dong jing`, as on Jellyfin.
    ///
    /// A row is rewritten only when its stored `SortName` is the key those
    /// builds derived from its non-ASCII `ForcedSortName` (when set) or `Name`
    /// ([`ferrofin_util::sort_name::untransliterated_sort_name`]), and the
    /// derivation now gives another ([`crate::kinds::fallback_sort_name`]).
    /// Jellyfin's own keys, a kind's number-ordered key and anything else
    /// stored are left alone. A row the previous version saves during a
    /// rolling update, after its partition, keeps its old key until its next
    /// save.
    ///
    /// Completion is recorded in `FerrofinMeta` under
    /// `transliterated_sort_names_v1`. Returns the number of rows rewritten.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a read or a partition's write fails; the
    /// marker is written only after the last partition, so the pass resumes on
    /// the next boot.
    pub async fn repair_transliterated_sort_names(&self) -> Result<u64, ServiceError> {
        const META_KEY: &str = "transliterated_sort_names_v1";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            #[allow(clippy::type_complexity)]
            let select = || {
                sql::query_as::<(
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<i64>,
                    Option<i64>,
                )>(
                    r#"SELECT "Id", "Type", "Name", "ForcedSortName", "SortName",
                          "ParentIndexNumber", "IndexNumber"
                   FROM "BaseItems" WHERE "Id" > ?1 ORDER BY "Id" LIMIT ?2"#,
                )
                .bind(&last_id)
                .bind(REPAIR_PARTITION)
            };
            let found = derived_rows(
                &self.db,
                select,
                |(_, type_, name, forced, stored, parent, index)| {
                    let row = BaseItemEntity {
                        type_: type_.clone(),
                        name: name.clone(),
                        forced_sort_name: forced.clone(),
                        parent_index_number: *parent,
                        index_number: *index,
                        ..BaseItemEntity::default()
                    };
                    rederived_sort_name(
                        &row,
                        stored.as_deref(),
                        ferrofin_util::sort_name::untransliterated_sort_name,
                    )
                },
            )
            .await?;
            let Some((mut tx, rows)) = found else {
                break;
            };
            let Some(((tail, ..), _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for ((id, ..), rewrite) in rows {
                let Some((previous, want)) = rewrite else {
                    continue;
                };
                tracing::debug!(item_id = %id, old = %previous, new = %want, "sort name transliterated");
                let written = sql::query(
                    r#"UPDATE "BaseItems" SET "SortName" = ?2 WHERE "Id" = ?1 AND "SortName" = ?3"#,
                )
                .bind(&id)
                .bind(&want)
                .bind(&previous)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                repaired += written.rows_affected();
            }
            tx.commit().await.map_err(db_err)?;
            if !full_partition {
                break;
            }
        }
        self.mark_repair_done(META_KEY).await?;
        Ok(repaired)
    }

    /// One-shot startup pass that moves the `CleanName`, `SortName` and
    /// `ItemValues.CleanValue` earlier builds stored for non-ASCII names onto
    /// upstream's `RemoveDiacritics`, the `Diacritics` package's table, which
    /// keeps combining marks and the letters it does not list (gl-1908): a
    /// person stored as `Zoe\u{308} Saldan\u{303}a` was cleaned to
    /// `zoe saldana`, and Jellyfin 12.4 derives `zoe saldan a`. A clean value
    /// also drops the characters outside the Basic Multilingual Plane now, as
    /// .NET's regex does (`𠀀大` cleans to `大`).
    ///
    /// A column is rewritten only when it holds the key those builds derived
    /// (with [`ferrofin_util::string_extensions::remove_diacritics_nfd`]:
    /// [`ferrofin_util::string_extensions::get_clean_value_nfd`],
    /// [`ferrofin_util::sort_name::nfd_folded_sort_name`]) and the derivation
    /// now gives another. Jellyfin's own keys, a person's verbatim sort name
    /// and anything else stored are left alone. A row the previous version
    /// saves during a rolling update, after its partition, keeps its old key
    /// until its next save.
    ///
    /// Completion is recorded in `FerrofinMeta` under
    /// `diacritics_package_names_v1`. Returns the number of columns rewritten.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a read or a partition's write fails; the
    /// marker is written only after the last partition, so the pass resumes on
    /// the next boot.
    pub async fn repair_diacritic_folds(&self) -> Result<u64, ServiceError> {
        const META_KEY: &str = "diacritics_package_names_v1";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        let repaired = self.refold_item_names().await? + self.refold_item_values().await?;
        self.mark_repair_done(META_KEY).await?;
        Ok(repaired)
    }

    /// [`Self::repair_diacritic_folds`] over `BaseItems`: `CleanName` from
    /// `Name`, `SortName` from `ForcedSortName` (when set) or `Name`.
    async fn refold_item_names(&self) -> Result<u64, ServiceError> {
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            #[allow(clippy::type_complexity)]
            let select = || {
                sql::query_as::<(
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<i64>,
                    Option<i64>,
                )>(
                    r#"SELECT "Id", "Type", "Name", "ForcedSortName", "SortName", "CleanName",
                          "ParentIndexNumber", "IndexNumber"
                   FROM "BaseItems" WHERE "Id" > ?1 ORDER BY "Id" LIMIT ?2"#,
                )
                .bind(&last_id)
                .bind(REPAIR_PARTITION)
            };
            let found = derived_rows(
                &self.db,
                select,
                |(_, type_, name, forced, sort_name, clean_name, parent, index)| {
                    let row = BaseItemEntity {
                        type_: type_.clone(),
                        name: name.clone(),
                        forced_sort_name: forced.clone(),
                        parent_index_number: *parent,
                        index_number: *index,
                        ..BaseItemEntity::default()
                    };
                    (
                        refolded_clean_value(name.as_deref(), clean_name.as_deref()),
                        rederived_sort_name(
                            &row,
                            sort_name.as_deref(),
                            ferrofin_util::sort_name::nfd_folded_sort_name,
                        ),
                    )
                },
            )
            .await?;
            let Some((mut tx, rows)) = found else {
                break;
            };
            let Some(((tail, ..), _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for ((id, ..), (clean_name, sort_name)) in rows {
                if let Some((previous, want)) = clean_name {
                    let written = sql::query(
                        r#"UPDATE "BaseItems" SET "CleanName" = ?2
                           WHERE "Id" = ?1 AND "CleanName" = ?3"#,
                    )
                    .bind(&id)
                    .bind(&want)
                    .bind(&previous)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    repaired += written.rows_affected();
                }
                let Some((previous, want)) = sort_name else {
                    continue;
                };
                tracing::debug!(item_id = %id, old = %previous, new = %want, "sort name refolded");
                let written = sql::query(
                    r#"UPDATE "BaseItems" SET "SortName" = ?2 WHERE "Id" = ?1 AND "SortName" = ?3"#,
                )
                .bind(&id)
                .bind(&want)
                .bind(&previous)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                repaired += written.rows_affected();
            }
            tx.commit().await.map_err(db_err)?;
            if !full_partition {
                break;
            }
        }
        Ok(repaired)
    }

    /// [`Self::repair_diacritic_folds`] over `ItemValues`: `CleanValue` from
    /// `Value`.
    async fn refold_item_values(&self) -> Result<u64, ServiceError> {
        let mut repaired: u64 = 0;
        let mut last_id = String::new();
        loop {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            let rows: Vec<(String, String, String)> = sql::query_as(
                r#"SELECT "ItemValueId", "Value", "CleanValue" FROM "ItemValues"
                   WHERE "ItemValueId" > ?1 ORDER BY "ItemValueId" LIMIT ?2"#,
            )
            .bind(&last_id)
            .bind(REPAIR_PARTITION)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some((tail, _, _)) = rows.last() else {
                break;
            };
            last_id.clone_from(tail);
            let full_partition = rows.len() == usize::try_from(REPAIR_PARTITION).unwrap_or(0);
            for (id, value, stored) in rows {
                let Some((previous, want)) = refolded_clean_value(Some(&value), Some(&stored))
                else {
                    continue;
                };
                let written = sql::query(
                    r#"UPDATE "ItemValues" SET "CleanValue" = ?2
                       WHERE "ItemValueId" = ?1 AND "CleanValue" = ?3"#,
                )
                .bind(&id)
                .bind(&want)
                .bind(&previous)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                repaired += written.rows_affected();
            }
            tx.commit().await.map_err(db_err)?;
            if !full_partition {
                break;
            }
        }
        Ok(repaired)
    }

    /// One-shot startup pass over the box sets and playlists an older
    /// Ferrofin created through `insert_named_item`, which wrote neither the
    /// dates nor, on a rename, the derived keys.
    ///
    /// Those rows are the ones with no `DateCreated`. Jellyfin stores NULL
    /// only for `DateTime.MinValue` (`BaseItemMapper.cs:307`), and its create
    /// paths always date the item's creation (`Folder.AddChild`), so an
    /// adopted row is selected only if Jellyfin itself left it undated; it
    /// then gets what Jellyfin's next save of it would store. For each one,
    /// in one transaction:
    /// - `CleanName` is re-derived from `Name` (empty for a whitespace-only
    ///   name, as in [`Self::repair_clean_values`]): a playlist renamed by the
    ///   old bare `UPDATE "Name"` still matched its old name, and one the old insert
    ///   wrote after that pass ran had none, so search never found it.
    /// - `SortName` is re-derived from `ForcedSortName`, or else from `Name`,
    ///   the way the C# getter does on every save.
    /// - `DateCreated` and `DateLastSaved` are set to now where NULL. The
    ///   creation time is lost; now is when the row starts being dated.
    /// - `DateModified` is left as stored (NULL on these rows unless an edit
    ///   dated it). Every box set and playlist is a folder, and the rekeys
    ///   later in the same boot (`run_rekey_pathless_playlists`,
    ///   `run_rekey_pathless_box_sets`) give these path-less rows their
    ///   directory, which Jellyfin's save restats and finds no
    ///   `DateModified` on (`MetadataService.cs:244-249`, D2): Jellyfin keeps
    ///   it NULL, as the create path does (gl-1617).
    ///
    /// Completion is recorded in `FerrofinMeta` under `named_item_rows_v1`.
    /// Returns the number of rows repaired.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when the read or the transaction fails. The
    /// marker is written inside the transaction, so a failure retries on the
    /// next boot.
    pub async fn repair_named_item_rows(&self) -> Result<u64, ServiceError> {
        const META_KEY: &str = "named_item_rows_v1";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let mut rows = Vec::new();
        for kind in [BaseItemKind::BoxSet, BaseItemKind::Playlist] {
            let type_name = stored_type_name(kind).ok_or_else(|| {
                ServiceError::backend(format!("no stored type name for {kind:?}"))
            })?;
            let found: Vec<(String, Option<String>, Option<String>)> = sql::query_as(
                r#"SELECT "Id", "Name", "ForcedSortName" FROM "BaseItems"
                   WHERE "Type" = ?1 AND "DateCreated" IS NULL"#,
            )
            .bind(type_name)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            rows.extend(found.into_iter().map(|row| (kind, row)));
        }
        let now = datetime_to_db(chrono::Utc::now());
        let mut repaired: u64 = 0;
        for (kind, (id, name, forced)) in &rows {
            let name = name.as_deref().unwrap_or_default();
            let clean = if name.trim().is_empty() {
                String::new()
            } else {
                get_clean_value(name)
            };
            let written = sql::query(
                r#"UPDATE "BaseItems" SET "CleanName" = ?2, "SortName" = ?3,
                       "DateCreated" = ?4,
                       "DateLastSaved" = COALESCE("DateLastSaved", ?4)
                   WHERE "Id" = ?1 AND "DateCreated" IS NULL"#,
            )
            .bind(id)
            .bind(&clean)
            .bind(crate::kinds::saved_sort_name(
                *kind,
                name,
                forced.as_deref(),
            ))
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            repaired += written.rows_affected();
        }
        Self::mark_repair_done_in(&mut tx, META_KEY).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(repaired)
    }

    /// One-shot startup pass: dates the container rows older builds created
    /// with dates missing, which [`Self::repair_named_item_rows`] does not
    /// select: the `PlaylistsFolder` (provisioned with `DateCreated` only)
    /// and the Collections `CollectionFolder` at `collections_path`. A library
    /// is never selected: every library is a `CollectionFolder`, so the type
    /// alone would take them all.
    ///
    /// Apart from the clear below, it fills NULL dates only, so a date
    /// Jellyfin wrote is kept.
    /// `DateCreated` and `DateModified` come from the row's directory, as
    /// `CreateRootFolder` dates a folder it creates, or are now when it cannot
    /// be read; `DateLastSaved` is now.
    ///
    /// A refreshed row (`DateLastRefreshed` set) gets no `DateModified`: its
    /// refresh saved it after restating the directory, which has none
    /// (`MetadataService.cs:244-256`, D2), and every folder row Jellyfin
    /// refreshed is stored so. Either row that has a `DateModified` while it
    /// is refreshed and its directory is there loses it. That undoes the
    /// first version of this pass (`container_dates_v1`), which filled it on
    /// every adopted Playlists folder (gl-1625).
    ///
    /// Completion is recorded in `FerrofinMeta` under `container_dates_v2`,
    /// so a database the first version ran on runs this one too. The first
    /// version's key is recorded with it, so an older build started on the
    /// database afterwards (a rollback, or the previous pod of a rolling
    /// update restarting) does not fill the NULL again.
    /// Returns the number of rows repaired: filled or cleared.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when the read or the transaction fails. The
    /// marker is written inside the transaction, so a failure retries on the
    /// next boot.
    pub async fn repair_container_dates(
        &self,
        collections_path: &str,
    ) -> Result<u64, ServiceError> {
        const META_KEY: &str = "container_dates_v2";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        let type_name = |kind: BaseItemKind| {
            stored_type_name(kind)
                .ok_or_else(|| ServiceError::backend(format!("no stored type name for {kind:?}")))
        };
        // Reads before it writes: lock first (see `Database::writer`). The rows
        // are the server's own two or so, each a directory to stat.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let rows: Vec<(String, Option<String>)> = sql::query_as(
            r#"SELECT "Id", "Path" FROM "BaseItems"
               WHERE ("Type" = ?1 OR ("Type" = ?2 AND "Path" IN (?3, ?4)))
                 AND ("DateCreated" IS NULL OR "DateLastSaved" IS NULL
                      OR ("DateModified" IS NULL AND "DateLastRefreshed" IS NULL)
                      OR ("DateModified" IS NOT NULL AND "DateLastRefreshed" IS NOT NULL))"#,
        )
        .bind(type_name(BaseItemKind::PlaylistsFolder)?)
        .bind(type_name(BaseItemKind::CollectionFolder)?)
        .bind(collections_path)
        // stored tokenised, as every save writes it (gl-1581)
        .bind(self.virtual_paths.reverse(collections_path))
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let now = chrono::Utc::now();
        let mut dated = Vec::with_capacity(rows.len());
        for (id, path) in rows {
            let dir = match path {
                Some(path) => tokio::fs::metadata(self.virtual_paths.expand(&path))
                    .await
                    .ok(),
                None => None,
            };
            let (created, modified) = dir
                .as_ref()
                .map_or((now, now), crate::library_scan::created_and_modified);
            let is_dir = dir.as_ref().is_some_and(std::fs::Metadata::is_dir);
            dated.push((id, created, modified, is_dir));
        }
        let mut repaired: u64 = 0;
        for (id, created, modified, is_dir) in &dated {
            let written = sql::query(
                r#"UPDATE "BaseItems" SET "DateCreated" = COALESCE("DateCreated", ?2),
                       "DateModified" = CASE
                           WHEN "DateLastRefreshed" IS NULL THEN COALESCE("DateModified", ?3)
                           WHEN ?5 THEN NULL
                           ELSE "DateModified" END,
                       "DateLastSaved" = COALESCE("DateLastSaved", ?4)
                   WHERE "Id" = ?1"#,
            )
            .bind(id)
            .bind(datetime_to_db(*created))
            .bind(datetime_to_db(*modified))
            .bind(datetime_to_db(now))
            .bind(is_dir)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            repaired += written.rows_affected();
        }
        Self::mark_repair_done_in(&mut tx, META_KEY).await?;
        Self::mark_repair_done_in(&mut tx, "container_dates_v1").await?;
        tx.commit().await.map_err(db_err)?;
        Ok(repaired)
    }

    /// One-shot startup pass: recomputes `InheritedParentalRatingValue` /
    /// `InheritedParentalRatingSubValue` from every row's OWN `OfficialRating`
    /// — Jellyfin's `MigrateRatingLevels` routine, as 12.2 re-dated it
    /// (`Jellyfin.Server/Migrations/Routines/20260915120000_MigrateRatingLevels.cs`),
    /// recorded in `FerrofinMeta` so later boots skip it. Like upstream, it
    /// does not run where `__EFMigrationsHistory` already records that routine
    /// (an adopted 12.2 database); the key is recorded and no row is touched.
    ///
    /// In one transaction, for each DISTINCT `OfficialRating`: a null/empty
    /// rating clears both columns; any other resolves through the localization
    /// manager's `GetRatingScore` (server default country) and writes its
    /// `Score`/`SubScore` — both NULL when the string does not resolve. Upstream
    /// writes from the item's own rating only, with no parent walk, and so
    /// does this. Returns the number of rows updated.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a query or the transaction fails; the
    /// marker is written inside the transaction, so a failure retries on the
    /// next boot.
    pub async fn repair_rating_levels(
        &self,
        localization: &dyn ferrofin_traits::localization::LocalizationManager,
    ) -> Result<u64, ServiceError> {
        // Jellyfin re-dates `MigrateRatingLevels` whenever its scoring changes,
        // so every database recomputes once more; this key follows it. 12.2
        // (`20260915120000`) brought new and corrected rating tables (ar, au,
        // de, fr, id, it, no, tw, 0-prefer), a leading `-` read as a minimum
        // age (`-12` → 12, not −12) and a guard that keeps a `/`-list from
        // being split as one country-prefixed rating. Earlier keys:
        // `rating_levels_v121` (12.1) and `rating_levels_all_countries` (the
        // first pass with every country's table loaded).
        const META_KEY: &str = ferrofin_db::repair_markers::RATING_LEVELS;
        // The upstream routine this key ports. Jellyfin runs a routine only
        // while its id is missing from `__EFMigrationsHistory`, and on an
        // adopted 12.2 database it is there: the routine ran and Jellyfin's
        // later scans re-derived the scores it cleared (an unrated episode's
        // is its series'). Re-running it would clear them until our next scan.
        const JELLYFIN_ROUTINE: &str = "20260915120000_MigrateRatingLevels";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        // PostgreSQL does not need it either: a new database has no score an
        // earlier version wrote, and a copied one comes from a server that ran it.
        if self.db.backend() == sql::Backend::Postgres
            || self.db.jellyfin_migration_applied(JELLYFIN_ROUTINE).await?
        {
            self.mark_repair_done(META_KEY).await?;
            return Ok(0);
        }
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let ratings: Vec<Option<String>> =
            sql::query_scalar(r#"SELECT DISTINCT "OfficialRating" FROM "BaseItems""#)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
        let mut updated: u64 = 0;
        for rating in ratings {
            let result = match rating.as_deref().filter(|r| !r.is_empty()) {
                None => sql::query(
                    r#"UPDATE "BaseItems"
                       SET "InheritedParentalRatingValue" = NULL,
                           "InheritedParentalRatingSubValue" = NULL
                       WHERE "OfficialRating" IS NULL OR "OfficialRating" = ''"#,
                )
                .execute(&mut *tx)
                .await
                .map_err(db_err)?,
                Some(rating) => {
                    let score = localization.get_rating_score(rating, None);
                    sql::query(
                        r#"UPDATE "BaseItems"
                           SET "InheritedParentalRatingValue" = ?2,
                               "InheritedParentalRatingSubValue" = ?3
                           WHERE "OfficialRating" = ?1"#,
                    )
                    .bind(rating)
                    .bind(score.map(|s| i64::from(s.score)))
                    .bind(score.and_then(|s| s.sub_score).map(i64::from))
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?
                }
            };
            updated += result.rows_affected();
        }
        Self::mark_repair_done_in(&mut tx, META_KEY).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(updated)
    }

    /// One-shot startup pass: recomputes every `Series`' `PresentationUniqueKey`
    /// under 12.0's rule ([`crate::kinds::series_presentation_unique_key`]) —
    /// Jellyfin 12.0's `RecomputeSeriesPresentationKey` routine
    /// (`Jellyfin.Server/Migrations/Routines/20260821120000_RecomputeSeriesPresentationKey.cs`),
    /// recorded in `FerrofinMeta` so later boots skip it.
    ///
    /// Why keys move: 12.0 falls back to `series-{name}` when grouping is on
    /// and the series has no provider id (10.11 kept the own id), and ORDERS
    /// the library-folder ids before joining them. For every series the new
    /// key is computed from its own name, provider ids, resolved metadata
    /// language and collection folders ([`series_key_scope`] over `folders`);
    /// when it differs the series row is updated and every row whose
    /// `SeriesId` is the series is re-pointed (scoped by `SeriesId`,
    /// deliberately not by the old key, which several libraries can share).
    /// Then every `Season` with an `IndexNumber` whose series was processed
    /// gets `{series key}-{index:000}`. Returns the rows changed.
    ///
    /// # Errors
    ///
    /// Returns a [`ServiceError`] when a query or the transaction fails; the
    /// marker is written inside the transaction, so a failure retries on the
    /// next boot.
    pub async fn repair_series_presentation_keys(
        &self,
        folders: &[ferrofin_model::entities_media::VirtualFolderInfo],
        default_metadata_language: &str,
    ) -> Result<u64, ServiceError> {
        const META_KEY: &str = "series_presentation_keys_v12";
        if self.repair_done(META_KEY).await? {
            return Ok(0);
        }
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        #[allow(clippy::type_complexity)]
        let series: Vec<(
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = sql::query_as(
            r#"SELECT "Id", "Name", "Path", "TopParentId", "PreferredMetadataLanguage",
                      "PresentationUniqueKey"
               FROM "BaseItems" WHERE "Type" = ?1"#,
        )
        .bind(stored_type_name(BaseItemKind::Series).unwrap_or_default())
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let ids: Vec<Uuid> = series
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.0).ok())
            .collect();
        let provider_ids = provider_id_sets(&mut tx, &ids).await?;
        let mut updated: u64 = 0;
        // Every processed series, changed or not — a season whose own key went
        // stale under an unchanged series key is repaired too (upstream fills
        // `newSeriesKeys` before the equality check).
        let mut new_keys: std::collections::HashMap<String, String> =
            std::collections::HashMap::with_capacity(series.len());
        for (id, name, path, top_parent_id, own_language, stored_key) in series {
            let Ok(uuid) = Uuid::parse_str(&id) else {
                continue;
            };
            let scope = series_key_scope(
                folders,
                default_metadata_language,
                top_parent_id.as_deref(),
                path.as_deref(),
                own_language.as_deref(),
            );
            let key = crate::kinds::series_presentation_unique_key(
                uuid,
                scope.enable_automatic_series_grouping,
                name.as_deref(),
                provider_ids.get(&uuid).map_or(&[][..], Vec::as_slice),
                scope.preferred_metadata_language.as_deref(),
                &scope.collection_folder_ids,
            );
            new_keys.insert(id.clone(), key.clone());
            if stored_key.as_deref() == Some(key.as_str()) {
                continue;
            }
            sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?2 WHERE "Id" = ?1"#)
                .bind(&id)
                .bind(&key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            updated += 1;
            updated += sql::query(
                r#"UPDATE "BaseItems" SET "SeriesPresentationUniqueKey" = ?2 WHERE "SeriesId" = ?1"#,
            )
            .bind(&id)
            .bind(&key)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?
            .rows_affected();
        }
        updated += Self::recompute_season_keys(&mut tx, &new_keys, None).await?;
        Self::mark_repair_done_in(&mut tx, META_KEY).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(updated)
    }

    /// `RecomputeSeasonsAsync`: every `Season` with an `IndexNumber` whose
    /// `SeriesId` is in `series_keys` gets `{series key}-{index:000}`
    /// (`Season.CreatePresentationUniqueKey`) when it does not already carry
    /// it. A season without an index number keeps the base key, which carries
    /// no series key at all. Returns the rows changed.
    ///
    /// `only_series` narrows the season read to one series' rows (the
    /// scan-time re-point, once per refreshed series); the boot repair passes
    /// `None` and reads every season once.
    async fn recompute_season_keys(
        tx: &mut sql::Tx<'_>,
        series_keys: &std::collections::HashMap<String, String>,
        only_series: Option<&str>,
    ) -> Result<u64, ServiceError> {
        let seasons: Vec<SeasonKeyRow> = sql::query_as(
            r#"SELECT "Id", "SeriesId", "IndexNumber", "PresentationUniqueKey"
               FROM "BaseItems"
               WHERE "Type" = ?1 AND "IndexNumber" IS NOT NULL
                 AND (?2 IS NULL OR "SeriesId" = ?2)"#,
        )
        .bind(stored_type_name(BaseItemKind::Season).unwrap_or_default())
        .bind(only_series)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_err)?;
        let mut updated: u64 = 0;
        for (id, series_id, index, stored_key) in seasons {
            let Some((series_key, index)) = series_id
                .as_deref()
                .and_then(|sid| series_keys.get(sid))
                .zip(index)
            else {
                continue;
            };
            let key = crate::kinds::season_presentation_key(series_key, index);
            if stored_key.as_deref() == Some(key.as_str()) {
                continue;
            }
            sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?2 WHERE "Id" = ?1"#)
                .bind(&id)
                .bind(&key)
                .execute(&mut **tx)
                .await
                .map_err(db_err)?;
            updated += 1;
        }
        Ok(updated)
    }

    /// Records the one-shot repair `key` as done, inside the repair's own
    /// transaction so a failed pass retries on the next boot.
    async fn mark_repair_done_in(tx: &mut sql::Tx<'_>, key: &str) -> Result<(), ServiceError> {
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, '1')
               ON CONFLICT("Key") DO UPDATE SET "Value" = '1'"#,
        )
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Upserts a single item row (`INSERT … ON CONFLICT("Id") DO UPDATE`) using
    /// `sql` — [`UPSERT_SQL`] for a full-row replace, [`scan_upsert_sql`] for
    /// the library scan's ownership-respecting variant. Both bind the same
    /// columns in the same order: [`written_columns`]'s, then the save time.
    ///
    /// The scan's variants also bind `?74`, whether the row's
    /// `DateModified` follows the save
    /// ([`crate::item_data::date_modified_follows_save`]: a directory's,
    /// which clears a stored one (D2), or a path-less item's); `scan` says
    /// which statement `sql` is.
    ///
    /// A playlist's save also rewrites the `OwnerUserId` / `OpenAccess` /
    /// `Shares` keys of its `Data` from the permission tables when those hold
    /// its permissions, in the same writer transaction
    /// ([`crate::item_data::sync_saved_playlist_in`]): the
    /// row the caller saves was read earlier, and its copy of those keys must
    /// not undo, in `Data`, a share change committed since (`Data` stays an
    /// exact copy of the tables, [`crate::item_data`]). A scan's save of a
    /// playlist without a `FerrofinPlaylists` row first imports one from the
    /// `Data` it wrote ([`crate::item_data::import_playlist_meta_if_missing_in`]).
    ///
    /// The `Path` is written through `ReverseVirtualPath`, as upstream's
    /// mapper writes every saved path (`BaseItemMapper.Map` →
    /// `GetPathToSave`): a path in this server's data or internal metadata
    /// directory is stored as `%AppDataPath%/…` or `%MetadataPath%/…`, and
    /// every read expands it back.
    async fn upsert_item(
        &self,
        item: &BaseItemEntity,
        sql: &'static str,
        scan: bool,
    ) -> Result<(), ServiceError> {
        let mut query = sql::query(sql);
        for (name, value) in written_columns(item) {
            let value = match (name, value) {
                ("Path", Column::Text(Some(path))) => {
                    Column::Text(Some(self.virtual_paths.reverse(&path)))
                }
                (_, value) => value,
            };
            query = match value {
                Column::Text(v) => query.bind(v),
                Column::Int(v) => query.bind(v),
                Column::Real(v) => query.bind(v),
                Column::Bool(v) => query.bind(v),
            };
        }
        query = query.bind(datetime_to_db(chrono::Utc::now()));
        if scan {
            query = query.bind(crate::item_data::date_modified_follows_save(item));
        }
        let playlist = Uuid::parse_str(&item.id).ok().filter(|_| {
            crate::item_type_lookup::kind_from_type_name(&item.type_)
                == Some(BaseItemKind::Playlist)
        });
        if let Some(playlist) = playlist {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            query
                .execute(&mut *tx)
                .await
                .map_err(|e| not_saved(item, e))?;
            if scan {
                // `PlaylistResolver`'s playlist is saved with its owner and
                // open access, so a scanned one is never without the row
                // that holds them: a missing row reads as a legacy playlist
                // every caller owns. A row already there is kept.
                crate::item_data::import_playlist_meta_if_missing_in(&mut tx, playlist).await?;
            }
            crate::item_data::sync_saved_playlist_in(&mut tx, playlist).await?;
            tx.commit().await.map_err(db_err)?;
        } else {
            query
                .execute(self.db.writer())
                .await
                .map_err(|e| not_saved(item, e))?;
        }
        note_written(
            &self.db,
            std::slice::from_ref(&item.id),
            in_library_set(item),
        );
        if scan {
            self.push_name_to_children(item).await?;
        }
        Ok(())
    }

    /// `BeforeSaveInternal` names an episode or a season after its parents
    /// (`FindSeriesName()`, `FindSeasonName()`), and upstream's library scan
    /// saves every child, so a renamed series' children take its name on the
    /// next scan. A Ferrofin scan leaves unchanged children alone (the scan
    /// names the ones it refreshes, `sync_series_name`/`sync_season_name`),
    /// so a saved series (season) writes its STORED name — a locked one's
    /// included — onto its seasons and episodes (episodes) here, stamping
    /// `DateLastSaved` so clients see the change. Like upstream's
    /// `BeforeSaveInternal`, a child's own lock does not keep a custom
    /// series (season) name.
    async fn push_name_to_children(&self, item: &BaseItemEntity) -> Result<(), ServiceError> {
        let sql = match crate::item_type_lookup::kind_from_type_name(&item.type_) {
            Some(BaseItemKind::Series) => CHILD_SERIES_NAME_SQL,
            Some(BaseItemKind::Season) => CHILD_SEASON_NAME_SQL,
            _ => return Ok(()),
        };
        sql::query(sql)
            .bind(datetime_to_db(chrono::Utc::now()))
            .bind(&item.id)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }
}

/// The failed save of `item`, by its id and, as a new item has no row to look
/// that up in, by the last two names of its path (a whole path can be 4 kB
/// long). By its name where it has no path or a URL, which can carry a token.
fn not_saved(item: &BaseItemEntity, source: sqlx::Error) -> ServiceError {
    use std::path::{Path, PathBuf};
    let file = item
        .path
        .as_deref()
        .filter(|path| !path.is_empty() && crate::media_info_resolver::is_file_protocol(path))
        .map(|path| {
            let names: Vec<_> = Path::new(path).components().rev().take(2).collect();
            names.iter().rev().collect::<PathBuf>()
        });
    let named = file
        .as_deref()
        .map(Path::to_string_lossy)
        .or_else(|| item.name.as_deref().map(Into::into))
        .unwrap_or_default();
    let item = format!("{} ({named})", item.id);
    ferrofin_db::DbError::ItemNotSaved { item, source }.into()
}

/// [`FerrofinItemPersistenceService::push_name_to_children`] for a series:
/// its seasons and episodes (the only rows with a `SeriesId`), through
/// `IX_BaseItems_SeriesId`.
const CHILD_SERIES_NAME_SQL: &str = r#"UPDATE "BaseItems" SET "SeriesName" = parent."Name", "DateLastSaved" = ?1
    FROM "BaseItems" AS parent
    WHERE parent."Id" = ?2 AND "BaseItems"."SeriesId" = ?2
      AND nullif(parent."Name", '') IS NOT NULL
      AND "BaseItems"."SeriesName" IS NOT parent."Name""#;

/// [`FerrofinItemPersistenceService::push_name_to_children`] for a season:
/// its episodes, through `IX_BaseItems_SeasonId`.
const CHILD_SEASON_NAME_SQL: &str = r#"UPDATE "BaseItems" SET "SeasonName" = parent."Name", "DateLastSaved" = ?1
    FROM "BaseItems" AS parent
    WHERE parent."Id" = ?2 AND "BaseItems"."SeasonId" = ?2
      AND nullif(parent."Name", '') IS NOT NULL
      AND "BaseItems"."SeasonName" IS NOT parent."Name""#;

/// One `BaseItems` column value as [`FerrofinItemPersistenceService`] binds
/// it: dates already in [`datetime_to_db`]'s text form, so two values compare
/// equal exactly when the stored text would.
#[derive(Debug, Clone, PartialEq)]
enum Column {
    Text(Option<String>),
    Int(Option<i64>),
    Real(Option<f64>),
    Bool(bool),
}

/// The column values the upsert binds for `item`, in [`UPSERT_SQL`]'s
/// column (= bind) order (an update writes the save time into
/// `DateLastSaved` instead of this value). The write-time derivations are
/// applied here, so this is exactly what reaches the table.
fn written_columns(item: &BaseItemEntity) -> Vec<(&'static str, Column)> {
    // C# `SaveItem` always stamps `CleanName = GetCleanValue(item.Name)` at
    // write time (no caller pre-computes it); deriving here keeps every
    // saved item matchable by the search filter, which queries `CleanName`.
    let clean_name = item
        .name
        .as_deref()
        .filter(|n| !n.is_empty())
        .map(crate::text_util::get_clean_value);
    let presentation_unique_key = derive_presentation_key(item);
    // Same reasoning for `SortName`, and it is why this belongs here rather
    // than at each call site. In C# `SortName` is not a field a caller can
    // forget: `BaseItem.SortName` is a lazy property that resolves to
    // `GetSortName(ForcedSortName, EnableAlphaNumericSorting, config)` or
    // `CreateSortName()` on first read, so `SaveItems` can never persist a
    // null. Modelled as a plain `Option` on the entity, every construction
    // site *could* forget — and several did, leaving 7,191 of 9,865 rows
    // with `SortName IS NULL`. That is not merely an unsorted list:
    // `nameStartsWith` filters `lower(SortName)` (faithfully to C#
    // `ApplyNameFilters`), so a NULL row matches nothing and the A-Z picker
    // returned `TotalRecordCount: 0` for types that had hundreds of rows.
    //
    // A caller-supplied value always wins — that is what carries the
    // per-kind `CreateSortName` overrides (episode/season) the scanner
    // computes, which drive the client's play queue.
    //
    // Both fallbacks go through the kind-aware helpers in `kinds`, not
    // `create_sort_name` / `forced_sort_key` directly, because `GetSortName`
    // has a per-kind branch: `Person` overrides `EnableAlphaNumericSorting
    // => false` and keeps its name — or its forced sort name — verbatim.
    // Deriving the generic key for a `Person` here lower-cased rows the
    // people repository had written correctly.
    let sort_name = item
        .sort_name
        .clone()
        .or_else(|| crate::kinds::fallback_sort_name(item));
    columns_of(item, clean_name, presentation_unique_key, sort_name)
}

/// `item`'s columns with the three derived ones given, in [`UPSERT_SQL`]'s
/// order.
///
/// A column the item has no value for gets the one upstream's mapper writes
/// (`BaseItemMapper.Map`, v12.4 `BaseItemMapper.cs:306-414`, which writes
/// every column from the item's properties): the zero GUID for `ChannelId`,
/// for `SeriesId` on the `IHasSeries` kinds and for an episode's `SeasonId`;
/// `''` for the joined `Genres`, `Studios`, `Tags` and `ProductionLocations`;
/// `0` for `Width` and `Height`; `Unknown` for `MediaType`; and
/// `GetBlockUnratedType()` for `UnratedType`. A stored row's absent value gets
/// the same default here, so an old NULL, a stored default and an absent value
/// all compare equal (a row reads the zero GUIDs and empty lists back as
/// `None`, `ferrofin_db::entities::unset`).
#[allow(clippy::too_many_lines)] // one entry per `BaseItems` column
fn columns_of(
    item: &BaseItemEntity,
    clean_name: Option<String>,
    presentation_unique_key: Option<String>,
    sort_name: Option<String>,
) -> Vec<(&'static str, Column)> {
    use Column::{Bool, Int, Real, Text};
    use ferrofin_db::entities::unset::NIL_GUID;
    let kind = crate::item_type_lookup::kind_from_type_name(&item.type_);
    let has_series = kind.is_some_and(|kind| {
        matches!(
            kind,
            BaseItemKind::AudioBook
                | BaseItemKind::Book
                | BaseItemKind::Episode
                | BaseItemKind::Season
        )
    });
    let nil_unless = |v: &Option<String>, applies: bool| {
        Text(v.clone().or_else(|| applies.then(|| NIL_GUID.to_owned())))
    };
    let list = |v: &Option<String>| Text(Some(v.clone().unwrap_or_default()));
    let size = |v: Option<i64>| Int(Some(v.unwrap_or(0)));
    let channel = item
        .channel_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| !id.is_nil());
    let unrated_type = item.unrated_type.clone().unwrap_or_else(|| {
        crate::kinds::unrated_item(kind.unwrap_or(BaseItemKind::Folder), channel)
            .json_name()
            .into_owned()
    });
    let text = |v: &Option<String>| Text(v.clone());
    // The backstop for the `BaseItem` setters' `FiniteOrNull`: whatever
    // built the entity, a NaN or infinite rating or gain is written as no
    // value (SQLite would keep an infinity).
    let real = |v: Option<f64>| Real(ferrofin_util::finite::finite_or_none(v));
    let date = |v: Option<chrono::DateTime<chrono::Utc>>| Text(opt_datetime_to_db(v));
    vec![
        ("Id", Text(Some(item.id.clone()))),
        ("Album", text(&item.album)),
        ("AlbumArtists", text(&item.album_artists)),
        ("Artists", text(&item.artists)),
        ("Audio", Int(item.audio.map(i64::from))),
        ("ChannelId", nil_unless(&item.channel_id, true)),
        ("CleanName", Text(clean_name)),
        ("CommunityRating", real(item.community_rating)),
        ("CriticRating", real(item.critic_rating)),
        ("CustomRating", text(&item.custom_rating)),
        ("Data", text(&item.data)),
        ("DateCreated", date(item.date_created)),
        ("DateLastMediaAdded", date(item.date_last_media_added)),
        ("DateLastRefreshed", date(item.date_last_refreshed)),
        // The value an INSERT stores; an update binds the save time instead
        // (`?73`).
        ("DateLastSaved", date(item.date_last_saved)),
        ("DateModified", date(item.date_modified)),
        ("EndDate", date(item.end_date)),
        ("EpisodeTitle", text(&item.episode_title)),
        ("ExternalId", text(&item.external_id)),
        ("ExternalSeriesId", text(&item.external_series_id)),
        ("ExternalServiceId", text(&item.external_service_id)),
        ("ExtraType", Int(item.extra_type.map(i64::from))),
        ("ForcedSortName", text(&item.forced_sort_name)),
        ("Genres", list(&item.genres)),
        ("Height", size(item.height)),
        ("IndexNumber", Int(item.index_number)),
        (
            "InheritedParentalRatingSubValue",
            Int(item.inherited_parental_rating_sub_value),
        ),
        (
            "InheritedParentalRatingValue",
            Int(item.inherited_parental_rating_value),
        ),
        ("IsFolder", Bool(item.is_folder)),
        ("IsInMixedFolder", Bool(item.is_in_mixed_folder)),
        ("IsLocked", Bool(item.is_locked)),
        ("IsMovie", Bool(item.is_movie)),
        ("IsRepeat", Bool(item.is_repeat)),
        ("IsSeries", Bool(item.is_series)),
        ("IsVirtualItem", Bool(item.is_virtual_item)),
        ("LUFS", real(item.lufs)),
        (
            "MediaType",
            Text(Some(
                item.media_type
                    .clone()
                    .unwrap_or_else(|| "Unknown".to_owned()),
            )),
        ),
        ("Name", text(&item.name)),
        ("NormalizationGain", real(item.normalization_gain)),
        ("OfficialRating", text(&item.official_rating)),
        ("OriginalLanguage", text(&item.original_language)),
        ("OriginalTitle", text(&item.original_title)),
        ("Overview", text(&item.overview)),
        ("OwnerId", text(&item.owner_id)),
        ("ParentId", text(&item.parent_id)),
        ("ParentIndexNumber", Int(item.parent_index_number)),
        ("Path", text(&item.path)),
        (
            "PreferredMetadataCountryCode",
            text(&item.preferred_metadata_country_code),
        ),
        (
            "PreferredMetadataLanguage",
            text(&item.preferred_metadata_language),
        ),
        ("PremiereDate", date(item.premiere_date)),
        ("PresentationUniqueKey", Text(presentation_unique_key)),
        ("PrimaryVersionId", text(&item.primary_version_id)),
        ("ProductionLocations", list(&item.production_locations)),
        ("ProductionYear", Int(item.production_year)),
        ("RunTimeTicks", Int(item.run_time_ticks)),
        (
            "SeasonId",
            nil_unless(&item.season_id, kind == Some(BaseItemKind::Episode)),
        ),
        ("SeasonName", text(&item.season_name)),
        ("SeriesId", nil_unless(&item.series_id, has_series)),
        ("SeriesName", text(&item.series_name)),
        (
            "SeriesPresentationUniqueKey",
            text(&item.series_presentation_unique_key),
        ),
        ("ShowId", text(&item.show_id)),
        ("Size", Int(item.size)),
        ("SortName", Text(sort_name)),
        ("StartDate", date(item.start_date)),
        ("Studios", list(&item.studios)),
        ("Tagline", text(&item.tagline)),
        ("Tags", list(&item.tags)),
        ("TopParentId", text(&item.top_parent_id)),
        ("TotalBitrate", Int(item.total_bitrate)),
        ("Type", Text(Some(item.type_.clone()))),
        ("UnratedType", Text(Some(unrated_type))),
        ("Width", size(item.width)),
    ]
}

/// Whether the library scan's save of `saved` over the row it read back as
/// `stored` would change any column other than `DateLastSaved` — the
/// "something changed" test of the scan's save rule for the row itself.
///
/// It evaluates [`scan_upsert_sql`]'s `SET` clause in Rust over the values
/// the upsert would bind ([`written_columns`], with the write-time
/// derivations) against the stored ones (as stored, no derivation):
/// `PrimaryVersionId` is never written, `DateCreated` only fills a gap,
/// `IsLocked` only rises, the never-cleared columns keep the stored value
/// over a `NULL`, and a locked row keeps its user-owned columns (its `Data`
/// taking only the resolver's video fields and the probe's keys,
/// [`locked_data_sql`]). With `writes_date_created` it evaluates
/// [`scan_upsert_date_created_sql`] instead, whose `DateCreated` is never
/// cleared but otherwise written.
pub(crate) fn scan_save_changes_row(
    saved: &BaseItemEntity,
    stored: &BaseItemEntity,
    writes_date_created: bool,
) -> bool {
    let incoming = written_columns(saved);
    let current = columns_of(
        stored,
        stored.clean_name.clone(),
        stored.presentation_unique_key.clone(),
        stored.sort_name.clone(),
    );
    let is_null = |v: &Column| {
        matches!(
            v,
            Column::Text(None) | Column::Int(None) | Column::Real(None)
        )
    };
    incoming
        .iter()
        .zip(&current)
        .any(|((name, new), (_, old))| {
            let result = match *name {
                // The save stamps it; that is not a change of the item.
                "DateLastSaved" | "PrimaryVersionId" => old,
                "DateCreated" if writes_date_created && is_null(new) => old,
                "DateCreated" if !writes_date_created && !is_null(old) => old,
                "IsLocked" => {
                    if stored.is_locked {
                        old
                    } else {
                        new
                    }
                }
                // A directory has none (D2): an older scan's stamp goes —
                // a folder's, or a disc rip's (a `Video`, not a folder,
                // whose path is the rip's directory). A path-less item's
                // (a season with no folder) is the one it was created with
                // (`Folder.AddChild`), which the saved row carries over.
                "DateModified" if crate::item_data::date_modified_follows_save(saved) => new,
                col if SCAN_NEVER_CLEARED_COLUMNS.contains(&col) && is_null(new) => old,
                // `locked_data_sql`: only the resolver's video fields and
                // the probe's keys move.
                "Data" if stored.is_locked => {
                    return crate::item_data::with_locked_scan_fields(
                        stored.data.as_deref(),
                        saved.data.as_deref(),
                    )
                    .is_some();
                }
                "Name" | "CleanName" | "SortName"
                    if saved.owner_id.is_some() && saved.extra_type.is_some() =>
                {
                    new
                }
                col if stored.is_locked && LOCKED_PRESERVED_COLUMNS.contains(&col) => old,
                _ => new,
            };
            result != old
        })
}

/// An identity repair knows the survivor. Move history directly, translating
/// its GUID key, and preserve any state already recorded for that user there.
pub(crate) async fn move_user_data(
    tx: &mut sql::Conn<'_>,
    old: &str,
    new: &str,
) -> Result<(), ServiceError> {
    if old == new {
        return Ok(());
    }
    sql::query(
        r#"WITH incoming AS MATERIALIZED (
            SELECT * FROM "UserData" old WHERE "ItemId" = ?1
            AND NOT EXISTS (SELECT 1 FROM "UserData" current
                WHERE current."ItemId" = ?2 AND current."UserId" = old."UserId")
        )
        INSERT INTO "UserData" (
            "ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
            "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks",
            "Played", "Rating", "RetentionDate", "SubtitleStreamIndex")
        SELECT ?2, "UserId", CASE WHEN "CustomDataKey" = lower(?1) THEN lower(?2)
                                 ELSE "CustomDataKey" END,
            "AudioStreamIndex", "IsFavorite", "LastPlayedDate", "Likes", "PlayCount",
            "PlaybackPositionTicks", "Played", "Rating", NULL, "SubtitleStreamIndex"
        FROM incoming WHERE true
        ON CONFLICT("ItemId", "UserId", "CustomDataKey") DO NOTHING"#,
    )
    .bind(old)
    .bind(new)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    sql::query(r#"DELETE FROM "UserData" WHERE "ItemId" = ?1"#)
        .bind(old)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Person cleanup uses the same retention-aware deletion as media pruning.
pub(crate) async fn remove_person_items(
    db: &Database,
    ids: &[Uuid],
) -> Result<usize, ServiceError> {
    // A service of its own, so not the playlist edits' lock: a person is never a playlist entry.
    Ok(FerrofinItemPersistenceService::new(db.clone())
        .delete_items(ids)
        .await?
        .len())
}

/// Preserve history before any member of a deletion set can cascade away.
/// The caller owns the transaction covering both detachment and deletion.
pub(crate) async fn detach_user_data(
    tx: &mut sql::Conn<'_>,
    ids: &[String],
) -> Result<(), ServiceError> {
    if ids.is_empty() {
        return Ok(());
    }
    let retained_at = datetime_to_db(chrono::Utc::now());
    crate::user_data_retention_repository::capture(tx, ids, &retained_at).await?;
    // Bind the entire deletion set as one JSON array, so ranking is global
    // even when the BaseItems deletion itself crosses SQL bind chunks.
    let ids = serde_json::to_string(ids).map_err(|e| ServiceError::Backend(e.to_string()))?;
    sql::query(
        r#"WITH ranked AS (
            SELECT *, ROW_NUMBER() OVER (
                PARTITION BY "UserId", "CustomDataKey"
                ORDER BY "LastPlayedDate" DESC, "PlayCount" DESC, "ItemId" ASC
            ) AS priority
            FROM "UserData"
            WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND "ItemId" <> ?2
        )
        INSERT INTO "UserData" (
            "ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
            "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks",
            "Played", "Rating", "RetentionDate", "SubtitleStreamIndex")
        SELECT ?2, "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
            "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks",
            "Played", "Rating", ?3, "SubtitleStreamIndex"
        FROM ranked WHERE priority = 1
        ON CONFLICT("ItemId", "UserId", "CustomDataKey") DO UPDATE SET
            "AudioStreamIndex" = excluded."AudioStreamIndex",
            "IsFavorite" = excluded."IsFavorite",
            "LastPlayedDate" = excluded."LastPlayedDate",
            "Likes" = excluded."Likes",
            "PlayCount" = excluded."PlayCount",
            "PlaybackPositionTicks" = excluded."PlaybackPositionTicks",
            "Played" = excluded."Played",
            "Rating" = excluded."Rating",
            "RetentionDate" = excluded."RetentionDate",
            "SubtitleStreamIndex" = excluded."SubtitleStreamIndex""#,
    )
    .bind(&ids)
    .bind(PLACEHOLDER_ID)
    .bind(retained_at)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    // Incoming history replaces an older detached copy, just as upstream.
    sql::query(
        r#"DELETE FROM "UserData"
           WHERE "ItemId" IN (SELECT value FROM json_each(?1)) AND "ItemId" <> ?2"#,
    )
    .bind(&ids)
    .bind(PLACEHOLDER_ID)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Restore a coherent snapshot under every current key, as SaveUserData does.
/// Existing destination state for a user wins as a whole (including explicit
/// unplayed/unfavorite changes); retained rows must never overwrite it.
async fn reattach_user_data_keys(
    tx: &mut sql::Conn<'_>,
    item_id: &str,
    keys: &[String],
    retention_keys: &[String],
) -> Result<(), ServiceError> {
    crate::user_data_retention_repository::recover(tx, item_id, keys, retention_keys).await?;
    let keys = serde_json::to_string(keys).map_err(|e| ServiceError::Backend(e.to_string()))?;
    // Legacy rows lack source/provider provenance. Only an exact GUID is a
    // safe automatic match. Never guess the type behind a bare provider key.
    let users: Vec<String> = sql::query_scalar(
        r#"SELECT DISTINCT "UserId" FROM "UserData" ud WHERE "ItemId" = ?1
        AND "CustomDataKey" = lower(?2)
        AND NOT EXISTS (SELECT 1 FROM "UserData" current
            WHERE current."ItemId" = ?3 AND current."UserId" = ud."UserId")
        AND NOT EXISTS (SELECT 1 FROM "FerrofinUserDataRetentionSnapshots" s
            JOIN "FerrofinUserDataRetentionKeys" k USING ("SnapshotId")
            WHERE s."UserId" = ud."UserId" AND k."Kind" = 'mirror'
            AND k."Key" = ud."CustomDataKey")"#,
    )
    .bind(PLACEHOLDER_ID)
    .bind(item_id)
    .bind(item_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    if users.is_empty() {
        return Ok(());
    }
    let users = serde_json::to_string(&users).map_err(|e| ServiceError::Backend(e.to_string()))?;
    sql::query(
        r#"WITH retained AS MATERIALIZED (
            SELECT * FROM "UserData" WHERE "ItemId" = ?3
            AND "CustomDataKey" = lower(?2)
            AND "UserId" IN (SELECT value FROM json_each(?4))
        )
        INSERT INTO "UserData" (
            "ItemId", "UserId", "CustomDataKey", "AudioStreamIndex", "IsFavorite",
            "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks",
            "Played", "Rating", "RetentionDate", "SubtitleStreamIndex")
        SELECT ?2, retained."UserId", keys.value, "AudioStreamIndex", "IsFavorite",
            "LastPlayedDate", "Likes", "PlayCount", "PlaybackPositionTicks",
            "Played", "Rating", NULL, "SubtitleStreamIndex"
        FROM retained CROSS JOIN json_each(?1) keys WHERE true
        ON CONFLICT("ItemId", "UserId", "CustomDataKey") DO NOTHING"#,
    )
    .bind(&keys)
    .bind(item_id)
    .bind(PLACEHOLDER_ID)
    .bind(&users)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    // Consume only recovered users; skipped users and unmatched keys remain
    // available for another matching destination until retention expires.
    sql::query(
        r#"DELETE FROM "UserData" AS ud WHERE "ItemId" = ?1
           AND "CustomDataKey" = lower(?2)
           AND "UserId" IN (SELECT value FROM json_each(?3))
           AND NOT EXISTS (SELECT 1 FROM "FerrofinUserDataRetentionSnapshots" s
               JOIN "FerrofinUserDataRetentionKeys" k USING ("SnapshotId")
               WHERE s."UserId" = ud."UserId" AND k."Kind" = 'mirror'
               AND k."Key" = ud."CustomDataKey")"#,
    )
    .bind(PLACEHOLDER_ID)
    .bind(item_id)
    .bind(&users)
    .execute(&mut *tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

#[async_trait]
impl ItemPersistenceService for FerrofinItemPersistenceService {
    fn indexed_text_limit(&self) -> Option<usize> {
        self.db.backend().indexed_text_limit()
    }

    async fn delete_items(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        // Upstream's `ItemPersistenceService.DeleteItem`
        // (`ItemPersistenceService.cs:51-157`): the whole closure — the
        // items, their `ParentId` descendants and the extras they own
        // (`OwnerId`), to a fixed point — in one transaction.
        let given: Vec<String> = ids
            .iter()
            .map(|id| guid_to_db(*id))
            .filter(|id| id != PLACEHOLDER_ID)
            .collect();
        if given.is_empty() {
            return Ok(Vec::new());
        }
        let _edits = self.playlist_entry_edits.lock().await;
        // It reads the closure before it writes, so it takes the write lock
        // first: a deferred transaction's upgrade fails at once, whatever the
        // busy timeout, with SQLITE_BUSY while another connection (the previous
        // version during a rolling update) holds the lock, or
        // SQLITE_BUSY_SNAPSHOT when one committed since the read.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // Two BaseItems references have no `ON DELETE CASCADE`: an extra's
        // `OwnerId`, and `LinkedChildren` (the item as a playlist or
        // collection and as a member). The closure holds every row either
        // points at, and the links are cleared below, so nothing dangles at
        // commit; deferring the checks to it lets the rows go in any order.
        sql::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let closure: Vec<String> = deletion_closure_rows(&mut tx, &given).await?;
        detach_user_data(&mut tx, &closure).await?;
        // The persons the closure credits, read before the delete cascades
        // their credit rows away (upstream `:147`); those left with no credit
        // go after it (`:154`).
        let credited: Vec<String> = sql::query_scalar(CLOSURE_CREDITS_SQL)
            .bind(
                serde_json::to_string(&closure)
                    .map_err(|e| ServiceError::Backend(e.to_string()))?,
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        // A playlist or collection that loses a member needs no `Data`
        // re-sync: 12.0 keeps membership out of `Data` (`[JsonIgnore]`), and
        // the playlist keys it does hold are not changed by a delete.
        for chunk in closure.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let ids = ferrofin_db::numbered_placeholders(1..=chunk.len());
            for sql in [
                format!(r#"DELETE FROM "LinkedChildren" WHERE "ParentId" IN ({ids})"#),
                format!(r#"DELETE FROM "LinkedChildren" WHERE "ChildId" IN ({ids})"#),
                // No foreign key from these four reaches `BaseItems`, so
                // nothing cascades: upstream deletes them with the rows
                // (`:142-143`, `:151`, `:155`), and a segment provider's scan
                // must not find the segments published.
                format!(r#"DELETE FROM "CustomItemDisplayPreferences" WHERE "ItemId" IN ({ids})"#),
                format!(r#"DELETE FROM "ItemDisplayPreferences" WHERE "ItemId" IN ({ids})"#),
                format!(r#"DELETE FROM "MediaSegments" WHERE "ItemId" IN ({ids})"#),
                format!(r#"DELETE FROM "TrickplayInfos" WHERE "ItemId" IN ({ids})"#),
            ] {
                let mut query = sql::query(sql::AssertSqlSafe(sql.as_str()));
                for id in chunk {
                    query = query.bind(id);
                }
                query.execute(&mut *tx).await.map_err(db_err)?;
            }
        }
        // Deepest first: a row's descendants were found after it.
        for chunk in closure.rchunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = format!(
                r#"DELETE FROM "BaseItems" WHERE "Id" IN ({})"#,
                ferrofin_db::numbered_placeholders(1..=chunk.len())
            );
            let mut query = sql::query(sql::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(id);
            }
            query.execute(&mut *tx).await.map_err(db_err)?;
        }
        // The deleted rows' `ItemValuesMap` rows went with them (`ON DELETE
        // CASCADE`); the values nothing maps to any more go too.
        sql::query(PRUNE_ORPHAN_ITEM_VALUES_SQL)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        crate::people_repository::delete_credits_without_mapping(&mut tx, &credited).await?;
        tx.commit().await.map_err(db_err)?;
        note_written(&self.db, &closure, false);
        Ok(closure
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn deletion_closure(&self, ids: &[Uuid]) -> Result<Vec<BaseItemEntity>, ServiceError> {
        let given: Vec<String> = ids
            .iter()
            .map(|id| guid_to_db(*id))
            .filter(|id| id != PLACEHOLDER_ID)
            .collect();
        if given.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        let closure = deletion_closure_rows(&mut conn, &given).await?;
        let mut rows: HashMap<String, BaseItemEntity> = HashMap::with_capacity(closure.len());
        for chunk in closure.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = format!(
                r#"SELECT * FROM "BaseItems" WHERE "Id" IN ({})"#,
                ferrofin_db::numbered_placeholders(1..=chunk.len())
            );
            let mut query = sql::query_as::<BaseItemEntity>(sql::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(id);
            }
            for row in query.fetch_all(&mut conn).await.map_err(db_err)? {
                rows.insert(row.id.clone(), row);
            }
        }
        Ok(closure.iter().filter_map(|id| rows.remove(id)).collect())
    }

    async fn deletion_closure_ids(&self, ids: &[Uuid]) -> Result<Vec<Uuid>, ServiceError> {
        let given: Vec<String> = ids
            .iter()
            .map(|id| guid_to_db(*id))
            .filter(|id| id != PLACEHOLDER_ID)
            .collect();
        if given.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        Ok(deletion_closure_rows(&mut conn, &given)
            .await?
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn save_items(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError> {
        for item in items {
            self.upsert_item(item, UPSERT_SQL, false).await?;
        }
        // `ItemUpdated`. An item the caller also reported as ADDED is folded back
        // out of the updated bucket by the notifier, so a creation's
        // `report_item_added` still wins.
        if let Some(changed) = self.changed.get() {
            changed.record_updated(items);
        }
        Ok(())
    }

    /// Persists scanned items one bounded statement at a time (a short
    /// transaction only for a playlist row): a scan pass must not hold the
    /// database-wide writer lock across its whole walk, so a long scan cannot
    /// block lease/ownership heartbeats past their TTL.
    async fn save_scanned_items(&self, items: &[BaseItemEntity]) -> Result<(), ServiceError> {
        for item in items {
            self.upsert_item(item, scan_upsert_sql(), true).await?;
        }
        Ok(())
    }

    async fn save_scanned_items_with_date_created(
        &self,
        items: &[BaseItemEntity],
    ) -> Result<(), ServiceError> {
        for item in items {
            self.upsert_item(item, scan_upsert_date_created_sql(), true)
                .await?;
        }
        Ok(())
    }

    async fn set_primary_version_id(
        &self,
        item_id: Uuid,
        primary_version_id: Option<Uuid>,
    ) -> Result<(), ServiceError> {
        // C# `Video.SetPrimaryVersionId` also rewrites the presentation key,
        // and `Video.CreatePresentationUniqueKey` returns the PRIMARY's id when
        // there is one, else the item's own — both in the "N" (32 hex, no
        // hyphen) form. That shared key is what makes every copy of a film
        // count as one item in "similar", Next Up and the resume rows; leaving
        // it stale makes a merged group behave as separate titles.
        let presentation_key = primary_version_id
            .unwrap_or(item_id)
            .as_simple()
            .to_string();
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(
            r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?1, "PresentationUniqueKey" = ?2
               WHERE "Id" = ?3"#,
        )
        .bind(primary_version_id.map(guid_to_db))
        .bind(&presentation_key)
        .bind(guid_to_db(item_id))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // 12.0 keeps the version link in `LinkedChildren` too — that is what
        // `GetLocalAlternateVersionIds` / `GetLinkedAlternateVersions` read —
        // so the pointer and the row move together: linking is a merge
        // (`VideosController.MergeVersions` adds a `LinkedAlternateVersion`,
        // which the save writes as a type-3 row wherever the files are),
        // unlinking removes the item's version rows. Local (type-2) rows are
        // the scan's ([`ItemPersistenceService::sync_local_versions`]).
        sql::query(
            r#"DELETE FROM "LinkedChildren" WHERE "ChildId" = ?1 AND "ChildType" IN (2, 3)"#,
        )
        .bind(guid_to_db(item_id))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if let Some(primary) = primary_version_id {
            sql::query(
                r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
                   VALUES (?1,
                       (SELECT COALESCE(MAX("SortOrder"), -1) + 1
                        FROM "LinkedChildren" WHERE "ParentId" = ?1),
                       ?2, ?3)"#,
            )
            .bind(guid_to_db(primary))
            .bind(guid_to_db(item_id))
            .bind(LINKED_ALTERNATE_VERSION)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn copy_metadata_to_owned_videos(
        &self,
        owner_ids: &[Uuid],
        versions: bool,
        parts: bool,
    ) -> Result<usize, ServiceError> {
        copy_owned_video_metadata(self, owner_ids, (versions, parts)).await
    }

    async fn copy_owner_metadata_to_extras(
        &self,
        refreshes: &[ferrofin_traits::persistence::OwnerExtrasRefresh],
    ) -> Result<usize, ServiceError> {
        copy_extras_metadata(self, refreshes).await
    }

    async fn sync_local_versions(&self, groups: &[LocalVersionGroup]) -> Result<(), ServiceError> {
        if groups.is_empty() {
            return Ok(());
        }
        // Decided on a reader first, in batches, so groups that already
        // stand as the resolver left them — every one on a rescan — take no
        // writer lock and no read per group.
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        let decided = local_version_writes(&mut conn, groups)
            .await
            .map_err(db_err)?;
        drop(conn);
        for (group, writes) in groups.iter().zip(&decided) {
            for version in &writes.missing {
                tracing::warn!(
                    item_id = %group.primary,
                    version = %version,
                    "skipping a local alternate version that is not stored"
                );
            }
        }
        let pending: Vec<LocalVersionGroup> = groups
            .iter()
            .zip(&decided)
            .filter(|(_, writes)| !writes.is_empty())
            .map(|(group, _)| group.clone())
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // Decided again under the writer: a merge or a refresh may have
        // written between the read and here.
        let decided = local_version_writes(&mut tx, &pending)
            .await
            .map_err(db_err)?;
        // Releases first, so a demote decided from the same read is never
        // undone by one.
        for writes in &decided {
            for &version in &writes.release {
                point_version_at(&mut tx, version, None)
                    .await
                    .map_err(db_err)?;
            }
        }
        for (group, writes) in pending.iter().zip(&decided) {
            apply_local_version_writes(&mut tx, group.primary, writes)
                .await
                .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        for (group, writes) in pending.iter().zip(&decided) {
            tracing::debug!(
                item_id = %group.primary,
                rows = writes.rows.as_ref().map(Vec::len),
                demoted = writes.demote.len(),
                released = writes.release.len(),
                "synced local alternate versions"
            );
        }
        Ok(())
    }

    async fn sync_scanned_playlists(
        &self,
        playlists: &[ScannedPlaylist],
    ) -> Result<(), ServiceError> {
        for playlist in playlists {
            let id = guid_to_db(playlist.id);
            // Resolved on a reader, before the writer is taken: one lookup
            // per entry, and a long playlist must not hold the writer.
            let resolved = match &playlist.members {
                Some(members) => {
                    let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
                    let mut ids = Vec::with_capacity(members.len());
                    let mut missing = Vec::new();
                    for member in members {
                        let id = if member.not_found {
                            None
                        } else {
                            resolve_playlist_member(&mut conn, member, &self.virtual_paths)
                                .await
                                .map_err(db_err)?
                        };
                        match id {
                            Some(id) => ids.push(id),
                            // An `<ItemId>` that is no id names nothing.
                            None if member.path.is_none() && member.item_id.is_none() => {}
                            None => missing.push(MissingEntry {
                                path: member.path.clone(),
                                item_id: member.item_id,
                                after: last_index(&ids),
                            }),
                        }
                    }
                    Some((ids, missing))
                }
                None => None,
            };
            let _edits = self.playlist_entry_edits.lock().await;
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            // `PlaylistResolver` creates `new Playlist { OpenAccess = true }`:
            // `OwnerUserId` is `Guid.Empty` — a user no caller is, so nobody
            // owns it, everybody reads it — and `Shares` is empty. The scan's
            // save of the playlist already wrote it (`upsert_item`); this
            // covers one an older build saved without it. A row an adoption
            // imported, or an earlier scan wrote, is kept.
            sql::query(
                r#"INSERT INTO "FerrofinPlaylists" ("PlaylistId", "OwnerUserId", "OpenAccess")
                   VALUES (?1, ?2, 1) ON CONFLICT("PlaylistId") DO NOTHING"#,
            )
            .bind(&id)
            .bind(guid_to_db(Uuid::nil()))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            // A change whose `playlist.xml` is not written yet came after the
            // file was read: it stays (gl-2318).
            let outdated = !playlist.from_file
                && crate::item_data::stale_file_in(&mut tx, &id)
                    .await?
                    .is_some();
            let resolved = resolved.filter(|_| !outdated);
            // `PlaylistMetadataService.MergeData`'s shares, into the row the
            // playlist has by now.
            if let Some(shares) = playlist.shares.as_ref().filter(|_| !outdated) {
                crate::item_data::merge_playlist_shares_in(
                    &mut tx,
                    playlist.id,
                    shares,
                    playlist.replace,
                )
                .await?;
            }
            if let Some((ids, missing)) = resolved {
                let named: Vec<String> = ids.iter().copied().map(guid_to_db).collect();
                // `PlaylistItemsProvider` drops the entries it cannot find,
                // and with none left has no metadata: the stored members stay
                // as they are. A `playlist.xml` that reads has metadata
                // whatever its entries name.
                if !playlist.from_file || !ids.is_empty() {
                    let written = write_scanned_members(&mut tx, &id, ids, playlist.replace)
                        .await
                        .map_err(db_err)?;
                    if let Some(count) = written {
                        tracing::debug!(item_id = %playlist.id, members = count, "synced playlist members");
                    }
                    // A reader with metadata makes the refresh a
                    // `MetadataImport`, which upstream saves: the saved stamp
                    // settles the `playlist.xml` change monitor
                    // (`BaseXmlProvider.HasChanged` compares with it).
                    sql::query(r#"UPDATE "BaseItems" SET "DateLastSaved" = ?2 WHERE "Id" = ?1"#)
                        .bind(&id)
                        .bind(datetime_to_db(chrono::Utc::now()))
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                }
                let named: Vec<(i64, &str)> = (0..).zip(named.iter().map(String::as_str)).collect();
                missing_entries::keep_in(&mut tx, &id, missing, &named).await?;
            }
            tx.commit().await.map_err(db_err)?;
        }
        Ok(())
    }

    async fn missing_playlist_entries(
        &self,
        playlist: Uuid,
    ) -> Result<Vec<(usize, PlaylistMember)>, ServiceError> {
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        let Some((missing, members)) =
            missing_entries::read_in(&mut conn, &guid_to_db(playlist)).await?
        else {
            return Ok(Vec::new());
        };
        Ok(missing
            .into_iter()
            .map(|entry| {
                let member = PlaylistMember {
                    item_id: entry.item_id,
                    path: entry.path,
                    not_found: false,
                };
                (missing_entries::place(entry.after, &members), member)
            })
            .collect())
    }

    async fn add_missing_playlist_entries(
        &self,
        playlist: Uuid,
        found: &[(PlaylistMember, Option<String>)],
        saved: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, ServiceError> {
        // On a reader, as the entries of a file being read are.
        let mut items = std::collections::HashMap::new();
        {
            let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
            for (entry, path) in found {
                let member = PlaylistMember {
                    path: path.clone(),
                    ..entry.clone()
                };
                if let Some(item) = resolve_playlist_member(&mut conn, &member, &self.virtual_paths)
                    .await
                    .map_err(db_err)?
                {
                    items.insert((entry.path.as_deref(), entry.item_id), item);
                }
            }
        }
        if items.is_empty() {
            return Ok(false);
        }
        let id = guid_to_db(playlist);
        let _edits = self.playlist_entry_edits.lock().await;
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let Some((missing, members)) = missing_entries::read_in(&mut tx, &id).await? else {
            return Ok(false);
        };
        let mut stored = members.iter().filter_map(|(_, child, kind, _)| {
            Uuid::parse_str(child).ok().map(|child| (child, *kind))
        });
        let mut list: Vec<(Uuid, i32)> = Vec::with_capacity(members.len() + items.len());
        let (mut taken, mut left) = (0, Vec::new());
        for entry in missing {
            let place = missing_entries::place(entry.after, &members);
            list.extend(stored.by_ref().take(place - taken));
            taken = place;
            match items.get(&(entry.path.as_deref(), entry.item_id)) {
                Some(item) => list.push((*item, 0)),
                None => left.push(MissingEntry {
                    after: last_index(&list),
                    ..entry
                }),
            }
        }
        list.extend(stored);
        // The entry was taken out of the list of missing ones meanwhile.
        if list.len() == members.len() {
            return Ok(false);
        }
        replace_members(&mut tx, &id, &list).await.map_err(db_err)?;
        sql::query(
            r#"UPDATE "BaseItems" SET "DateLastSaved" = ?2
               WHERE "Id" = ?1 AND ("DateLastSaved" IS NULL OR "DateLastSaved" < ?2)"#,
        )
        .bind(&id)
        .bind(datetime_to_db(saved))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        missing_entries::store_in(&mut tx, &id, &left).await?;
        tx.commit().await.map_err(db_err)?;
        tracing::debug!(
            item_id = %playlist,
            added = list.len() - members.len(),
            missing = left.len(),
            "added playlist entries whose items are stored now"
        );
        Ok(true)
    }

    async fn playlist_ownership(
        &self,
        playlist: Uuid,
    ) -> Result<Option<ferrofin_traits::persistence::PlaylistOwnership>, ServiceError> {
        crate::item_data::playlist_ownership(&self.db, playlist).await
    }

    async fn merge_box_set_members(
        &self,
        box_set: Uuid,
        members: &[PlaylistMember],
    ) -> Result<bool, ServiceError> {
        // Resolved on a reader, before the writer is taken, as a playlist's
        // entries are. `ItemPersistenceService` keeps one entry per child of
        // any container but a playlist.
        let mut ids: Vec<Uuid> = Vec::with_capacity(members.len());
        {
            let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
            for member in members {
                if let Some(id) = resolve_playlist_member(&mut conn, member, &self.virtual_paths)
                    .await
                    .map_err(db_err)?
                    && !ids.contains(&id)
                {
                    ids.push(id);
                }
            }
        }
        // The stored members stay: a file naming none adds nothing.
        if ids.is_empty() {
            return Ok(false);
        }
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // As for a playlist: a change its file does not hold yet stays.
        let box_set = guid_to_db(box_set);
        if crate::item_data::stale_file_in(&mut tx, &box_set)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let written = write_scanned_members(&mut tx, &box_set, ids, false)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(written.is_some())
    }

    async fn provider_ids_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
        let mut map: std::collections::HashMap<Uuid, Vec<(String, String)>> =
            std::collections::HashMap::new();
        if item_ids.is_empty() {
            return Ok(map);
        }
        let stored: Vec<String> = item_ids.iter().copied().map(guid_to_db).collect();
        for (item_id, key, value) in self
            .db
            .provider_ids_for_items(&stored)
            .await
            .map_err(ServiceError::from)?
        {
            if let Ok(id) = Uuid::parse_str(&item_id) {
                map.entry(id).or_default().push((key, value));
            }
        }
        Ok(map)
    }

    async fn repoint_series_children(
        &self,
        series_id: Uuid,
        key: &str,
    ) -> Result<u64, ServiceError> {
        let stored = guid_to_db(series_id);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let mut updated = sql::query(
            r#"UPDATE "BaseItems" SET "SeriesPresentationUniqueKey" = ?2
               WHERE "SeriesId" = ?1 AND "SeriesPresentationUniqueKey" IS NOT ?2"#,
        )
        .bind(&stored)
        .bind(key)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        let keys = std::collections::HashMap::from([(stored.clone(), key.to_owned())]);
        updated += Self::recompute_season_keys(&mut tx, &keys, Some(&stored)).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(updated)
    }

    async fn save_provider_id(
        &self,
        item_id: Uuid,
        provider: &str,
        value: &str,
    ) -> Result<(), ServiceError> {
        // One row per (item, provider key) — the table's primary key — so a
        // re-save replaces the value (the C# `ProviderIds[key] = value` write).
        sql::query(PROVIDER_ID_UPSERT_SQL)
            .bind(guid_to_db(item_id))
            .bind(provider)
            .bind(value)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn replace_provider_ids(
        &self,
        item_id: Uuid,
        ids: &[(String, String)],
    ) -> Result<(), ServiceError> {
        // One transaction so the clear+rewrite is atomic on the single writer
        // connection (same shape as `set_ancestors`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        write_provider_ids(&mut tx, item_id, ids).await?;
        tx.commit().await.map_err(db_err)
    }

    async fn replace_provider_ids_for_items(
        &self,
        items: &[(Uuid, Vec<(String, String)>)],
    ) -> Result<(), ServiceError> {
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for (item_id, ids) in items {
            write_provider_ids(&mut tx, *item_id, ids).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn set_parent_id(&self, item_id: Uuid, parent_id: Uuid) -> Result<(), ServiceError> {
        let id = guid_to_db(item_id);
        let parent = guid_to_db(parent_id);
        // Read first on the pool: the steady state (already parented) must not
        // touch the single writer connection.
        let current: Option<Option<String>> =
            sql::query_scalar(r#"SELECT "ParentId" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&id)
                .fetch_optional(self.db.pool())
                .await
                .map_err(db_err)?;
        match current {
            None => return Ok(()),
            Some(Some(existing)) if existing.eq_ignore_ascii_case(&parent) => return Ok(()),
            Some(_) => {}
        }
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?2 WHERE "Id" = ?1"#)
            .bind(&id)
            .bind(&parent)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        note_written(&self.db, std::slice::from_ref(&id), false);
        Ok(())
    }

    async fn set_collection_type(
        &self,
        item_id: Uuid,
        collection_type: &str,
    ) -> Result<(), ServiceError> {
        let mut fields = serde_json::Map::new();
        fields.insert(
            "CollectionType".to_owned(),
            serde_json::Value::String(collection_type.to_owned()),
        );
        self.merge_data_fields(item_id, &fields).await
    }

    async fn merge_data_fields(
        &self,
        item_id: Uuid,
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), ServiceError> {
        const READ: &str = r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#;
        let id = guid_to_db(item_id);
        // Merge into whatever the blob already holds, which replacing it
        // wholesale would drop; `None` when nothing changes.
        let fields: Vec<(&str, Option<serde_json::Value>)> = fields
            .iter()
            .map(|(key, value)| (key.as_str(), Some(value.clone())))
            .collect();
        let merged = |stored: Option<Option<String>>| {
            stored.and_then(|data| crate::item_data::merge_data_fields(data.as_deref(), &fields))
        };
        // Read on the pool first: the steady state (already recorded) must not
        // touch the single writer connection.
        let current: Option<Option<String>> = sql::query_scalar(READ)
            .bind(&id)
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)?;
        if merged(current).is_none() {
            return Ok(());
        }
        // Read again under the write lock, so a save landing between the two
        // reads is merged into, not overwritten (CONTRIBUTING.md, "Migrations
        // and one-shot repairs").
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let current: Option<Option<String>> = sql::query_scalar(READ)
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        let Some(data) = merged(current) else {
            return Ok(());
        };
        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
            .bind(&id)
            .bind(data)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        note_written(&self.db, std::slice::from_ref(&id), false);
        Ok(())
    }

    async fn save_item_values(
        &self,
        item_id: Uuid,
        values: &[(i32, String)],
    ) -> Result<(), ServiceError> {
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let identity = self.by_name_identity.as_ref();
        write_item_values(&mut tx, item_id, values, identity, &self.virtual_paths).await?;
        tx.commit().await.map_err(db_err)
    }

    async fn save_item_values_for_items(
        &self,
        items: &[(Uuid, Vec<(i32, String)>)],
    ) -> Result<(), ServiceError> {
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let identity = self.by_name_identity.as_ref();
        for (item_id, values) in items {
            write_item_values(&mut tx, *item_id, values, identity, &self.virtual_paths).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    #[allow(clippy::too_many_lines)] // one transaction: the lookup, the insert and its read-back
    async fn ensure_by_name_item(
        &self,
        kind: BaseItemKind,
        name: &str,
        path: &str,
        date_created: chrono::DateTime<chrono::Utc>,
        date_modified: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<Uuid>, ServiceError> {
        let name = name.trim();
        let (Some(type_name), false) = (stored_type_name(kind), name.is_empty()) else {
            return Ok(None);
        };
        let clean = get_clean_value(name);
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        if let Some(id) = existing_by_name_id(&mut *tx, type_name, &clean).await? {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Uuid::parse_str(&id).ok());
        }
        // Mint the id the SCANNER would mint for this name, not a fresh one, so
        // that a later scan of content carrying this value converges on THIS
        // row instead of inserting a second one beside it: Jellyfin's
        // path-derived id where the identity covers the kind (gl-1597,
        // gl-1624), else the `ItemValues` id for the value-backed kinds (what
        // `save_item_values` uses) and the name-derived id for `MusicGenre`
        // (what `music_genre_row` uses).
        // With the derived id, no `ItemValues` row is made for a genre, studio
        // or artist, as upstream's `GetGenre`/`GetArtist` make none: a row no
        // item tags is dead, and the next validation's dead by-name sweep
        // removes it.
        let derived = self
            .by_name_identity
            .as_ref()
            .and_then(|ids| ids.id(kind, name));
        let id = match (derived, by_name_value_type(kind)) {
            (Some(id), _) => Some(id),
            (None, Some(value_type)) => {
                let fresh = guid_to_db(Uuid::new_v4());
                sql::query(
                    r#"INSERT OR IGNORE INTO "ItemValues" ("ItemValueId","CleanValue","Type","Value")
                       VALUES (?1,?2,?3,?4)"#,
                )
                .bind(&fresh)
                .bind(&clean)
                .bind(value_type)
                .bind(name)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                let value_id: String = sql::query_scalar(
                    r#"SELECT "ItemValueId" FROM "ItemValues" WHERE "Type" = ?1 AND "Value" = ?2"#,
                )
                .bind(value_type)
                .bind(name)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                Uuid::parse_str(&value_id).ok()
            }
            (None, None) if kind == BaseItemKind::MusicGenre => {
                crate::item_type_lookup::derive_item_id(BaseItemKind::MusicGenre, name)
            }
            (None, None) => None,
        };
        let Some(id) = id else {
            tx.rollback().await.map_err(db_err)?;
            return Ok(None);
        };
        sql::query(
            // `IsFolder` is 0: `Genre`, `MusicGenre` and `Studio` all derive
            // from `BaseItem`, not `Folder`, and a parentless `MusicArtist` is
            // `IsAccessedByName`, whose `IsFolder` is `!IsAccessedByName`
            // (`MusicArtist.cs:33`). A real 10.11.8 stores 0 on the row a GET
            // lazily creates.
            concat!(
                r#"INSERT OR IGNORE INTO "BaseItems"
               ("Id","Type","Name","CleanName","SortName","PresentationUniqueKey","Path",
                "DateCreated","DateModified","UnratedType",
                "IsFolder","IsInMixedFolder","IsLocked","IsMovie","IsRepeat","IsSeries","IsVirtualItem","#,
                unset_columns!(),
                r#")
               VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0,0,0,0,0,0,"#,
                unset_values!(),
                ")"
            ),
        )
        .bind(guid_to_db(id))
        .bind(type_name)
        .bind(name)
        .bind(&clean)
        .bind(ferrofin_util::sort_name::create_sort_name(name))
        .bind(crate::kinds::presentation_unique_key(
            kind,
            id,
            Some(name),
            None,
            None,
            None,
        ))
        .bind(self.virtual_paths.reverse(path))
        .bind(datetime_to_db(date_created))
        .bind(datetime_to_db(date_modified))
        .bind(unrated_type_name(kind))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(id))
    }

    async fn by_name_item_id(
        &self,
        kind: BaseItemKind,
        name: &str,
    ) -> Result<Option<Uuid>, ServiceError> {
        let name = name.trim();
        let (Some(type_name), false) = (stored_type_name(kind), name.is_empty()) else {
            return Ok(None);
        };
        Ok(
            existing_by_name_id(self.db.pool(), type_name, &get_clean_value(name))
                .await?
                .and_then(|id| Uuid::parse_str(&id).ok()),
        )
    }

    async fn by_name_rows_without_path(
        &self,
        kind: BaseItemKind,
    ) -> Result<Vec<(Uuid, String)>, ServiceError> {
        let Some(type_name) = stored_type_name(kind) else {
            return Ok(Vec::new());
        };
        let rows: Vec<(String, String)> = sql::query_as(
            r#"SELECT "Id", "Name" FROM "BaseItems"
               WHERE "Type" = ?1 AND "Path" IS NULL AND "Name" IS NOT NULL"#,
        )
        .bind(type_name)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, name)| Uuid::parse_str(&id).ok().map(|id| (id, name)))
            .collect())
    }

    async fn set_item_path(&self, id: Uuid, path: &str) -> Result<(), ServiceError> {
        let id = guid_to_db(id);
        sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
            .bind(&id)
            .bind(self.virtual_paths.reverse(path))
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        note_written(&self.db, std::slice::from_ref(&id), false);
        Ok(())
    }

    async fn item_exists(&self, id: Uuid) -> Result<bool, ServiceError> {
        let exists: Option<i32> = sql::query_scalar(r#"SELECT 1 FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(exists.is_some())
    }

    async fn item_path(&self, id: Uuid) -> Result<Option<Option<String>>, ServiceError> {
        let stored: Option<Option<String>> =
            sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .fetch_optional(self.db.pool())
                .await
                .map_err(db_err)?;
        // Read expanded, as `set_item_path` stores it reversed (gl-1581).
        Ok(stored.map(|path| self.virtual_paths.expand_opt(path.as_deref())))
    }

    async fn set_ancestors(
        &self,
        item_id: Uuid,
        ancestor_ids: &[Uuid],
    ) -> Result<(), ServiceError> {
        use std::fmt::Write as _;
        let id = guid_to_db(item_id);
        // One transaction so the clear+rewrite is atomic on a single connection —
        // otherwise the DELETE and INSERTs land on different pool connections and
        // can interleave with a concurrent rebuild, and `INSERT OR IGNORE` makes
        // a duplicate ancestor (or a lost race) a no-op instead of a UNIQUE 500.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(r#"DELETE FROM "AncestorIds" WHERE "ItemId" = ?1"#)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        // The whole closure in one statement (gl-1084): the scan writes every
        // item's ancestors, one awaited statement per ancestor otherwise.
        for chunk in ancestor_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let mut sql = String::from(
                r#"INSERT OR IGNORE INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES "#,
            );
            // `?1` is the item, each ancestor the next number.
            for bind in 2..chunk.len() + 2 {
                if bind > 2 {
                    sql.push_str(", ");
                }
                // Writing to a String cannot fail.
                let _ = write!(sql, "(?1, ?{bind})");
            }
            let mut query = sql::query(sql::AssertSqlSafe(sql.as_str())).bind(&id);
            for ancestor in chunk {
                query = query.bind(guid_to_db(*ancestor));
            }
            query.execute(&mut *tx).await.map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn set_parent_ancestors(&self, item_ids: &[Uuid]) -> Result<(), ServiceError> {
        if item_ids.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = item_ids.iter().map(|id| guid_to_db(*id)).collect();
        let ids = serde_json::to_string(&ids).map_err(|e| ServiceError::Backend(e.to_string()))?;
        // One transaction: no reader sees an item between the two halves.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for sql in [REMOVE_STALE_PARENT_ANCESTORS_SQL, ADD_PARENT_ANCESTORS_SQL] {
            sql::query(sql)
                .bind(&ids)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn save_item_images(
        &self,
        item_id: Uuid,
        images: &[ItemImageInfo],
    ) -> Result<(), ServiceError> {
        // Reserve the writer before reading: a concurrent image edit must not
        // invalidate a deferred transaction's snapshot before its first write.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        write_item_images(&mut tx, item_id, images, &self.virtual_paths).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn save_item_images_if_unchanged(
        &self,
        item_id: Uuid,
        expected: &[ItemImageInfo],
        images: &[ItemImageInfo],
    ) -> Result<bool, ServiceError> {
        // The writer is reserved before the read, so nothing can be stored
        // between the comparison and the write.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let stored = image_rows(&mut tx, &[item_id])
            .await?
            .remove(&item_id)
            .unwrap_or_default()
            .into_iter()
            .map(|row| crate::item_repository::image_info_from_row(row, &self.virtual_paths));
        if !stored.eq(expected.iter().cloned()) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(false);
        }
        write_item_images(&mut tx, item_id, images, &self.virtual_paths).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn add_item_image_if_absent(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
    ) -> Result<bool, ServiceError> {
        // One statement: a write takes the lock before it reads, so no image
        // of the type can be stored between the check and the insert.
        let added = sql::query(
            r#"INSERT INTO "BaseItemImageInfos"
               ("Id", "ItemId", "ImageType", "Path", "Width", "Height", "Blurhash", "DateModified")
               SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
               WHERE NOT EXISTS (SELECT 1 FROM "BaseItemImageInfos"
                                 WHERE "ItemId" = ?2 AND "ImageType" = ?3)"#,
        )
        .bind(guid_to_db(Uuid::new_v4()))
        .bind(guid_to_db(item_id))
        .bind(image_type_to_disc(image.image_type))
        .bind(&image.path)
        .bind(i64::from(image.width))
        .bind(i64::from(image.height))
        .bind(image.blur_hash.as_deref().map(str::as_bytes))
        .bind(datetime_to_db(image.date_modified))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?
        .rows_affected();
        Ok(added > 0)
    }

    async fn save_items_images(
        &self,
        items: &[(Uuid, Vec<ItemImageInfo>)],
    ) -> Result<(), ServiceError> {
        // A chunk of items per transaction: one per item would be tens of
        // thousands of commits on a guide's first refresh, and one for all of
        // them would hold the single writer for the whole write.
        for chunk in items.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            for (item_id, images) in chunk {
                write_item_images(&mut tx, *item_id, images, &self.virtual_paths).await?;
            }
            tx.commit().await.map_err(db_err)?;
        }
        Ok(())
    }

    async fn image_metadata_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Vec<StoredImageMetadata>, ServiceError> {
        let mut out: Vec<StoredImageMetadata> = Vec::new();
        if item_ids.is_empty() {
            return Ok(out);
        }
        // Chunked to stay under SQLite's bound-parameter ceiling, in the
        // shape every other batched id lookup here uses.
        for chunk in item_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let placeholders = ferrofin_db::numbered_placeholders(1..=chunk.len());
            let mut query =
                sql::query_as::<ferrofin_db::entities::base_items::BaseItemImageInfoEntity>(
                    sql::AssertSqlSafe(crate::item_repository::images_of_items_sql(&placeholders)),
                );
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            let rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;
            // An empty or non-UTF-8 blurhash reads back as none, and a row with
            // no stored mtime as `DateTime.MinValue`, which no file's matches: both
            // fall through to a recompute, as C# does for a `default(DateTime)` image.
            out.extend(rows.into_iter().filter_map(|row| {
                let item_id = Uuid::parse_str(&row.item_id).ok()?;
                let image = crate::item_repository::image_info_from_row(row, &self.virtual_paths);
                Some(StoredImageMetadata {
                    item_id,
                    image_type: image.image_type,
                    path: image.path,
                    width: image.width,
                    height: image.height,
                    blur_hash: image.blur_hash,
                    date_modified: image.date_modified,
                })
            }));
        }
        Ok(out)
    }

    async fn scan_stored_links(
        &self,
        item_ids: &[Uuid],
    ) -> Result<Option<HashMap<Uuid, StoredItemLinks>>, ServiceError> {
        use ferrofin_model::entities::MediaStreamType;
        let mut out: HashMap<Uuid, StoredItemLinks> = HashMap::with_capacity(item_ids.len());
        let key = |id: &str| Uuid::parse_str(id).ok();
        for chunk in item_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let placeholders = ferrofin_db::numbered_placeholders(1..=chunk.len());
            let mut query =
                sql::query_as::<ferrofin_db::entities::base_items::BaseItemImageInfoEntity>(
                    sql::AssertSqlSafe(crate::item_repository::images_of_items_sql(&placeholders)),
                );
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for row in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                let Some(id) = key(&row.item_id) else {
                    continue;
                };
                out.entry(id).or_default().images.push(
                    crate::item_repository::image_info_from_row(row, &self.virtual_paths),
                );
            }
            let ancestors = format!(
                r#"SELECT "ItemId", "ParentItemId" FROM "AncestorIds"
                   WHERE "ItemId" IN ({placeholders})"#
            );
            let mut query =
                sql::query_as::<(String, String)>(sql::AssertSqlSafe(ancestors.as_str()));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (item, parent) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let (Some(id), Some(parent)) = (key(&item), key(&parent)) {
                    out.entry(id).or_default().ancestors.push(parent);
                }
            }
            let streams = format!(
                r#"SELECT "ItemId", "StreamType", "Path", "StreamIndex", "Comment"
                   FROM "MediaStreamInfos"
                   WHERE "ItemId" IN ({placeholders})
                     AND (("IsExternal" = 1 AND "Path" IS NOT NULL) OR "StreamType" = {})"#,
                crate::db_error::media_stream_type_to_disc(MediaStreamType::EmbeddedImage)
            );
            let mut query = sql::query_as::<(String, i32, Option<String>, i64, Option<String>)>(
                sql::AssertSqlSafe(streams.as_str()),
            );
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (item, stream_type, path, index, comment) in
                query.fetch_all(self.db.pool()).await.map_err(db_err)?
            {
                let Some(id) = key(&item) else { continue };
                let links = out.entry(id).or_default();
                let kind = crate::db_error::media_stream_type_from_disc(stream_type);
                if kind == MediaStreamType::EmbeddedImage {
                    links.embedded_images.push(
                        ferrofin_db::entities::base_items::MediaStreamInfoEntity {
                            item_id: item,
                            stream_index: index,
                            stream_type,
                            comment,
                            ..Default::default()
                        },
                    );
                    continue;
                }
                // the scan compares these with the files beside the media:
                // a stored token is expanded first (`RestorePath`)
                let Some(path) = path.map(|path| self.virtual_paths.expand(&path)) else {
                    continue;
                };
                match kind {
                    MediaStreamType::Subtitle => links.external_subtitles.push(path),
                    MediaStreamType::Audio => links.external_audio.push(path),
                    _ => {}
                }
            }
        }
        for (id, fields) in self.locked_fields_for_items(item_ids).await? {
            out.entry(id).or_default().locked_fields = fields;
        }
        Ok(Some(out))
    }

    async fn items_at_paths(
        &self,
        paths: &[String],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        let mut out = Vec::new();
        for chunk in self.path_keys(paths).chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = items_at_paths_sql(chunk.len());
            let mut query = sql::query_as::<PathRow>(sql::AssertSqlSafe(sql.as_str()));
            for path in chunk {
                query = query.bind(path);
            }
            out.extend(self.path_rows(query.fetch_all(self.db.pool()).await.map_err(db_err)?));
        }
        Ok(Some(out))
    }

    async fn pathless_seasons(
        &self,
        series_ids: &[Uuid],
    ) -> Result<Option<Vec<PathlessSeasonRow>>, ServiceError> {
        let mut out = Vec::new();
        for chunk in series_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = pathless_seasons_sql(chunk.len());
            let mut query = sql::query_as::<(String, String, Option<i64>, Option<String>)>(
                sql::AssertSqlSafe(sql.as_str()),
            );
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            query = query.bind(stored_type_name(BaseItemKind::Season).unwrap_or_default());
            for (id, series, index_number, name) in
                query.fetch_all(self.db.pool()).await.map_err(db_err)?
            {
                if let (Ok(id), Ok(series_id)) = (Uuid::parse_str(&id), Uuid::parse_str(&series)) {
                    out.push(PathlessSeasonRow {
                        id,
                        series_id,
                        index_number,
                        name,
                    });
                }
            }
        }
        Ok(Some(out))
    }

    async fn library_top_parents(&self, library: Uuid) -> Result<Option<Vec<Uuid>>, ServiceError> {
        Ok(Some(
            crate::item_repository::library_top_parents_by_view(&self.db, &[library])
                .await?
                .remove(&library)
                .unwrap_or_else(|| vec![library]),
        ))
    }

    async fn library_items(
        &self,
        top_parent_ids: &[Uuid],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        if top_parent_ids.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut out = Vec::new();
        for sql in [
            library_items_sql(top_parent_ids.len()),
            owned_extra_items_sql(top_parent_ids.len(), 0),
        ] {
            let mut query = sql::query_as::<PathRow>(sql::AssertSqlSafe(sql.as_str()));
            for library in top_parent_ids {
                query = query.bind(guid_to_db(*library));
            }
            out.extend(self.path_rows(query.fetch_all(self.db.pool()).await.map_err(db_err)?));
        }
        // Extras written by older scans may also match their own TopParentId.
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|row| seen.insert(row.id));
        Ok(Some(out))
    }

    async fn items_in_scope(
        &self,
        top_parent_ids: &[Uuid],
        roots: &[String],
    ) -> Result<Option<Vec<ItemPathRow>>, ServiceError> {
        self.items_in_scope_with(top_parent_ids, roots, std::path::is_separator)
            .await
    }

    async fn child_links(
        &self,
        parents: &[Uuid],
    ) -> Result<Option<Vec<ItemChildLink>>, ServiceError> {
        let mut out: Vec<ItemChildLink> = Vec::new();
        for chunk in parents.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = child_links_sql(chunk.len());
            let mut query = sql::query_as::<ChildLinkRow>(sql::AssertSqlSafe(sql.as_str()));
            for parent in chunk {
                query = query.bind(guid_to_db(*parent));
            }
            let parse = |id: Option<String>| id.as_deref().and_then(|id| Uuid::parse_str(id).ok());
            for (id, parent, season, owner, path, extra_type) in
                query.fetch_all(self.db.pool()).await.map_err(db_err)?
            {
                if let Ok(id) = Uuid::parse_str(&id) {
                    out.push(ItemChildLink {
                        id,
                        parent_id: parse(parent),
                        season_id: parse(season),
                        owner_id: parse(owner),
                        extra_type,
                        path: {
                            let mut path = path;
                            self.virtual_paths.expand_in_place(&mut path);
                            path
                        },
                    });
                }
            }
        }
        let mut seen = std::collections::HashSet::with_capacity(out.len());
        out.retain(|row| seen.insert(row.id));
        Ok(Some(out))
    }

    async fn local_group_paths(
        &self,
        paths: &[String],
    ) -> Result<Option<Vec<String>>, ServiceError> {
        let mut out: Vec<String> = Vec::new();
        for chunk in self.path_keys(paths).chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = local_group_paths_sql(chunk.len());
            let mut query = sql::query_scalar::<String>(sql::AssertSqlSafe(sql.as_str()));
            for path in chunk {
                query = query.bind(path);
            }
            out.extend(
                query
                    .fetch_all(self.db.pool())
                    .await
                    .map_err(db_err)?
                    .iter()
                    .map(|path| self.virtual_paths.expand(path)),
            );
        }
        out.sort_unstable();
        out.dedup();
        Ok(Some(out))
    }

    async fn release_owned_versions(&self, ids: &[Uuid]) -> Result<bool, ServiceError> {
        if ids.is_empty() {
            return Ok(true);
        }
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for &id in ids {
            sql::query(
                r#"UPDATE "BaseItems" SET "OwnerId" = NULL, "PrimaryVersionId" = NULL,
                       "PresentationUniqueKey" = ?2
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(id.as_simple().to_string())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sql::query(r#"DELETE FROM "LinkedChildren" WHERE "ChildId" = ?1 AND "ChildType" = ?2"#)
                .bind(guid_to_db(id))
                .bind(LOCAL_ALTERNATE_VERSION)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        // The released rows as they now stand, for `ItemUpdated`: each is an
        // item of its own from here on, which a client must hear of now, not
        // at its next refresh.
        let mut released: Vec<BaseItemEntity> = Vec::with_capacity(ids.len());
        if self.changed.get().is_some() {
            for &id in ids {
                released.extend(
                    sql::query_as::<BaseItemEntity>(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#)
                        .bind(guid_to_db(id))
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_err)?,
                );
            }
        }
        tx.commit().await.map_err(db_err)?;
        if let Some(changed) = self.changed.get() {
            changed.record_updated(&released);
        }
        Ok(true)
    }

    async fn library_locations(&self) -> Result<Vec<LibraryLocations>, ServiceError> {
        let Some(type_name) =
            crate::item_type_lookup::stored_type_name(BaseItemKind::CollectionFolder)
        else {
            return Ok(Vec::new());
        };
        let rows: Vec<(String, Option<String>, Option<String>)> = sql::query_as(
            r#"SELECT b."Id", b."Data", m."Value" FROM "BaseItems" b
               LEFT JOIN "FerrofinMeta" m ON m."Key" = ?2 || upper(b."Id")
               WHERE b."Type" = ?1"#,
        )
        .bind(type_name)
        .bind(LIBRARY_SCANNED_KEY_PREFIX)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, data, scanned_by)| {
                Some(LibraryLocations {
                    id: Uuid::parse_str(&id).ok()?,
                    locations: crate::item_data::parse_data(data.as_deref())
                        .get("PhysicalLocationsList")
                        .and_then(serde_json::Value::as_array)
                        .map_or_default(|list| {
                            list.iter()
                                .filter_map(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        }),
                    scanned_by,
                })
            })
            .collect())
    }

    async fn record_library_scanned(
        &self,
        library: Uuid,
        generation: &str,
    ) -> Result<(), ServiceError> {
        // Written only when it changes: a rescan of an unchanged library
        // writes nothing.
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES (?1, ?2)
               ON CONFLICT("Key") DO UPDATE SET "Value" = excluded."Value"
               WHERE "Value" IS NOT excluded."Value""#,
        )
        .bind(format!(
            "{LIBRARY_SCANNED_KEY_PREFIX}{}",
            guid_to_db(library)
        ))
        .bind(generation)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn gather_statistics(&self) -> Result<(), ServiceError> {
        Ok(self.db.gather_statistics().await?)
    }

    async fn version_links(&self, primary: Uuid) -> Result<Vec<(Uuid, i32)>, ServiceError> {
        let rows: Vec<(String, i32)> = sql::query_as(
            r#"SELECT "ChildId", "ChildType" FROM "LinkedChildren"
               WHERE "ParentId" = ?1 AND "ChildType" IN (?2, ?3)
               ORDER BY "ChildType", "SortOrder""#,
        )
        .bind(guid_to_db(primary))
        .bind(LOCAL_ALTERNATE_VERSION)
        .bind(LINKED_ALTERNATE_VERSION)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, child_type)| Uuid::parse_str(&id).ok().map(|id| (id, child_type)))
            .collect())
    }

    #[allow(clippy::too_many_lines)] // one transaction: every row the promotion moves
    async fn promote_version(&self, promotion: &VersionPromotion) -> Result<(), ServiceError> {
        let old = guid_to_db(promotion.old_primary);
        let new = guid_to_db(promotion.new_primary);
        let new_key = promotion.new_primary.as_simple().to_string();
        let saved = datetime_to_db(chrono::Utc::now());
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let data: Option<Option<String>> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&new)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let Some(data) = data else {
            tx.commit().await.map_err(db_err)?;
            return Ok(());
        };
        // `newPrimary.SetPrimaryVersionId(null); newPrimary.OwnerId = Guid.Empty;`
        // and the `LocalAlternateVersions` it takes over.
        sql::query(
            r#"UPDATE "BaseItems" SET "OwnerId" = NULL, "PrimaryVersionId" = NULL,
                   "PresentationUniqueKey" = ?2, "Data" = ?3, "DateLastSaved" = ?4
               WHERE "Id" = ?1"#,
        )
        .bind(&new)
        .bind(&new_key)
        .bind(with_local_versions(data.as_deref(), &promotion.local_versions).or(data))
        .bind(&saved)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // Its save writes the version rows it took over, under itself and in
        // their order; it is no version of anything any more.
        sql::query(
            r#"DELETE FROM "LinkedChildren" WHERE "ChildId" = ?1 AND "ChildType" IN (?2, ?3)"#,
        )
        .bind(&new)
        .bind(LOCAL_ALTERNATE_VERSION)
        .bind(LINKED_ALTERNATE_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // Appended after any row it has, in the old order; a child it lists
        // already keeps its row (the table's key is `(ParentId, SortOrder)`).
        sql::query(
            r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
               SELECT ?2,
                   (SELECT COALESCE(MAX("SortOrder"), -1) FROM "LinkedChildren"
                    WHERE "ParentId" = ?2)
                   + ROW_NUMBER() OVER (ORDER BY "ChildType", "SortOrder"),
                   "ChildId", "ChildType"
               FROM "LinkedChildren" moved
               WHERE "ParentId" = ?1 AND "ChildType" IN (?3, ?4)
                 AND NOT EXISTS (SELECT 1 FROM "LinkedChildren" listed
                     WHERE listed."ParentId" = ?2 AND listed."ChildId" = moved."ChildId")"#,
        )
        .bind(&old)
        .bind(&new)
        .bind(LOCAL_ALTERNATE_VERSION)
        .bind(LINKED_ALTERNATE_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sql::query(
            r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "ChildType" IN (?2, ?3)"#,
        )
        .bind(&old)
        .bind(LOCAL_ALTERNATE_VERSION)
        .bind(LINKED_ALTERNATE_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // `alternate.SetPrimaryVersionId(newPrimary.Id); alternate.OwnerId =
        // localAlternateIds.Contains(alternate.Id) ? newPrimary.Id : Guid.Empty;`
        for &(other, local) in &promotion.others {
            sql::query(
                r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2,
                       "PresentationUniqueKey" = ?3, "OwnerId" = ?4,
                       "DateLastSaved" = ?5
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(other))
            .bind(&new)
            .bind(&new_key)
            .bind(local.then_some(new.as_str()))
            .bind(&saved)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        let mut written: Vec<BaseItemEntity> = Vec::new();
        if self.changed.get().is_some() {
            let ids = std::iter::once(promotion.new_primary)
                .chain(promotion.others.iter().map(|(id, _)| *id));
            for id in ids {
                written.extend(
                    sql::query_as::<BaseItemEntity>(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#)
                        .bind(guid_to_db(id))
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_err)?,
                );
            }
        }
        tx.commit().await.map_err(db_err)?;
        if let Some(changed) = self.changed.get() {
            changed.record_updated(&written);
        }
        Ok(())
    }

    async fn drop_version(
        &self,
        primary: Uuid,
        version: Uuid,
        version_path: Option<&str>,
    ) -> Result<(), ServiceError> {
        let primary_db = guid_to_db(primary);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(
            r#"DELETE FROM "LinkedChildren"
               WHERE "ParentId" = ?1 AND "ChildId" = ?2 AND "ChildType" = ?3"#,
        )
        .bind(&primary_db)
        .bind(guid_to_db(version))
        .bind(LINKED_ALTERNATE_VERSION)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // The primary's save rewrites its version rows from 0
        // (`ItemPersistenceService.cs:702-724`), here in their stored order,
        // which the scan keeps local first (gl-1637).
        let own = links_under(&mut tx, &[primary])
            .await
            .map_err(db_err)?
            .remove(&primary)
            .unwrap_or_default();
        let versions = own
            .iter()
            .filter(|(_, child_type, _)| is_version_link(*child_type))
            .map(|&(child, child_type, _)| (child, child_type))
            .collect();
        let writes = LocalVersionWrites {
            rows: renumbered_version_rows(versions, &own),
            ..LocalVersionWrites::default()
        };
        apply_local_version_writes(&mut tx, primary, &writes)
            .await
            .map_err(db_err)?;
        if let Some(path) = version_path.filter(|p| !p.is_empty()) {
            let data: Option<Option<String>> =
                sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(&primary_db)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if let Some(data) = data {
                let listed = crate::video_versions::local_alternate_versions(data.as_deref());
                if listed.iter().any(|p| equals_ignore_case(p, path)) {
                    let kept: Vec<String> = listed
                        .into_iter()
                        .filter(|p| !equals_ignore_case(p, path))
                        .collect();
                    if let Some(text) = with_local_versions(data.as_deref(), &kept) {
                        sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
                            .bind(&primary_db)
                            .bind(text)
                            .execute(&mut *tx)
                            .await
                            .map_err(db_err)?;
                    }
                }
            }
        }
        tx.commit().await.map_err(db_err)
    }

    async fn rekey_items(&self, moves: &[ItemRekey]) -> Result<Vec<ItemRekey>, ServiceError> {
        let _edits = self.playlist_entry_edits.lock().await;
        rekey_rows(&self.db, moves, RekeyKind::Changed).await
    }

    async fn item_user_weights(
        &self,
        ids: &[Uuid],
    ) -> Result<Option<Vec<ItemUserWeight>>, ServiceError> {
        user_weights(&self.db, ids).await.map(Some)
    }

    async fn update_file_facts(
        &self,
        item: &BaseItemEntity,
        date_if_changed: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        /// Milliseconds per day, for `julianday` differences.
        const MS_PER_DAY: f64 = 86_400_000.0;
        let date_modified = opt_datetime_to_db(item.date_modified);
        // `BaseItemExtensions.HasChanged`'s tolerance, in `julianday` days.
        #[allow(clippy::cast_precision_loss)] // 1_000 is exact in an f64
        let tolerance =
            ferrofin_providers::refresh_plan::FILE_CHANGE_TOLERANCE_MS as f64 / MS_PER_DAY;
        // Every `SET` expression reads the row as it was, so the re-date
        // compares the new mtime with the `DateModified` it replaces. A stored
        // value `julianday` cannot read compares as unchanged.
        let written = sql::query(
            r#"UPDATE "BaseItems"
               SET "Path" = ?2, "ParentId" = ?3, "TopParentId" = ?4,
                   "DateCreated" = CASE
                       WHEN ?8 IS NOT NULL AND ?5 IS NOT NULL
                            AND ("DateModified" IS NULL
                                 OR abs(julianday(?5) - julianday("DateModified")) > ?9)
                       THEN ?8 ELSE "DateCreated" END,
                   "DateModified" = CASE WHEN ?10 THEN ?5
                                         ELSE coalesce(?5, "DateModified") END,
                   "Size" = coalesce(?6, "Size"),
                   "DateLastSaved" = ?7
               WHERE "Id" = ?1
                 AND ("Path" IS NOT ?2 OR "ParentId" IS NOT ?3 OR "TopParentId" IS NOT ?4
                      OR (?5 IS NOT NULL AND "DateModified" IS NOT ?5)
                      OR (?6 IS NOT NULL AND "Size" IS NOT ?6))"#,
        )
        .bind(&item.id)
        // stored as every save stores it (`GetPathToSave`), so the guard
        // below compares like with like
        .bind(
            item.path
                .as_deref()
                .map(|path| self.virtual_paths.reverse(path)),
        )
        .bind(&item.parent_id)
        .bind(&item.top_parent_id)
        .bind(date_modified)
        .bind(item.size)
        .bind(datetime_to_db(chrono::Utc::now()))
        .bind(opt_datetime_to_db(date_if_changed))
        .bind(tolerance)
        .bind(crate::item_data::path_is_directory(item))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        note_written(
            &self.db,
            std::slice::from_ref(&item.id),
            in_library_set(item),
        );
        Ok(written.rows_affected() > 0)
    }

    async fn update_run_time_ticks(&self, item_id: Uuid, ticks: i64) -> Result<bool, ServiceError> {
        let written = sql::query(
            r#"UPDATE "BaseItems" SET "RunTimeTicks" = ?2, "DateLastSaved" = ?3
               WHERE "Id" = ?1 AND "RunTimeTicks" IS NOT ?2"#,
        )
        .bind(guid_to_db(item_id))
        .bind(ticks)
        .bind(datetime_to_db(chrono::Utc::now()))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(written.rows_affected() > 0)
    }

    async fn folder_run_time_sums(
        &self,
        folder_ids: &[Uuid],
        child_kinds: &[BaseItemKind],
    ) -> Result<HashMap<Uuid, FolderAggregate<i64>>, ServiceError> {
        let types: Vec<&str> = child_kinds
            .iter()
            .filter_map(|k| stored_type_name(*k))
            .collect();
        let mut out = HashMap::with_capacity(folder_ids.len());
        if types.is_empty() {
            return Ok(out);
        }
        for chunk in folder_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = folder_run_time_sums_sql(chunk.len(), types.len());
            let mut query =
                sql::query_as::<(String, Option<i64>, i64)>(sql::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for type_name in &types {
                query = query.bind(*type_name);
            }
            for (id, stored, sum) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&id) {
                    out.insert(
                        id,
                        FolderAggregate {
                            stored,
                            aggregate: Some(sum),
                        },
                    );
                }
            }
        }
        Ok(out)
    }

    async fn folder_last_media_added(
        &self,
        folder_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, FolderAggregate<chrono::DateTime<chrono::Utc>>>, ServiceError> {
        let mut out = HashMap::with_capacity(folder_ids.len());
        for chunk in folder_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = folder_last_media_added_sql(chunk.len());
            let mut query = sql::query_as::<(String, DateTimeText, DateTimeText)>(
                sql::AssertSqlSafe(sql.as_str()),
            );
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (id, stored, aggregate) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&id) {
                    let (stored, aggregate) = (stored.into(), aggregate.into());
                    out.insert(id, FolderAggregate { stored, aggregate });
                }
            }
        }
        Ok(out)
    }

    async fn update_date_last_media_added(
        &self,
        item_id: Uuid,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        let written = sql::query(
            r#"UPDATE "BaseItems" SET "DateLastMediaAdded" = ?2, "DateLastSaved" = ?3
               WHERE "Id" = ?1 AND "DateLastMediaAdded" IS NOT ?2"#,
        )
        .bind(guid_to_db(item_id))
        .bind(opt_datetime_to_db(at))
        .bind(datetime_to_db(chrono::Utc::now()))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(written.rows_affected() > 0)
    }

    async fn update_rating(&self, item: &BaseItemEntity) -> Result<bool, ServiceError> {
        let written = sql::query(
            r#"UPDATE "BaseItems"
               SET "OfficialRating" = ?2, "UnratedType" = coalesce(?3, "UnratedType"),
                   "InheritedParentalRatingValue" = ?4,
                   "InheritedParentalRatingSubValue" = ?5, "DateLastSaved" = ?6
               WHERE "Id" = ?1"#,
        )
        .bind(&item.id)
        .bind(&item.official_rating)
        .bind(&item.unrated_type)
        .bind(item.inherited_parental_rating_value)
        .bind(item.inherited_parental_rating_sub_value)
        .bind(datetime_to_db(chrono::Utc::now()))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?
        .rows_affected()
            > 0;
        if written {
            note_written(&self.db, std::slice::from_ref(&item.id), false);
        }
        if written && let Some(changed) = self.changed.get() {
            changed.record_updated(std::slice::from_ref(item));
        }
        Ok(written)
    }

    async fn touch_item_updated(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        let written = sql::query(r#"UPDATE "BaseItems" SET "DateLastSaved" = ?2 WHERE "Id" = ?1"#)
            .bind(guid_to_db(item_id))
            .bind(datetime_to_db(chrono::Utc::now()))
            .execute(self.db.writer())
            .await
            .map_err(db_err)?
            .rows_affected()
            > 0;
        if written && let Some(changed) = self.changed.get() {
            // `ItemUpdated`, as every other repository save announces it.
            let item =
                sql::query_as::<BaseItemEntity>(r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(guid_to_db(item_id))
                    .fetch_optional(self.db.pool())
                    .await
                    .map_err(db_err)?;
            if let Some(item) = item {
                changed.record_updated(&[item]);
            }
        }
        Ok(written)
    }

    async fn report_item_added(&self, item_id: Uuid) -> Result<bool, ServiceError> {
        let Some(item) = container_row(&self.db, item_id).await? else {
            return Ok(false);
        };
        if let Some(changed) = self.changed.get() {
            changed.record_added(&[item]);
        }
        Ok(true)
    }

    async fn never_refreshed_ids(
        &self,
        kind: BaseItemKind,
        by_name_only: bool,
    ) -> Result<Vec<Uuid>, ServiceError> {
        let Some(type_name) = stored_type_name(kind) else {
            return Ok(Vec::new());
        };
        let ids: Vec<String> = sql::query_scalar(never_refreshed_ids_sql(by_name_only))
            .bind(type_name)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn superseded_by_name_artists(&self) -> Result<Vec<Uuid>, ServiceError> {
        let Some(type_name) = stored_type_name(BaseItemKind::MusicArtist) else {
            return Ok(Vec::new());
        };
        let ids: Vec<String> = sql::query_scalar(SUPERSEDED_BY_NAME_ARTISTS_SQL)
            .bind(type_name)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn dead_by_name_artists(&self) -> Result<Vec<Uuid>, ServiceError> {
        let Some(type_name) = stored_type_name(BaseItemKind::MusicArtist) else {
            return Ok(Vec::new());
        };
        let ids: Vec<String> = sql::query_scalar(DEAD_BY_NAME_ARTISTS_SQL)
            .bind(type_name)
            .fetch_all(self.db.pool())
            .await
            .map_err(db_err)?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn stamp_date_last_refreshed(
        &self,
        item_ids: &[Uuid],
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, ServiceError> {
        let mut written = 0;
        let at = datetime_to_db(at);
        for chunk in item_ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let placeholders = ferrofin_db::numbered_placeholders(2..=chunk.len() + 1);
            let sql = format!(
                r#"UPDATE "BaseItems" SET "DateLastRefreshed" = ?1, "DateLastSaved" = ?1
                   WHERE "Id" IN ({placeholders})"#
            );
            let mut query = sql::query(sql::AssertSqlSafe(sql.as_str())).bind(&at);
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            written += query
                .execute(self.db.writer())
                .await
                .map_err(db_err)?
                .rows_affected();
        }
        Ok(written)
    }

    async fn set_date_last_refreshed(
        &self,
        item_id: Uuid,
        at: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<bool, ServiceError> {
        let written =
            sql::query(r#"UPDATE "BaseItems" SET "DateLastRefreshed" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(item_id))
                .bind(opt_datetime_to_db(at))
                .execute(self.db.writer())
                .await
                .map_err(db_err)?;
        Ok(written.rows_affected() > 0)
    }

    async fn record_pending_child_metadata(&self, item_id: Uuid) -> Result<(), ServiceError> {
        sql::query(
            r#"INSERT OR IGNORE INTO "FerrofinPendingChildMetadata" ("ItemId")
               SELECT ?1 WHERE EXISTS (SELECT 1 FROM "BaseItems" WHERE "Id" = ?1)"#,
        )
        .bind(guid_to_db(item_id))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn pending_child_metadata_ids(&self) -> Result<Vec<Uuid>, ServiceError> {
        let ids: Vec<String> =
            sql::query_scalar(r#"SELECT "ItemId" FROM "FerrofinPendingChildMetadata""#)
                .fetch_all(self.db.pool())
                .await
                .map_err(db_err)?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn clear_pending_child_metadata(&self, item_id: Uuid) -> Result<(), ServiceError> {
        sql::query(r#"DELETE FROM "FerrofinPendingChildMetadata" WHERE "ItemId" = ?1"#)
            .bind(guid_to_db(item_id))
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn mark_container_file_stale(&self, item_id: Uuid) -> Result<(), ServiceError> {
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        crate::item_data::mark_file_stale_in(&mut tx, &guid_to_db(item_id)).await?;
        tx.commit().await.map_err(db_err)
    }

    async fn stale_container_file(&self, item_id: Uuid) -> Result<Option<String>, ServiceError> {
        let mut conn = self.db.pool().acquire().await.map_err(db_err)?;
        crate::item_data::stale_file_in(&mut conn, &guid_to_db(item_id)).await
    }

    async fn stale_container_files(&self) -> Result<Vec<Uuid>, ServiceError> {
        let ids: Vec<String> =
            sql::query_scalar(r#"SELECT "ItemId" FROM "FerrofinStaleContainerFiles""#)
                .fetch_all(self.db.pool())
                .await
                .map_err(db_err)?;
        Ok(ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    async fn clear_stale_container_file(
        &self,
        item_id: Uuid,
        change: &str,
    ) -> Result<(), ServiceError> {
        sql::query(
            r#"DELETE FROM "FerrofinStaleContainerFiles" WHERE "ItemId" = ?1 AND "Change" = ?2"#,
        )
        .bind(guid_to_db(item_id))
        .bind(change)
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn presentation_unique_key(&self, item_id: Uuid) -> Result<Option<String>, ServiceError> {
        let key: Option<Option<String>> =
            sql::query_scalar(r#"SELECT "PresentationUniqueKey" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(item_id))
                .fetch_optional(self.db.pool())
                .await
                .map_err(db_err)?;
        Ok(key.flatten())
    }

    async fn stored_rating_score(
        &self,
        item_id: Uuid,
    ) -> Result<Option<(i64, Option<i64>)>, ServiceError> {
        let score: Option<(Option<i64>, Option<i64>)> = sql::query_as(
            r#"SELECT "InheritedParentalRatingValue", "InheritedParentalRatingSubValue"
               FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(item_id))
        .fetch_optional(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(score.and_then(|(value, sub)| Some((value?, sub))))
    }

    async fn locked_fields_for_items(
        &self,
        item_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<ferrofin_model::entities::MetadataField>>, ServiceError> {
        let mut out: HashMap<Uuid, Vec<ferrofin_model::entities::MetadataField>> = HashMap::new();
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let placeholders = ferrofin_db::numbered_placeholders(1..=chunk.len());
            // `IX_BaseItemMetadataFields_ItemId` serves the lookup; ordered by
            // field so the set reads back the same way every time.
            let sql = format!(
                r#"SELECT "ItemId", "Id" FROM "BaseItemMetadataFields"
                   WHERE "ItemId" IN ({placeholders}) ORDER BY "ItemId", "Id""#
            );
            let mut query = sql::query_as::<(String, i64)>(sql::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (item, field) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                let Ok(id) = Uuid::parse_str(&item) else {
                    continue;
                };
                // An id this server does not know (a newer Jellyfin's field) is
                // skipped rather than failing the item's read.
                let Some(field) = i32::try_from(field)
                    .ok()
                    .and_then(|f| ferrofin_db::enums::metadata_field::from_i32(f).ok())
                else {
                    continue;
                };
                out.entry(id).or_default().push(field);
            }
        }
        Ok(out)
    }

    async fn replace_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        let id = guid_to_db(item_id);
        // Upstream rewrites an updated item's `BaseItemMetadataFields` rows
        // wholesale (`ItemPersistenceService.SaveItems`: delete, then add the
        // current set) — one transaction here, like `replace_provider_ids`.
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        sql::query(r#"DELETE FROM "BaseItemMetadataFields" WHERE "ItemId" = ?1"#)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        for field in field_ids {
            // `OR IGNORE`: a set that names a field twice is one lock (the
            // composite key would otherwise reject the save).
            sql::query(
                r#"INSERT OR IGNORE INTO "BaseItemMetadataFields" ("Id", "ItemId") VALUES (?1, ?2)"#,
            )
            .bind(*field)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn add_locked_fields(
        &self,
        item_id: Uuid,
        field_ids: &[i32],
    ) -> Result<(), ServiceError> {
        let id = guid_to_db(item_id);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for field in field_ids {
            sql::query(
                r#"INSERT OR IGNORE INTO "BaseItemMetadataFields" ("Id", "ItemId") VALUES (?1, ?2)"#,
            )
            .bind(*field)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn set_item_image(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
    ) -> Result<(), ServiceError> {
        let item = guid_to_db(item_id);
        let disc = image_type_to_disc(image.image_type);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        // Replace any existing rows of this type (an uploaded image supersedes the
        // prior one of the same type).
        sql::query(r#"DELETE FROM "BaseItemImageInfos" WHERE "ItemId" = ?1 AND "ImageType" = ?2"#)
            .bind(&item)
            .bind(disc)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sql::query(
            r#"INSERT INTO "BaseItemImageInfos"
               ("Id", "ItemId", "ImageType", "Path", "Width", "Height", "DateModified")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
        )
        .bind(guid_to_db(Uuid::new_v4()))
        .bind(&item)
        .bind(disc)
        .bind(&image.path)
        .bind(i64::from(image.width))
        .bind(i64::from(image.height))
        .bind(datetime_to_db(image.date_modified))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn set_item_image_at_index(
        &self,
        item_id: Uuid,
        image: &ItemImageInfo,
        index: usize,
    ) -> Result<(), ServiceError> {
        use ferrofin_model::entities::ImageType;
        if image.image_type != ImageType::Backdrop {
            return self.set_item_image(item_id, image).await;
        }
        let item = guid_to_db(item_id);
        let kind = image_type_to_disc(image.image_type);
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        let rows = sql::query_scalar::<String>(
            r#"SELECT "Id" FROM "BaseItemImageInfos" WHERE "ItemId" = ?1 AND "ImageType" = ?2 ORDER BY rowid"#,
        ).bind(&item).bind(kind).fetch_all(&mut *tx).await.map_err(db_err)?;
        if let Some(id) = rows.get(index) {
            // UPDATE preserves both identity and insertion order of this slot.
            sql::query(
                r#"UPDATE "BaseItemImageInfos" SET "Path" = ?2, "Width" = ?3,
                "Height" = ?4, "Blurhash" = ?5, "DateModified" = ?6 WHERE "Id" = ?1"#,
            )
            .bind(id)
            .bind(&image.path)
            .bind(i64::from(image.width))
            .bind(i64::from(image.height))
            .bind(image.blur_hash.as_deref().map(str::as_bytes))
            .bind(datetime_to_db(image.date_modified))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        } else {
            sql::query(
                r#"INSERT INTO "BaseItemImageInfos"
                ("Id", "ItemId", "ImageType", "Path", "Width", "Height", "Blurhash", "DateModified")
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            )
            .bind(guid_to_db(Uuid::new_v4()))
            .bind(&item)
            .bind(kind)
            .bind(&image.path)
            .bind(i64::from(image.width))
            .bind(i64::from(image.height))
            .bind(image.blur_hash.as_deref().map(str::as_bytes))
            .bind(datetime_to_db(image.date_modified))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn delete_item_image(
        &self,
        item_id: Uuid,
        image_type: ferrofin_model::entities::ImageType,
        path: &str,
    ) -> Result<(), ServiceError> {
        // The rows as get_image_infos reads them, in its order; an adopted row
        // names its file by `%MetadataPath%` (`BaseItemRepository.Map`'s
        // `ExpandVirtualPath`). The one found goes by its id, so an edit of the
        // item's other images since the caller's read cannot change which.
        let rows: Vec<(String, String)> = sql::query_as(
            r#"SELECT "Id", "Path" FROM "BaseItemImageInfos"
                WHERE "ItemId" = ?1 AND "ImageType" = ?2 ORDER BY rowid"#,
        )
        .bind(guid_to_db(item_id))
        .bind(image_type_to_disc(image_type))
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        let Some((id, _)) = rows
            .iter()
            .find(|(_, stored)| self.virtual_paths.expand(stored) == path)
        else {
            return Ok(());
        };
        sql::query(r#"DELETE FROM "BaseItemImageInfos" WHERE "Id" = ?1"#)
            .bind(id)
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn reattach_user_data(&self, item: &BaseItemEntity) -> Result<(), ServiceError> {
        let id = Uuid::parse_str(&item.id).map_err(|e| ServiceError::Backend(e.to_string()))?;
        // A local version or a stacked part shares its primary's provider ids
        // and so its keys: retained history goes back to the primary, never
        // to one of the videos it owns.
        if guid_to_db(id) == PLACEHOLDER_ID || is_owned_video(item) {
            return Ok(());
        }
        // Usually nothing is detached, so ask a reader and leave the writer
        // free. The caller committed this item's keys first: history detached
        // after this read was detached after its destination was saved, which
        // the recovery sweep after a scan places (`reattach_all_user_data`;
        // for a refresh or a guide refresh, the next scan's), as it places
        // history detached just after this call returns.
        let detached: bool = sql::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM "UserData" WHERE "ItemId" = ?1)
                OR EXISTS(SELECT 1 FROM "FerrofinUserDataRetentionSnapshots")"#,
        )
        .bind(PLACEHOLDER_ID)
        .fetch_one(self.db.pool())
        .await
        .map_err(db_err)?;
        if !detached {
            return Ok(());
        }
        // The reattach reads what is still detached under the writer.
        // Reads before it writes: lock first (see `Database::writer`).
        let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
        for identity in
            crate::user_data_key_repository::load_identities(&mut tx, &[guid_to_db(id)]).await?
        {
            reattach_user_data_keys(
                &mut tx,
                &identity.id,
                &identity.keys,
                &identity.retention_keys,
            )
            .await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn user_data_detach_epoch(&self) -> Result<Option<i64>, ServiceError> {
        // Every detach (`detach_user_data`, from `delete_items` and the boot
        // repairs) inserts its source snapshots, and the table's
        // `AUTOINCREMENT` sequence never goes back, not even when expired
        // snapshots are purged.
        //
        // A scan that kept a number whose rows it could not see yet would never
        // look for them, which `begin_sequence_read` rules out.
        let mut tx = self.db.begin_sequence_read().await.map_err(db_err)?;
        let seq: Option<Option<i64>> = sql::query_scalar(
            r#"SELECT "seq" FROM "sqlite_sequence"
               WHERE "name" = 'FerrofinUserDataRetentionSnapshots'"#,
        )
        // By hand: what both have, `max("SnapshotId")`, goes back when expired
        // snapshots are purged, and a rule would have to know which column's
        // sequence a row of `sqlite_sequence` stands for.
        .on_postgres(
            r#"SELECT pg_sequence_last_value(pg_get_serial_sequence(
                 '"FerrofinUserDataRetentionSnapshots"', 'SnapshotId')::regclass)"#,
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(seq.flatten().unwrap_or(0)))
    }

    async fn reattach_all_user_data(&self) -> Result<(), ServiceError> {
        // Snapshot candidate keys once, rather than reading all detached
        // history again for each page. Actual state is read under the writer
        // transaction below. History detached concurrently after this snapshot
        // is picked up by the next scan or its destination's refresh.
        let retained: std::collections::HashSet<String> = sql::query_scalar::<String>(
            r#"SELECT "CustomDataKey" FROM "UserData" WHERE "ItemId" = ?1
               UNION SELECT "Key" FROM "FerrofinUserDataRetentionKeys" WHERE "Kind" = 'identity'"#,
        )
        .bind(PLACEHOLDER_ID)
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?
        .into_iter()
        .collect();
        if retained.is_empty() {
            return Ok(());
        }
        let mut after = String::new();
        loop {
            // Release the single writer between pages. No metadata read here
            // can become stale before its recovery write in this transaction.
            // Reads before it writes: lock first (see `Database::writer`).
            let mut tx = self.db.writer().begin_write().await.map_err(db_err)?;
            // Every row, paged by id; the videos another one owns (local
            // versions, stacked parts: owned, no extra) are no destination —
            // their primary is ([`is_owned_video`]).
            let page: Vec<(String, bool)> = sql::query_as(
                r#"SELECT "Id", ("OwnerId" IS NOT NULL AND "ExtraType" IS NULL)
                   FROM "BaseItems" WHERE "Id" > ?1 AND "Id" <> ?2
                   ORDER BY "Id" LIMIT 500"#,
            )
            .bind(&after)
            .bind(PLACEHOLDER_ID)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some((last, _)) = page.last() else {
                tx.commit().await.map_err(db_err)?;
                break;
            };
            after.clone_from(last);
            let ids: Vec<String> = page
                .into_iter()
                .filter(|(_, owned)| !owned)
                .map(|(id, _)| id)
                .collect();
            for identity in crate::user_data_key_repository::load_identities(&mut tx, &ids).await? {
                if retained.contains(&identity.id.to_lowercase())
                    || identity
                        .retention_keys
                        .iter()
                        .any(|key| retained.contains(key))
                {
                    reattach_user_data_keys(
                        &mut tx,
                        &identity.id,
                        &identity.keys,
                        &identity.retention_keys,
                    )
                    .await?;
                    // Keep candidates for later items/pages: this destination
                    // may already have state for some or all retained users.
                }
            }
            tx.commit().await.map_err(db_err)?;
        }
        Ok(())
    }

    async fn update_inherited_values(&self) -> Result<(), ServiceError> {
        // `ItemPersistenceService.cs:161-170`: one statement, so no transaction.
        sql::query(
            r#"DELETE FROM "ItemValuesMap" WHERE "ItemValueId" IN
               (SELECT "ItemValueId" FROM "ItemValues" WHERE "Type" = ?1)"#,
        )
        .bind(i32::from(ferrofin_db::enums::ItemValueType::InheritedTags))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

/// [`ItemPersistenceService::rekey_items`], and the boot repair that gives a
/// Jellyfin 10.11 local version its primary's kind
/// ([`crate::adoption_repairs::rehome_local_versions`]): every move in one
/// transaction, one savepoint each, so a move that fails is undone alone and
/// left out of the returned list. `kind` says whether the item changes what
/// it is ([`RekeyKind`]).
///
/// # Errors
/// Returns [`ServiceError`] if the transaction cannot be opened or committed.
pub(crate) async fn rekey_rows(
    db: &Database,
    moves: &[ItemRekey],
    kind: RekeyKind,
) -> Result<Vec<ItemRekey>, ServiceError> {
    rekey_rows_at(db, moves, &[], kind).await
}

/// [`rekey_rows`], each move also storing its item at a new path —
/// `paths[i]` for `moves[i]`, none for a move past its end — in that move's
/// savepoint, so no item is left moved without its path, or at its path
/// under the old id.
///
/// # Errors
/// Returns [`ServiceError`] if the transaction cannot be opened or committed.
pub(crate) async fn rekey_rows_at(
    db: &Database,
    moves: &[ItemRekey],
    paths: &[String],
    kind: RekeyKind,
) -> Result<Vec<ItemRekey>, ServiceError> {
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    // Reserve the writer before reading the schema: a deferred transaction
    // fails at its first write when another process commits in between, and a
    // boot repair runs this beside the previous version (CONTRIBUTING.md,
    // "Migrations and one-shot repairs").
    let mut tx = db.writer().begin_write().await.map_err(db_err)?;
    // Every reference moves inside the one transaction; the foreign
    // keys are checked once, at its end, against the moved rows.
    sql::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let references = rekey_references(&mut tx).await.map_err(db_err)?;
    let mut done = Vec::new();
    for (i, m) in moves.iter().enumerate() {
        // One savepoint per move: a move that fails is undone alone and
        // reported unmade, and the rest go ahead.
        let mut savepoint = tx.begin().await.map_err(db_err)?;
        match rekey_one_at(
            &mut savepoint,
            m,
            paths.get(i).map(String::as_str),
            &references,
            kind,
        )
        .await
        {
            Ok(made) => {
                savepoint.commit().await.map_err(db_err)?;
                if made {
                    done.push(m.clone());
                }
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    item_id = %m.from,
                    to = %m.to,
                    "could not move an item to its new kind's id; it keeps the old one"
                );
                savepoint.rollback().await.map_err(db_err)?;
            }
        }
    }
    tx.commit().await.map_err(db_err)?;
    if !done.is_empty() {
        // Ids and kinds changed, and merged rows went with their cascades: the cached library
        // set may name any of them.
        db.invalidate_libraries();
    }
    Ok(done)
}

/// What users made of each stored item of `ids`
/// ([`ItemPersistenceService::item_user_weights`]; also the boot repair's
/// fold, [`crate::adoption_repairs::rehome_local_versions`]).
///
/// # Errors
/// Returns [`ServiceError`] if the read fails.
pub(crate) async fn user_weights(
    db: &Database,
    ids: &[Uuid],
) -> Result<Vec<ItemUserWeight>, ServiceError> {
    let mut out = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let sql = item_user_weights_sql(chunk.len());
        let mut query = sql::query_as::<(String, bool, Option<String>, i32, bool, bool)>(
            sql::AssertSqlSafe(sql.as_str()),
        );
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (id, has_user_data, last_played, play_count, edited, linked) in
            query.fetch_all(db.pool()).await.map_err(db_err)?
        {
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            out.push(ItemUserWeight {
                id,
                has_user_data,
                last_played: last_played.as_deref().and_then(parse_stored_datetime),
                play_count: i64::from(play_count),
                edited,
                linked,
            });
        }
    }
    Ok(out)
}

/// What a [`rekey_rows`] move says of the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RekeyKind {
    /// Its kind changed (a scan resolved it as another): it is refreshed
    /// as the new kind on the next pass (`DateLastRefreshed` cleared) and
    /// its provider ids, a match for the old kind, go.
    Changed,
    /// Only its id and stored type change, not what it is — a Jellyfin
    /// 10.11 local alternate version stored as a `Video` that 12.x keeps as
    /// its primary's kind: it keeps its refresh stamp and provider ids (the
    /// same title's), so the move itself has no scan re-probe or re-match it
    /// (`adoption_repairs::rederive_adopted_versions` then clears an adopted
    /// local version's stamp).
    Represented,
}

/// Columns that hold an item id without a foreign key on it. History
/// (`ActivityLogs`, playback sessions) and display preferences stay on the
/// old id: they record what was, and a leaf item has none worth carrying.
const REKEY_LOOSE_REFERENCES: [(&str, &str); 5] = [
    ("BaseItems", "PrimaryVersionId"),
    ("BaseItems", "SeriesId"),
    ("BaseItems", "SeasonId"),
    ("MediaSegments", "ItemId"),
    ("TrickplayInfos", "ItemId"),
];

/// The stored paths that may lie in a folder named after an item.
/// One reference to a `BaseItems` row a re-key or a merge carries: its
/// table, its column, and whether its foreign key cascades a delete (`false`
/// for the loose references, which have none).
type RekeyReference = (String, String, bool);

const REKEY_PATH_COLUMNS: [(&str, &str); 3] = [
    ("BaseItemImageInfos", "Path"),
    ("MediaStreamInfos", "Path"),
    ("Chapters", "ImagePath"),
];

/// What a re-key carries: every foreign key on `BaseItems`, read off the schema
/// so that a table added later moves too, and [`REKEY_LOOSE_REFERENCES`].
async fn rekey_references(conn: &mut sql::Conn<'_>) -> Result<Vec<RekeyReference>, sqlx::Error> {
    let mut references: Vec<RekeyReference> = sql::query_as(
        r#"SELECT m."name", p."from", upper(p."on_delete") = 'CASCADE'
           FROM "sqlite_master" m
           JOIN pragma_foreign_key_list(m."name") p
           WHERE m."type" = 'table' AND p."table" = 'BaseItems' COLLATE NOCASE
             AND (p."to" IS NULL OR p."to" = 'Id' COLLATE NOCASE)"#,
    )
    // By hand: each database keeps its foreign keys in a catalog of its own, so no
    // text reads both, and a rule would serve this one statement.
    .on_postgres(
        r#"SELECT c.relname::text, a.attname::text, f.confdeltype = 'c'
           FROM pg_constraint f
           JOIN pg_class c ON c.oid = f.conrelid
           JOIN pg_attribute a ON a.attrelid = f.conrelid AND a.attnum = f.conkey[1]
           WHERE f.contype = 'f' AND f.confrelid = '"BaseItems"'::regclass"#,
    )
    .fetch_all(conn)
    .await?;
    references.extend(
        REKEY_LOOSE_REFERENCES
            .iter()
            .map(|(table, column)| ((*table).to_owned(), (*column).to_owned(), false)),
    );
    Ok(references)
}

/// One [`ItemPersistenceService::rekey_items`] move and the merges into its
/// target, inside the caller's transaction: `false` when the old id is not
/// stored or the new one is (for a merge alone, `from` = `to`: when it is
/// not stored). A stored target among the merged rows folds into `from`
/// first, which then moves to its id.
async fn rekey_one(
    conn: &mut sql::Conn<'_>,
    m: &ItemRekey,
    references: &[RekeyReference],
    kind: RekeyKind,
) -> Result<bool, sqlx::Error> {
    if m.from == m.to {
        if !is_stored(conn, m.to).await? {
            return Ok(false);
        }
    } else {
        if m.merged.contains(&m.to) && is_stored(conn, m.from).await? {
            merge_one(conn, (m.to, m.from), m.extra, references).await?;
        }
        if !move_one(conn, m, references, kind).await? {
            return Ok(false);
        }
    }
    for &loser in m.merged.iter().filter(|&&id| id != m.to) {
        merge_one(conn, (loser, m.to), m.extra, references).await?;
    }
    Ok(true)
}

/// [`rekey_one`], then the moved item's new `path`, if it has one, and —
/// when the move lists rows to fold into it — its users' rows brought into
/// agreement ([`agree_user_data`]).
async fn rekey_one_at(
    conn: &mut sql::Conn<'_>,
    m: &ItemRekey,
    path: Option<&str>,
    references: &[RekeyReference],
    kind: RekeyKind,
) -> Result<bool, ServiceError> {
    let made = rekey_one(conn, m, references, kind).await.map_err(db_err)?;
    if made && let Some(path) = path {
        set_item_path_in(conn, m.to, path).await.map_err(db_err)?;
    }
    if made && !m.merged.is_empty() {
        agree_user_data(conn, m.to).await?;
    }
    Ok(made)
}

/// Whether a `BaseItems` row has the id `id`.
async fn is_stored(conn: &mut sql::Conn<'_>, id: Uuid) -> Result<bool, sqlx::Error> {
    let stored: Option<String> =
        sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_optional(&mut *conn)
            .await?;
    Ok(stored.is_some())
}

/// Folds stored row `loser` into item `to`, inside the caller's transaction
/// (both stand for one item at one path; [`ItemRekey::merged`]): its user
/// data moves to `to` — its own guid-keyed row renamed — where `to` has none
/// for that user and key, and replaces `to`'s where it was played later
/// (then more often), as upstream keeps the best of duplicate user data
/// (`ItemPersistenceService.cs:103-110`); every other row's reference to it
/// (its extras' `OwnerId`, a playlist's or collection's entry, a version's
/// `PrimaryVersionId`, …) follows, an entry the container already holds
/// for `to` dropped. Its version link goes to `to` when `to` has none (its
/// `PrimaryVersionId`, presentation key and version `OwnerId`); else the
/// containers' version entries for it go. A reference the two rows held to
/// each other leaves none to itself. What is keyed by its id without a
/// cascading foreign key (media segments, trickplay) moves to `to` where
/// `to` has none in that table, else goes; its Intro Skipper rows follow by
/// that extension's rule ([`crate::intro_skipper_repository::fold_item_rows`]).
/// Then the row is deleted, its own data (streams, images, people, …) with
/// it. A `loser` not stored is skipped. [`rekey_one_at`] brings the kept
/// item's user-data rows into agreement once the move's folds are done.
async fn merge_one(
    conn: &mut sql::Conn<'_>,
    (loser, to): (Uuid, Uuid),
    extra: bool,
    references: &[RekeyReference],
) -> Result<(), sqlx::Error> {
    let (from, into) = (guid_to_db(loser), guid_to_db(to));
    let stored: Option<String> =
        sql::query_scalar(r#"SELECT "Type" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&from)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(loser_type) = stored else {
        return Ok(());
    };
    merge_user_data(conn, loser, to).await?;
    carry_version_link(conn, (loser, to), extra, references).await?;
    crate::intro_skipper_repository::fold_item_rows(
        conn,
        loser,
        to,
        crate::intro_skipper_repository::listable_type(&loser_type),
    )
    .await?;
    for reference in references
        .iter()
        .filter(|(table, ..)| !table.eq_ignore_ascii_case("UserData"))
    {
        let (table, column, cascades) = reference;
        let mut held = false;
        if !cascades && column.eq_ignore_ascii_case("ItemId") {
            let sql = format!(r#"SELECT EXISTS (SELECT 1 FROM "{table}" WHERE "ItemId" = ?1)"#);
            held = sql::query_scalar(sql::AssertSqlSafe(sql))
                .bind(&into)
                .fetch_one(&mut *conn)
                .await?;
        }
        for sql in merge_statements(reference, held) {
            sql::query(sql::AssertSqlSafe(sql))
                .bind(&into)
                .bind(&from)
                .execute(&mut *conn)
                .await?;
        }
    }
    // A version keyed by the loser's presentation key follows the target.
    sql::query(
        r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?1
           WHERE "PresentationUniqueKey" = ?2 AND "Id" <> ?3"#,
    )
    .bind(to.simple().to_string())
    .bind(loser.simple().to_string())
    .bind(&from)
    .execute(&mut *conn)
    .await?;
    sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(&from)
        .execute(&mut *conn)
        .await?;
    // The two rows linked to each other (one a version, an extra or an entry
    // of the other): the kept row names itself nowhere.
    sql::query(
        r#"UPDATE "BaseItems" SET "PrimaryVersionId" = NULL, "PresentationUniqueKey" = ?2
           WHERE "Id" = ?1 AND "PrimaryVersionId" = ?1"#,
    )
    .bind(&into)
    .bind(to.simple().to_string())
    .execute(&mut *conn)
    .await?;
    sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = NULL WHERE "Id" = ?1 AND "OwnerId" = ?1"#)
        .bind(&into)
        .execute(&mut *conn)
        .await?;
    for table in link_tables(references) {
        let sql = format!(r#"DELETE FROM "{table}" WHERE "ParentId" = ?1 AND "ChildId" = ?1"#);
        sql::query(sql::AssertSqlSafe(sql))
            .bind(&into)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// How [`merge_one`] carries the rows of one reference from item `?2` to item
/// `?1`. `held`, read only for an `ItemId` that does not cascade, is whether the
/// table has rows of `?1` already.
fn merge_statements((table, column, cascades): &RekeyReference, held: bool) -> Vec<String> {
    let mut statements = Vec::new();
    if column.eq_ignore_ascii_case("ItemId") {
        // The loser's own data: a cascading key deletes it with the row;
        // what has none moves where the target has none, else goes.
        if *cascades {
            return statements;
        }
        if !held {
            statements.push(format!(
                r#"UPDATE OR IGNORE "{table}" SET "ItemId" = ?1 WHERE "ItemId" = ?2"#
            ));
        }
        statements.push(format!(r#"DELETE FROM "{table}" WHERE "ItemId" = ?2"#));
    } else if table.eq_ignore_ascii_case("BaseItems") {
        statements.push(format!(
            r#"UPDATE "BaseItems" SET "{column}" = ?1 WHERE "{column}" = ?2"#
        ));
    } else {
        if column.eq_ignore_ascii_case("ChildId") {
            // A container that already holds the target drops the loser.
            statements.push(format!(
                r#"DELETE FROM "{table}" WHERE "ChildId" = ?2 AND "ParentId" IN
                     (SELECT "ParentId" FROM "{table}" WHERE "ChildId" = ?1)"#
            ));
        }
        statements.push(format!(
            r#"UPDATE OR IGNORE "{table}" SET "{column}" = ?1 WHERE "{column}" = ?2"#
        ));
        statements.push(format!(r#"DELETE FROM "{table}" WHERE "{column}" = ?2"#));
    }
    statements
}

/// [`merge_one`]'s user data: `loser`'s rows move to `to`, its guid-keyed
/// row renamed; on a (user, key) both hold, the row played later (then more
/// often) stays. That leaves a user's rows of `to` under different keys
/// free to disagree; [`agree_user_data`] settles them once the move's
/// folds are done.
async fn merge_user_data(
    conn: &mut sql::Conn<'_>,
    loser: Uuid,
    to: Uuid,
) -> Result<(), sqlx::Error> {
    let (from, into) = (guid_to_db(loser), guid_to_db(to));
    // The loser's own rows first: its guid-keyed row and one it holds under
    // the target's guid key (a user's row for both) would meet on renaming.
    keep_one_of_renamed_keys(conn, &from, (&loser.to_string(), &to.to_string())).await?;
    // The key a loser's row takes: its guid-keyed row is renamed.
    let key = r#"CASE WHEN l."CustomDataKey" = ?3 THEN ?4 ELSE l."CustomDataKey" END"#;
    let beats = USER_DATA_BEATS;
    for sql in [
        // The target's rows a loser's row beats go…
        format!(
            r#"DELETE FROM "UserData" AS w WHERE w."ItemId" = ?2 AND EXISTS (
                 SELECT 1 FROM "UserData" AS l WHERE l."ItemId" = ?1
                   AND l."UserId" = w."UserId" AND {key} = w."CustomDataKey" AND {beats})"#
        ),
        // …the loser's rows the target's still beat go…
        format!(
            r#"DELETE FROM "UserData" AS l WHERE l."ItemId" = ?1 AND EXISTS (
                 SELECT 1 FROM "UserData" AS w WHERE w."ItemId" = ?2
                   AND w."UserId" = l."UserId" AND w."CustomDataKey" = {key})"#
        ),
        // …and the rest move.
        format!(
            r#"UPDATE "UserData" AS l SET "ItemId" = ?2, "CustomDataKey" = {key}
               WHERE l."ItemId" = ?1"#
        ),
    ] {
        sql::query(sql::AssertSqlSafe(sql))
            .bind(&from)
            .bind(&into)
            .bind(loser.to_string())
            .bind(to.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Played later, then more often: user-data row `l` beats `w`, as upstream
/// keeps the best of duplicate user data (`ItemPersistenceService.cs:103-110`).
const USER_DATA_BEATS: &str = r#"(coalesce(julianday(l."LastPlayedDate"), -1)
                      > coalesce(julianday(w."LastPlayedDate"), -1)
                    OR (coalesce(julianday(l."LastPlayedDate"), -1)
                          = coalesce(julianday(w."LastPlayedDate"), -1)
                        AND l."PlayCount" > w."PlayCount"))"#;

/// After a fold into item `to`, inside the caller's transaction: each user's
/// `UserData` rows of `to` take the nine user fields of the row its DTO
/// reads, the first of `to`'s user-data keys the user holds
/// (`ResolveUserDataRow`, [`crate::user_data_keys::user_data_keys`]). A user
/// holding none of them takes the row upstream's harmonize routine would
/// keep: played latest, then most often, then furthest, then the lowest key
/// ([`crate::adoption_repairs::harmonize_conflicting_user_data`]; the dates
/// are compared to the millisecond here, through `julianday`).
///
/// The keys are the item's as stored when the move is done. A move that
/// changes what the item is ([`RekeyKind::Changed`]) has dropped its
/// provider ids unless the item is locked, so a movie's keys are then its id
/// alone until a refresh matches it again: its guid-keyed row is the one the
/// DTO reads, and the one the others take.
///
/// [`merge_user_data`] resolves history per key, so without this a user's
/// rows of the kept item can disagree: one key played, another resumable or
/// a favourite. The DTO reads one of them, but the list filters (`IsPlayed`,
/// `IsResumable`, `IsFavorite`) match any, so the item would sit in a list
/// its DTO contradicts until the user's next save of it brought the rows
/// into line (`UserDataManager`'s retired-key update). This is that update,
/// made by the fold. It follows the row the DTO reads, not the latest play:
/// where the user holds one of the keys it changes nothing the DTO reads,
/// only the rows the lists match, and an explicit unplay under that key is
/// never undone by an older row's play. (Holding none, the DTO reads the row
/// with the lowest key before the fold; the fold gives every row the values of
/// the one played latest, so what the DTO shows can change.)
///
/// No row is deleted; `CustomDataKey` and `RetentionDate` stay, and a
/// user's source row is left as it is.
///
/// # Errors
/// Returns [`ServiceError`] if the item's keys or the update fail.
async fn agree_user_data(conn: &mut sql::Conn<'_>, to: Uuid) -> Result<(), ServiceError> {
    let keys = crate::user_data_key_repository::load_keys(conn, to)
        .await?
        .unwrap_or_else(|| vec![to.to_string()]);
    let keys = serde_json::to_string(&keys).map_err(|e| ServiceError::backend(e.to_string()))?;
    sql::query(AGREE_USER_DATA)
        .bind(guid_to_db(to))
        .bind(keys)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// [`agree_user_data`]'s statement: item `?1`, its user-data keys `?2` (a
/// JSON array, in order). `source` names each user's row to copy, chosen
/// before anything is written; only users holding more than one row are
/// touched. The values are copied as stored, the date's text included, so
/// the rows agree byte for byte.
const AGREE_USER_DATA: &str = r#"WITH source AS MATERIALIZED (
       SELECT held."UserId", (
           SELECT s."CustomDataKey" FROM "UserData" AS s
           LEFT JOIN json_each(?2) AS k ON k.value = s."CustomDataKey"
           WHERE s."ItemId" = ?1 AND s."UserId" = held."UserId"
           ORDER BY k.key IS NULL, k.key, julianday(s."LastPlayedDate") DESC,
                    s."PlayCount" DESC, s."PlaybackPositionTicks" DESC, s."CustomDataKey"
           LIMIT 1) AS "CustomDataKey"
       FROM "UserData" AS held WHERE held."ItemId" = ?1
       GROUP BY held."UserId" HAVING COUNT(*) > 1
   )
   UPDATE "UserData" AS r SET
       "AudioStreamIndex" = s."AudioStreamIndex", "IsFavorite" = s."IsFavorite",
       "LastPlayedDate" = s."LastPlayedDate", "Likes" = s."Likes",
       "PlaybackPositionTicks" = s."PlaybackPositionTicks", "PlayCount" = s."PlayCount",
       "Played" = s."Played", "Rating" = s."Rating",
       "SubtitleStreamIndex" = s."SubtitleStreamIndex"
   FROM source CROSS JOIN "UserData" AS s
   WHERE s."ItemId" = ?1 AND s."UserId" = source."UserId"
     AND s."CustomDataKey" = source."CustomDataKey"
     AND r."ItemId" = ?1 AND r."UserId" = source."UserId"
     AND r."CustomDataKey" <> source."CustomDataKey""#;

/// Before item `item`'s user-data rows keyed `old` are renamed to `new`:
/// where a user has a row under each, the one played later (then more
/// often) stays, so the rename meets no primary key.
async fn keep_one_of_renamed_keys(
    conn: &mut sql::Conn<'_>,
    item: &str,
    (old, new): (&str, &str),
) -> Result<(), sqlx::Error> {
    for sql in [
        format!(
            r#"DELETE FROM "UserData" AS w WHERE w."ItemId" = ?1 AND w."CustomDataKey" = ?3
               AND EXISTS (SELECT 1 FROM "UserData" AS l WHERE l."ItemId" = ?1
                 AND l."UserId" = w."UserId" AND l."CustomDataKey" = ?2 AND {USER_DATA_BEATS})"#
        ),
        r#"DELETE FROM "UserData" AS l WHERE l."ItemId" = ?1 AND l."CustomDataKey" = ?2
             AND EXISTS (SELECT 1 FROM "UserData" AS w WHERE w."ItemId" = ?1
               AND w."UserId" = l."UserId" AND w."CustomDataKey" = ?3)"#
            .to_owned(),
    ] {
        sql::query(sql::AssertSqlSafe(sql))
            .bind(item)
            .bind(old)
            .bind(new)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The link tables among `references`: those whose `ChildId` names an item
/// (`LinkedChildren`).
fn link_tables(references: &[RekeyReference]) -> impl Iterator<Item = &str> {
    references
        .iter()
        .filter(|(_, column, _)| column.eq_ignore_ascii_case("ChildId"))
        .map(|(table, ..)| table.as_str())
}

/// A row's `(PrimaryVersionId, PresentationUniqueKey, OwnerId, ExtraType)`.
type VersionLink = (Option<String>, Option<String>, Option<String>, Option<i32>);

/// [`merge_one`]'s version link: when `loser` is a version of another item
/// (`PrimaryVersionId`) and `to` is a version of none, `to` takes its link —
/// the primary, the presentation key and, for a version stored under its
/// primary (`OwnerId` = `PrimaryVersionId`, no `ExtraType`), the owner — so
/// the containers' version entries re-pointed to `to` agree with it; when
/// `to` already is another item's version, or is an extra (`extra`), those
/// entries for `loser` go
/// (`ChildType` 2 and 3: local and linked alternate versions). A link
/// between the two rows themselves is no link.
async fn carry_version_link(
    conn: &mut sql::Conn<'_>,
    (loser, to): (Uuid, Uuid),
    extra: bool,
    references: &[RekeyReference],
) -> Result<(), sqlx::Error> {
    let (from, into) = (guid_to_db(loser), guid_to_db(to));
    let mine = |id: &Option<String>| {
        id.as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(&from) || id.eq_ignore_ascii_case(&into))
    };
    let lost: Option<VersionLink> = sql::query_as(
        r#"SELECT "PrimaryVersionId", "PresentationUniqueKey", "OwnerId", "ExtraType"
               FROM "BaseItems" WHERE "Id" = ?1"#,
    )
    .bind(&from)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((Some(primary), key, owner, extra_type)) = lost else {
        return Ok(());
    };
    if mine(&Some(primary.clone())) {
        return Ok(());
    }
    let kept: Option<Option<String>> =
        sql::query_scalar(r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&into)
            .fetch_optional(&mut *conn)
            .await?;
    let kept = kept.flatten();
    if !extra && (kept.is_none() || mine(&kept)) {
        let owned_as_version = extra_type.is_none()
            && owner
                .as_deref()
                .is_some_and(|owner| owner.eq_ignore_ascii_case(&primary));
        sql::query(
            r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2, "PresentationUniqueKey" = ?3,
                 "OwnerId" = CASE WHEN ?4 AND "OwnerId" IS NULL AND "ExtraType" IS NULL
                                  THEN ?2 ELSE "OwnerId" END
               WHERE "Id" = ?1"#,
        )
        .bind(&into)
        .bind(&primary)
        .bind(key)
        .bind(owned_as_version)
        .execute(&mut *conn)
        .await?;
    } else {
        for table in link_tables(references) {
            let sql =
                format!(r#"DELETE FROM "{table}" WHERE "ChildId" = ?1 AND "ChildType" IN (2, 3)"#);
            sql::query(sql::AssertSqlSafe(sql))
                .bind(&from)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// The move of one [`ItemPersistenceService::rekey_items`] entry, inside the
/// caller's transaction: `false` when the old id is not stored or the new
/// one is.
async fn move_one(
    conn: &mut sql::Conn<'_>,
    m: &ItemRekey,
    references: &[RekeyReference],
    kind: RekeyKind,
) -> Result<bool, sqlx::Error> {
    let (from, to) = (guid_to_db(m.from), guid_to_db(m.to));
    let stored: Vec<(String, bool, String)> =
        sql::query_as(r#"SELECT "Id", "IsLocked", "Type" FROM "BaseItems" WHERE "Id" IN (?1, ?2)"#)
            .bind(&from)
            .bind(&to)
            .fetch_all(&mut *conn)
            .await?;
    let Some((_, locked, old_type)) = stored.iter().find(|(id, ..)| *id == from) else {
        return Ok(false);
    };
    let locked = *locked;
    if stored.iter().any(|(id, ..)| *id == to) {
        return Ok(false);
    }
    // Only an episode or a movie (or what becomes one) is named in a
    // season's settled list.
    let listed = crate::intro_skipper_repository::listable_type(old_type)
        || crate::intro_skipper_repository::listable_type(&m.type_name);
    // Rows without a foreign key can outlive an item an older scan pruned:
    // whatever is still keyed by the unstored new id is stale.
    for sql in [
        r#"DELETE FROM "MediaSegments" WHERE "ItemId" = ?1"#,
        r#"DELETE FROM "TrickplayInfos" WHERE "ItemId" = ?1"#,
    ] {
        sql::query(sql).bind(&to).execute(&mut *conn).await?;
    }
    // The Intro Skipper's rows (lowercase ids, some inside JSON lists; no
    // foreign key reaches them): segments, exclusions, season state.
    crate::intro_skipper_repository::move_item_rows(conn, m.from, m.to, listed).await?;
    for (table, column, _) in references {
        let sql = format!(r#"UPDATE "{table}" SET "{column}" = ?1 WHERE "{column}" = ?2"#);
        sql::query(sql::AssertSqlSafe(sql))
            .bind(&to)
            .bind(&from)
            .execute(&mut *conn)
            .await?;
    }
    // Paths stored under a folder named after the item follow its rename.
    for (old, new) in &m.dirs {
        for (table, column) in REKEY_PATH_COLUMNS {
            let sql = format!(
                r#"UPDATE "{table}" SET "{column}" = ?2 || substr("{column}", length(?1) + 1)
                   WHERE "ItemId" = ?3 AND substr("{column}", 1, length(?1) + 1) = ?1 || ?4"#
            );
            sql::query(sql::AssertSqlSafe(sql))
                .bind(old)
                .bind(new)
                .bind(&to)
                .bind(std::path::MAIN_SEPARATOR_STR)
                .execute(&mut *conn)
                .await?;
        }
    }
    // The item's own user-data row is keyed by its id as well
    // (`UserDataManager`'s guid row, lowercase hyphenated).
    keep_one_of_renamed_keys(conn, &to, (&m.from.to_string(), &m.to.to_string())).await?;
    sql::query(
        r#"UPDATE "UserData" SET "CustomDataKey" = ?1
           WHERE "ItemId" = ?2 AND "CustomDataKey" = ?3"#,
    )
    .bind(m.to.to_string())
    .bind(&to)
    .bind(m.from.to_string())
    .execute(&mut *conn)
    .await?;
    // The row takes its new kind and — when that changes what it is — is
    // refreshed as one on the next pass (`DateLastRefreshed` cleared).
    // `IsMovie` is false for every kind the scan plans, a `Movie` too
    // (upstream writes it for Live TV programs only); an older scan's
    // `Movie` stored true.
    let changed = kind == RekeyKind::Changed;
    sql::query(
        r#"UPDATE "BaseItems" SET "Id" = ?1, "Type" = ?2, "IsMovie" = 0,
           "DateLastRefreshed" = CASE WHEN ?4 THEN NULL ELSE "DateLastRefreshed" END
           WHERE "Id" = ?3"#,
    )
    .bind(&to)
    .bind(&m.type_name)
    .bind(&from)
    .bind(changed)
    .execute(&mut *conn)
    .await?;
    // A merged version keyed by the old id's presentation key follows it;
    // the item's own key is derived anew when the scan saves it.
    sql::query(
        r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?1
           WHERE "PresentationUniqueKey" = ?2"#,
    )
    .bind(m.to.simple().to_string())
    .bind(m.from.simple().to_string())
    .execute(&mut *conn)
    .await?;
    // Provider ids name a match for the old kind (a movie's TMDB id is no
    // episode's): the new kind's first refresh matches it afresh. A locked
    // item refreshes nothing, so it keeps what the user set; an item whose
    // kind changed only in representation keeps them too.
    if changed && !locked {
        sql::query(r#"DELETE FROM "BaseItemProviders" WHERE "ItemId" = ?1"#)
            .bind(&to)
            .execute(&mut *conn)
            .await?;
    }
    Ok(true)
}

/// The `FerrofinMeta` key prefix recording, per library (its stored
/// `CollectionFolder` id follows), the scanner generation whose full scan last
/// went over it ([`ItemPersistenceService::record_library_scanned`]).
const LIBRARY_SCANNED_KEY_PREFIX: &str = "library_scanned_by:";

/// Whether `item` is a video another one owns — a local alternate version
/// or a stacked part (`OwnerId` set, no `ExtraType`) — which retained user
/// data never recovers onto: it shares its primary's provider ids, and so
/// the keys history is matched by.
fn is_owned_video(item: &BaseItemEntity) -> bool {
    item.extra_type.is_none()
        && item
            .owner_id
            .as_deref()
            .and_then(|o| Uuid::parse_str(o).ok())
            .is_some_and(|o| !o.is_nil())
}

/// `data` with its `LocalAlternateVersions` set to `paths`, every other key
/// kept; `None` for a blob that is not a JSON object (never rewritten).
fn with_local_versions(data: Option<&str>, paths: &[String]) -> Option<String> {
    let mut object = match data.filter(|d| !d.is_empty()) {
        None => serde_json::Map::new(),
        Some(text) => match serde_json::from_str::<serde_json::Value>(text).ok()? {
            serde_json::Value::Object(map) => map,
            _ => return None,
        },
    };
    object.insert(
        "LocalAlternateVersions".to_owned(),
        serde_json::Value::Array(
            paths
                .iter()
                .map(|p| serde_json::Value::String(p.clone()))
                .collect(),
        ),
    );
    serde_json::to_string(&serde_json::Value::Object(object)).ok()
}

/// .NET `string.Equals(a, b, StringComparison.OrdinalIgnoreCase)`.
fn equals_ignore_case(a: &str, b: &str) -> bool {
    ferrofin_util::string_extensions::equals_ordinal_ignore_case(a, b)
}

/// `LinkedChildren.ChildType` of a file-based version
/// (`LinkedChildType.LocalAlternateVersion`).
const LOCAL_ALTERNATE_VERSION: i64 = 2;

/// `LinkedChildren.ChildType` of a merged version
/// (`LinkedChildType.LinkedAlternateVersion`).
const LINKED_ALTERNATE_VERSION: i64 = 3;

/// Whether a `LinkedChildren` row is a version row: a local or a linked
/// alternate version.
fn is_version_link(child_type: i64) -> bool {
    matches!(
        child_type,
        LOCAL_ALTERNATE_VERSION | LINKED_ALTERNATE_VERSION
    )
}

/// A row's version state, as [`local_version_writes`] reads it.
struct VersionState {
    /// `OwnerId` of an owned row that is no extra — a stacked part or a local
    /// alternate of that owner.
    owner: Option<Uuid>,
    /// `PrimaryVersionId`.
    primary: Option<Uuid>,
}

/// What [`ItemPersistenceService::sync_local_versions`] writes for one
/// group — nothing ([`is_empty`](Self::is_empty)) when the stored rows
/// already agree.
#[derive(Debug, Default)]
struct LocalVersionWrites {
    /// The primary's version rows as they are to stand — `(ChildId,
    /// ChildType, SortOrder)` — when they differ from the stored ones.
    rows: Option<Vec<(Uuid, i64, i64)>>,
    /// Versions to point at the primary.
    demote: Vec<Uuid>,
    /// Released versions to point at nothing.
    release: Vec<Uuid>,
    /// Listed versions that are not stored (skipped, as upstream does).
    missing: Vec<Uuid>,
    /// Version rows to drop under another parent, `(ParentId, ChildId)`: the
    /// merge that pointed the primary at one of its own local versions.
    unlink: Vec<(Uuid, Uuid)>,
}

impl LocalVersionWrites {
    fn is_empty(&self) -> bool {
        self.rows.is_none()
            && self.demote.is_empty()
            && self.release.is_empty()
            && self.unlink.is_empty()
    }
}

/// Every `LinkedChildren` row under each of `parents`, by parent:
/// `(ChildId, ChildType, SortOrder)` in `SortOrder` order.
pub(crate) async fn links_under(
    conn: &mut sql::Conn<'_>,
    parents: &[Uuid],
) -> Result<HashMap<Uuid, Vec<(Uuid, i64, i64)>>, sqlx::Error> {
    let mut links: HashMap<Uuid, Vec<(Uuid, i64, i64)>> = HashMap::new();
    for chunk in parents.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let sql = format!(
            r#"SELECT "ParentId", "ChildId", "ChildType", "SortOrder" FROM "LinkedChildren"
               WHERE "ParentId" IN ({}) ORDER BY "ParentId", "SortOrder""#,
            ferrofin_db::numbered_placeholders(1..=chunk.len())
        );
        let mut query = sql::query_as::<(String, String, i32, i64)>(sql::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (parent, child, child_type, sort) in query.fetch_all(&mut *conn).await? {
            if let (Ok(parent), Ok(child)) = (Uuid::parse_str(&parent), Uuid::parse_str(&child)) {
                links
                    .entry(parent)
                    .or_default()
                    .push((child, i64::from(child_type), sort));
            }
        }
    }
    Ok(links)
}

/// The version state of each stored row of `ids`.
async fn version_states(
    conn: &mut sql::Conn<'_>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, VersionState>, sqlx::Error> {
    let parse = |id: Option<String>| id.and_then(|id| Uuid::parse_str(&id).ok());
    let mut states = HashMap::new();
    for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let sql = format!(
            r#"SELECT "Id", "OwnerId", "ExtraType", "PrimaryVersionId"
               FROM "BaseItems" WHERE "Id" IN ({})"#,
            ferrofin_db::numbered_placeholders(1..=chunk.len())
        );
        let mut query = sql::query_as::<(String, Option<String>, Option<i32>, Option<String>)>(
            sql::AssertSqlSafe(sql),
        );
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (id, owner, extra, primary) in query.fetch_all(&mut *conn).await? {
            let Ok(id) = Uuid::parse_str(&id) else {
                continue;
            };
            let state = VersionState {
                owner: parse(owner).filter(|_| extra.is_none()),
                primary: parse(primary),
            };
            states.insert(id, state);
        }
    }
    Ok(states)
}

/// Decides [`ItemPersistenceService::sync_local_versions`] for each of
/// `groups`, in order, from the rows as stored — two batched reads for all
/// of them: the rows under the primaries, and the version state of every
/// row they name.
async fn local_version_writes(
    conn: &mut sql::Conn<'_>,
    groups: &[LocalVersionGroup],
) -> Result<Vec<LocalVersionWrites>, sqlx::Error> {
    let primaries: Vec<Uuid> = groups.iter().map(|g| g.primary).collect();
    let links = links_under(conn, &primaries).await?;
    let mut ids: Vec<Uuid> = groups
        .iter()
        .flat_map(|g| {
            std::iter::once(g.primary)
                .chain(g.versions.iter().flatten().copied())
                .chain(g.released.iter().copied())
        })
        .chain(links.values().flatten().map(|(child, ..)| *child))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let states = version_states(conn, &ids).await?;
    let mut writes: Vec<LocalVersionWrites> = groups
        .iter()
        .map(|group| {
            let own = links.get(&group.primary).map_or(&[][..], Vec::as_slice);
            group_writes(group, own, &states)
        })
        .collect();
    // All of them decide from one read: a version that moved from one
    // primary to another in the same scan is released by the old group and
    // demoted by the new one. The new group's list wins.
    let listed: std::collections::HashSet<Uuid> = groups
        .iter()
        .flat_map(|g| g.versions.iter().flatten().copied())
        .collect();
    for w in &mut writes {
        w.release.retain(|id| !listed.contains(id));
    }
    Ok(writes)
}

/// One group's [`local_version_writes`] — the version part of upstream's
/// `UpdateOrInsertItems` for a saved video (`ItemPersistenceService.cs:
/// 651-780`), over the primary's stored rows `own` and the rows' `states`:
///
/// - the listed versions take `ChildType` 2 rows under the primary, first
///   and in order; a version listed twice and a version not stored
///   (`:705-714`) are left out, and so is the primary itself (upstream
///   writes that row but never points the video at itself, `:730`, and
///   `RepairAlternateVersionLinks` skips a self-link). Local outranks linked within the
///   primary's list (`:688-692`): the pair's type-3 row becomes the type-2
///   one. Rows under other parents are never touched — only upstream's
///   one-shot `RepairAlternateVersionLinks` ranks across parents;
/// - upstream rewrites all of a saved video's version rows from its
///   `LocalAlternateVersions` and `LinkedAlternateVersions`; a scan here
///   knows only the first, so a row the scanner did not make — a merge's
///   (type 3; type 2 where Ferrofin once wrote a same-folder merge so,
///   until `retype_merged_version_links` re-types it) — is kept behind the
///   listed ones. The type alone is not trusted: the scanner's rows are
///   those whose child the primary owns (`OwnerId`, no extra) while the
///   group is known, and those in `released`; one of them no longer listed
///   goes (`:758-781`). Upstream also deletes such an owned child; here the
///   row stays for the scan's prune to judge (owner decision D9b);
/// - each listed version not yet pointing at the primary is demoted
///   (`:727-756`): `PrimaryVersionId` = the primary and
///   `PresentationUniqueKey` = its "N" id;
/// - a primary that a merge pointed at one of its own listed versions — a
///   type-3 row under the version — is released from it, local beating
///   linked as within one list (`:688-692`): the primary points at nothing
///   again, with its own id as its key, the merge's row for the pair goes,
///   and the version is demoted to it like any other. Upstream skips that
///   version's demotion (`:731`) and keeps the primary's pointer, which
///   leaves the version owned by the primary and the primary merged onto the
///   version — the whole group hidden, no next-up candidate. That is not
///   ported. Other versions merged onto the old target stay as they are,
///   one level further from the group's primary;
/// - a released version still pointing at the primary and no longer owned
///   by it points at nothing again, with its own id as its key.
fn group_writes(
    group: &LocalVersionGroup,
    own: &[(Uuid, i64, i64)],
    states: &HashMap<Uuid, VersionState>,
) -> LocalVersionWrites {
    let mut writes = LocalVersionWrites::default();
    let primary = group.primary;
    let Some(head) = states.get(&primary) else {
        return writes;
    };
    let mut seen = std::collections::HashSet::from([primary]);
    let (listed, missing): (Vec<Uuid>, Vec<Uuid>) = group
        .versions
        .iter()
        .flatten()
        .copied()
        .filter(|v| seen.insert(*v))
        .partition(|v| states.contains_key(v));
    writes.missing = missing;
    let is_listed = |id: &Uuid| listed.contains(id);
    let owned = |id: &Uuid| states.get(id).is_some_and(|s| s.owner == Some(primary));
    let released: Vec<Uuid> = group
        .released
        .iter()
        .copied()
        .filter(|id| *id != primary && !is_listed(id))
        .collect();
    let scanners = |id: &Uuid| released.contains(id) || (group.versions.is_some() && owned(id));

    let wanted: Vec<(Uuid, i64)> = listed
        .iter()
        .map(|&v| (v, LOCAL_ALTERNATE_VERSION))
        .chain(
            own.iter()
                .filter(|(child, child_type, _)| {
                    is_version_link(*child_type)
                        && *child != primary
                        && !is_listed(child)
                        && !scanners(child)
                })
                .map(|(child, child_type, _)| (*child, *child_type)),
        )
        .collect();
    writes.rows = renumbered_version_rows(wanted, own);
    writes.demote = listed
        .iter()
        .copied()
        .filter(|v| states.get(v).is_some_and(|s| s.primary != Some(primary)))
        .collect();
    writes.release = released
        .into_iter()
        .filter(|id| {
            states
                .get(id)
                .is_some_and(|s| s.primary == Some(primary) && s.owner != Some(primary))
        })
        .collect();
    if let Some(target) = head.primary.filter(|target| is_listed(target)) {
        writes.release.push(primary);
        writes.unlink.push((target, primary));
    }
    writes
}

/// `wanted` — a primary's version rows in order, `(ChildId, ChildType)` —
/// numbered from 0 around the `SortOrder`s its other rows hold (the key is
/// `(ParentId, SortOrder)`), or `None` when that is how its version rows
/// among `own` already stand.
fn renumbered_version_rows(
    wanted: Vec<(Uuid, i64)>,
    own: &[(Uuid, i64, i64)],
) -> Option<Vec<(Uuid, i64, i64)>> {
    let taken: std::collections::HashSet<i64> = own
        .iter()
        .filter(|(_, child_type, _)| !is_version_link(*child_type))
        .map(|(.., sort)| *sort)
        .collect();
    let mut sorts = (0..).filter(|sort| !taken.contains(sort));
    let wanted: Vec<(Uuid, i64, i64)> = wanted
        .into_iter()
        .zip(&mut sorts)
        .map(|((child, child_type), sort)| (child, child_type, sort))
        .collect();
    let stored = own
        .iter()
        .filter(|(_, child_type, _)| is_version_link(*child_type));
    (!wanted.iter().eq(stored)).then_some(wanted)
}

/// Points version `id` at primary `to` — or at nothing — with the
/// presentation key `Video.CreatePresentationUniqueKey` gives it: the
/// primary's "N" id, else its own.
async fn point_version_at(
    conn: &mut sql::Conn<'_>,
    id: Uuid,
    to: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sql::query(
        r#"UPDATE "BaseItems" SET "PrimaryVersionId" = ?2, "PresentationUniqueKey" = ?3
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(to.map(guid_to_db))
    .bind(to.unwrap_or(id).as_simple().to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Writes a scanned playlist's members inside the caller's transaction —
/// `PlaylistMetadataService.MergeData`: `members` (resolved ids, in order)
/// replace the stored ones, or — `replace` false and some stored — come
/// first with the stored ones not among them after, told apart by the item
/// each resolves to (upstream's `DistinctBy` key; see
/// `library_scan/playlists.rs` for where it differs).
/// Returns the member count when it wrote, `None` when the stored members
/// already were the result.
async fn write_scanned_members(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
    members: Vec<Uuid>,
    replace: bool,
) -> Result<Option<usize>, sqlx::Error> {
    // Manual links (`LinkedChildType.Manual`).
    let mut ids: Vec<(Uuid, i32)> = members.into_iter().map(|id| (id, 0)).collect();
    let stored: Vec<(String, i32)> = sql::query_as(
        r#"SELECT "ChildId", "ChildType" FROM "LinkedChildren"
           WHERE "ParentId" = ?1 ORDER BY "SortOrder""#,
    )
    .bind(playlist)
    .fetch_all(&mut *conn)
    .await?;
    let stored: Vec<(Uuid, i32)> = stored
        .into_iter()
        .filter_map(|(id, kind)| Uuid::parse_str(&id).ok().map(|id| (id, kind)))
        .collect();
    // `if (replaceData || targetItem.LinkedChildren.Length == 0)` takes the
    // reader's list whole, its repeats with it.
    if !replace && !stored.is_empty() {
        let mut seen = std::collections::HashSet::new();
        ids = ids
            .into_iter()
            .chain(stored.iter().copied())
            .filter(|(id, _)| seen.insert(*id))
            .collect();
    }
    if ids == stored {
        return Ok(None);
    }
    replace_members(conn, playlist, &ids).await?;
    Ok(Some(ids.len()))
}

/// Replaces `playlist`'s members with `ids`, each beside its
/// `LinkedChildType`. Fails when an item among them is gone since it was
/// resolved: the caller stores nothing, and the next scan resolves them again.
async fn replace_members(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
    ids: &[(Uuid, i32)],
) -> Result<(), sqlx::Error> {
    sql::query(r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1"#)
        .bind(playlist)
        .execute(&mut *conn)
        .await?;
    // Dense positions, repeats kept: the key is `(ParentId, SortOrder)`, and
    // a playlist that lists a track twice plays it twice.
    let pair = |(id, kind): &(Uuid, i32)| serde_json::json!([guid_to_db(*id), kind]);
    let pairs: serde_json::Value = ids.iter().map(pair).collect();
    let inserted = sql::query(INSERT_ENTRIES_SQL)
        .bind(playlist)
        .bind(pairs.to_string())
        .execute(conn)
        .await?
        .rows_affected();
    if usize::try_from(inserted) == Ok(ids.len()) {
        Ok(())
    } else {
        Err(sqlx::Error::Protocol("a member's item is gone".into()))
    }
}

/// The position of the last of `list`; `None` when it is empty.
fn last_index<T>(list: &[T]) -> Option<i64> {
    i64::try_from(list.len().checked_sub(1)?).ok()
}

/// The stored item a playlist entry names: the item at its path —
/// `LibraryManager.FindByPath`, the newest `DateCreated` first, then by
/// `SortName` (`BaseItemRepository.ApplyOrder`'s last key), then the oldest
/// row — else its id when that is stored (`ItemPersistenceService` resolves a
/// `LinkedChild` by `Path` before its `LibraryItemId`).
async fn resolve_playlist_member(
    conn: &mut sql::Conn<'_>,
    member: &PlaylistMember,
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<Option<Uuid>, sqlx::Error> {
    if let Some(path) = member.path.as_deref() {
        // the stored form first, as `FindByPath` seeks it, and the resolved
        // one an earlier build stored (gl-1581)
        let id: Option<String> = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Path" IN (?1, ?2)
               ORDER BY "DateCreated" DESC, "SortName", rowid LIMIT 1"#,
        )
        .bind(virtual_paths.reverse(path))
        .bind(path)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(id) = id.and_then(|id| Uuid::parse_str(&id).ok()) {
            return Ok(Some(id));
        }
    }
    let Some(id) = member.item_id else {
        return Ok(None);
    };
    let stored: Option<i32> = sql::query_scalar(r#"SELECT 1 FROM "BaseItems" WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .fetch_optional(&mut *conn)
        .await?;
    Ok(stored.map(|_| id))
}

/// Writes what [`local_version_writes`] decided for `primary` but its
/// releases (which the caller writes first, for every group), inside the
/// caller's transaction: single columns and the primary's version rows
/// only, so a merge or a refresh's other columns stay as they are.
async fn apply_local_version_writes(
    conn: &mut sql::Conn<'_>,
    primary: Uuid,
    writes: &LocalVersionWrites,
) -> Result<(), sqlx::Error> {
    let parent = guid_to_db(primary);
    if let Some(rows) = &writes.rows {
        sql::query(
            r#"DELETE FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "ChildType" IN (2, 3)"#,
        )
        .bind(&parent)
        .execute(&mut *conn)
        .await?;
        for (child, child_type, sort) in rows {
            sql::query(
                r#"INSERT INTO "LinkedChildren" ("ParentId", "SortOrder", "ChildId", "ChildType")
                   VALUES (?1, ?2, ?3, ?4)"#,
            )
            .bind(&parent)
            .bind(sort)
            .bind(guid_to_db(*child))
            .bind(child_type)
            .execute(&mut *conn)
            .await?;
        }
    }
    for &(parent, child) in &writes.unlink {
        sql::query(
            r#"DELETE FROM "LinkedChildren"
               WHERE "ParentId" = ?1 AND "ChildId" = ?2 AND "ChildType" IN (2, 3)"#,
        )
        .bind(guid_to_db(parent))
        .bind(guid_to_db(child))
        .execute(&mut *conn)
        .await?;
    }
    for &version in &writes.demote {
        point_version_at(conn, version, Some(primary)).await?;
    }
    Ok(())
}

/// Which `LinkedChildren.ChildType` the version link of a stored
/// `PrimaryVersionId` pointer gets: `LocalAlternateVersion` (2) when the
/// version is owned by its primary (`OwnerId`, no `ExtraType`) — the shape
/// upstream's scanner stores a local alternate in
/// (`LibraryManager.ResolveAlternateVersion`) — else `LinkedAlternateVersion`
/// (3), what a merge writes wherever the files are
/// (`VideosController.MergeVersions` → `LinkedAlternateVersions`).
pub(crate) async fn alternate_version_child_type(
    conn: &mut sql::Conn<'_>,
    item_id: Uuid,
    primary_id: Uuid,
) -> Result<i64, ServiceError> {
    let owned: Option<i32> = sql::query_scalar(
        r#"SELECT 1 FROM "BaseItems"
           WHERE "Id" = ?1 AND "OwnerId" = ?2 AND "ExtraType" IS NULL"#,
    )
    .bind(guid_to_db(item_id))
    .bind(guid_to_db(primary_id))
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(if owned.is_some() {
        LOCAL_ALTERNATE_VERSION
    } else {
        LINKED_ALTERNATE_VERSION
    })
}

/// The full-column upsert statement for a `BaseItems` row. Column order matches
/// the bind order in [`FerrofinItemPersistenceService::upsert_item`].
///
/// `?73` is the save time: an insert stores the row's own `DateLastSaved`
/// (`NULL` for a new item — `CreateItems` never stamps it), and every update
/// stamps it (`LibraryManager.UpdateItemsAsync`: `item.DateLastSaved =
/// DateTime.UtcNow`).
const UPSERT_SQL: &str = r#"INSERT INTO "BaseItems" (
    "Id", "Album", "AlbumArtists", "Artists", "Audio", "ChannelId", "CleanName",
    "CommunityRating", "CriticRating", "CustomRating", "Data", "DateCreated",
    "DateLastMediaAdded", "DateLastRefreshed", "DateLastSaved", "DateModified",
    "EndDate", "EpisodeTitle", "ExternalId", "ExternalSeriesId", "ExternalServiceId",
    "ExtraType", "ForcedSortName", "Genres", "Height", "IndexNumber",
    "InheritedParentalRatingSubValue", "InheritedParentalRatingValue", "IsFolder",
    "IsInMixedFolder", "IsLocked", "IsMovie", "IsRepeat", "IsSeries", "IsVirtualItem",
    "LUFS", "MediaType", "Name", "NormalizationGain", "OfficialRating",
    "OriginalLanguage", "OriginalTitle", "Overview", "OwnerId", "ParentId",
    "ParentIndexNumber", "Path", "PreferredMetadataCountryCode",
    "PreferredMetadataLanguage", "PremiereDate", "PresentationUniqueKey",
    "PrimaryVersionId", "ProductionLocations", "ProductionYear", "RunTimeTicks",
    "SeasonId", "SeasonName", "SeriesId", "SeriesName", "SeriesPresentationUniqueKey",
    "ShowId", "Size", "SortName", "StartDate", "Studios", "Tagline", "Tags",
    "TopParentId", "TotalBitrate", "Type", "UnratedType", "Width"
) VALUES (
    ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
    ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
    ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
) ON CONFLICT("Id") DO UPDATE SET
    "Album" = excluded."Album", "AlbumArtists" = excluded."AlbumArtists",
    "Artists" = excluded."Artists", "Audio" = excluded."Audio",
    "ChannelId" = excluded."ChannelId", "CleanName" = excluded."CleanName",
    "CommunityRating" = excluded."CommunityRating", "CriticRating" = excluded."CriticRating",
    "CustomRating" = excluded."CustomRating", "Data" = excluded."Data",
    "DateCreated" = excluded."DateCreated", "DateLastMediaAdded" = excluded."DateLastMediaAdded",
    "DateLastRefreshed" = excluded."DateLastRefreshed", "DateLastSaved" = ?73,
    "DateModified" = excluded."DateModified", "EndDate" = excluded."EndDate",
    "EpisodeTitle" = excluded."EpisodeTitle", "ExternalId" = excluded."ExternalId",
    "ExternalSeriesId" = excluded."ExternalSeriesId", "ExternalServiceId" = excluded."ExternalServiceId",
    "ExtraType" = excluded."ExtraType", "ForcedSortName" = excluded."ForcedSortName",
    "Genres" = excluded."Genres", "Height" = excluded."Height",
    "IndexNumber" = excluded."IndexNumber",
    "InheritedParentalRatingSubValue" = excluded."InheritedParentalRatingSubValue",
    "InheritedParentalRatingValue" = excluded."InheritedParentalRatingValue",
    "IsFolder" = excluded."IsFolder", "IsInMixedFolder" = excluded."IsInMixedFolder",
    "IsLocked" = excluded."IsLocked", "IsMovie" = excluded."IsMovie",
    "IsRepeat" = excluded."IsRepeat", "IsSeries" = excluded."IsSeries",
    "IsVirtualItem" = excluded."IsVirtualItem", "LUFS" = excluded."LUFS",
    "MediaType" = excluded."MediaType", "Name" = excluded."Name",
    "NormalizationGain" = excluded."NormalizationGain", "OfficialRating" = excluded."OfficialRating",
    "OriginalLanguage" = excluded."OriginalLanguage",
    "OriginalTitle" = excluded."OriginalTitle",
    "Overview" = excluded."Overview", "OwnerId" = excluded."OwnerId",
    "ParentId" = excluded."ParentId", "ParentIndexNumber" = excluded."ParentIndexNumber",
    "Path" = excluded."Path",
    "PreferredMetadataCountryCode" = excluded."PreferredMetadataCountryCode",
    "PreferredMetadataLanguage" = excluded."PreferredMetadataLanguage",
    "PremiereDate" = excluded."PremiereDate",
    "PresentationUniqueKey" = excluded."PresentationUniqueKey",
    "PrimaryVersionId" = excluded."PrimaryVersionId",
    "ProductionLocations" = excluded."ProductionLocations",
    "ProductionYear" = excluded."ProductionYear", "RunTimeTicks" = excluded."RunTimeTicks",
    "SeasonId" = excluded."SeasonId", "SeasonName" = excluded."SeasonName",
    "SeriesId" = excluded."SeriesId", "SeriesName" = excluded."SeriesName",
    "SeriesPresentationUniqueKey" = excluded."SeriesPresentationUniqueKey",
    "ShowId" = excluded."ShowId", "Size" = excluded."Size", "SortName" = excluded."SortName",
    "StartDate" = excluded."StartDate", "Studios" = excluded."Studios",
    "Tagline" = excluded."Tagline", "Tags" = excluded."Tags",
    "TopParentId" = excluded."TopParentId", "TotalBitrate" = excluded."TotalBitrate",
    "Type" = excluded."Type", "UnratedType" = excluded."UnratedType", "Width" = excluded."Width"
"#;

/// The user-editable metadata columns (everything the metadata editor's
/// `POST /Items/{id}` writes, plus the `Name`-derived `CleanName`/`SortName`)
/// and the `Data` blob that holds the rest of a row's provider metadata
/// (`RemoteTrailers`, a series' `Status`, …): the scan's upsert keeps the
/// stored value for each of these when the row is locked, so a locked item's
/// edits survive every rescan.
const LOCKED_PRESERVED_COLUMNS: &[&str] = &[
    "Data",
    "Name",
    "CleanName",
    "SortName",
    "ForcedSortName",
    "OriginalTitle",
    "CriticRating",
    "CommunityRating",
    "IndexNumber",
    "ParentIndexNumber",
    "Overview",
    "Genres",
    "Tagline",
    "Studios",
    "SeriesName",
    "EndDate",
    "PremiereDate",
    "ProductionYear",
    "OfficialRating",
    "CustomRating",
    "Tags",
    "ProductionLocations",
    "PreferredMetadataCountryCode",
    "PreferredMetadataLanguage",
    "Album",
    "Artists",
    "AlbumArtists",
];

/// The [`LOCKED_PRESERVED_COLUMNS`] a locked row's scan save may still FILL
/// when they are empty: what upstream's `BeforeMetadataRefresh` derives
/// from a locked item's path (its name, year, numbers and a by-date air
/// date), and the sort keys that follow the name. A value the row holds is
/// kept as for every other preserved column.
const LOCKED_FILLABLE_COLUMNS: &[&str] = &[
    "Name",
    "CleanName",
    "SortName",
    "ProductionYear",
    "IndexNumber",
    "ParentIndexNumber",
    "PremiereDate",
];

/// What a locked row's `Data` becomes on a scan save: the stored blob with
/// the resolver's video fields from the incoming one patched in
/// (`Video.UpdateFromResolvedItem`, `Video.cs:500-526`, which upstream runs
/// whatever the lock) — its `VideoType`, and each of the
/// [`RESOLVED_VIDEO_PATH_LISTS`] it carries that differs from the stored
/// list (a stored list absent or `null`, or a resolved `null` or non-list,
/// is `[]`; one the incoming blob does not carry is left as stored, until
/// the planner writes both, PLAN_ITEM_FILE_DELETION step 12 S4) — and every other key kept
/// with its value and place (`json_patch` re-renders the document
/// minified). The video fields move only when the incoming blob names a
/// `VideoType` (it is a `Video`). Then each of the [`PROBE_OWNED_KEYS`] the
/// incoming blob carries takes its value (a JSON `null` reads as absent and
/// is stored absent, but the [`PROBE_NULL_KEPT_KEY`]'s, set as a `null` after
/// the merge patch), and the [`PROBE_CLEARED_KEY`] goes when it does not
/// carry it: upstream's probe runs before a refresh's lock check and saves
/// the item whole. A key the incoming blob does not carry is otherwise kept,
/// as a failed probe on a row the scan could not read sends none. Left as
/// stored when nothing differs, or either is not a JSON object (`NULL` or
/// empty stored is `{}`). The `VideoType` and the probe keys compare here as
/// their `->` text and in Rust as values, so one stored with a JSON escape the
/// other side spells out (an adopted `ShortcutPath` with `&`; no `VideoType`
/// Jellyfin writes has one) is rewritten here when another difference saves
/// the row, the same value either way.
/// [`with_resolved_video_fields`] is the video rule in Rust, which the scan's
/// merge applies, and [`with_locked_scan_fields`] the whole rule, which
/// [`scan_save_changes_row`] applies; the lists compare there as
/// JSON values and here as their minified text. Those differ for a path
/// stored with a JSON escape the other side spells out — an adopted blob
/// does: Jellyfin's `JsonDefaults` keeps the default `JavaScriptEncoder`,
/// which escapes `'`, `&`, `+`, `<`, `>` and non-ASCII. That is harmless:
/// the blob this SQL receives is the scan overlay's, not the resolver's,
/// and the overlay passes the stored text through unchanged unless the
/// Rust rule changes something — so the lists compared here are the same
/// text, and no save decision differs.
///
/// The CASEs nest so the JSON functions only ever read valid JSON: they
/// raise an error on malformed input, which would fail the whole save.
///
/// [`RESOLVED_VIDEO_PATH_LISTS`]: crate::item_data::RESOLVED_VIDEO_PATH_LISTS
/// [`PROBE_OWNED_KEYS`]: crate::item_data::PROBE_OWNED_KEYS
/// [`PROBE_CLEARED_KEY`]: crate::item_data::PROBE_CLEARED_KEY
/// [`PROBE_NULL_KEPT_KEY`]: crate::item_data::PROBE_NULL_KEPT_KEY
/// [`with_resolved_video_fields`]: crate::item_data::with_resolved_video_fields
/// [`with_locked_scan_fields`]: crate::item_data::with_locked_scan_fields
fn locked_data_sql() -> &'static str {
    static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        const STORED: &str = r#"coalesce(nullif("Data", ''), '{}')"#;
        const INCOMING: &str = r#"excluded."Data""#;
        // The resolver's video fields: (differs, the one-key patch applied
        // when it does). `->` for the type, so that a stored 1 differs from an
        // incoming "1": PostgreSQL's `json_extract` reads both as the text 1.
        // Only an incoming string gets here (`= 'text'` below).
        let mut fields = vec![(
            format!("{STORED} -> '$.VideoType' IS NOT {INCOMING} -> '$.VideoType'"),
            format!("json_object('VideoType', json({INCOMING} -> '$.VideoType'))"),
        )];
        for key in crate::item_data::RESOLVED_VIDEO_PATH_LISTS {
            let path = format!("'$.{key}'");
            let resolved = format!(
                "CASE WHEN json_type({INCOMING}, {path}) = 'array' \
                 THEN json_extract({INCOMING}, {path}) ELSE '[]' END"
            );
            // A stored value that is no list (nor absent, nor `null`) is
            // NULL here, which differs from every list.
            let stored = format!(
                "CASE WHEN coalesce(json_type({STORED}, {path}), 'null') = 'null' THEN '[]' \
                 WHEN json_type({STORED}, {path}) = 'array' \
                 THEN json_extract({STORED}, {path}) END"
            );
            // A list the incoming blob does not carry is left as stored.
            fields.push((
                format!(
                    "json_type({INCOMING}, {path}) IS NOT NULL AND ({stored}) IS NOT ({resolved})"
                ),
                format!("json_object('{key}', json({resolved}))"),
            ));
        }
        // The video fields speak only for a `Video`.
        for (differs, _) in &mut fields {
            *differs = format!("json_type({INCOMING}, '$.VideoType') = 'text' AND ({differs})");
        }
        let video_patched = fields
            .iter()
            .fold(STORED.to_owned(), |doc, (differs, patch)| {
                format!("json_patch({doc}, CASE WHEN {differs} THEN {patch} ELSE '{{}}' END)")
            });
        // `->` reads an absent key as NULL and a JSON `null` as 'null': both
        // are absent here, and a merge patch's `null` removes the key.
        let probe_value = |doc: &str, key: &str| format!("nullif({doc} -> '$.{key}', 'null')");
        let mut differs = fields
            .iter()
            .map(|(differs, _)| differs.clone())
            .collect::<Vec<_>>();
        let mut probe_patch = Vec::new();
        for key in crate::item_data::PROBE_OWNED_KEYS {
            let (stored, incoming) = (probe_value(STORED, key), probe_value(INCOMING, key));
            if key == crate::item_data::PROBE_CLEARED_KEY {
                differs.push(format!("{stored} IS NOT {incoming}"));
                probe_patch.push(format!("'{key}', json({incoming})"));
            } else if key == crate::item_data::PROBE_NULL_KEPT_KEY {
                // Its `null` is a value here, so the raw `->` texts compare,
                // and it is set after the patch, which would drop a `null`.
                let (stored, incoming) = (
                    format!("{STORED} -> '$.{key}'"),
                    format!("{INCOMING} -> '$.{key}'"),
                );
                differs.push(format!(
                    "{incoming} IS NOT NULL AND {stored} IS NOT {incoming}"
                ));
            } else {
                // A key the incoming blob does not carry keeps its stored value.
                let carried = format!("{INCOMING} -> '$.{key}' IS NOT NULL");
                differs.push(format!("{carried} AND {stored} IS NOT {incoming}"));
                probe_patch.push(format!(
                    "'{key}', json(CASE WHEN {carried} THEN {incoming} ELSE {stored} END)"
                ));
            }
        }
        let any_differs = differs
            .iter()
            .map(|differs| format!("({differs})"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let patched = format!(
            "json_patch({video_patched}, json_object({}))",
            probe_patch.join(", ")
        );
        // The kept-null key, set whole: the incoming value when carried, else
        // the stored one; absent from both, it stays absent.
        let key = crate::item_data::PROBE_NULL_KEPT_KEY;
        let kept = format!("coalesce({INCOMING} -> '$.{key}', {STORED} -> '$.{key}')");
        let patched = format!(
            "CASE WHEN {kept} IS NULL THEN {patched} \
             ELSE json_set({patched}, '$.{key}', json({kept})) END"
        );
        format!(
            r#"CASE WHEN json_valid({INCOMING}) = 1
            AND json_valid({STORED}) = 1
        THEN CASE WHEN json_type({INCOMING}) = 'object'
                AND json_type({STORED}) = 'object'
                AND ({any_differs})
            THEN {patched}
            ELSE "Data" END
        ELSE "Data" END"#
        )
    });
    &SQL
}

/// The columns a scan save may set but never clear — see [`scan_upsert_sql`].
const SCAN_NEVER_CLEARED_COLUMNS: &[&str] = &[
    "DateLastRefreshed",
    "DateLastMediaAdded",
    "DateModified",
    "Size",
];

/// The library scan's upsert: identical to [`UPSERT_SQL`] except for the
/// columns the scanner does not own on an existing row —
///
/// - `PrimaryVersionId` is left untouched (a scanned entity always carries
///   `None`, and overwriting erased every merge-versions link on each scan),
/// - `DateCreated` keeps its stored first-import value (`coalesce` still fills
///   it when the stored value is `NULL`),
/// - `IsLocked` can be set by the scan (an NFO `<lockdata>`) but never
///   cleared (`max`) — otherwise every scan would silently unlock edits,
/// - `DateLastRefreshed`, `DateLastMediaAdded`, `DateModified` and `Size` are
///   never cleared (`coalesce(excluded, stored)`): the scan saves them from
///   the stored row or its stat, and a row it could not read, or a path it
///   could not stat, must not lose them — except the `DateModified` of a
///   row whose path is a directory (a folder's, a disc rip's), which a
///   directory never has (owner decision D2), so the stamp an older scan
///   stored is cleared, and of a path-less row, which no stat sets and the
///   saved row carries as it is (bound as `?74`,
///   [`crate::item_data::date_modified_follows_save`]),
/// - every [`LOCKED_PRESERVED_COLUMNS`] entry keeps its stored value when the
///   row is locked (in the `CASE`, the unqualified `"IsLocked"` reads the
///   existing row, so the guard sees the pre-write lock state) — an empty
///   [`LOCKED_FILLABLE_COLUMNS`] entry excepted, which the save may fill,
///   `Data`, whose video fields alone follow the resolver and whose
///   probe-owned keys the probe ([`locked_data_sql`]), and an extra's name,
///   which `FindExtras` sets.
///
/// Derived from [`UPSERT_SQL`] by text substitution so the column/bind layout
/// cannot drift between the two statements; the substitutions are asserted in
/// `scan_upsert_preserves_unowned_columns`.
fn scan_upsert_sql() -> &'static str {
    static SQL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| build_scan_upsert_sql(false));
    &SQL
}

/// [`scan_upsert_sql`] whose `DateCreated` is set but never cleared
/// (`coalesce(excluded, stored)`), like the other never-cleared columns: the
/// save of a file re-dated by `BeforeSaveInternal`
/// ([`ItemPersistenceService::save_scanned_items_with_date_created`]).
fn scan_upsert_date_created_sql() -> &'static str {
    static SQL: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| build_scan_upsert_sql(true));
    &SQL
}

/// See [`scan_upsert_sql`]; `writes_date_created` keeps a stored
/// `DateCreated` only over a `NULL` instead of always.
fn build_scan_upsert_sql(writes_date_created: bool) -> String {
    let date_created = if writes_date_created {
        r#""DateCreated" = coalesce(excluded."DateCreated", "DateCreated"),"#
    } else {
        r#""DateCreated" = coalesce("DateCreated", excluded."DateCreated"),"#
    };
    let mut sql = UPSERT_SQL
        .replace(r#""DateCreated" = excluded."DateCreated","#, date_created)
        .replace(r#""PrimaryVersionId" = excluded."PrimaryVersionId","#, "")
        .replace(
            r#""IsLocked" = excluded."IsLocked","#,
            r#""IsLocked" = max("IsLocked", excluded."IsLocked"),"#,
        );
    for col in SCAN_NEVER_CLEARED_COLUMNS {
        let kept = format!(r#"coalesce(excluded."{col}", "{col}")"#);
        let kept = if *col == "DateModified" {
            format!(r#"CASE WHEN ?74 THEN excluded."{col}" ELSE {kept} END"#)
        } else {
            kept
        };
        sql = sql.replace(
            &format!(r#""{col}" = excluded."{col}""#),
            &format!(r#""{col}" = {kept}"#),
        );
    }
    for col in LOCKED_PRESERVED_COLUMNS {
        let kept = if LOCKED_FILLABLE_COLUMNS.contains(col) {
            // Some of them are numbers, which PostgreSQL compares with no text.
            format!(r#""IsLocked" = 1 AND nullif(CAST("{col}" AS TEXT), '') IS NOT NULL"#)
        } else {
            r#""IsLocked" = 1"#.to_owned()
        };
        // FindExtras owns an extra's filename-derived display name (an owned
        // row that is no extra — a stacked part, a local alternate — keeps
        // its own). The scanner preserves an explicit Name field lock before
        // handing us the row.
        let kept = if ["Name", "CleanName", "SortName"].contains(col) {
            format!(r#"({kept}) AND (excluded."OwnerId" IS NULL OR excluded."ExtraType" IS NULL)"#)
        } else {
            kept
        };
        let locked_value = if *col == "Data" {
            locked_data_sql().to_owned()
        } else {
            format!(r#""{col}""#)
        };
        sql = sql.replace(
            &format!(r#""{col}" = excluded."{col}""#),
            &format!(r#""{col}" = CASE WHEN {kept} THEN {locked_value} ELSE excluded."{col}" END"#),
        );
    }
    sql
}

/// Fills in `BaseItems."SortName"` for rows written before the write path
/// derived it — run once at startup, and cheap thereafter.
///
/// `upsert_item` now guarantees a non-null `SortName` on every save, but that
/// only covers rows written from here on. Rows already in the database keep
/// whatever they were created with, and a `Person`/`Genre`/`Studio` row is
/// inserted with `INSERT OR IGNORE` — a rescan will not rewrite it. Without a
/// repair pass those rows stay invisible to `nameStartsWith` forever.
///
/// The derivation cannot be expressed in SQLite: it strips articles as whole
/// words and left-pads every run of digits to width 10. So the rows are read,
/// computed in Rust, and written back in one transaction on the single writer,
/// after a second read under its lock.
///
/// Only NULL `SortName`s are touched — an adopted Jellyfin database, where the
/// column is already populated, is left byte-identical. The one exception is
/// the `PLACEHOLDER` row migration `0001` seeds (UserData detached from its
/// item): Jellyfin inserts it with a NULL `SortName` and never lists it, so
/// writing one would be a gratuitous divergence from an adopted database.
/// Returns the number of rows repaired.
///
/// # Errors
/// Returns [`ServiceError`] if the read or the write fails.
pub async fn backfill_missing_sort_names(db: &Database) -> Result<usize, ServiceError> {
    type Unsorted = (
        String,
        String,
        Option<String>,
        String,
        Option<i64>,
        Option<i64>,
    );
    let select = || {
        sql::query_as::<Unsorted>(
            r#"SELECT "Id", "Name", "ForcedSortName", "Type", "IndexNumber", "ParentIndexNumber"
           FROM "BaseItems"
           WHERE "SortName" IS NULL AND "Name" IS NOT NULL AND "Name" <> ''
             AND "Type" <> 'PLACEHOLDER'"#,
        )
    };
    let derive = |(_, name, forced, type_name, index_number, parent_index_number): &Unsorted| {
        // `Type` and the numbers are selected so the per-kind rules apply
        // to both the derived and the forced key: a `Person` keeps its name
        // verbatim (`EnableAlphaNumericSorting => false`), and an episode,
        // season or track sorts by its numbers (`CreateSortName`).
        // Backfilling the generic key here wrote the WRONG value into
        // exactly the rows this function exists to repair.
        crate::kinds::fallback_sort_name(&BaseItemEntity {
            name: Some(name.clone()),
            forced_sort_name: forced.clone(),
            type_: type_name.clone(),
            index_number: *index_number,
            parent_index_number: *parent_index_number,
            ..BaseItemEntity::default()
        })
    };
    let Some((mut tx, rows)) = derived_rows(db, select, derive).await? else {
        return Ok(0);
    };
    for ((id, ..), sort_name) in &rows {
        let Some(sort_name) = sort_name else {
            continue;
        };
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = ?1 WHERE "Id" = ?2"#)
            .bind(sort_name)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(rows.len())
}

/// The library-side inputs of a series' presentation key — what C#
/// `Series.CreatePresentationUniqueKey` reads off `LibraryManager` — resolved
/// by [`series_key_scope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesKeyScope {
    /// `LibraryOptions.EnableAutomaticSeriesGrouping` of the owning library
    /// (TRUE for a library with no saved options, upstream's default).
    pub enable_automatic_series_grouping: bool,
    /// `GetPreferredMetadataLanguage()`: the row's own value, else the
    /// library's, else the server's; `None` when all three are blank.
    pub preferred_metadata_language: Option<String>,
    /// `GetCollectionFolders(series)`: every library whose locations include
    /// the series' parent directory — in the caller's order; the key sorts
    /// them.
    pub collection_folder_ids: Vec<Uuid>,
}

/// Resolves a series' [`SeriesKeyScope`] from the configured libraries.
///
/// C# `GetCollectionFolders(item)` walks up to the top-level physical folder
/// (the location the series sits in) and returns every `CollectionFolder`
/// whose `PhysicalLocations` contain it, compared `OrdinalIgnoreCase` — which
/// is how one show folder shared by two libraries lands in both. A series
/// with no path (or one under no library) falls back to its `TopParentId`
/// when that is a library (a row an older scan wrote; a location's folder is
/// not one). The library options come from the owning library
/// ([`owning_library`](ferrofin_model::entities_media::owning_library)).
#[must_use]
pub fn series_key_scope(
    folders: &[ferrofin_model::entities_media::VirtualFolderInfo],
    default_metadata_language: &str,
    top_parent_id: Option<&str>,
    path: Option<&str>,
    own_language: Option<&str>,
) -> SeriesKeyScope {
    fn blank(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let folder_id = |f: &ferrofin_model::entities_media::VirtualFolderInfo| {
        f.item_id.as_deref().and_then(|id| Uuid::parse_str(id).ok())
    };
    let owning = ferrofin_model::entities_media::owning_library(folders, top_parent_id, path);
    let options = owning.and_then(|f| f.library_options.as_ref());
    let mut collection_folder_ids: Vec<Uuid> = path
        .map_or_default(|path| ferrofin_model::entities_media::libraries_holding(folders, path))
        .into_iter()
        .filter_map(folder_id)
        .collect();
    if collection_folder_ids.is_empty() {
        // Only a library: a location's folder never names the key.
        collection_folder_ids.extend(
            top_parent_id
                .and_then(|id| Uuid::parse_str(id).ok())
                .filter(|top| owning.and_then(folder_id) == Some(*top)),
        );
    }
    let preferred_metadata_language = blank(own_language)
        .or_else(|| blank(options.and_then(|o| o.preferred_metadata_language.as_deref())))
        .or_else(|| blank(Some(default_metadata_language)))
        .map(str::to_owned);
    SeriesKeyScope {
        enable_automatic_series_grouping: options
            .is_none_or(|o| o.enable_automatic_series_grouping),
        preferred_metadata_language,
        collection_folder_ids,
    }
}

/// The `PresentationUniqueKey` to store for `item`.
///
/// Derived at write time for the same reason `CleanName` and `SortName` are:
/// upstream recomputes it on every refresh (`MetadataService.cs:335`), so no
/// caller can forget it. It is the column a query groups on, and Ferrofin left
/// it null on nearly every row — which is why merging two versions of a film
/// stopped hiding the alternate the moment the grouping was ported. On a first
/// merge, `merge_versions` only touches the alternates (upstream does the
/// same), so the primary's key has to have been right all along: null on the
/// primary and the primary's id on the alternate are two different groups.
///
/// A row whose stored type or id cannot be parsed keeps whatever it arrived
/// with rather than losing its key.
fn derive_presentation_key(item: &BaseItemEntity) -> Option<String> {
    let stored = item
        .presentation_unique_key
        .as_deref()
        .filter(|k| !k.is_empty());
    let Some((kind, id)) = crate::item_type_lookup::kind_from_type_name(&item.type_)
        .zip(Uuid::parse_str(&item.id).ok())
    else {
        return stored.map(str::to_owned);
    };
    // A `Series` keeps whatever is stored. Upstream's key depends on
    // `LibraryOptions.EnableAutomaticSeriesGrouping` — which defaults to TRUE
    // (`LibraryOptions.cs:34`) and then derives the key from the provider ids,
    // the metadata language and the library folders (`Series.cs:79`). Those
    // inputs live with the library scan (`kinds::series_presentation_unique_key`
    // over a `series_key_scope`), not with a bare row, so recomputing here
    // would flip every re-saved series on such a server to its own id and
    // orphan its seasons' `SeriesPresentationUniqueKey`. The scan and the
    // `series_presentation_keys_v12` boot repair are the two writers of it.
    if kind == BaseItemKind::Series && stored.is_some() {
        return stored.map(str::to_owned);
    }
    // A guide programme keeps whatever it arrived with — which is nothing.
    // `PresentationUniqueKey` is populated by exactly one thing upstream,
    // `MetadataService.UpdatePresentationUniqueKey` (v10.11.8
    // MediaBrowser.Providers/Manager/MetadataService.cs:332-336), and the guide
    // refresh calls `RefreshMetadata` on a CHANNEL only (v10.11.8
    // src/Jellyfin.LiveTv/Guide/GuideManager.cs:305) — an airing is written
    // straight through by `CreateItems`/`UpdateItemsAsync` and never sees the
    // metadata service. A real 10.11.8 database bears that out exactly: all four
    // channel rows carry their own id as the key, all 338 programme rows carry
    // NULL.
    //
    // The null is load-bearing, not cosmetic. `EnableGroupByPresentationUniqueKey`
    // is TRUE for a user query with an empty `IncludeItemTypes`
    // (Jellyfin.Server.Implementations/Item/BaseItemRepository.cs:1557-1589), and
    // SQLite groups NULLs together — so the whole guide collapses to ONE row on
    // an unfiltered recursive page. Minting a key per airing here would put the
    // entire guide on every user's home screen.
    if kind == BaseItemKind::LiveTvProgram {
        return stored.map(str::to_owned);
    }
    let derived = crate::kinds::presentation_unique_key(
        kind,
        id,
        item.name.as_deref(),
        item.primary_version_id.as_deref(),
        item.series_presentation_unique_key.as_deref(),
        item.index_number,
    );
    // Where the per-kind inputs were incomplete the rule falls back to the
    // row's own id, which is a *guess* — a season with no series key, a
    // by-name row with no name. Never overwrite a stored key with a guess:
    // upstream would have resolved the missing half rather than given up.
    let guessed = derived == id.as_simple().to_string()
        && !matches!(kind, BaseItemKind::Movie | BaseItemKind::Episode)
        && incomplete_inputs(kind, item);
    if guessed {
        return stored.map(str::to_owned).or(Some(derived));
    }
    Some(derived)
}

/// Whether the per-kind rule had to fall back for `item` because an input it
/// needed was absent — see [`derive_presentation_key`].
fn incomplete_inputs(kind: BaseItemKind, item: &BaseItemEntity) -> bool {
    let blank = |v: Option<&String>| v.is_none_or(String::is_empty);
    match kind {
        BaseItemKind::Season => {
            blank(item.series_presentation_unique_key.as_ref()) || item.index_number.is_none()
        }
        BaseItemKind::Genre
        | BaseItemKind::MusicGenre
        | BaseItemKind::Person
        | BaseItemKind::Studio
        | BaseItemKind::MusicArtist => blank(item.name.as_ref()),
        _ => false,
    }
}

/// One `(Id, Type, Path, ParentId, ExtraType)` row of the path-scoped reads.
type PathRow = (String, String, Option<String>, Option<String>, Option<i32>);

/// The binds that match a path at or under `root`, component-wise:
/// `(root, root + "/", root + "0")` — the root itself, then the half-open
/// range of every path that starts with `root/` (`'0'` is the byte after
/// `'/'`, and a `BINARY` comparison orders paths bytewise), so `/tv/Show`
/// matches `/tv/Show/e.mkv` but neither `/tv/Show (2019)` nor `/tv/Show2`.
/// A trailing separator is not part of the root.
///
/// On Windows, where `\` separates too (as upstream's `ContainsSubPath`
/// takes it), the range ends at `root + "]"` (`']'` is the byte after
/// `'\'`), and [`root_terms`] keeps only a path whose next character after
/// the root is a separator: `D:\TV\Show2` and `D:\TV\ShowAgain` sort inside
/// that range.
///
/// `is_separator` is the platform's ([`std::path::is_separator`]), or a test's.
pub(crate) fn path_prefix_range(
    root: &str,
    is_separator: fn(char) -> bool,
) -> (String, String, String) {
    let root = root.trim_end_matches(is_separator);
    let end = if is_separator('\\') { ']' } else { '0' };
    (root.to_owned(), format!("{root}/"), format!("{root}{end}"))
}

/// [`ItemPersistenceService::pathless_seasons`] over `n` series ids (binds
/// `?1..?n` the ids, `?{n+1}` the season type): each series' children
/// sought on `IX_BaseItems_ParentId`, in id order, so the season a scan
/// keeps of two with one number is the same every time. The unary `+` on
/// `Type` and `Path` keeps the planner off `IX_BaseItems_Path` (every
/// path-less row — Live TV programs among them — on a Jellyfin schema) and
/// the type index (every season); `EXPLAIN QUERY PLAN` pinned by
/// `pathless_seasons_seek_by_parent`.
pub(crate) fn pathless_seasons_sql(n: usize) -> String {
    format!(
        r#"SELECT "Id", "ParentId", "IndexNumber", "Name" FROM "BaseItems"
           WHERE "ParentId" IN ({}) AND +"Type" = ?{} AND +"Path" IS NULL
           ORDER BY "Id""#,
        ferrofin_db::numbered_placeholders(1..=n),
        n + 1
    )
}

/// [`ItemPersistenceService::items_at_paths`] over `n` paths: a batched
/// `FindByPath`, each path an equality seek on `IX_BaseItems_Path`;
/// `EXPLAIN QUERY PLAN` pinned by `the_path_scoped_reads_seek_by_path`.
pub(crate) fn items_at_paths_sql(n: usize) -> String {
    format!(
        r#"SELECT "Id", "Type", "Path", "ParentId", "ExtraType" FROM "BaseItems" WHERE "Path" IN ({})"#,
        ferrofin_db::numbered_placeholders(1..=n)
    )
}

/// [`ItemPersistenceService::item_user_weights`] over `n` ids (binds
/// `?1..?n`): each row's user data aggregates by the `UserData` primary key
/// (`ItemId` first), its locked fields by theirs and its links by
/// `IX_LinkedChildren_ChildId_ChildType`.
pub(crate) fn item_user_weights_sql(n: usize) -> String {
    format!(
        r#"SELECT i."Id",
             EXISTS (SELECT 1 FROM "UserData" u WHERE u."ItemId" = i."Id"),
             (SELECT max(u."LastPlayedDate") FROM "UserData" u WHERE u."ItemId" = i."Id"),
             coalesce((SELECT max(u."PlayCount") FROM "UserData" u WHERE u."ItemId" = i."Id"), 0),
             i."IsLocked" OR EXISTS (SELECT 1 FROM "BaseItemMetadataFields" f
                                     WHERE f."ItemId" = i."Id"),
             EXISTS (SELECT 1 FROM "LinkedChildren" l WHERE l."ChildId" = i."Id")
           FROM "BaseItems" i WHERE i."Id" IN ({})"#,
        ferrofin_db::numbered_placeholders(1..=n)
    )
}

/// A stored `DateTime` column's text — Jellyfin's `yyyy-MM-dd HH:mm:ss.FFFFFFF`
/// (fraction trimmed) or an RFC 3339 form — as UTC; `None` when unreadable.
fn parse_stored_datetime(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
        .map(|naive| naive.and_utc())
        .ok()
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(text)
                .ok()
                .map(|at| at.with_timezone(&chrono::Utc))
        })
}

/// The rows of a library — `TopParentId` one of the `libraries` top
/// parents bound as `?1..?libraries` ([`ItemPersistenceService::library_top_parents`])
/// — that its pruning weighs: every one but the placeholder and an owned
/// non-extra (a part, or a version stored under its owner). An unowned
/// alternate version — one merged by hand — is weighed like any other row,
/// as Jellyfin 12.1's `Folder.GetChildrenForValidation` reads the children
/// with `IncludeAlternateVersions = true` and the owner filter only: kept
/// while its file is on disk, pruned once it is gone. `top_parent` is the
/// `TopParentId` term's column expression, which the caller pins (`+`) or
/// not. The outer table is aliased `bi`.
fn prune_candidate_terms(libraries: usize, top_parent: &str) -> String {
    let tops = ferrofin_db::numbered_placeholders(1..=libraries);
    format!(
        r#"{top_parent} IN ({tops}) AND bi."Id" <> '{PLACEHOLDER_ID}'
            AND (+bi."OwnerId" IS NULL
                 OR +bi."OwnerId" = '00000000-0000-0000-0000-000000000000'
                 OR +bi."ExtraType" IS NOT NULL)"#
    )
}

/// [`ItemPersistenceService::library_items`] over the `libraries` top
/// parents bound as `?1..?libraries`: the library's rows by a `TopParentId`
/// index seek per top parent, the other terms a filter on the rows found,
/// unordered — the pruning needs no order, and sorting some 20,000 rows
/// spilled to a temp file on every scan. `EXPLAIN QUERY PLAN` pinned by
/// `the_library_read_seeks_by_top_parent`.
pub(crate) fn library_items_sql(libraries: usize) -> String {
    let terms = prune_candidate_terms(libraries, r#"bi."TopParentId""#);
    format!(
        r#"SELECT bi."Id", bi."Type", bi."Path", bi."ParentId", bi."ExtraType" FROM "BaseItems" AS bi WHERE {terms}"#
    )
}

/// [`ItemPersistenceService::items_in_scope`]'s rows at or under `n` roots
/// of the library whose `libraries` top parents
/// ([`ItemPersistenceService::library_top_parents`]) are bound as
/// `?1..?libraries`, three binds per root after them
/// ([`path_prefix_range`]): one `IX_BaseItems_Path` seek per root and range
/// (SQLite's multi-index `OR`), the library and the candidate terms
/// ([`prune_candidate_terms`], the same as the library scan's) a filter on
/// the rows found. The `+` keeps the planner off the `TopParentId` indexes,
/// which would walk every row of the library; `EXPLAIN QUERY PLAN` pinned by
/// `the_path_scoped_reads_seek_by_path`.
pub(crate) fn items_under_roots_sql(libraries: usize, n: usize) -> String {
    let roots = root_terms(libraries, n);
    let terms = prune_candidate_terms(libraries, r#"+bi."TopParentId""#);
    format!(
        r#"SELECT bi."Id", bi."Type", bi."Path", bi."ParentId", bi."ExtraType" FROM "BaseItems" AS bi
            WHERE {terms} AND ({roots})"#
    )
}

/// Parentless extras belong to the library through their owner. A full scan
/// seeks owners by top parent then extras by OwnerId. A scoped scan instead
/// seeks extras by Path and checks each owner by primary key, so a watcher
/// event does not walk every owner in the library.
fn owned_extra_items_sql(libraries: usize, roots: usize) -> String {
    let tops = ferrofin_db::numbered_placeholders(1..=libraries);
    if roots > 0 {
        let paths = root_terms(libraries, roots).replace("\"Path\"", "e.\"Path\"");
        return format!(
            r#"SELECT e."Id", e."Type", e."Path", e."ParentId", e."ExtraType"
                FROM "BaseItems" AS e CROSS JOIN "BaseItems" AS p
                WHERE ({paths}) AND +e."ExtraType" IS NOT NULL
                  AND p."Id" = e."OwnerId" AND +p."TopParentId" IN ({tops})"#
        );
    }
    format!(
        r#"SELECT e."Id", e."Type", e."Path", e."ParentId", e."ExtraType"
            FROM "BaseItems" AS p CROSS JOIN "BaseItems" AS e
            WHERE p."TopParentId" IN ({tops}) AND e."OwnerId" = p."Id"
              AND e."ExtraType" IS NOT NULL"#
    )
}

/// The `Path` terms of `n` roots bound after the `libraries` top parents,
/// three binds each ([`path_prefix_range`]): the root itself, or the range
/// under it where a separator follows the root. Outside Windows every path
/// in the range has `/` there; the check sorts out the look-alike siblings
/// of Windows' wider range, on the rows the range seek found.
fn root_terms(libraries: usize, n: usize) -> String {
    Vec::from_fn(n, |i| {
        let at = libraries + 1 + 3 * i;
        format!(
            r#""Path" = ?{at} OR ("Path" >= ?{} AND "Path" < ?{} AND substr("Path", length(?{at}) + 1, 1) IN ('/', '\'))"#,
            at + 1,
            at + 2
        )
    })
    .join(" OR ")
}

/// [`ItemPersistenceService::items_in_scope`]'s path-less rows of the
/// library whose `libraries` top parents are bound as `?1..?libraries` whose
/// parent is at or under one of the `n` roots bound after them (three binds
/// each, as [`items_under_roots_sql`]), less what [`prune_candidate_terms`]
/// leaves out — the
/// virtual seasons (`Season` rows with no path) a scan of a series plans
/// and so may find gone, which the `ParentId` cascade would otherwise
/// delete unannounced with it. No other path-less row: upstream's
/// validation removes only a child that is `IsFileProtocol`
/// (`Folder.cs:569`), so an adopted Jellyfin missing episode (a virtual
/// `Episode` with no path) is never weighed. The parents are found by the
/// roots' `IX_BaseItems_Path` seeks and their children by
/// `IX_BaseItems_ParentId`, never the `NULL` end of `IX_BaseItems_Path` or a
/// `Type` index (every season in the database) — the `+`s pin it;
/// `EXPLAIN QUERY PLAN` pinned by `the_path_scoped_reads_seek_by_path`.
pub(crate) fn pathless_children_sql(libraries: usize, n: usize) -> String {
    let roots = root_terms(libraries, n);
    let terms = prune_candidate_terms(libraries, r#"+bi."TopParentId""#);
    let season = stored_type_name(BaseItemKind::Season).unwrap_or_default();
    format!(
        r#"SELECT bi."Id", bi."Type", bi."Path", bi."ParentId", bi."ExtraType" FROM "BaseItems" AS bi
            WHERE {terms} AND +bi."Path" IS NULL AND +bi."Type" = '{season}'
              AND bi."ParentId" IN (SELECT "Id" FROM "BaseItems" WHERE {roots})"#
    )
}

/// [`ItemPersistenceService::child_links`] over `n` parent ids (binds
/// `?1..?n`, each used for both columns): one `IX_BaseItems_ParentId` and
/// one `IX_BaseItems_OwnerId` seek per id (SQLite's multi-index `OR`);
/// `EXPLAIN QUERY PLAN` pinned by `the_path_scoped_reads_seek_by_path`.
/// [`ItemPersistenceService::local_group_paths`] over `n` paths (binds
/// `?1..?n`): from the rows at them up the `OwnerId` chain while the row is
/// no extra (to the group's primary), then down every non-extra owned row
/// from there; the paths of all of them. Each step seeks by primary key or
/// by `IX_BaseItems_OwnerId`; a `UNION` ends an ownership cycle.
pub(crate) fn local_group_paths_sql(n: usize) -> String {
    let paths = ferrofin_db::numbered_placeholders(1..=n);
    format!(
        r#"WITH RECURSIVE
             up("Id") AS (
               SELECT "Id" FROM "BaseItems" WHERE "Path" IN ({paths})
               UNION
               SELECT b."OwnerId" FROM "BaseItems" b JOIN up ON b."Id" = up."Id"
                WHERE b."OwnerId" IS NOT NULL AND b."ExtraType" IS NULL),
             down("Id") AS (
               SELECT "Id" FROM up
               UNION
               SELECT b."Id" FROM "BaseItems" b JOIN down ON b."OwnerId" = down."Id"
                WHERE b."ExtraType" IS NULL)
           SELECT b."Path" FROM "BaseItems" b JOIN down ON b."Id" = down."Id"
            WHERE b."Path" IS NOT NULL"#
    )
}

/// One row of [`child_links_sql`]: `Id`, `ParentId`, `SeasonId`,
/// `OwnerId`, `Path`, `ExtraType`.
type ChildLinkRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i32>,
);

pub(crate) fn child_links_sql(n: usize) -> String {
    let ids = ferrofin_db::numbered_placeholders(1..=n);
    format!(
        r#"SELECT "Id", "ParentId", "SeasonId", "OwnerId", "Path", "ExtraType" FROM "BaseItems"
            WHERE "ParentId" IN ({ids}) OR "SeasonId" IN ({ids}) OR "OwnerId" IN ({ids})"#
    )
}

/// The deletion closure of `given` (stored ids, the placeholder already
/// dropped): the rows that exist among them, then their `ParentId` children
/// and `OwnerId` extras, level by level to a fixed point — upstream's
/// `ItemPersistenceService.DeleteItem` frontier loop
/// (`ItemPersistenceService.cs:63-90`). In discovery order, so a row's
/// descendants follow it.
///
/// Read on whatever connection the caller holds: [`ItemPersistenceService::
/// delete_items`] runs it inside its transaction, and
/// [`ItemPersistenceService::deletion_closure`] on a pooled reader.
async fn deletion_closure_rows(
    conn: &mut sql::Conn<'_>,
    given: &[String],
) -> Result<Vec<String>, ServiceError> {
    let mut closure: Vec<String> = Vec::new();
    let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
    for chunk in given.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let sql = format!(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Id" IN ({})"#,
            ferrofin_db::numbered_placeholders(1..=chunk.len())
        );
        let mut query = sql::query_scalar::<String>(sql::AssertSqlSafe(sql.as_str()));
        for id in chunk {
            query = query.bind(id);
        }
        for id in query.fetch_all(&mut *conn).await.map_err(db_err)? {
            if known.insert(id.clone()) {
                closure.push(id);
            }
        }
    }
    let mut frontier = closure.clone();
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for chunk in frontier.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
            let sql = child_links_sql(chunk.len());
            let mut query = sql::query_as::<ChildLinkRow>(sql::AssertSqlSafe(sql.as_str()));
            for id in chunk {
                query = query.bind(id);
            }
            for (id, ..) in query.fetch_all(&mut *conn).await.map_err(db_err)? {
                // Only ids not seen yet go on, so ownership cycles end.
                if id != PLACEHOLDER_ID && known.insert(id.clone()) {
                    next.push(id);
                }
            }
        }
        closure.extend(next.iter().cloned());
        frontier = next;
    }
    Ok(closure)
}

/// [`ItemPersistenceService::folder_run_time_sums`] over `n` folder ids
/// (binds `?1..?n`) and `kinds` child types (binds after them): each folder
/// by its primary key, and per folder a correlated sum over its non-folder
/// descendants of those types — `AncestorIds` sought by `ParentItemId`, each
/// child reached by its id. The `CROSS JOIN` pins that order: left free,
/// SQLite may drive the sum from `BaseItems."IsFolder"` (every non-folder
/// row in the database) and probe `AncestorIds` per row. `EXPLAIN QUERY
/// PLAN` pinned by `folder_aggregates_seek_from_the_ancestor_closure`. The
/// `CAST` is for PostgreSQL, whose sum of BIGINTs is a NUMERIC.
pub(crate) fn folder_run_time_sums_sql(n: usize, kinds: usize) -> String {
    let types = ferrofin_db::numbered_placeholders(n + 1..=n + kinds);
    format!(
        r#"SELECT f."Id", f."RunTimeTicks",
                  (SELECT CAST(COALESCE(SUM(c."RunTimeTicks"), 0) AS BIGINT)
                     FROM "AncestorIds" AS a
                     CROSS JOIN "BaseItems" AS c ON c."Id" = a."ItemId"
                    WHERE a."ParentItemId" = f."Id" AND c."IsFolder" = 0
                      AND c."Type" IN ({types}))
             FROM "BaseItems" AS f
            WHERE f."Id" IN ({})"#,
        ferrofin_db::numbered_placeholders(1..=n)
    )
}

/// [`ItemPersistenceService::folder_last_media_added`] over `n` folder ids,
/// shaped and pinned as [`folder_run_time_sums_sql`]: the latest
/// `DateCreated` of the non-folder, non-virtual descendants. The column is
/// `YYYY-MM-DD HH:MM:SS[.fffffff]` text (EF Core's form, and
/// [`datetime_to_db`]'s), whose textual order is chronological, so its
/// `MAX` is the latest.
///
/// The descendants are the ones upstream's `Folder.GetRecursiveChildren`
/// walks (`MetadataService.cs:429-436`): each folder's children as
/// `GetCachedChildren` lists them (`Folder.cs:932-940`), through the default
/// arm of `TranslateQuery` (`BaseItemRepository.TranslateQuery.cs:798-811`)
/// — no stacked part or local alternate version (owned, no extra), and no
/// version merged onto a primary in the same library. A version file found
/// beside an episode is no new media of its series.
pub(crate) fn folder_last_media_added_sql(n: usize) -> String {
    format!(
        r#"SELECT f."Id", f."DateLastMediaAdded",
                  (SELECT MAX(c."DateCreated")
                     FROM "AncestorIds" AS a
                     CROSS JOIN "BaseItems" AS c ON c."Id" = a."ItemId"
                    WHERE a."ParentItemId" = f."Id"
                      AND c."IsFolder" = 0 AND c."IsVirtualItem" = 0
                      AND (c."OwnerId" IS NULL OR c."ExtraType" IS NOT NULL)
                      AND (c."PrimaryVersionId" IS NULL OR NOT EXISTS (
                          SELECT 1 FROM "BaseItems" AS p
                           WHERE p."Id" = c."PrimaryVersionId"
                             AND p."TopParentId" IS c."TopParentId")))
             FROM "BaseItems" AS f
            WHERE f."Id" IN ({})"#,
        ferrofin_db::numbered_placeholders(1..=n)
    )
}

/// [`ItemPersistenceService::never_refreshed_ids`]: the rows of the type
/// bound as `?1` never refreshed, sought by the `Type`-leading
/// `IX_BaseItems_Type_TopParentId_Id` (with `by_name_only`, its
/// `TopParentId` too); `EXPLAIN QUERY PLAN` pinned by
/// `the_closing_pass_selections_seek_by_type`.
pub(crate) fn never_refreshed_ids_sql(by_name_only: bool) -> &'static str {
    if by_name_only {
        r#"SELECT "Id" FROM "BaseItems"
           WHERE "Type" = ?1 AND "DateLastRefreshed" IS NULL
             AND ("TopParentId" IS NULL OR "TopParentId" = '')
           ORDER BY "Id""#
    } else {
        r#"SELECT "Id" FROM "BaseItems"
           WHERE "Type" = ?1 AND "DateLastRefreshed" IS NULL
           ORDER BY "Id""#
    }
}

/// [`ItemPersistenceService::superseded_by_name_artists`] over the
/// `MusicArtist` type bound as `?1`: the rows in no library whose
/// `CleanName` a row in a library carries too. Both sides are sought by
/// `Type` — the twin by `IX_BaseItems_Type_CleanName` — never a scan of
/// `BaseItems`; `EXPLAIN QUERY PLAN` pinned by
/// `the_closing_pass_selections_seek_by_type`. The `+` on the twin's
/// `TopParentId` keeps SQLite (3.50+) off the `(Type, TopParentId, …)`
/// indexes, which it otherwise ranges on `TopParentId <> ''` instead of
/// seeking the `CleanName` equality.
pub(crate) const SUPERSEDED_BY_NAME_ARTISTS_SQL: &str = r#"SELECT b."Id" FROM "BaseItems" AS b
   WHERE b."Type" = ?1
     AND (b."TopParentId" IS NULL OR b."TopParentId" = '')
     AND b."CleanName" IS NOT NULL
     AND EXISTS (SELECT 1 FROM "BaseItems" AS f
                  WHERE f."Type" = ?1 AND f."CleanName" = b."CleanName"
                    AND +f."TopParentId" IS NOT NULL AND +f."TopParentId" <> '')
   ORDER BY b."Id""#;

/// [`ItemPersistenceService::dead_by_name_artists`] over the `MusicArtist`
/// type bound as `?1`: the unlocked rows accessed by name (no `ParentId`,
/// `MusicArtist.IsAccessedByName`) outside v12.2 `ArtistsValidator`'s live
/// set, which is every artist and album-artist value an item maps to
/// (`GetAllArtistNames`), resolved to its artist by `CleanName`
/// (`FindArtists`). Sought by `Type`, the values by
/// `IX_ItemValues_Type_CleanValue` and their maps by `PK_ItemValuesMap`;
/// `EXPLAIN QUERY PLAN` pinned by `the_closing_pass_selections_seek_by_type`.
pub(crate) const DEAD_BY_NAME_ARTISTS_SQL: &str = r#"SELECT b."Id" FROM "BaseItems" AS b
   WHERE b."Type" = ?1
     AND b."ParentId" IS NULL
     AND NOT b."IsLocked"
     AND NOT EXISTS (SELECT 1 FROM "ItemValues" AS v
                      -- ItemValueType::Artist (0), ItemValueType::AlbumArtist (1)
                      WHERE v."Type" IN (0, 1) AND v."CleanValue" = b."CleanName"
                        AND EXISTS (SELECT 1 FROM "ItemValuesMap" AS m
                                     WHERE m."ItemValueId" = v."ItemValueId"))
   ORDER BY b."Id""#;

/// The `ItemValues` rows no item maps to any more, deleted with every
/// deletion (`ItemPersistenceService.cs:149`), so a genre, studio or artist
/// name only the deleted items carried is gone and its by-name row reads
/// dead. One pass over `ItemValues` (a few rows per distinct name), each
/// row's maps sought by `PK_ItemValuesMap`; `EXPLAIN QUERY PLAN` pinned by
/// `the_item_values_prune_seeks_each_values_maps`.
pub(crate) const PRUNE_ORPHAN_ITEM_VALUES_SQL: &str = r#"DELETE FROM "ItemValues"
   WHERE NOT EXISTS (SELECT 1 FROM "ItemValuesMap" AS m
                      WHERE m."ItemValueId" = "ItemValues"."ItemValueId")"#;

/// The distinct persons credited on a deletion closure (`?1`, a JSON array
/// of ids), each item's credits sought by its id; `EXPLAIN QUERY PLAN` pinned
/// by `the_closure_credits_read_seeks_each_items_credits`.
const CLOSURE_CREDITS_SQL: &str = r#"SELECT DISTINCT "PeopleId" FROM "PeopleBaseItemMap"
   WHERE "ItemId" IN (SELECT value FROM json_each(?1))"#;

/// `"chain"("ItemId", "ParentItemId")`: the `ParentId` chain of each item in
/// the JSON id array `?1`, up to the root. The many-item form of
/// `library_structure_repository::add_parent_chain_in`'s walk.
macro_rules! parent_chain {
    () => {
        r#"WITH RECURSIVE "chain"("ItemId", "ParentItemId") AS (
               SELECT "Id", "ParentId" FROM "BaseItems"
                WHERE "Id" IN (SELECT value FROM json_each(?1)) AND "ParentId" IS NOT NULL
               UNION
               SELECT c."ItemId", p."ParentId" FROM "chain" c
                 JOIN "BaseItems" p ON p."Id" = c."ParentItemId"
                WHERE p."ParentId" IS NOT NULL)
           "#
    };
}

/// `set_parent_ancestors`' first half: the items' ancestor rows their chain
/// does not hold (upstream's `RemoveRange(existingAncestorIds)`, `:475`). A
/// `NOT IN`, not a correlated `NOT EXISTS`, so the chain is walked once rather
/// than once per row; `EXPLAIN QUERY PLAN` pinned by
/// `the_parent_ancestor_writes_walk_the_chain_once`.
const REMOVE_STALE_PARENT_ANCESTORS_SQL: &str = concat!(
    parent_chain!(),
    r#"DELETE FROM "AncestorIds"
        WHERE "ItemId" IN (SELECT value FROM json_each(?1))
          AND ("ItemId", "ParentItemId") NOT IN (SELECT "ItemId", "ParentItemId" FROM "chain")"#
);

/// `set_parent_ancestors`' second half: the chain's rows not stored yet, each
/// parent with no row skipped (upstream's existence filter, `:443-455`).
const ADD_PARENT_ANCESTORS_SQL: &str = concat!(
    parent_chain!(),
    r#"INSERT OR IGNORE INTO "AncestorIds" ("ItemId", "ParentItemId")
       SELECT "ItemId", "ParentItemId" FROM "chain"
        WHERE "ParentItemId" IN (SELECT "Id" FROM "BaseItems")"#
);

/// The ids of the `item_type` rows never refreshed (`DateLastRefreshed`
/// unset), in id order — `PeopleValidator`'s new person items.
///
/// # Errors
///
/// [`ServiceError::Backend`] on a storage failure.
pub(crate) async fn never_refreshed_items(
    db: &Database,
    item_type: &str,
) -> Result<Vec<String>, ServiceError> {
    sql::query_scalar(never_refreshed_ids_sql(false))
        .bind(item_type)
        .fetch_all(db.pool())
        .await
        .map_err(db_err)
}

/// The `item_type` rows not refreshed since `cutoff` (or never) that lack an
/// overview or a primary image, in id order, each as `(id, has overview, has
/// primary image)` — `PeopleValidator.RefreshPeopleImagesAsync`'s selection.
///
/// # Errors
///
/// [`ServiceError::Backend`] on a storage failure.
pub(crate) async fn items_lacking_overview_or_primary(
    db: &Database,
    item_type: &str,
    cutoff: &str,
) -> Result<Vec<(String, bool, bool)>, ServiceError> {
    sql::query_as(
        r#"SELECT "Id",
                  coalesce("Overview", '') <> '',
                  EXISTS (SELECT 1 FROM "BaseItemImageInfos" i
                          WHERE i."ItemId" = b."Id" AND i."ImageType" = 0)
           FROM "BaseItems" b
           WHERE "Type" = ?1
             AND ("DateLastRefreshed" IS NULL OR "DateLastRefreshed" < ?2)
             AND (("Overview" IS NULL OR "Overview" = '')
                  OR NOT EXISTS (SELECT 1 FROM "BaseItemImageInfos" i
                                 WHERE i."ItemId" = b."Id" AND i."ImageType" = 0))
           ORDER BY "Id""#,
    )
    .bind(item_type)
    .bind(cutoff)
    .fetch_all(db.pool())
    .await
    .map_err(db_err)
}

/// Test-only: sets a row's `ProductionYear` directly (a value a user
/// cleared, say), stamping nothing else.
#[cfg(test)]
pub(crate) async fn seed_production_year(db: &Database, id: Uuid, year: Option<i64>) {
    sql::query(r#"UPDATE "BaseItems" SET "ProductionYear" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(year)
        .execute(db.writer())
        .await
        .expect("seed production year");
}

/// Test-only: stamps a row as refreshed at `refreshed` (stored text) with
/// `overview`, keeping the raw SQL inside the repository boundary.
#[cfg(test)]
pub(crate) async fn seed_refreshed_overview(
    db: &Database,
    id: Uuid,
    refreshed: &str,
    overview: &str,
) {
    sql::query(
        r#"UPDATE "BaseItems" SET "DateLastRefreshed" = ?2, "Overview" = ?3 WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(refreshed)
    .bind(overview)
    .execute(db.writer())
    .await
    .expect("seed refreshed overview");
}

/// Test-only: a primary image row at `path` for `item`.
#[cfg(test)]
pub(crate) async fn seed_primary_image(db: &Database, image_id: Uuid, item: Uuid, path: &str) {
    sql::query(
        r#"INSERT INTO "BaseItemImageInfos" ("Id", "ItemId", "Path", "ImageType", "DateModified", "Width", "Height")
           VALUES (?1, ?2, ?3, 0, '2026-09-01 00:00:00.0000000', 0, 0)"#,
    )
    .bind(guid_to_db(image_id))
    .bind(guid_to_db(item))
    .bind(path)
    .execute(db.writer())
    .await
    .expect("seed primary image");
}

/// Sets `id`'s `DateModified`, `DateLastRefreshed` and `DateLastSaved` to
/// each date given, keeping the stored one for a `None`: a refresh's due
/// rules, read back without a save stamping the row.
#[cfg(test)]
pub(crate) async fn seed_refresh_dates(
    db: &Database,
    id: Uuid,
    modified: Option<chrono::DateTime<chrono::Utc>>,
    refreshed: Option<chrono::DateTime<chrono::Utc>>,
    saved: Option<chrono::DateTime<chrono::Utc>>,
) {
    sql::query(
        r#"UPDATE "BaseItems" SET "DateModified" = coalesce(?2, "DateModified"),
               "DateLastRefreshed" = coalesce(?3, "DateLastRefreshed"),
               "DateLastSaved" = coalesce(?4, "DateLastSaved")
           WHERE "Id" = ?1"#,
    )
    .bind(guid_to_db(id))
    .bind(opt_datetime_to_db(modified))
    .bind(opt_datetime_to_db(refreshed))
    .bind(opt_datetime_to_db(saved))
    .execute(db.writer())
    .await
    .expect("seed refresh dates");
}

/// Stamps a row's `PresentationUniqueKey` directly, for tests that need a
/// specific key rather than the one [`crate::kinds::presentation_unique_key`]
/// derives (the writer always recomputes it, exactly as C# `MetadataService`
/// does, so a fixture cannot express a shared key by saving one).
///
/// It lives here so the raw SQL stays inside the repository boundary.
#[cfg(test)]
pub(crate) async fn seed_presentation_key(db: &Database, id: Uuid, key: &str) {
    sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?2 WHERE "Id" = ?1"#)
        .bind(guid_to_db(id))
        .bind(key)
        .execute(db.writer())
        .await
        .expect("seed presentation key");
}

/// Test-only: makes every delete of row `id` fail, to prove a failed delete
/// leaves everything as it was.
#[cfg(test)]
pub(crate) async fn fail_deletes_of(db: &Database, id: Uuid) {
    ferrofin_db::test_support::writes::refuse_writes(
        db,
        r#"DELETE ON "BaseItems""#,
        &format!(r#"OLD."Id" = '{}'"#, guid_to_db(id)),
    )
    .await;
}

/// One owned video's planned copy from its owner
/// ([`ItemPersistenceService::copy_metadata_to_owned_videos`]).
struct OwnedCopy {
    /// The row with the owner's metadata applied.
    row: BaseItemEntity,
    /// A local alternate version (the `Video.UpdateToRepositoryAsync` set);
    /// else a stacked part or an extra (the `copyTitleMetadata` set, or the
    /// dates alone).
    local: bool,
    /// Whether a `BaseItems` column changed.
    columns: bool,
    /// Whether its genres or studios changed, so its `ItemValues` links
    /// must follow.
    values: bool,
    /// The owner's provider ids, when they replace the row's.
    provider_ids: Option<Vec<(String, String)>>,
    /// The owner's images, when they replace the row's.
    images: Option<Vec<ferrofin_db::entities::base_items::BaseItemImageInfoEntity>>,
}

impl OwnedCopy {
    /// Whether writing the copy changes anything.
    fn changed(&self) -> bool {
        self.columns || self.provider_ids.is_some() || self.images.is_some()
    }
}

/// The provider ids of `ids`, each item's set sorted.
async fn provider_id_sets(
    conn: &mut sql::Conn<'_>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<(String, String)>>, ServiceError> {
    let mut sets: HashMap<Uuid, Vec<(String, String)>> = HashMap::new();
    for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let marks = ferrofin_db::numbered_placeholders(1..=chunk.len());
        let sql = format!(
            r#"SELECT "ItemId", "ProviderId", "ProviderValue" FROM "BaseItemProviders"
               WHERE "ItemId" IN ({marks})"#
        );
        let mut query = sql::query_as::<(String, String, String)>(sql::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for (item, provider, value) in query.fetch_all(&mut *conn).await.map_err(db_err)? {
            if let Ok(item) = Uuid::parse_str(&item) {
                sets.entry(item).or_default().push((provider, value));
            }
        }
    }
    for set in sets.values_mut() {
        set.sort();
    }
    Ok(sets)
}

/// Replaces `item_id`'s image rows with `images` inside `tx`, keeping
/// identical rows and matching each by its path expanded ([`same_image_path`];
/// see [`ItemPersistenceService::save_item_images`]).
async fn write_item_images(
    tx: &mut sql::Conn<'_>,
    item_id: Uuid,
    images: &[ItemImageInfo],
    virtual_paths: &crate::virtual_paths::VirtualPathExpander,
) -> Result<(), ServiceError> {
    use ferrofin_db::entities::base_items::BaseItemImageInfoEntity;
    let item = guid_to_db(item_id);
    let mut stored = sql::query_as::<BaseItemImageInfoEntity>(
        r#"SELECT * FROM "BaseItemImageInfos" WHERE "ItemId" = ?1 ORDER BY "ImageType", rowid"#,
    )
    .bind(&item)
    .fetch_all(&mut *tx)
    .await
    .map_err(db_err)?;
    // Preserve exact matches first, including their row ids and therefore
    // the stable order of multiple Backdrops. Consume matches one-to-one
    // so duplicate paths do not hide additions or removals.
    let mut changed = Vec::new();
    for image in images {
        if let Some(index) = stored
            .iter()
            .position(|row| image_row_matches(row, image, virtual_paths))
        {
            stored.swap_remove(index);
        } else {
            changed.push(image);
        }
    }
    // Every reader lists an item's images by type, then by `rowid`
    // ([`image_rows`]), so kept rows keep their place and the images a
    // save adds list after them, in the order it was given them.
    // Upstream draws a random id per row on every save
    // (`MapImageToEntity`, `BaseItemMapper.cs:450-463`) and reads them
    // back by `Id`, which shuffles a list of backdrops.
    for image in changed {
        // A changed file's metadata updates its own row; a new path/type
        // gets a new row. The other images remain untouched.
        let id = stored
            .iter()
            .position(|row| {
                row.image_type == image_type_to_disc(image.image_type)
                    && same_image_path(row, image, virtual_paths)
            })
            .map_or_else(
                || guid_to_db(Uuid::new_v4()),
                |index| stored.swap_remove(index).id,
            );
        sql::query(
                r#"INSERT INTO "BaseItemImageInfos"
                   ("Id", "ItemId", "ImageType", "Path", "Width", "Height", "Blurhash", "DateModified")
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                   ON CONFLICT("Id") DO UPDATE SET
                     "Width" = excluded."Width", "Height" = excluded."Height",
                     "Blurhash" = excluded."Blurhash", "DateModified" = excluded."DateModified""#,
            )
            .bind(id)
            .bind(&item)
            .bind(image_type_to_disc(image.image_type))
            .bind(&image.path)
            .bind(i64::from(image.width))
            .bind(i64::from(image.height))
            .bind(image.blur_hash.as_deref().map(str::as_bytes))
            .bind(datetime_to_db(image.date_modified))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    for row in stored {
        sql::query(r#"DELETE FROM "BaseItemImageInfos" WHERE "Id" = ?1"#)
            .bind(row.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// The image rows of `ids`, each item's in the order every reader lists
/// them: by type, then by `rowid` (insertion order). Upstream reads them by
/// `Id` (`Include(e => e.Images!.OrderBy(i => i.Id))`,
/// `BaseItemRepository.QueryBuilding.cs:272-275`), but its ids are random
/// per save, so that order is a shuffle.
async fn image_rows(
    conn: &mut sql::Conn<'_>,
    ids: &[Uuid],
) -> Result<
    HashMap<Uuid, Vec<ferrofin_db::entities::base_items::BaseItemImageInfoEntity>>,
    ServiceError,
> {
    use ferrofin_db::entities::base_items::BaseItemImageInfoEntity;
    let mut rows: HashMap<Uuid, Vec<BaseItemImageInfoEntity>> = HashMap::new();
    for chunk in ids.chunks(ferrofin_db::BATCH_BIND_CHUNK) {
        let marks = ferrofin_db::numbered_placeholders(1..=chunk.len());
        let mut query = sql::query_as::<BaseItemImageInfoEntity>(sql::AssertSqlSafe(
            crate::item_repository::images_of_items_sql(&marks),
        ));
        for id in chunk {
            query = query.bind(guid_to_db(*id));
        }
        for row in query.fetch_all(&mut *conn).await.map_err(db_err)? {
            if let Ok(item) = Uuid::parse_str(&row.item_id) {
                rows.entry(item).or_default().push(row);
            }
        }
    }
    Ok(rows)
}

/// An image row without its own identity, for comparing two items'
/// `ImageInfos` lists.
fn image_key(
    row: &ferrofin_db::entities::base_items::BaseItemImageInfoEntity,
) -> (i32, &str, i64, i64, Option<&[u8]>, Option<String>) {
    (
        row.image_type,
        row.path.as_str(),
        row.width,
        row.height,
        row.blurhash.as_deref(),
        row.date_modified.map(datetime_to_db),
    )
}

/// A parental score as `InheritedParentalRatingValue` and
/// `InheritedParentalRatingSubValue` store it.
type StoredScore = (Option<i64>, Option<i64>);

/// The score each of `planned` stores, in order: `BaseItem.OnMetadataChanged`
/// (`BaseItem.cs:2968-3000`), which `LibraryManager.UpdateItemsAsync` runs on
/// every save (`LibraryManager.cs:2665`), through the service's scorer, the
/// rule every other save stores it by. Its rating is taken along its display
/// chain and scored against `GetPreferredMetadataCountryCode()`, so a
/// library's country counts. The scorer reads through the pool, so no
/// connection may be held. `None` with no scorer, or when the rows' hierarchy
/// could not be read: the copies keep their stored scores.
async fn copy_scores(
    service: &FerrofinItemPersistenceService,
    planned: &[OwnedCopy],
) -> Option<Vec<StoredScore>> {
    let scorer = service.rating_scorer.get()?;
    let mut rows: Vec<BaseItemEntity> = planned.iter().map(|copy| copy.row.clone()).collect();
    if let Err(err) = scorer.update_rating_scores(&mut rows).await {
        tracing::warn!(
            %err,
            items = rows.len(),
            "could not score the ratings copied to owned items; they keep their stored parental scores"
        );
        return None;
    }
    Some(
        rows.iter()
            .map(|row| {
                (
                    row.inherited_parental_rating_value,
                    row.inherited_parental_rating_sub_value,
                )
            })
            .collect(),
    )
}

/// Whether storing `score` changes `row`. As in `OnMetadataChanged`, a
/// score compares both values, and no score compares only the value.
fn score_changes(row: &BaseItemEntity, (value, sub): StoredScore) -> bool {
    row.inherited_parental_rating_value != value
        || (value.is_some() && row.inherited_parental_rating_sub_value != sub)
}

/// Whether any of `planned` writes something once it is given its score from
/// `scores` ([`copy_scores`]).
fn copies_change(planned: &[OwnedCopy], scores: Option<&[StoredScore]>) -> bool {
    planned.iter().enumerate().any(|(i, copy)| {
        copy.changed()
            || scores
                .and_then(|scores| scores.get(i))
                .is_some_and(|score| score_changes(&copy.row, *score))
    })
}

/// Gives each of `copies` the score [`copy_scores`] found for its row in
/// `planned`, then keeps only the copies that write something. A row whose
/// copy is not the one that was scored keeps its stored score: a save landed
/// between the two plans, and the copy that save runs scores it.
///
/// shortcut: an ancestor's rating or a library's country saved between the
/// two plans is not seen, so the score from the first plan is stored; the
/// row's next save or copy scores it again. Upgrade if such a window shows.
fn settle_scores(
    copies: &mut Vec<OwnedCopy>,
    planned: &[OwnedCopy],
    scores: Option<&[StoredScore]>,
) {
    if let Some(scores) = scores {
        let found: HashMap<&str, (&BaseItemEntity, StoredScore)> = planned
            .iter()
            .zip(scores)
            .map(|(copy, score)| (copy.row.id.as_str(), (&copy.row, *score)))
            .collect();
        for copy in copies.iter_mut() {
            if let Some(&(row, score)) = found.get(copy.row.id.as_str())
                && *row == copy.row
                && score_changes(&copy.row, score)
            {
                (
                    copy.row.inherited_parental_rating_value,
                    copy.row.inherited_parental_rating_sub_value,
                ) = score;
                copy.columns = true;
            }
        }
    }
    copies.retain(OwnedCopy::changed);
}

/// [`ItemPersistenceService::copy_metadata_to_owned_videos`]: planned on a
/// reader and scored ([`copy_scores`]) first, so owners whose owned rows
/// already match — every one on a quiet rescan — take no writer lock;
/// otherwise read again and written under one `BEGIN IMMEDIATE`
/// transaction, so a save landing in between is never overwritten with what
/// was read before it. The genres/studios of the rows whose lists changed
/// are re-linked after, and every written row is announced (`ItemUpdated`).
async fn copy_owned_video_metadata(
    service: &FerrofinItemPersistenceService,
    owner_ids: &[Uuid],
    which: (bool, bool),
) -> Result<usize, ServiceError> {
    if owner_ids.is_empty() || which == (false, false) {
        return Ok(0);
    }
    let planned = {
        let mut conn = service.db.pool().acquire().await.map_err(db_err)?;
        plan_owned_copies(&mut conn, owner_ids, which).await?
    };
    let scores = copy_scores(service, &planned).await;
    if !copies_change(&planned, scores.as_deref()) {
        return Ok(0);
    }
    let mut tx = service.db.writer().begin_write().await.map_err(db_err)?;
    let mut copies = plan_owned_copies(&mut tx, owner_ids, which).await?;
    settle_scores(&mut copies, &planned, scores.as_deref());
    write_owned_copies(&mut tx, &copies).await?;
    tx.commit().await.map_err(db_err)?;
    relink_owned_copies(service, &copies).await?;
    Ok(copies.len())
}

/// After [`write_owned_copies`] commits: re-links the genres and studios of
/// the copies whose lists changed (`SaveItems` rewrites `ItemValues` with
/// the row), and reports the rows as updated.
async fn relink_owned_copies(
    service: &FerrofinItemPersistenceService,
    copies: &[OwnedCopy],
) -> Result<(), ServiceError> {
    for copy in copies.iter().filter(|c| c.values) {
        if let Ok(id) = Uuid::parse_str(&copy.row.id) {
            service
                .save_item_values(
                    id,
                    &ferrofin_db::entities::base_items::item_values_of(&copy.row),
                )
                .await?;
        }
    }
    if let Some(changed) = service.changed.get() {
        let rows: Vec<BaseItemEntity> = copies.iter().map(|c| c.row.clone()).collect();
        changed.record_updated(&rows);
    }
    Ok(())
}

/// [`ItemPersistenceService::copy_owner_metadata_to_extras`]: planned on a
/// reader and scored ([`copy_scores`]) first, so refreshes whose extras
/// already match — every one on a quiet rescan — take no writer lock;
/// decided again under the writer and written there.
async fn copy_extras_metadata(
    service: &FerrofinItemPersistenceService,
    refreshes: &[ferrofin_traits::persistence::OwnerExtrasRefresh],
) -> Result<usize, ServiceError> {
    if refreshes.is_empty() {
        return Ok(0);
    }
    let planned = {
        let mut conn = service.db.pool().acquire().await.map_err(db_err)?;
        plan_extra_copies(&mut conn, refreshes).await?
    };
    let scores = copy_scores(service, &planned).await;
    if !copies_change(&planned, scores.as_deref()) {
        return Ok(0);
    }
    let mut tx = service.db.writer().begin_write().await.map_err(db_err)?;
    let mut copies = plan_extra_copies(&mut tx, refreshes).await?;
    settle_scores(&mut copies, &planned, scores.as_deref());
    write_owned_copies(&mut tx, &copies).await?;
    tx.commit().await.map_err(db_err)?;
    relink_owned_copies(service, &copies).await?;
    Ok(copies.len())
}

/// The primaries the refreshes stand for, each with how they reached its
/// extras ([`plan_extra_copies`]): an owner that is a local version stands
/// for its primary (`GetOwnedVersionIds`), and one that is a linked version
/// for none (`Video.RefreshedOwnedItems` returns for any version).
fn extras_groups(
    refreshes: &[ferrofin_traits::persistence::OwnerExtrasRefresh],
    rows: &HashMap<Uuid, BaseItemEntity>,
) -> HashMap<Uuid, ExtrasGroup> {
    use crate::video_versions::is_local_version_of;
    let mut groups: HashMap<Uuid, ExtrasGroup> = HashMap::new();
    for refresh in refreshes {
        let Some(row) = rows.get(&refresh.owner) else {
            continue;
        };
        let primary = match row
            .primary_version_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            None => refresh.owner,
            Some(primary) if is_local_version_of(row, primary) => primary,
            Some(_) => continue,
        };
        let group = groups.entry(primary).or_insert_with(|| ExtrasGroup {
            title: false,
            found: Some(std::collections::HashSet::new()),
        });
        group.title |= refresh.changed;
        match (&mut group.found, &refresh.found) {
            (Some(all), Some(found)) => all.extend(found),
            (found, _) => *found = None,
        }
    }
    groups
}

/// The extras each of `primaries` maintains, keyed by it: those it owns and
/// those its local versions own (one query on `OwnerId` for the primaries,
/// and one for their versions only when there are any).
async fn maintained_extras(
    conn: &mut sql::Conn<'_>,
    primaries: &[Uuid],
) -> Result<Vec<(Uuid, BaseItemEntity)>, ServiceError> {
    use crate::item_repository::select_item_rows_on;
    use crate::video_versions::is_local_version_of;
    let parse = |id: Option<&str>| id.and_then(|id| Uuid::parse_str(id).ok());
    let mut extras: Vec<(Uuid, BaseItemEntity)> = Vec::new();
    let mut versions: HashMap<Uuid, Uuid> = HashMap::new();
    for row in select_item_rows_on(&mut *conn, r#""OwnerId""#, primaries).await? {
        let Some(owner) = parse(row.owner_id.as_deref()) else {
            continue;
        };
        if row.extra_type.is_some() {
            extras.push((owner, row));
        } else if is_local_version_of(&row, owner)
            && let Ok(id) = Uuid::parse_str(&row.id)
        {
            versions.insert(id, owner);
        }
    }
    if !versions.is_empty() {
        let ids: Vec<Uuid> = versions.keys().copied().collect();
        for row in select_item_rows_on(&mut *conn, r#""OwnerId""#, &ids).await? {
            if row.extra_type.is_some()
                && let Some(&primary) =
                    parse(row.owner_id.as_deref()).and_then(|o| versions.get(&o))
            {
                extras.push((primary, row));
            }
        }
    }
    Ok(extras)
}

/// How a refresh reached one primary's extras ([`plan_extra_copies`]).
struct ExtrasGroup {
    /// Whether they take the title metadata, not only the dates.
    title: bool,
    /// The extras the refreshes found, when every one of them looked.
    found: Option<std::collections::HashSet<Uuid>>,
}

/// The extras of the refreshed owners, each with what its primary gives it
/// ([`copy_extras_metadata`]'s reads): the owners, the primaries they stand
/// for (an owner that is a local version stands for its primary,
/// `GetOwnedVersionIds`), the rows those primaries own (their extras and
/// local versions, one query on `OwnerId`), and — only when there are local
/// versions — the extras those own. Each extra is planned as a part is: the
/// `copyTitleMetadata` columns, or only the dates. An extra that already
/// matches is planned too: its score may still change ([`settle_scores`]).
async fn plan_extra_copies(
    conn: &mut sql::Conn<'_>,
    refreshes: &[ferrofin_traits::persistence::OwnerExtrasRefresh],
) -> Result<Vec<OwnedCopy>, ServiceError> {
    use crate::item_repository::select_item_rows_on;
    use crate::video_versions::{copy_title_metadata, inherit_dates_from_owner};
    let mut owner_ids: Vec<Uuid> = refreshes.iter().map(|r| r.owner).collect();
    owner_ids.sort_unstable();
    owner_ids.dedup();
    let mut rows: HashMap<Uuid, BaseItemEntity> =
        select_item_rows_on(&mut *conn, r#""Id""#, &owner_ids)
            .await?
            .into_iter()
            .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
            .collect();
    let mut groups = extras_groups(refreshes, &rows);
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    // Saved from their owner's title metadata with their own readers merged
    // on: they stand as saved.
    // TODO(parity, open work item — NOT an accepted divergence; gl-1989): an
    // untitled sibling of a changed set whose own NFO changed in the same
    // walk loses it here. Un-defer path: let the walk know `extrasChanged`
    // before it reaches the extras and give every extra of the set the copy.
    let titled: std::collections::HashSet<Uuid> = refreshes
        .iter()
        .flat_map(|r| r.titled.iter().copied())
        .collect();
    let mut primaries: Vec<Uuid> = groups.keys().copied().collect();
    primaries.sort_unstable();
    let missing: Vec<Uuid> = primaries
        .iter()
        .filter(|id| !rows.contains_key(id))
        .copied()
        .collect();
    if !missing.is_empty() {
        rows.extend(
            select_item_rows_on(&mut *conn, r#""Id""#, &missing)
                .await?
                .into_iter()
                .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row))),
        );
    }
    let extras = maintained_extras(conn, &primaries).await?;
    // `extrasChanged`: the stored extras are not the ones found — one is
    // gone (a new one is already stored, and marked `changed`).
    for (primary, group) in &mut groups {
        if let Some(found) = &group.found {
            let stored: std::collections::HashSet<Uuid> = extras
                .iter()
                .filter(|(owner, _)| owner == primary)
                .filter_map(|(_, row)| Uuid::parse_str(&row.id).ok())
                .collect();
            group.title |= stored != *found;
        }
    }
    let mut copies = Vec::new();
    for (primary, row) in extras {
        let (Some(group), Some(owner)) = (groups.get(&primary), rows.get(&primary)) else {
            continue;
        };
        if Uuid::parse_str(&row.id).is_ok_and(|id| titled.contains(&id)) {
            continue;
        }
        let mut copy = OwnedCopy {
            row: row.clone(),
            local: false,
            columns: false,
            values: false,
            provider_ids: None,
            images: None,
        };
        copy.columns = if group.title {
            copy_title_metadata(owner, &mut copy.row)
        } else {
            inherit_dates_from_owner(owner, &mut copy.row)
        };
        copy.values = copy.row.genres != row.genres || copy.row.studios != row.studios;
        copies.push(copy);
    }
    Ok(copies)
}

/// The owned rows of `owner_ids`, each with what its owner gives it
/// ([`copy_owned_video_metadata`]'s reads): the owners' owned non-extra rows
/// (one query on `OwnerId`), and — only when there are any — the owners,
/// plus the provider ids and images of the owners and their local versions.
/// A row that already matches is planned too: its score may still change
/// ([`settle_scores`]).
async fn plan_owned_copies(
    conn: &mut sql::Conn<'_>,
    owner_ids: &[Uuid],
    (versions, parts): (bool, bool),
) -> Result<Vec<OwnedCopy>, ServiceError> {
    use crate::item_repository::select_item_rows_on;
    use crate::video_versions::{copy_title_metadata, copy_version_metadata, is_local_version_of};
    let candidates: Vec<(Uuid, BaseItemEntity)> =
        select_item_rows_on(&mut *conn, r#""OwnerId""#, owner_ids)
            .await?
            .into_iter()
            .filter(|row| row.extra_type.is_none())
            .filter_map(|row| {
                let owner = Uuid::parse_str(row.owner_id.as_deref()?).ok()?;
                let take = if is_local_version_of(&row, owner) {
                    versions
                } else {
                    parts && row.primary_version_id.is_none()
                };
                take.then_some((owner, row))
            })
            .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut wanted: Vec<Uuid> = candidates.iter().map(|(owner, _)| *owner).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let owners: HashMap<Uuid, BaseItemEntity> = select_item_rows_on(&mut *conn, r#""Id""#, &wanted)
        .await?
        .into_iter()
        .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row)))
        .collect();
    let locals: Vec<Uuid> = candidates
        .iter()
        .filter(|(owner, row)| is_local_version_of(row, *owner))
        .filter_map(|(_, row)| Uuid::parse_str(&row.id).ok())
        .collect();
    let (providers, images) = if locals.is_empty() {
        (HashMap::new(), HashMap::new())
    } else {
        let ids: Vec<Uuid> = wanted.iter().chain(&locals).copied().collect();
        (
            provider_id_sets(&mut *conn, &ids).await?,
            image_rows(&mut *conn, &ids).await?,
        )
    };
    let mut copies: Vec<OwnedCopy> = Vec::new();
    for (owner_id, row) in candidates {
        let Some(owner) = owners.get(&owner_id) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        let local = is_local_version_of(&row, owner_id);
        let mut copy = OwnedCopy {
            row: row.clone(),
            local,
            columns: false,
            values: false,
            provider_ids: None,
            images: None,
        };
        if local {
            copy.columns = copy_version_metadata(owner, &mut copy.row);
            copy.values = copy.row.genres != row.genres;
            let theirs = providers.get(&owner_id).cloned().unwrap_or_default();
            if providers.get(&id).cloned().unwrap_or_default() != theirs {
                copy.provider_ids = Some(theirs);
            }
            let theirs = images.get(&owner_id).cloned().unwrap_or_default();
            // In listed order ([`image_rows`]): `ImageInfos` is a list,
            // and reordering a primary's backdrops reorders its versions'.
            let mine: Vec<_> = images
                .get(&id)
                .into_iter()
                .flatten()
                .map(image_key)
                .collect();
            let want: Vec<_> = theirs.iter().map(image_key).collect();
            if mine != want {
                copy.images = Some(theirs);
            }
        } else {
            copy.columns = copy_title_metadata(owner, &mut copy.row);
            copy.values = copy.row.genres != row.genres || copy.row.studios != row.studios;
        }
        copies.push(copy);
    }
    Ok(copies)
}

/// Writes the planned copies on `tx`: for a local version only the columns
/// `Video.UpdateToRepositoryAsync` copies (`Video.cs:704-726`), its provider
/// ids and its images; for a part or an extra only the `copyTitleMetadata`
/// columns and the dates (`BaseItem.cs:2805-2858`) — each with the parental
/// score its ratings now give.
async fn write_owned_copies(
    tx: &mut sql::Conn<'_>,
    copies: &[OwnedCopy],
) -> Result<(), ServiceError> {
    let saved_at = datetime_to_db(chrono::Utc::now());
    for copy in copies {
        let row = &copy.row;
        // An empty list is stored as the joined empty list upstream's mapper writes, never NULL
        // (a row reads '' back as `None`).
        if copy.local {
            sql::query(
                r#"UPDATE "BaseItems"
                   SET "Overview" = ?2, "ProductionYear" = ?3, "PremiereDate" = ?4,
                       "CommunityRating" = ?5, "OfficialRating" = ?6, "Genres" = coalesce(?7, ''),
                       "InheritedParentalRatingValue" = ?8,
                       "InheritedParentalRatingSubValue" = ?9, "DateLastSaved" = ?10
                   WHERE "Id" = ?1"#,
            )
            .bind(&row.id)
            .bind(&row.overview)
            .bind(row.production_year)
            .bind(opt_datetime_to_db(row.premiere_date))
            .bind(row.community_rating)
            .bind(&row.official_rating)
            .bind(&row.genres)
            .bind(row.inherited_parental_rating_value)
            .bind(row.inherited_parental_rating_sub_value)
            .bind(&saved_at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        } else {
            sql::query(
                r#"UPDATE "BaseItems"
                   SET "Genres" = coalesce(?2, ''), "Studios" = coalesce(?3, ''),
                       "ProductionLocations" = coalesce(?4, ''),
                       "CommunityRating" = ?5, "CriticRating" = ?6, "Overview" = ?7,
                       "OfficialRating" = ?8, "CustomRating" = ?9, "ProductionYear" = ?10,
                       "PremiereDate" = ?11, "InheritedParentalRatingValue" = ?12,
                       "InheritedParentalRatingSubValue" = ?13, "DateLastSaved" = ?14
                   WHERE "Id" = ?1"#,
            )
            .bind(&row.id)
            .bind(&row.genres)
            .bind(&row.studios)
            .bind(&row.production_locations)
            .bind(row.community_rating)
            .bind(row.critic_rating)
            .bind(&row.overview)
            .bind(&row.official_rating)
            .bind(&row.custom_rating)
            .bind(row.production_year)
            .bind(opt_datetime_to_db(row.premiere_date))
            .bind(row.inherited_parental_rating_value)
            .bind(row.inherited_parental_rating_sub_value)
            .bind(&saved_at)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        write_owned_relations(&mut *tx, copy).await?;
    }
    Ok(())
}

/// A copied local version's provider ids and images, replaced whole when
/// they differ from its primary's ([`write_owned_copies`]).
async fn write_owned_relations(
    tx: &mut sql::Conn<'_>,
    copy: &OwnedCopy,
) -> Result<(), ServiceError> {
    let row = &copy.row;
    if let Some(ids) = &copy.provider_ids {
        sql::query(r#"DELETE FROM "BaseItemProviders" WHERE "ItemId" = ?1"#)
            .bind(&row.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        for (provider, value) in ids {
            sql::query(PROVIDER_ID_UPSERT_SQL)
                .bind(&row.id)
                .bind(provider)
                .bind(value)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
    }
    if let Some(images) = &copy.images {
        sql::query(r#"DELETE FROM "BaseItemImageInfos" WHERE "ItemId" = ?1"#)
            .bind(&row.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        // Fresh ids (upstream's `MapImageToEntity` draws a new one per save),
        // inserted in the primary's order: every reader orders an item's
        // images by `rowid`.
        for image in images {
            sql::query(
                r#"INSERT INTO "BaseItemImageInfos"
                   ("Id", "ItemId", "ImageType", "Path", "Width", "Height", "Blurhash", "DateModified")
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            )
            .bind(guid_to_db(Uuid::new_v4()))
            .bind(&row.id)
            .bind(image.image_type)
            .bind(&image.path)
            .bind(image.width)
            .bind(image.height)
            .bind(image.blurhash.as_deref())
            .bind(image.date_modified.map(datetime_to_db))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use ferrofin_db::test_support::writes::{
        allow_writes, record_table_writes, refuse_writes, take_writes,
    };
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_traits::persistence::{ItemPersistenceService, LinkedChildrenService};
    use uuid::Uuid;

    use crate::item_type_lookup::stored_type_name;
    use crate::linked_children_service::FerrofinLinkedChildrenService;
    use crate::test_support::{seed_item, test_db};
    use ferrofin_db::sql;
    use ferrofin_db::store::guid_to_db;

    use super::FerrofinItemPersistenceService;

    /// A repair works its values out before it asks for the write lock, which another
    /// server's saves need too: here that server holds it until they are worked out.
    /// Under the lock, only a row that changed since the first read is worked out again.
    #[tokio::test]
    async fn derived_rows_derives_before_the_lock_all_but_the_changed_rows() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("library.db");
        let db = ferrofin_db::test_support::file_db(&file).await;
        let other = ferrofin_db::test_support::file_db(&file).await;
        ferrofin_db::test_support::writes::run_ddl(
            &db,
            "CREATE TABLE names (name TEXT);
             INSERT INTO names VALUES ('deleted'), ('old'), ('same')",
        )
        .await;
        let mut save = other.writer().begin_write().await.expect("the lock");
        for statement in [
            "DELETE FROM names WHERE name = 'deleted'",
            "UPDATE names SET name = 'new' WHERE name = 'old'",
        ] {
            let saved = sql::query(statement).execute(&mut *save).await;
            saved.expect(statement);
        }

        let (saved, derived) = (Cell::new(false), RefCell::new(Vec::new()));
        let select = || sql::query_as::<(String,)>("SELECT name FROM names ORDER BY name");
        let derive = |(name,): &(String,)| {
            derived.borrow_mut().push((saved.get(), name.clone()));
            name.to_uppercase()
        };
        let commit = async {
            // A repair that takes the lock first derives nothing until this gives up,
            // which is long before the 30 s after which that repair would fail.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while derived.borrow().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await;
            saved.set(true);
            save.commit().await.expect("committed");
        };
        let (read, ()) = tokio::join!(super::derived_rows(&db, select, derive), commit);

        let (_tx, rows) = read.expect("read").expect("rows");
        let row = |name: &str, key: &str| ((name.to_owned(),), key.to_owned());
        assert_eq!(rows, [row("new", "NEW"), row("same", "SAME")]);
        let expected = [
            (false, "deleted"),
            (false, "old"),
            (false, "same"),
            (true, "new"),
        ];
        assert_eq!(
            derived.into_inner(),
            expected.map(|(saved, name)| (saved, name.to_owned()))
        );
    }

    /// gl-608: an album's owed children-derived tags are recorded once and
    /// listed until cleared; an id with no row is quietly not recorded, since
    /// the walk also records an album whose row it could not read.
    #[tokio::test]
    async fn pending_child_metadata_records_lists_and_clears() {
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let album = Uuid::new_v4();
        seed_item(&db, album, BaseItemKind::MusicAlbum).await;
        store.record_pending_child_metadata(album).await.unwrap();
        store.record_pending_child_metadata(album).await.unwrap();
        store
            .record_pending_child_metadata(Uuid::new_v4())
            .await
            .unwrap();
        assert_eq!(store.pending_child_metadata_ids().await.unwrap(), [album]);
        store.clear_pending_child_metadata(album).await.unwrap();
        assert_eq!(
            store.pending_child_metadata_ids().await.unwrap(),
            Vec::<Uuid>::new()
        );
    }

    /// The renderer lists the tables whose rows an `UPDATE OR IGNORE` may move, and
    /// refuses another only when the statement runs, on PostgreSQL alone.
    #[tokio::test]
    async fn every_reference_of_a_merge_is_rendered_for_postgres() {
        let db = test_db().await;
        let mut tx = db.writer().begin_write().await.unwrap();
        let references = super::rekey_references(&mut tx).await.unwrap();
        assert!(references.len() > super::REKEY_LOOSE_REFERENCES.len());
        let refused: Vec<_> = references
            .iter()
            .flat_map(|reference| super::merge_statements(reference, false))
            .filter_map(|sql| sql::render(&sql).err())
            .collect();
        assert!(refused.is_empty(), "{refused:#?}");
    }

    mod postgres {
        use ferrofin_db::test_support::postgres::TestServer;
        use ferrofin_db::test_support::sqlite_test_db;

        /// PostgreSQL's catalog names the references SQLite's schema does.
        #[tokio::test]
        async fn a_merge_finds_the_references_it_finds_on_sqlite() {
            let Some(server) = TestServer::from_env() else {
                return;
            };
            let postgres = server.migrated().await.open().await;
            let mut found = Vec::new();
            for db in [sqlite_test_db().await, postgres] {
                let mut tx = db.writer().begin_write().await.unwrap();
                let mut references = super::super::rekey_references(&mut tx).await.unwrap();
                references.sort_unstable();
                found.push(references);
            }
            assert_eq!(found[0], found[1], "SQLite, PostgreSQL");
        }
    }

    /// One stored column of row `id`, as text.
    async fn stored_text(db: &ferrofin_db::Database, id: Uuid, column: &str) -> Option<String> {
        let sql = format!(r#"SELECT CAST("{column}" AS TEXT) FROM "BaseItems" WHERE "Id" = ?1"#);
        sql::query_scalar(sql::AssertSqlSafe(sql))
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("the row exists")
    }

    /// What upstream's mapper stores in [`super::unset_columns!`]'s columns for an item with
    /// none of them, in that order.
    const STORED_DEFAULTS: [&str; 8] = [
        "00000000-0000-0000-0000-000000000000",
        "",
        "",
        "",
        "",
        "0",
        "0",
        "Unknown",
    ];

    /// Row `id`'s values in [`super::unset_columns!`]'s columns, as text.
    async fn stored_defaults(db: &ferrofin_db::Database, id: Uuid) -> Vec<Option<String>> {
        let mut values = Vec::new();
        for column in [
            "ChannelId",
            "Genres",
            "Studios",
            "Tags",
            "ProductionLocations",
            "Width",
            "Height",
            "MediaType",
        ] {
            values.push(stored_text(db, id, column).await);
        }
        values
    }

    fn expected_defaults() -> Vec<Option<String>> {
        STORED_DEFAULTS.map(|v| Some(v.to_owned())).to_vec()
    }

    /// Every writer of a `BaseItems` row stores what upstream's mapper writes for the columns
    /// an item has none of, never NULL, and the row reads them back as `None` (gl-1580).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table of kinds, then the read-back and caller-value cases
    async fn writers_store_the_mappers_defaults_and_read_them_back_as_none() {
        use ferrofin_db::entities::base_items::BaseItemEntity;
        use ferrofin_db::entities::unset::NIL_GUID;
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        // The upsert, for every `IHasSeries` kind (`SeriesId`), an episode (`SeasonId`) and
        // two kinds with neither.
        let saved = [
            (BaseItemKind::Movie, "Movie"),
            (BaseItemKind::Book, "Book"),
            (BaseItemKind::AudioBook, "Book"),
            (BaseItemKind::Season, "Series"),
            (BaseItemKind::Episode, "Series"),
            (BaseItemKind::Folder, "Other"),
        ]
        .map(|(kind, unrated)| (Uuid::new_v4(), kind, unrated));
        let entities: Vec<BaseItemEntity> = saved
            .iter()
            .map(|(id, kind, _)| BaseItemEntity {
                id: guid_to_db(*id),
                type_: stored_type_name(*kind).unwrap().to_owned(),
                name: Some(format!("{kind:?}")),
                ..Default::default()
            })
            .collect();
        store.save_items(&entities).await.unwrap();
        for (id, kind, unrated) in &saved {
            assert_eq!(
                stored_defaults(&db, *id).await,
                expected_defaults(),
                "{kind:?}"
            );
            assert_eq!(
                stored_text(&db, *id, "UnratedType").await.as_deref(),
                Some(*unrated),
                "{kind:?}"
            );
            let has_series = matches!(
                kind,
                BaseItemKind::Book
                    | BaseItemKind::AudioBook
                    | BaseItemKind::Season
                    | BaseItemKind::Episode
            );
            assert_eq!(
                stored_text(&db, *id, "SeriesId").await.as_deref(),
                has_series.then_some(NIL_GUID),
                "{kind:?}"
            );
            assert_eq!(
                stored_text(&db, *id, "SeasonId").await.as_deref(),
                (*kind == BaseItemKind::Episode).then_some(NIL_GUID),
                "{kind:?}"
            );
        }
        let [(movie, ..), _, _, _, (episode, ..), _] = saved;
        // An item of a channel is channel content (`GetBlockUnratedType`'s `SourceType`).
        let channel_folder = Uuid::new_v4();
        store
            .save_items(&[BaseItemEntity {
                id: guid_to_db(channel_folder),
                channel_id: Some(guid_to_db(Uuid::new_v4())),
                ..entities[5].clone()
            }])
            .await
            .unwrap();
        assert_eq!(
            stored_text(&db, channel_folder, "UnratedType")
                .await
                .as_deref(),
            Some("ChannelContent")
        );
        // A stored zero GUID or empty list reads as no value; a size of 0 and
        // `Unknown` are values Ferrofin also writes and reads as such.
        let row = super::container_row(&db, episode).await.unwrap().unwrap();
        assert_eq!(
            (
                row.channel_id,
                row.series_id,
                row.season_id,
                row.genres,
                row.tags
            ),
            (None, None, None, None, None)
        );
        assert_eq!(
            (row.width, row.media_type.as_deref()),
            (Some(0), Some("Unknown"))
        );
        // A value the item has wins.
        let channel = guid_to_db(Uuid::new_v4());
        store
            .save_items(&[BaseItemEntity {
                genres: Some("Drama".into()),
                width: Some(1920),
                media_type: Some("Video".into()),
                channel_id: Some(channel.clone()),
                ..entities[0].clone()
            }])
            .await
            .unwrap();
        let row = super::container_row(&db, movie).await.unwrap().unwrap();
        assert_eq!(
            (
                row.channel_id,
                row.genres.as_deref(),
                row.width,
                row.media_type.as_deref()
            ),
            (Some(channel), Some("Drama"), Some(1920), Some("Video"))
        );
        assert_eq!(
            stored_text(&db, movie, "UnratedType").await.as_deref(),
            Some("Movie")
        );
    }

    /// The inserts that bypass the upsert write the same values as it (gl-1580).
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn inserts_beside_the_upsert_store_the_mappers_defaults() {
        use crate::item_persistence_service::null_mapper_columns;
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let boxset = Uuid::new_v4();
        super::insert_named_item(&db, boxset, BaseItemKind::BoxSet, "Box", true, None, false)
            .await
            .unwrap();
        let (root, rekeyed) = (Uuid::new_v4(), Uuid::new_v4());
        super::insert_root_folder(&db, root, BaseItemKind::AggregateFolder, "root", "/root")
            .await
            .unwrap();
        super::rekey_container(&db, root, rekeyed, BaseItemKind::UserRootFolder)
            .await
            .unwrap();
        // A container an older Ferrofin wrote has NULLs, which the rekey fills, and keeps a
        // value it has.
        let (legacy, legacy_rekeyed) = (Uuid::new_v4(), Uuid::new_v4());
        super::insert_root_folder(
            &db,
            legacy,
            BaseItemKind::AggregateFolder,
            "legacy",
            "/legacy",
        )
        .await
        .unwrap();
        sql::query(
            r#"UPDATE "BaseItems" SET "ChannelId" = NULL, "Genres" = NULL, "Studios" = NULL,
                   "Tags" = 'Kept', "ProductionLocations" = NULL, "Width" = NULL, "Height" = NULL,
                   "MediaType" = NULL WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(legacy))
        .execute(db.writer())
        .await
        .unwrap();
        super::rekey_container(&db, legacy, legacy_rekeyed, BaseItemKind::UserRootFolder)
            .await
            .unwrap();
        let mut kept = expected_defaults();
        kept[3] = Some("Kept".to_owned());
        assert_eq!(stored_defaults(&db, legacy_rekeyed).await, kept);
        let now = chrono::Utc::now();
        let artist = store
            .ensure_by_name_item(BaseItemKind::MusicArtist, "Band", "/artists/Band", now, now)
            .await
            .unwrap()
            .unwrap();
        store
            .save_item_values(movie, &[(2, "Drama".to_owned())])
            .await
            .unwrap();
        let genre: String = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Type" = ?1 AND "Name" = 'Drama'"#,
        )
        .bind(stored_type_name(BaseItemKind::Genre).unwrap())
        .fetch_one(db.pool())
        .await
        .unwrap();
        let genre = Uuid::parse_str(&genre).unwrap();
        let location = Uuid::new_v4();
        let now = chrono::Utc::now();
        crate::library_structure_repository::insert_location_folder(
            &db,
            location,
            None,
            "/media/movies",
            (now, now),
        )
        .await
        .unwrap();
        for (writer, id, unrated) in [
            ("insert_named_item_in", boxset, "Movie"),
            ("rekey_container", rekeyed, "Other"),
            ("ensure_by_name_item", artist, "Music"),
            ("by_name_insert_sql", genre, "Other"),
            ("insert_location_folder", location, "Other"),
        ] {
            assert_eq!(
                null_mapper_columns(&db, id).await,
                Vec::<&str>::new(),
                "{writer}"
            );
            assert_eq!(
                stored_defaults(&db, id).await,
                expected_defaults(),
                "{writer}"
            );
            assert_eq!(
                stored_text(&db, id, "UnratedType").await.as_deref(),
                Some(unrated),
                "{writer}"
            );
        }
        // The scan's genre has `CreateItemByName`'s `DateCreated` and, its path being a
        // directory, no `DateModified`; its first refresh stamps the rest (gl-1586).
        let row: ferrofin_db::entities::base_items::BaseItemEntity =
            crate::test_support::fetch_item(&db, genre).await;
        assert!(row.date_created.is_some(), "DateCreated");
        assert_eq!(
            (
                row.date_modified,
                row.date_last_saved,
                row.date_last_refreshed
            ),
            (None, None, None)
        );
    }

    /// A row Ferrofin wrote before the defaults (NULL) and one that holds them compare as the
    /// same saved item, so the scan does not rewrite every row for them alone.
    #[tokio::test]
    async fn a_stored_default_or_null_is_no_change_to_a_scan_save() {
        use ferrofin_db::entities::base_items::BaseItemEntity;
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let id = Uuid::new_v4();
        let saved = BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Book).unwrap().to_owned(),
            name: Some("Book".into()),
            ..Default::default()
        };
        store
            .save_items(std::slice::from_ref(&saved))
            .await
            .unwrap();
        let stored = super::container_row(&db, id).await.unwrap().unwrap();
        assert!(!super::scan_save_changes_row(&saved, &stored, false));
        sql::query(
            r#"UPDATE "BaseItems" SET "ChannelId" = NULL, "Genres" = NULL, "Width" = NULL,
                   "MediaType" = NULL, "UnratedType" = NULL, "SeriesId" = NULL WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .execute(db.writer())
        .await
        .unwrap();
        let stored = super::container_row(&db, id).await.unwrap().unwrap();
        assert!(!super::scan_save_changes_row(&saved, &stored, false));
    }

    #[tokio::test]
    async fn image_deletion_removes_the_row_naming_the_path_and_keeps_siblings() {
        use ferrofin_model::entities::ImageType;
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        let other = Uuid::new_v4();
        for id in [item, other] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        // Deliberately descending IDs: slots are insertion order, not GUID order.
        for (id, owner, kind, path) in [
            (9_u128, item, 2, "first.png"),
            (8, item, 2, "middle.png"),
            (7, item, 2, "last.png"),
            (6, item, 0, "primary.png"),
            (5, other, 2, "other.png"),
            (4, item, 8, "screenshot-first.png"),
            (3, item, 8, "screenshot-last.png"),
        ] {
            sql::query(r#"INSERT INTO "BaseItemImageInfos" ("Id","ItemId","ImageType","Path","Width","Height") VALUES (?1,?2,?3,?4,0,0)"#)
                .bind(guid_to_db(Uuid::from_u128(id))).bind(guid_to_db(owner))
                .bind(kind).bind(path).execute(db.writer()).await.unwrap();
        }
        // A path no row of the type names (another type's, another item's,
        // none at all) removes nothing.
        for path in ["primary.png", "other.png", "gone.png"] {
            store
                .delete_item_image(item, ImageType::Backdrop, path)
                .await
                .unwrap();
        }
        let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItemImageInfos""#)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 7);
        store
            .delete_item_image(item, ImageType::Backdrop, "middle.png")
            .await
            .unwrap();
        // The last image becomes index 1, retaining its row identity.
        let remaining: Vec<String> = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItemImageInfos" WHERE "ItemId"=?1 AND "ImageType"=2 ORDER BY rowid"#,
        ).bind(guid_to_db(item)).fetch_all(db.pool()).await.unwrap();
        assert_eq!(
            remaining,
            [
                guid_to_db(Uuid::from_u128(9)),
                guid_to_db(Uuid::from_u128(7))
            ]
        );
        for (kind, path) in [
            (ImageType::Backdrop, "last.png"),
            (ImageType::Backdrop, "first.png"),
            (ImageType::Screenshot, "screenshot-first.png"),
        ] {
            store.delete_item_image(item, kind, path).await.unwrap();
        }
        let paths: Vec<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "BaseItemImageInfos" ORDER BY rowid"#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(paths, ["primary.png", "other.png", "screenshot-last.png"]);
    }

    #[tokio::test]
    async fn indexed_screenshot_writes_replace_the_single_image() {
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let db = test_db().await;
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let repo = crate::test_support::item_repository_over(db);
        for (index, path) in [
            (0, "first.png"),
            (1, "second.png"),
            (usize::MAX, "last.png"),
        ] {
            let image = ItemImageInfo {
                image_type: ImageType::Screenshot,
                path: path.to_owned(),
                date_modified: chrono::Utc::now(),
                width: 2,
                height: 3,
                blur_hash: None,
            };
            store
                .set_item_image_at_index(item, &image, index)
                .await
                .unwrap();
            let images = repo.get_image_infos(item).await.unwrap();
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].path, path);
            assert_eq!((images[0].width, images[0].height), (2, 3));
        }
    }

    #[tokio::test]
    async fn indexed_images_preserve_insertion_order_and_replacement_identity() {
        use chrono::Utc;
        use ferrofin_db::entities::base_items::BaseItemEntity;
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let db = test_db().await;
        let store = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        store
            .save_items(&[BaseItemEntity {
                id: guid_to_db(item),
                type_: "MediaBrowser.Controller.Entities.Movie".into(),
                ..Default::default()
            }])
            .await
            .unwrap();
        // Reverse GUID order exposes a reader that confuses UUID sorting with slots.
        for (id, path) in [(2_u128, "first.png"), (1, "second.png")] {
            sql::query(r#"INSERT INTO "BaseItemImageInfos" ("Id","ItemId","ImageType","Path","Width","Height") VALUES (?1,?2,2,?3,0,0)"#)
                .bind(guid_to_db(Uuid::from_u128(id))).bind(guid_to_db(item)).bind(path)
                .execute(db.writer()).await.unwrap();
        }
        let repo = crate::test_support::item_repository_over(db.clone());
        assert_eq!(
            repo.get_image_infos(item)
                .await
                .unwrap()
                .iter()
                .map(|image| image.path.as_str())
                .collect::<Vec<_>>(),
            ["first.png", "second.png"]
        );
        let image = |path: &str| ItemImageInfo {
            path: path.into(),
            image_type: ImageType::Backdrop,
            date_modified: Utc::now(),
            width: 3,
            height: 4,
            blur_hash: Some("hash".into()),
        };
        store
            .set_item_image_at_index(item, &image("new-first.png"), 0)
            .await
            .unwrap();
        store
            .set_item_image_at_index(item, &image("third.png"), 2)
            .await
            .unwrap();
        let images = repo.get_image_infos(item).await.unwrap();
        assert_eq!(
            images
                .iter()
                .map(|image| image.path.as_str())
                .collect::<Vec<_>>(),
            ["new-first.png", "second.png", "third.png"]
        );
        assert_eq!((images[0].width, images[0].height), (3, 4));
        let first_id: String = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItemImageInfos" WHERE "ItemId"=?1 AND "Path"='new-first.png'"#,
        )
        .bind(guid_to_db(item))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(first_id, guid_to_db(Uuid::from_u128(2)));
    }

    #[tokio::test]
    async fn retention_delete_resolves_keys_across_chunks_and_existing_placeholders() {
        let db = test_db().await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        let mut ids = Vec::new();
        // Duplicate keys land in different chunks; all ties resolve by ItemId.
        for i in 0..=ferrofin_db::BATCH_BIND_CHUNK {
            let id = Uuid::from_u128(100 + i as u128);
            seed_item(&db, id, BaseItemKind::Movie).await;
            ids.push(id);
        }
        for (id, count, date) in [
            (Uuid::from_u128(1), 99, "2026-09-01 00:00:00.0000000"),
            (ids[0], 50, "2026-09-02 00:00:00.0000000"),
            (*ids.last().unwrap(), 2, "2026-09-03 00:00:00.0000000"),
        ] {
            crate::test_support::seed_user_data(&db, user, id, true, None).await;
            sql::query(
                r#"UPDATE "UserData" SET "CustomDataKey" = 'shared',
                   "PlayCount" = ?2, "LastPlayedDate" = ?3 WHERE "ItemId" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(count)
            .bind(date)
            .execute(db.writer())
            .await
            .unwrap();
        }
        FerrofinItemPersistenceService::new(db.clone())
            .delete_items(&ids)
            .await
            .unwrap();
        let rows: Vec<(String, i32)> =
            sql::query_as(r#"SELECT "ItemId", "PlayCount" FROM "UserData" WHERE "UserId" = ?1"#)
                .bind(guid_to_db(user))
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(rows, vec![(super::PLACEHOLDER_ID.to_owned(), 2)]);
    }

    // Regressions from the retention investigation, now enabled by default.
    #[rstest::rstest]
    #[case::latest_play(Some("2026-09-01"), Some("2026-09-02"), 9, 1, 1)]
    #[case::play_count(Some("2026-09-01"), Some("2026-09-01"), 1, 9, 1)]
    #[case::stable_tie(None, None, 1, 1, 0)]
    #[case::dated_over_undated(None, Some("2026-09-01"), 9, 1, 1)]
    #[tokio::test]
    async fn retention_duplicate_priority_is_deterministic(
        #[case] first_date: Option<&str>,
        #[case] second_date: Option<&str>,
        #[case] first_count: i32,
        #[case] second_count: i32,
        #[case] expected: i64,
    ) {
        let db = test_db().await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let ids = [Uuid::from_u128(100), Uuid::from_u128(101)];
        for (index, (date, count)) in [(first_date, first_count), (second_date, second_count)]
            .into_iter()
            .enumerate()
        {
            seed_item(&db, ids[index], BaseItemKind::Movie).await;
            svc.save_provider_id(ids[index], "Tmdb", "shared")
                .await
                .unwrap();
            crate::test_support::seed_user_data(&db, user, ids[index], true, None).await;
            sql::query(
                r#"UPDATE "UserData" SET "CustomDataKey" = 'shared',
                "LastPlayedDate" = ?2, "PlayCount" = ?3, "PlaybackPositionTicks" = ?4
                WHERE "ItemId" = ?1"#,
            )
            .bind(guid_to_db(ids[index]))
            .bind(date.map(|date| format!("{date} 00:00:00.0000000")))
            .bind(count)
            .bind(i64::try_from(index).unwrap())
            .execute(db.writer())
            .await
            .unwrap();
        }
        FerrofinItemPersistenceService::new(db.clone())
            .delete_items(&[ids[1], ids[0]])
            .await
            .unwrap();
        let kept: i64 = sql::query_scalar(r#"SELECT "PlaybackPositionTicks" FROM "UserData""#)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(kept, expected);
        let destination = Uuid::new_v4();
        seed_item(&db, destination, BaseItemKind::Movie).await;
        svc.save_provider_id(destination, "Tmdb", "shared")
            .await
            .unwrap();
        svc.reattach_all_user_data().await.unwrap();
        let recovered: i64 = sql::query_scalar(
            r#"SELECT "PlaybackPositionTicks" FROM "UserData" WHERE "ItemId" = ?1 LIMIT 1"#,
        )
        .bind(guid_to_db(destination))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            recovered, expected,
            "source snapshots keep the same batch tie-breaks"
        );
    }

    #[tokio::test]
    async fn retention_reattach_failure_rolls_back_and_can_be_retried() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, item, true, None).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.delete_items(&[item]).await.unwrap();
        seed_item(&db, item, BaseItemKind::Movie).await;
        refuse_writes(&db, r#"DELETE ON "UserData""#, "TRUE").await;
        let row = crate::test_support::fetch_item(&db, item).await;
        assert!(svc.reattach_user_data(&row).await.is_err());
        let owners: Vec<String> = sql::query_scalar(r#"SELECT "ItemId" FROM "UserData""#)
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(owners, vec![super::PLACEHOLDER_ID]);
        allow_writes(&db).await;
        // Simultaneous retries serialize and consume the snapshot only once.
        let (first, second) =
            tokio::join!(svc.reattach_user_data(&row), svc.reattach_user_data(&row));
        first.unwrap();
        second.unwrap();
        let owners: Vec<String> = sql::query_scalar(r#"SELECT "ItemId" FROM "UserData""#)
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(owners, vec![guid_to_db(item)]);
    }

    /// A delete reads the rows it removes before it writes, so it takes the
    /// write lock first: another process's write (the previous version in a
    /// rolling update) makes it wait. A deferred transaction failed at once:
    /// with SQLITE_BUSY while the other held the lock, which this reproduces,
    /// or SQLITE_BUSY_SNAPSHOT when it committed after the read, which the
    /// same lock-first order prevents.
    #[tokio::test]
    async fn a_delete_waits_for_another_processes_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database opened twice: two processes' connections.
        let file = tmp.path().join("delete.db");
        let db = ferrofin_db::test_support::file_db(&file).await;
        let other = ferrofin_db::test_support::file_db(&file).await;
        let svc = std::sync::Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let (gone, kept) = (Uuid::new_v4(), Uuid::new_v4());
        for item in [gone, kept] {
            seed_item(&db, item, BaseItemKind::Movie).await;
        }
        let mut held = other
            .writer()
            .begin_write()
            .await
            .expect("the other process writes");
        sql::query(r#"UPDATE "BaseItems" SET "Name" = 'renamed' WHERE "Id" = ?1"#)
            .bind(guid_to_db(kept))
            .execute(&mut *held)
            .await
            .expect("rename");
        let delete = tokio::spawn({
            let svc = std::sync::Arc::clone(&svc);
            async move { svc.delete_items(&[gone]).await }
        });
        // Long enough for a deferred delete to read before the commit.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !delete.is_finished(),
            "the delete went on while another process held the write lock"
        );
        held.commit().await.expect("commit");
        tokio::time::timeout(std::time::Duration::from_secs(20), delete)
            .await
            .expect("the delete finishes")
            .expect("join")
            .expect("the delete waits for the other write, then removes the row");
        let left: Vec<String> =
            sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" IN (?1, ?2)"#)
                .bind(guid_to_db(gone))
                .bind(guid_to_db(kept))
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(left, vec![guid_to_db(kept)]);
    }

    /// An item-value save, on the scan's save path, reads the owner's type
    /// before it writes, so it takes the write lock first, as a delete does:
    /// another process's write makes it wait. A deferred transaction failed
    /// at once with SQLITE_BUSY, whatever the busy timeout.
    #[tokio::test]
    async fn an_item_value_save_waits_for_another_processes_write() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database opened twice: two processes' connections.
        let file = tmp.path().join("values.db");
        let db = ferrofin_db::test_support::file_db(&file).await;
        let other = ferrofin_db::test_support::file_db(&file).await;
        let svc = std::sync::Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let mut held = other
            .writer()
            .begin_write()
            .await
            .expect("the other process writes");
        sql::query(r#"UPDATE "BaseItems" SET "Name" = 'renamed' WHERE "Id" = ?1"#)
            .bind(guid_to_db(movie))
            .execute(&mut *held)
            .await
            .expect("rename");
        let mut save = tokio::spawn({
            let svc = std::sync::Arc::clone(&svc);
            async move {
                svc.save_item_values(movie, &[(2, "Drama".to_owned())])
                    .await
            }
        });
        // Long enough for a deferred save to read and fail its first write.
        if let Ok(early) =
            tokio::time::timeout(std::time::Duration::from_millis(200), &mut save).await
        {
            panic!("the save went on while another process held the write lock: {early:?}");
        }
        held.commit().await.expect("commit");
        tokio::time::timeout(std::time::Duration::from_secs(20), save)
            .await
            .expect("the save finishes")
            .expect("join")
            .expect("the save waits for the other write, then links the genre");
        let genres: Vec<String> = sql::query_scalar(
            r#"SELECT v."Value" FROM "ItemValuesMap" m
               JOIN "ItemValues" v ON v."ItemValueId" = m."ItemValueId"
               WHERE m."ItemId" = ?1"#,
        )
        .bind(guid_to_db(movie))
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(genres, vec!["Drama".to_owned()]);
    }

    /// With nothing detached, a save's reattach takes no writer: it finishes
    /// while another writer holds the database. History a writer detached just
    /// before is still seen through the reader pool, and reattached.
    #[tokio::test]
    async fn retention_reattach_takes_no_writer_when_nothing_is_detached() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database: an in-memory one reads through its writer too.
        let db = ferrofin_db::test_support::file_db(&tmp.path().join("reattach.db")).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (old, new, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for item in [old, new] {
            seed_item(&db, item, BaseItemKind::Movie).await;
            svc.save_provider_id(item, "Tmdb", "retained-movie")
                .await
                .unwrap();
        }
        let new_row = crate::test_support::fetch_item(&db, new).await;

        let held = db.writer().begin_write().await.expect("hold the writer");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            svc.reattach_user_data(&new_row),
        )
        .await
        .expect("a reattach with nothing detached waited for the writer")
        .unwrap();
        held.rollback().await.expect("release the writer");

        crate::test_support::seed_named_user(&db, user, "retained").await;
        crate::test_support::seed_user_data(&db, user, old, true, None).await;
        sql::query(r#"UPDATE "UserData" SET "CustomDataKey" = 'retained-movie'"#)
            .execute(db.writer())
            .await
            .unwrap();
        svc.delete_items(&[old]).await.unwrap();
        svc.reattach_user_data(&new_row).await.unwrap();
        let owners: Vec<String> = sql::query_scalar(r#"SELECT DISTINCT "ItemId" FROM "UserData""#)
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(owners, vec![guid_to_db(new)]);
    }

    /// A `Data` merge that waits for the writer merges into the blob as it is
    /// once it holds the writer: a key a save wrote meanwhile stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_data_merge_behind_a_held_writer_keeps_the_save_before_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database: an in-memory one reads through its writer too.
        let db = ferrofin_db::test_support::file_db(&tmp.path().join("merge.db")).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Folder).await;

        let mut held = db.writer().begin_write().await.expect("hold the writer");
        sql::query(r#"UPDATE "BaseItems" SET "Data" = '{"Before":1}' WHERE "Id" = ?1"#)
            .bind(guid_to_db(item))
            .execute(&mut *held)
            .await
            .expect("the earlier save");
        let fields = serde_json::Map::from_iter([("Merged".to_owned(), serde_json::json!(1))]);
        let merge = tokio::spawn(async move { svc.merge_data_fields(item, &fields).await });
        // Time for the merge to read the blob and wait for the writer.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        held.commit().await.expect("release the writer");
        merge.await.expect("joined").expect("merge");
        let data = stored_text(&db, item, "Data").await.expect("data");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&data).expect("json"),
            serde_json::json!({ "Before": 1, "Merged": 1 })
        );
    }

    #[tokio::test]
    async fn retention_recovery_crosses_pages_and_leaves_unknown_keys_detached() {
        let db = test_db().await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        let restored = Uuid::from_u128(900);
        for i in 100..=900 {
            seed_item(&db, Uuid::from_u128(i), BaseItemKind::Movie).await;
        }
        crate::test_support::seed_user_data(&db, user, restored, true, None).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.delete_items(&[restored]).await.unwrap();
        seed_item(&db, restored, BaseItemKind::Movie).await;
        crate::test_support::seed_user_data(&db, user, Uuid::from_u128(1), false, None).await;
        svc.reattach_all_user_data().await.unwrap();
        let owners: Vec<String> =
            sql::query_scalar(r#"SELECT "ItemId" FROM "UserData" ORDER BY "ItemId""#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            owners,
            vec![super::PLACEHOLDER_ID.to_owned(), guid_to_db(restored)]
        );
    }

    #[tokio::test]
    async fn retention_container_rekey_moves_history_and_its_guid_key() {
        let db = test_db().await;
        let old = Uuid::new_v4();
        let new = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, old, BaseItemKind::CollectionFolder).await;
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, old, true, None).await;
        super::rekey_container(&db, old, new, BaseItemKind::CollectionFolder)
            .await
            .unwrap();
        let (item, key, played): (String, String, bool) = sql::query_as(
            r#"SELECT "ItemId", "CustomDataKey", "Played" FROM "UserData" WHERE "UserId" = ?1"#,
        )
        .bind(guid_to_db(user))
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(
            (item, key, played),
            (guid_to_db(new), new.to_string(), true)
        );
    }

    #[tokio::test]
    async fn retention_person_cleanup_preserves_favorites() {
        let db = test_db().await;
        let person = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, person, BaseItemKind::Person).await;
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, person, false, None).await;
        sql::query(r#"UPDATE "UserData" SET "IsFavorite" = 1, "CustomDataKey" = 'Person-Kept'"#)
            .execute(db.writer())
            .await
            .unwrap();
        assert_eq!(super::remove_person_items(&db, &[person]).await.unwrap(), 1);
        let (item, favorite): (String, bool) =
            sql::query_as(r#"SELECT "ItemId", "IsFavorite" FROM "UserData" WHERE "UserId" = ?1"#)
                .bind(guid_to_db(user))
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!((item.as_str(), favorite), (super::PLACEHOLDER_ID, true));
    }

    /// Retained history comes back to a primary, never to the local version
    /// or stacked part it owns, though they share its provider ids — by the
    /// item's own recovery and by the scan's sweep alike.
    #[tokio::test]
    async fn retained_history_skips_owned_versions_and_parts() {
        let db = test_db().await;
        let (old, primary, version, part) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let user = Uuid::new_v4();
        let svc = FerrofinItemPersistenceService::new(db.clone());
        for item in [old, primary, version, part] {
            seed_item(&db, item, BaseItemKind::Movie).await;
            svc.save_provider_id(item, "Tmdb", "owned-versions")
                .await
                .unwrap();
        }
        for owned in [version, part] {
            let mut row = crate::test_support::fetch_item(&db, owned).await;
            row.owner_id = Some(guid_to_db(primary));
            if owned == version {
                row.primary_version_id = Some(guid_to_db(primary));
            }
            crate::test_support::save_item(&db, &row).await;
        }
        crate::test_support::seed_named_user(&db, user, "watcher").await;
        crate::test_support::seed_user_data(&db, user, old, true, None).await;
        sql::query(r#"UPDATE "UserData" SET "CustomDataKey" = 'owned-versions'"#)
            .execute(db.writer())
            .await
            .unwrap();
        svc.delete_items(&[old]).await.unwrap();
        let rows_of = |item: Uuid| {
            let db = db.clone();
            async move {
                sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1"#)
                    .bind(guid_to_db(item))
                    .fetch_one(db.pool())
                    .await
                    .unwrap()
            }
        };
        for owned in [version, part] {
            svc.reattach_user_data(&crate::test_support::fetch_item(&db, owned).await)
                .await
                .unwrap();
            assert_eq!(rows_of(owned).await, 0, "an owned video recovers nothing");
        }
        svc.reattach_all_user_data().await.unwrap();
        assert_eq!(rows_of(version).await, 0);
        assert_eq!(rows_of(part).await, 0);
        assert!(rows_of(primary).await > 0, "the primary gets the history");
    }

    #[tokio::test]
    async fn retention_move_restores_every_field_and_preserves_destination_state() {
        use ferrofin_db::entities::playback::UserDataEntity;
        let db = test_db().await;
        let old = Uuid::new_v4();
        let new = Uuid::new_v4();
        let users = [Uuid::new_v4(), Uuid::new_v4()];
        let svc = FerrofinItemPersistenceService::new(db.clone());
        for item in [old, new] {
            seed_item(&db, item, BaseItemKind::Movie).await;
            svc.save_provider_id(item, "Tmdb", "retained-movie")
                .await
                .unwrap();
        }
        for user in users {
            crate::test_support::seed_named_user(&db, user, &user.to_string()).await;
            crate::test_support::seed_user_data(&db, user, old, true, None).await;
        }
        sql::query(
            r#"UPDATE "UserData" SET "CustomDataKey" = 'retained-movie',
               "AudioStreamIndex" = 2, "SubtitleStreamIndex" = 3, "IsFavorite" = 1,
               "LastPlayedDate" = '2026-10-01 00:00:00.0000000', "Likes" = 0,
               "PlayCount" = 7, "PlaybackPositionTicks" = 1234567, "Rating" = 8.5"#,
        )
        .execute(db.writer())
        .await
        .unwrap();
        let original: UserDataEntity =
            sql::query_as(r#"SELECT * FROM "UserData" WHERE "UserId" = ?1"#)
                .bind(guid_to_db(users[0]))
                .fetch_one(db.pool())
                .await
                .unwrap();
        // This user's explicit unplayed state must win over retained history.
        crate::test_support::seed_user_data(&db, users[1], new, false, None).await;
        svc.delete_items(&[old]).await.unwrap();
        let new_row = crate::test_support::fetch_item(&db, new).await;
        svc.reattach_user_data(&new_row).await.unwrap();
        svc.reattach_user_data(&new_row).await.unwrap();
        let restored: Vec<UserDataEntity> = sql::query_as(
            r#"SELECT * FROM "UserData" WHERE "ItemId" = ?1 ORDER BY "UserId", "CustomDataKey""#,
        )
        .bind(guid_to_db(new))
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(restored.len(), 3);
        for row in restored {
            if row.user_id == guid_to_db(users[0]) {
                let mut expected = original.clone();
                expected.item_id = guid_to_db(new);
                expected.custom_data_key.clone_from(&row.custom_data_key);
                assert_eq!(row, expected, "every saved field survives");
            } else {
                assert!(!row.played);
                assert!(!row.is_favorite);
                assert_eq!(row.play_count, 0);
                assert!(row.retention_date.is_none());
            }
        }
        let retained: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1"#)
                .bind(super::PLACEHOLDER_ID)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(retained, 1, "the skipped user's snapshot remains available");
    }

    #[tokio::test]
    async fn retention_investigation_delete_preserves_history() {
        let db = test_db().await;
        let item = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, item, true, None).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.delete_items(&[item]).await.expect("delete item");
        assert!(
            crate::test_support::fetch_item_opt(&db, item)
                .await
                .is_none()
        );
        let rows: Vec<(String, bool, Option<String>)> = sql::query_as(
            r#"SELECT "ItemId", "Played", "RetentionDate" FROM "UserData"
               WHERE "UserId" = ?1 AND "CustomDataKey" = ?2"#,
        )
        .bind(guid_to_db(user))
        .bind(item.to_string())
        .fetch_all(db.pool())
        .await
        .expect("read retained history");
        assert_eq!(rows.len(), 1, "history must survive deletion");
        assert_eq!(rows[0].0, super::PLACEHOLDER_ID);
        assert!(rows[0].1);
        assert!(rows[0].2.is_some());
    }

    #[rstest::rstest]
    #[case::user_data_key(false)]
    #[case::retention_timestamp(true)]
    #[tokio::test]
    async fn retention_investigation_reattach_restores_history(
        #[case] match_presentation_key: bool,
    ) {
        let db = test_db().await;
        let item = Uuid::new_v4();
        let user = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, item, true, None).await;
        // Simulate detached history imported from Jellyfin, independently
        // of Ferrofin's broken deletion path. A GUID key should reconnect
        // a file restored at its original path.
        sql::query(
            r#"UPDATE "UserData" SET "ItemId" = ?1,
               "RetentionDate" = '2026-10-01 00:00:00.0000000'
               WHERE "ItemId" = ?2"#,
        )
        .bind(super::PLACEHOLDER_ID)
        .bind(guid_to_db(item))
        .execute(db.writer())
        .await
        .expect("detach fixture");
        let mut row = crate::test_support::fetch_item(&db, item).await;
        row.presentation_unique_key = Some(if match_presentation_key {
            item.to_string()
        } else {
            crate::kinds::presentation_unique_key(BaseItemKind::Movie, item, None, None, None, None)
        });
        FerrofinItemPersistenceService::new(db.clone())
            .reattach_user_data(&row)
            .await
            .expect("reattach");
        let (owner, played, retention): (String, bool, Option<String>) = sql::query_as(
            r#"SELECT "ItemId", "Played", "RetentionDate" FROM "UserData"
               WHERE "UserId" = ?1"#,
        )
        .bind(guid_to_db(user))
        .fetch_one(db.pool())
        .await
        .expect("read history");
        assert_eq!(owner, guid_to_db(item), "match the user-data key");
        assert!(played);
        assert!(retention.is_none(), "clear retention on reattachment");
    }

    // A playlist (parent) and one of its members (child) both live in
    // `LinkedChildren`, whose BaseItems FK lacks `ON DELETE CASCADE`. Deleting
    // either must clear those links first instead of tripping constraint 787.
    #[tokio::test]
    async fn delete_clears_linked_children_both_directions() {
        let db = test_db().await;
        let playlist = Uuid::new_v4();
        let (member_a, member_b) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, playlist, BaseItemKind::Playlist).await;
        seed_item(&db, member_a, BaseItemKind::Movie).await;
        seed_item(&db, member_b, BaseItemKind::Movie).await;

        let links = FerrofinLinkedChildrenService::new(db.clone());
        links
            .upsert_linked_child(playlist, member_a, 0)
            .await
            .expect("link a");
        links
            .upsert_linked_child(playlist, member_b, 0)
            .await
            .expect("link b");

        let svc = FerrofinItemPersistenceService::new(db.clone());
        crate::item_data::seed_playlist_owner(&db, playlist, Uuid::new_v4()).await;
        crate::item_data::sync_container_data(&db, playlist)
            .await
            .expect("sync");
        let playlist_data = || async {
            sql::query_scalar::<Option<String>>(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(playlist))
                .fetch_one(db.pool())
                .await
                .expect("playlist Data")
        };
        let data_before = playlist_data().await;

        // Delete a member (the ChildId FK direction): its link clears, the
        // playlist and other member survive — no FK 787. Membership is not in
        // `Data`, so the playlist's copy is left as it was.
        svc.delete_items(&[member_a])
            .await
            .expect("delete member_a");
        assert!(!svc.item_exists(member_a).await.expect("exists a"));
        assert!(svc.item_exists(playlist).await.expect("playlist survives"));
        assert_eq!(playlist_data().await, data_before);
        // A re-sync leaves it as it is too: the delete changed nothing it writes.
        crate::item_data::sync_container_data(&db, playlist)
            .await
            .expect("re-sync");
        assert_eq!(playlist_data().await, data_before);

        // Delete the playlist (the ParentId FK direction) while member_b's link
        // still exists — must clear it instead of tripping FK 787.
        svc.delete_items(&[playlist])
            .await
            .expect("delete playlist");
        assert!(!svc.item_exists(playlist).await.expect("exists p"));
        assert!(svc.item_exists(member_b).await.expect("member_b survives"));

        let remaining: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "LinkedChildren""#)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(remaining, 0, "all links should be cleared");
    }

    // A provider id round-trips through the repository's by-provider lookup,
    // and a re-save for the same (item, key) replaces the value instead of
    // stacking rows (the table's composite primary key).
    #[tokio::test]
    async fn save_provider_id_upserts_the_row() {
        use ferrofin_traits::persistence::ItemRepository;

        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let repo = crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            std::sync::Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );

        svc.save_provider_id(movie, "Tmdb", "603")
            .await
            .expect("save");
        svc.save_provider_id(movie, "Tmdb", "604")
            .await
            .expect("replace");

        let rows = repo
            .get_items_with_provider_id("Tmdb")
            .await
            .expect("lookup");
        assert_eq!(rows, vec![(movie, "604".to_owned())]);
    }

    // "Identify → Apply" assigns the chosen result's whole id set: stale keys
    // go, the new ones land, blanks are dropped.
    #[tokio::test]
    async fn replace_provider_ids_swaps_the_whole_set() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());

        svc.save_provider_id(movie, "Tvdb", "1")
            .await
            .expect("seed stale id");
        svc.replace_provider_ids(
            movie,
            &[
                ("Tmdb".to_owned(), "603".to_owned()),
                ("Imdb".to_owned(), "tt0133093".to_owned()),
                ("Blank".to_owned(), "  ".to_owned()),
            ],
        )
        .await
        .expect("replace");

        let mut rows = svc
            .provider_ids_for_items(&[movie])
            .await
            .expect("read back")
            .remove(&movie)
            .unwrap_or_default();
        rows.sort();
        assert_eq!(
            rows,
            vec![
                ("Imdb".to_owned(), "tt0133093".to_owned()),
                ("Tmdb".to_owned(), "603".to_owned()),
            ]
        );
    }

    /// The batch form replaces each item's set, and an empty set clears it.
    #[tokio::test]
    async fn replace_provider_ids_for_items_swaps_each_items_set() {
        let db = test_db().await;
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, first, BaseItemKind::LiveTvProgram).await;
        seed_item(&db, second, BaseItemKind::LiveTvProgram).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        for id in [first, second] {
            svc.save_provider_id(id, "Custom", "x")
                .await
                .expect("seed id");
        }
        svc.replace_provider_ids_for_items(&[
            (first, vec![("ProgramEtag".to_owned(), "A".to_owned())]),
            (second, Vec::new()),
        ])
        .await
        .expect("replace");

        let rows = svc
            .provider_ids_for_items(&[first, second])
            .await
            .expect("read back");
        assert_eq!(
            rows.get(&first).cloned().unwrap_or_default(),
            [("ProgramEtag".to_owned(), "A".to_owned())]
        );
        assert_eq!(rows.get(&second).cloned().unwrap_or_default(), []);
    }

    // Saving an item must stamp the derived `CleanName` (C# `SaveItem` computes
    // `GetCleanValue(item.Name)` at write time). No scan path pre-computes it,
    // and the `searchTerm` filter queries `CleanName` — a NULL there makes the
    // item invisible to search (the web search page returned nothing). The
    // titles after `Amélie` are upstream `SearchPunctuationTests.cs` (PR
    // 14879), which saves a `Series` through `BaseItemRepository.Map`.
    #[rstest::rstest]
    #[case("Amélie", "amelie")]
    #[case("Mr. Robot", "mr robot")]
    #[case("Spider-Man: Homecoming", "spider man homecoming")]
    #[case("Beyoncé — Live!", "beyonce live")]
    #[case("Hello, World!", "hello world")]
    #[case("(The) Good, the Bad & the Ugly", "the good the bad the ugly")]
    #[case("Wall-E", "wall e")]
    #[case("No. 1: The Beginning", "no 1 the beginning")]
    #[case("Café-au-lait", "cafe au lait")]
    #[case("Face/Off", "face off")]
    #[case("V/H/S", "v h s")]
    #[tokio::test]
    async fn save_items_stamps_derived_clean_name(#[case] name: &str, #[case] expected: &str) {
        let db = test_db().await;
        let id = Uuid::new_v4();
        let svc = FerrofinItemPersistenceService::new(db.clone());

        let item = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: "MediaBrowser.Controller.Entities.TV.Series".to_owned(),
            name: Some(name.to_owned()),
            ..ferrofin_db::entities::base_items::BaseItemEntity::default()
        };
        svc.save_items(std::slice::from_ref(&item))
            .await
            .expect("save");

        let clean: Option<String> =
            sql::query_scalar(r#"SELECT "CleanName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("query");
        assert_eq!(clean.as_deref(), Some(expected));
    }

    /// gl-1581: the scan's path reads — the by-path lookup (`FindByPath`),
    /// a scoped scan's rows under its roots and a library scan's rows — find a
    /// recording under the data directory whether its row is stored
    /// tokenised, as every save now writes it, or resolved, as an earlier
    /// build saved it; and they hand back the resolved path the scan matches
    /// against, so the prune can find a deleted recording gone.
    #[tokio::test]
    async fn the_scan_path_reads_find_a_row_in_either_stored_form() {
        use ferrofin_traits::persistence::ItemPathRow;
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(&*paths);
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let library = Uuid::from_u128(0x11B);
        let recording = |n: u128, path: String| ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::from_u128(n)),
            type_: "MediaBrowser.Controller.Entities.Movie".to_owned(),
            path: Some(path),
            parent_id: Some(ferrofin_db::store::guid_to_db(library)),
            top_parent_id: Some(ferrofin_db::store::guid_to_db(library)),
            ..ferrofin_db::entities::base_items::BaseItemEntity::default()
        };
        let new = format!("{data}/livetv/recordings/New.ts");
        let old = format!("{data}/livetv/recordings/Old.ts");
        seed_item(&db, library, BaseItemKind::CollectionFolder).await;
        svc.save_items(&[recording(0x5EC1, new.clone())])
            .await
            .expect("save");
        seed_item(&db, Uuid::from_u128(0x5EC2), BaseItemKind::Movie).await;
        sql::query(
            r#"UPDATE "BaseItems" SET "Path" = ?1, "ParentId" = ?3, "TopParentId" = ?3
               WHERE "Id" = ?2"#,
        )
        .bind(&old)
        .bind(ferrofin_db::store::guid_to_db(Uuid::from_u128(0x5EC2)))
        .bind(ferrofin_db::store::guid_to_db(library))
        .execute(db.writer())
        .await
        .expect("an earlier build's resolved row");

        let stored: Option<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(Uuid::from_u128(0x5EC1)))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(
            stored.as_deref(),
            Some("%AppDataPath%/livetv/recordings/New.ts")
        );

        let both = vec![(0x5EC1, Some(new.clone())), (0x5EC2, Some(old.clone()))];
        let sorted = |rows: Vec<ItemPathRow>| {
            let mut rows: Vec<(u128, Option<String>)> = rows
                .into_iter()
                .map(|row| (row.id.as_u128(), row.path))
                .collect();
            rows.sort();
            rows
        };
        let at = svc
            .items_at_paths(&[new.clone(), old.clone(), "/media/absent.mkv".to_owned()])
            .await
            .expect("lookup")
            .expect("answers");
        assert_eq!(sorted(at), both, "by path");
        let scoped = svc
            .items_in_scope(&[library], &[format!("{data}/livetv/recordings")])
            .await
            .expect("scope")
            .expect("answers");
        assert_eq!(sorted(scoped), both, "under the scanned root");
        let all = svc
            .library_items(&[library])
            .await
            .expect("library")
            .expect("answers");
        assert_eq!(sorted(all), both, "the library's rows");
        let mut children: Vec<(u128, Option<String>)> = svc
            .child_links(&[library])
            .await
            .expect("children")
            .expect("answers")
            .into_iter()
            .map(|link| (link.id.as_u128(), link.path))
            .collect();
        children.sort();
        assert_eq!(children, both, "the folder's children");
    }

    /// Every save writes `Path` the way upstream's `ReverseVirtualPath` does
    /// (`BaseItemMapper.Map` → `GetPathToSave`): a row adopted from Jellyfin
    /// keeps `%MetadataPath%/Genre/…` when saved back (gl-848), a row whose
    /// save moves it within the metadata directory is stored tokenised too
    /// (gl-1581: Ferrofin used to store that resolved), and a server with no
    /// directories to reverse writes the path it is given.
    #[tokio::test]
    async fn every_save_stores_the_path_reverse_virtual_path_gives() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let stored_path = |id: String| {
            let db = db.clone();
            async move {
                sql::query_scalar::<Option<String>>(
                    r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(id)
                .fetch_one(db.pool())
                .await
                .expect("path")
            }
        };
        let mut genre = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            type_: "MediaBrowser.Controller.Entities.Genre".to_owned(),
            name: Some("Action".to_owned()),
            path: Some("%MetadataPath%/Genre/Action".to_owned()),
            ..ferrofin_db::entities::base_items::BaseItemEntity::default()
        };
        svc.save_items(std::slice::from_ref(&genre))
            .await
            .expect("adopt");

        genre.path = Some(format!("{metadata}/Genre/Action"));
        genre.overview = Some("edited".to_owned());
        svc.save_items(std::slice::from_ref(&genre))
            .await
            .expect("save");
        svc.save_scanned_items(std::slice::from_ref(&genre))
            .await
            .expect("scan save");
        assert_eq!(
            stored_path(genre.id.clone()).await.as_deref(),
            Some("%MetadataPath%/Genre/Action")
        );

        genre.path = Some(format!("{metadata}/Genre/Action Movies"));
        svc.save_items(std::slice::from_ref(&genre))
            .await
            .expect("move");
        assert_eq!(
            stored_path(genre.id.clone()).await.as_deref(),
            Some("%MetadataPath%/Genre/Action Movies")
        );

        // a new row: what a fresh Ferrofin writes for its own by-name items
        let studio = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            type_: "MediaBrowser.Controller.Entities.Studio".to_owned(),
            name: Some("Acme".to_owned()),
            path: Some(format!("{metadata}/Studio/Acme")),
            ..ferrofin_db::entities::base_items::BaseItemEntity::default()
        };
        svc.save_items(std::slice::from_ref(&studio))
            .await
            .expect("create");
        assert_eq!(
            stored_path(studio.id.clone()).await.as_deref(),
            Some("%MetadataPath%/Studio/Acme")
        );

        let plain = FerrofinItemPersistenceService::new(db.clone());
        let mut adopted = genre.clone();
        adopted.path = Some("%MetadataPath%/Genre/Drama".to_owned());
        plain
            .save_items(std::slice::from_ref(&adopted))
            .await
            .expect("adopt");
        adopted.path = Some(format!("{metadata}/Genre/Drama"));
        plain
            .save_items(std::slice::from_ref(&adopted))
            .await
            .expect("save");
        assert_eq!(stored_path(adopted.id.clone()).await, adopted.path);
    }

    /// The scan's image reads expand an adopted row's `%MetadataPath%` image
    /// path, as every other read does (`BaseItemMapper.MapImageFromEntity`'s
    /// `ExpandVirtualPath`), so change detection compares the path the scan
    /// finds with the one the row names.
    #[tokio::test]
    async fn the_scan_image_reads_expand_an_adopted_image_path() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        super::seed_primary_image(
            &db,
            Uuid::new_v4(),
            item,
            "%MetadataPath%/library/ab/poster.jpg",
        )
        .await;
        let expanded = format!("{metadata}/library/ab/poster.jpg");

        let links = svc
            .scan_stored_links(&[item])
            .await
            .expect("read")
            .expect("supported");
        assert_eq!(links[&item].images[0].path, expanded);
        let stored = svc.image_metadata_for_items(&[item]).await.expect("read");
        assert_eq!(stored[0].path, expanded);
    }

    /// A save that names an adopted row's file by its expanded path, as every
    /// read hands it out, updates that row in place: its id, and so its place
    /// among the item's backdrops, and its `%MetadataPath%` form are kept.
    #[tokio::test]
    async fn an_image_save_updates_an_adopted_row_in_place() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let metadata =
            ferrofin_traits::system::ServerApplicationPaths::internal_metadata_path(&*paths);
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let (item, row) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, item, BaseItemKind::Movie).await;
        let token = "%MetadataPath%/library/ab/poster.jpg";
        super::seed_primary_image(&db, row, item, token).await;

        let remeasured = ferrofin_traits::options::ItemImageInfo {
            path: format!("{metadata}/library/ab/poster.jpg"),
            image_type: ferrofin_model::entities::ImageType::Primary,
            date_modified: chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("date"),
            width: 10,
            height: 20,
            blur_hash: Some("hash".to_owned()),
        };
        svc.save_item_images(item, std::slice::from_ref(&remeasured))
            .await
            .expect("save");
        let rows: Vec<(String, String, i64)> = sql::query_as(
            r#"SELECT "Id", "Path", "Width" FROM "BaseItemImageInfos" WHERE "ItemId" = ?1"#,
        )
        .bind(guid_to_db(item))
        .fetch_all(db.pool())
        .await
        .expect("rows");
        assert_eq!(rows, vec![(guid_to_db(row), token.to_owned(), 10)]);
    }

    /// Saves `entity` and returns the `SortName` the write path persisted.
    async fn persisted_sort_name(
        db: &ferrofin_db::Database,
        entity: ferrofin_db::entities::base_items::BaseItemEntity,
    ) -> Option<String> {
        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.save_items(std::slice::from_ref(&entity))
            .await
            .expect("save");
        sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(&entity.id)
            .fetch_one(db.pool())
            .await
            .expect("query")
    }

    fn named(name: &str) -> ferrofin_db::entities::base_items::BaseItemEntity {
        ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(Uuid::new_v4()),
            type_: "MediaBrowser.Controller.Entities.Movies.Movie".to_owned(),
            name: Some(name.to_owned()),
            ..ferrofin_db::entities::base_items::BaseItemEntity::default()
        }
    }

    // C# `BaseItem.SortName` is a lazy property, so `SaveItems` can never write
    // a null. Deriving it here is what makes that true for every construction
    // site — including the ones (virtual folders, by-name items) that never set
    // the field and left the column NULL, which made `nameStartsWith` — it
    // filters `lower(SortName)` — match nothing.
    #[tokio::test]
    async fn save_items_derives_a_sort_name_when_the_caller_leaves_it_unset() {
        let db = test_db().await;
        assert_eq!(
            persisted_sort_name(&db, named("The Matrix"))
                .await
                .as_deref(),
            Some("matrix")
        );
    }

    // The repair pass for rows written before the derivation existed. Those
    // rows are unreachable by `nameStartsWith` (it filters `lower(SortName)`),
    // and an `INSERT OR IGNORE` by-name row is never rewritten by a rescan, so
    // without this they stay broken forever.
    #[tokio::test]
    async fn backfill_fills_null_sort_names_and_leaves_populated_ones_alone() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());

        // Two rows the write path would now derive for, forced to NULL to stand
        // in for what a pre-fix insert left behind, plus one already populated.
        let (null_plain, null_forced, populated) =
            (named("The Matrix"), named("Alien"), named("Up"));
        for e in [&null_plain, &null_forced, &populated] {
            svc.save_items(std::slice::from_ref(e)).await.expect("save");
        }
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = NULL WHERE "Id" IN (?1, ?2)"#)
            .bind(&null_plain.id)
            .bind(&null_forced.id)
            .execute(db.writer())
            .await
            .expect("null them out");
        sql::query(r#"UPDATE "BaseItems" SET "ForcedSortName" = 'Zzz 9' WHERE "Id" = ?1"#)
            .bind(&null_forced.id)
            .execute(db.writer())
            .await
            .expect("force");
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = 'hand-written' WHERE "Id" = ?1"#)
            .bind(&populated.id)
            .execute(db.writer())
            .await
            .expect("populate");

        assert_eq!(
            super::backfill_missing_sort_names(&db)
                .await
                .expect("backfill"),
            2,
            "only the NULL rows are repaired"
        );

        let read = |id: String| async {
            let v: Option<String> =
                sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(id)
                    .fetch_one(db.pool())
                    .await
                    .expect("query");
            v
        };
        assert_eq!(read(null_plain.id.clone()).await.as_deref(), Some("matrix"));
        assert_eq!(
            read(null_forced.id.clone()).await.as_deref(),
            Some("zzz 0000000009"),
            "a forced sort name is padded and lower-cased, not article-stripped"
        );
        assert_eq!(
            read(populated.id.clone()).await.as_deref(),
            Some("hand-written"),
            "an adopted Jellyfin database must come through byte-identical"
        );

        assert_eq!(
            super::backfill_missing_sort_names(&db)
                .await
                .expect("second run"),
            0,
            "the pass is a no-op once repaired"
        );
    }

    /// The backfill applies the per-kind `CreateSortName` branch: `Person`
    /// overrides `EnableAlphaNumericSorting => false` on both trees, so its key
    /// is the name verbatim. Writing the generic lower-cased key here would
    /// corrupt exactly the rows this pass exists to repair.
    #[tokio::test]
    async fn backfill_missing_sort_names_uses_the_person_rule_for_a_person() {
        async fn read(db: &ferrofin_db::Database, id: Uuid) -> Option<String> {
            sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("query")
        }
        let db = test_db().await;
        let person = Uuid::from_u128(0xB101);
        let movie = Uuid::from_u128(0xB102);
        crate::test_support::seed_named_item(&db, person, BaseItemKind::Person, "The Rock").await;
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "The Rock").await;
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = NULL"#)
            .execute(db.writer())
            .await
            .expect("null them out");

        assert_eq!(
            super::backfill_missing_sort_names(&db)
                .await
                .expect("backfill"),
            2
        );
        assert_eq!(read(&db, person).await.as_deref(), Some("The Rock"));
        assert_eq!(
            read(&db, movie).await.as_deref(),
            Some("rock"),
            "every other kind still gets the alphanumeric key"
        );
    }

    /// A row saved without a sort name, and one the boot backfill repairs,
    /// gets its kind's `CreateSortName` as the writers settle it: an episode,
    /// season or track sorts by its numbers, never by its title.
    #[rstest::rstest]
    #[case(BaseItemKind::Episode, Some(1), Some(4), "Pilot", "001 - 0004 - Pilot")]
    #[case(BaseItemKind::Season, None, Some(3), "Season 3", "0003")]
    #[case(BaseItemKind::Audio, Some(2), Some(5), "Song", "0002 - 0005 - Song")]
    #[tokio::test]
    async fn a_missing_sort_name_takes_the_kinds_create_sort_name(
        #[case] kind: BaseItemKind,
        #[case] parent_index_number: Option<i64>,
        #[case] index_number: Option<i64>,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        let db = test_db().await;
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            type_: stored_type_name(kind).expect("type").to_owned(),
            parent_index_number,
            index_number,
            ..named(name)
        };
        assert_eq!(
            persisted_sort_name(&db, entity.clone()).await.as_deref(),
            Some(expected),
            "save_items"
        );
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = NULL WHERE "Id" = ?1"#)
            .bind(&entity.id)
            .execute(db.writer())
            .await
            .expect("null it out");
        super::backfill_missing_sort_names(&db)
            .await
            .expect("backfill");
        let repaired: Option<String> =
            sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(&entity.id)
                .fetch_one(db.pool())
                .await
                .expect("query");
        assert_eq!(repaired.as_deref(), Some(expected), "backfill");
    }

    // A caller-supplied sort name wins: that is what carries the per-kind
    // `CreateSortName` overrides (episode/season) the scanner computes, and
    // those drive the client's play queue.
    #[tokio::test]
    async fn save_items_keeps_a_caller_supplied_sort_name() {
        let db = test_db().await;
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            sort_name: Some("0003".to_owned()),
            ..named("The Matrix")
        };
        assert_eq!(
            persisted_sort_name(&db, entity).await.as_deref(),
            Some("0003")
        );
    }

    /// `OriginalLanguage` (12.0) is written by both upsert statements and read
    /// back by the entity.
    #[tokio::test]
    async fn original_language_round_trips_through_the_row() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            original_language: Some("ja".to_owned()),
            ..named("Seven Samurai")
        };
        let id = entity.id.clone();
        svc.save_items(std::slice::from_ref(&entity))
            .await
            .expect("save");
        let read = |db: ferrofin_db::Database, id: String| async move {
            sql::query_as::<ferrofin_db::entities::base_items::BaseItemEntity>(
                r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#,
            )
            .bind(id)
            .fetch_one(db.pool())
            .await
            .expect("row")
        };
        assert_eq!(
            read(db.clone(), id.clone())
                .await
                .original_language
                .as_deref(),
            Some("ja")
        );
        // The scan's statement carries the column too (and a later save can
        // change it: the column is not lock-preserved).
        let rescanned = ferrofin_db::entities::base_items::BaseItemEntity {
            original_language: Some("en".to_owned()),
            ..entity
        };
        svc.save_scanned_items(std::slice::from_ref(&rescanned))
            .await
            .expect("scan save");
        assert_eq!(read(db, id).await.original_language.as_deref(), Some("en"));
    }

    /// The backstop for `BaseItem`'s `FiniteOrNull` setters: whatever entry
    /// point built the entity, a non-finite rating or gain is written as no
    /// value by both statements (SQLite would store an infinity as one).
    #[tokio::test]
    async fn non_finite_ratings_and_gains_are_written_as_no_value() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            community_rating: Some(f64::INFINITY),
            critic_rating: Some(f64::NEG_INFINITY),
            lufs: Some(f64::INFINITY),
            normalization_gain: Some(f64::NAN),
            ..named("Unrated")
        };
        let stored = |db: ferrofin_db::Database, id: String| async move {
            sql::query_as::<(Option<f64>, Option<f64>, Option<f64>, Option<f64>)>(
                r#"SELECT "CommunityRating", "CriticRating", "LUFS", "NormalizationGain"
                   FROM "BaseItems" WHERE "Id" = ?1"#,
            )
            .bind(id)
            .fetch_one(db.pool())
            .await
            .expect("row")
        };
        svc.save_items(std::slice::from_ref(&entity))
            .await
            .expect("save");
        assert_eq!(
            stored(db.clone(), entity.id.clone()).await,
            (None, None, None, None)
        );
        let rescanned = ferrofin_db::entities::base_items::BaseItemEntity {
            community_rating: Some(f64::NEG_INFINITY),
            critic_rating: Some(f64::INFINITY),
            // Past `float`'s range: an infinity in upstream's `float` column.
            lufs: Some(1e39),
            normalization_gain: Some(f64::INFINITY),
            ..entity.clone()
        };
        svc.save_scanned_items(std::slice::from_ref(&rescanned))
            .await
            .expect("scan save");
        assert_eq!(
            stored(db.clone(), entity.id.clone()).await,
            (None, None, None, None)
        );
        // A finite value is written as it is.
        let rated = ferrofin_db::entities::base_items::BaseItemEntity {
            community_rating: Some(7.5),
            critic_rating: Some(80.0),
            lufs: Some(-14.0),
            normalization_gain: Some(-3.5),
            ..entity.clone()
        };
        svc.save_items(std::slice::from_ref(&rated))
            .await
            .expect("save");
        assert_eq!(
            stored(db, entity.id).await,
            (Some(7.5), Some(80.0), Some(-14.0), Some(-3.5))
        );
    }

    // `ForcedSortName` short-circuits `CreateSortName` in C#: it is padded and
    // lower-cased, but its articles and punctuation are left alone.

    // A `ForcedSortName` wins over the name, and since 12.0 it goes through
    // the same `GetSortName` cleaning as an auto-generated key (article and
    // remove-characters stripped, digits padded, lower-cased).
    #[tokio::test]
    async fn save_items_derives_from_a_forced_sort_name_when_present() {
        let db = test_db().await;
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            forced_sort_name: Some("The Matrix 2".to_owned()),
            ..named("Unrelated")
        };
        assert_eq!(
            persisted_sort_name(&db, entity).await.as_deref(),
            Some("matrix 0000000002")
        );
    }

    // …except for a `Person`, whose `EnableAlphaNumericSorting => false`
    // sends the forced name down the verbatim `TrimStart()` branch too.
    #[tokio::test]
    async fn save_items_keeps_a_person_forced_sort_name_verbatim() {
        let db = test_db().await;
        let entity = ferrofin_db::entities::base_items::BaseItemEntity {
            type_: stored_type_name(BaseItemKind::Person)
                .expect("person type")
                .to_owned(),
            forced_sort_name: Some("  Parity, Alice".to_owned()),
            ..named("Alice Parity")
        };
        assert_eq!(
            persisted_sort_name(&db, entity).await.as_deref(),
            Some("Parity, Alice")
        );
    }

    // Saving a movie's genre/studio values must also materialize the browsable
    // by-name BaseItems row (with no identity wired, sharing the ItemValueId
    // as its id) so the Genres/Studios tabs list it and a `GenreIds=<id>`
    // filter resolves.
    #[tokio::test]
    async fn save_item_values_materializes_by_name_items() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());

        // 2 = Genre, 3 = Studios, 4 = Tags (tags get no browse item).
        svc.save_item_values(
            movie,
            &[
                (2, "Horror".to_owned()),
                (3, "A24".to_owned()),
                (4, "4k".to_owned()),
            ],
        )
        .await
        .expect("save values");

        // The Genre by-name row exists, and its id equals the shared ItemValueId.
        let genre: Option<(String, String)> = sql::query_as(
            r#"SELECT bi."Id", iv."ItemValueId"
               FROM "BaseItems" bi
               JOIN "ItemValues" iv ON iv."Value" = bi."Name" AND iv."Type" = 2
               WHERE bi."Type" LIKE '%.Genre' AND bi."Name" = 'Horror'"#,
        )
        .fetch_optional(db.pool())
        .await
        .expect("query genre");
        let (genre_item_id, genre_value_id) = genre.expect("genre by-name row exists");
        assert_eq!(genre_item_id, genre_value_id, "id is the shared value id");

        // Studio row exists too; the tag does NOT get a by-name row.
        let studios: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Type" LIKE '%.Studio'"#)
                .fetch_one(db.pool())
                .await
                .expect("studio count");
        assert_eq!(studios, 1);
        let tags: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Name" = '4k' AND "Type" NOT LIKE '%.Movie'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("tag count");
        assert_eq!(tags, 0, "tags are not browsable by-name items");
    }

    // Every artist name — a performer (Artist, 0) and an album artist (1) alike —
    // materializes one browsable MusicArtist row (with no identity wired, under
    // an ItemValueId), so the
    // track's `ArtistItems` can link to it; a name that is both has ONE row.
    #[tokio::test]
    async fn save_item_values_materializes_music_artist_items() {
        let db = test_db().await;
        let track = Uuid::new_v4();
        seed_item(&db, track, BaseItemKind::Audio).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());

        svc.save_item_values(
            track,
            &[
                (0, "John Coltrane".to_owned()), // Artist (track performer) only
                (0, "Miles Davis".to_owned()),   // Artist too
                (1, "Miles Davis".to_owned()),   // AlbumArtist (same name)
                (1, "Various Artists".to_owned()),
            ],
        )
        .await
        .expect("save values");

        // Exactly one MusicArtist row per distinct artist name.
        let rows: Vec<(String, String)> = sql::query_as(
            r#"SELECT bi."Name", bi."Id"
               FROM "BaseItems" bi
               WHERE bi."Type" LIKE '%.MusicArtist'
               ORDER BY bi."Name""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("query artists");
        let names: Vec<&str> = rows.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec!["John Coltrane", "Miles Davis", "Various Artists"]
        );
        for (name, id) in &rows {
            // With no identity wired, the id is the ItemValueId of whichever
            // value of that name wrote the row first (the performer, for a
            // name that is both).
            let value_ids: Vec<String> = sql::query_scalar(
                r#"SELECT "ItemValueId" FROM "ItemValues"
                   WHERE "Type" IN (0, 1) AND "Value" = ?1"#,
            )
            .bind(name)
            .fetch_all(db.pool())
            .await
            .expect("value ids");
            assert!(value_ids.contains(id), "{name}: {id} not in {value_ids:?}");
        }
    }

    /// The by-name materializer must be a NO-OP once the scanner has resolved a
    /// folder-backed `MusicArtist` of the same `CleanName`
    /// (`MusicArtistResolver`). `item_repository::push_by_name_join` joins
    /// `agg.cval = bi."CleanName"`, so a second row of the same name makes
    /// /Artists list that artist twice — the failure a previous attempt at this
    /// port was rolled back for. The rows saved beside it, in the same by-name
    /// insert (gl-1282), are still written.
    #[tokio::test]
    async fn save_item_values_does_not_duplicate_a_resolved_music_artist() {
        let db = test_db().await;
        let track = Uuid::new_v4();
        seed_item(&db, track, BaseItemKind::Audio).await;

        // The row the scanner writes: path-derived id, real media Path, parented
        // into the music library (so it has a TopParentId).
        let resolved = Uuid::new_v4();
        sql::query(
            r#"INSERT INTO "BaseItems"
               ("Id","Type","Name","CleanName","Path","IsFolder","IsInMixedFolder",
                "IsLocked","IsMovie","IsRepeat","IsSeries","IsVirtualItem")
               VALUES (?1,?2,'Miles Davis','miles davis','/media/music/Miles Davis',
                       1,0,0,0,0,0,0)"#,
        )
        .bind(guid_to_db(resolved))
        .bind(stored_type_name(BaseItemKind::MusicArtist).expect("type name"))
        .execute(db.pool())
        .await
        .expect("seed resolved artist");

        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.save_item_values(
            track,
            &[
                (2, "Jazz".to_owned()),
                (1, "Miles Davis".to_owned()),
                (3, "Blue Note".to_owned()),
            ],
        )
        .await
        .expect("save values");
        let beside: Vec<String> = sql::query_scalar(
            r#"SELECT "Type" || '|' || "Name" FROM "BaseItems"
               WHERE "Path" IS NULL AND "Name" IN ('Jazz', 'Blue Note') ORDER BY 1"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("rows beside the artist");
        assert_eq!(
            beside,
            [
                "MediaBrowser.Controller.Entities.Audio.MusicGenre|Jazz",
                "MediaBrowser.Controller.Entities.Studio|Blue Note",
            ]
        );

        let rows: Vec<(String, Option<String>)> = sql::query_as(
            r#"SELECT bi."Id", bi."Path" FROM "BaseItems" bi
               WHERE bi."Type" LIKE '%.MusicArtist' AND bi."CleanName" = 'miles davis'"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("query artists");
        assert_eq!(rows.len(), 1, "one row per artist: {rows:?}");
        assert_eq!(rows[0].0, guid_to_db(resolved), "the scanned row survives");
        assert_eq!(rows[0].1.as_deref(), Some("/media/music/Miles Davis"));

        // The ItemValues link is still written — the artist is still browsable
        // through the by-name aggregate, it just resolves to the scanned row.
        let linked: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "ItemValuesMap" m
               JOIN "ItemValues" v ON v."ItemValueId" = m."ItemValueId"
               WHERE m."ItemId" = ?1 AND v."Type" = 1 AND v."Value" = 'Miles Davis'"#,
        )
        .bind(guid_to_db(track))
        .fetch_one(db.pool())
        .await
        .expect("count links");
        assert_eq!(linked, 1);
    }

    /// Every `ItemValues` link and by-name row, by value rather than by the
    /// random `ItemValueId`, so two databases written the same way compare equal.
    async fn item_value_state(db: &ferrofin_db::Database) -> Vec<String> {
        let links: Vec<(String, i32, String)> = sql::query_as(
            r#"SELECT m."ItemId", v."Type", v."Value" FROM "ItemValuesMap" m
               JOIN "ItemValues" v ON v."ItemValueId" = m."ItemValueId""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("links");
        let by_name: Vec<(String, String)> = sql::query_as(
            r#"SELECT "Type", "Name" FROM "BaseItems" WHERE "Path" IS NULL AND "Name" IS NOT NULL"#,
        )
        .fetch_all(db.pool())
        .await
        .expect("by-name rows");
        let mut state: Vec<String> = links
            .into_iter()
            .map(|(item, type_, value)| format!("link {item} {type_} {value}"))
            .chain(
                by_name
                    .into_iter()
                    .map(|(type_, name)| format!("row {type_} {name}")),
            )
            .collect();
        state.sort();
        state
    }

    /// The batched write leaves exactly what one `save_item_values` per item
    /// leaves: the links replaced (an empty list clears them), the by-name
    /// rows materialized once, and a music item's genre kept a `MusicGenre`.
    #[tokio::test]
    async fn save_item_values_for_items_matches_one_write_per_item() {
        let movie = Uuid::new_v4();
        let track = Uuid::new_v4();
        let cleared = Uuid::new_v4();
        let items = vec![
            (movie, vec![(2, "News".to_owned()), (3, "A24".to_owned())]),
            (track, vec![(2, "News".to_owned())]),
            (cleared, Vec::new()),
        ];
        let mut states = Vec::new();
        for batched in [false, true] {
            let db = test_db().await;
            seed_item(&db, movie, BaseItemKind::Movie).await;
            seed_item(&db, track, BaseItemKind::Audio).await;
            seed_item(&db, cleared, BaseItemKind::Movie).await;
            let svc = FerrofinItemPersistenceService::new(db.clone());
            svc.save_item_values(cleared, &[(2, "Drama".to_owned())])
                .await
                .expect("an earlier link");
            if batched {
                svc.save_item_values_for_items(&items)
                    .await
                    .expect("batched write");
            } else {
                for (id, values) in &items {
                    svc.save_item_values(*id, values).await.expect("one write");
                }
            }
            states.push(item_value_state(&db).await);
        }
        assert_eq!(states[0], states[1]);
        let cleared_links = states[1]
            .iter()
            .filter(|line| line.starts_with(&format!("link {}", guid_to_db(cleared))))
            .count();
        assert_eq!(cleared_links, 0, "an empty list clears the item's links");
        assert!(
            states[1]
                .iter()
                .any(|line| line.ends_with("MusicGenre News")),
            "{:?}",
            states[1]
        );
    }

    /// The by-name rows of one save are one statement, whose guard sees only
    /// the rows stored before it (gl-1282). Two values of one clean name still
    /// make one row, the first's, as one value at a time did; a repeated value
    /// makes one link. For a music item the two `MusicGenre` rows would share
    /// their derived id and fail the insert.
    #[tokio::test]
    async fn one_by_name_row_per_clean_name_in_a_save() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        let track = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        seed_item(&db, track, BaseItemKind::Audio).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let values = [
            (2, "Rock".to_owned()),
            (2, "rock".to_owned()),
            (2, "Rock".to_owned()),
        ];
        svc.save_item_values(movie, &values)
            .await
            .expect("movie values");
        svc.save_item_values(track, &values)
            .await
            .expect("track values");

        let rows: Vec<(String, String, String)> = sql::query_as(
            r#"SELECT "Type", "Id", "Name" FROM "BaseItems"
               WHERE "CleanName" = 'rock' ORDER BY "Type""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("by-name rows");
        let first_value_id: String = sql::query_scalar(
            r#"SELECT "ItemValueId" FROM "ItemValues" WHERE "Type" = 2 AND "Value" = 'Rock'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("value id");
        let music_genre_id =
            crate::item_type_lookup::derive_item_id(BaseItemKind::MusicGenre, "Rock")
                .map(guid_to_db)
                .expect("derived id");
        let mut expected = vec![
            (
                stored_type_name(BaseItemKind::Genre)
                    .expect("genre type")
                    .to_owned(),
                first_value_id,
                "Rock".to_owned(),
            ),
            (
                stored_type_name(BaseItemKind::MusicGenre)
                    .expect("music genre type")
                    .to_owned(),
                music_genre_id,
                "Rock".to_owned(),
            ),
        ];
        expected.sort();
        assert_eq!(rows, expected);
        for item in [movie, track] {
            let links: i64 =
                sql::query_scalar(r#"SELECT COUNT(*) FROM "ItemValuesMap" WHERE "ItemId" = ?1"#)
                    .bind(guid_to_db(item))
                    .fetch_one(db.pool())
                    .await
                    .expect("links");
            assert_eq!(links, 2, "one link per distinct value");
        }
    }

    /// A save of more values than one statement binds writes them all: the
    /// `ItemValues` insert and the by-name insert run in power-of-two runs,
    /// the id read in chunks of 128, and each by-name row keeps its value's id.
    #[tokio::test]
    async fn a_save_past_one_statement_writes_every_value() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let values: Vec<(i32, String)> = Vec::from_fn(300, |i| (2, format!("Genre {i:03}")));
        svc.save_item_values(movie, &values)
            .await
            .expect("save values");

        let linked: Vec<(String, String, Option<String>)> = sql::query_as(
            r#"SELECT v."Value", v."ItemValueId", bi."Id" FROM "ItemValuesMap" m
               JOIN "ItemValues" v ON v."ItemValueId" = m."ItemValueId"
               LEFT JOIN "BaseItems" bi ON bi."Id" = v."ItemValueId" AND bi."Name" = v."Value"
               WHERE m."ItemId" = ?1 ORDER BY v."Value""#,
        )
        .bind(guid_to_db(movie))
        .fetch_all(db.pool())
        .await
        .expect("links");
        assert_eq!(linked.len(), 300);
        for ((value, value_id, row_id), (_, expected)) in linked.iter().zip(&values) {
            assert_eq!(value, expected);
            assert_eq!(row_id.as_ref(), Some(value_id), "{value}: its by-name row");
        }
    }

    /// The id of the by-name row of `type_suffix` named `name`.
    async fn by_name_row_id(
        db: &ferrofin_db::Database,
        type_suffix: &str,
        name: &str,
    ) -> Option<String> {
        sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItems" WHERE "Type" LIKE '%.' || ?1 AND "Name" = ?2"#,
        )
        .bind(type_suffix)
        .bind(name)
        .fetch_optional(db.pool())
        .await
        .expect("row")
    }

    /// gl-1597: with the identity wired, a scanned genre, studio and music
    /// genre take the ids Jellyfin derives from their paths, not the shared
    /// `ItemValues` id or one derived from the bare name; the on-demand
    /// creator mints the same, so a later scan finds its row.
    #[tokio::test]
    async fn by_name_rows_take_the_ids_jellyfin_derives() {
        let db = test_db().await;
        let (movie, song) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, movie, BaseItemKind::Movie).await;
        seed_item(&db, song, BaseItemKind::Audio).await;
        let identity = crate::test_support::by_name_identity();
        let svc = FerrofinItemPersistenceService::new(db.clone())
            .with_by_name_identity(Some(identity.clone()));
        svc.save_item_values(
            movie,
            &[(2, "Adventure".to_owned()), (3, "Pixar".to_owned())],
        )
        .await
        .expect("movie values");
        svc.save_item_values(song, &[(2, "Ambient".to_owned())])
            .await
            .expect("song values");
        // Each has its path from the start, as `CreateItemByName` sets it: an
        // edit adds a genre with no scan after it.
        let paths: Vec<Option<String>> = sql::query_scalar(
            r#"SELECT "Path" FROM "BaseItems" WHERE "Name" IN ('Adventure', 'Pixar', 'Ambient')
               ORDER BY "Name""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("paths");
        assert_eq!(
            paths.iter().map(Option::as_deref).collect::<Vec<_>>(),
            [
                Some("/config/metadata/Genre/Adventure"),
                Some("/config/metadata/MusicGenre/Ambient"),
                Some("/config/metadata/Studio/Pixar"),
            ]
        );
        let derived = |kind, name| identity.id(kind, name).map(guid_to_db);
        assert_eq!(
            by_name_row_id(&db, "Genre", "Adventure").await,
            Some("51CEC964-5B89-6084-D12B-259ACD05CCB1".to_owned())
        );
        // The name in another case, and the name of a row renamed since, make no
        // second row at the path.
        let later = Uuid::new_v4();
        seed_item(&db, later, BaseItemKind::Movie).await;
        let named = |name: &str| [(2, name.to_owned())];
        svc.save_item_values(later, &named("ADVENTURE"))
            .await
            .expect("another case");
        sql::query(
            r#"UPDATE "BaseItems" SET "Name" = 'Quest', "CleanName" = 'quest'
               WHERE "Name" = 'Adventure'"#,
        )
        .execute(db.writer())
        .await
        .expect("rename");
        svc.save_item_values(later, &named("Adventure"))
            .await
            .expect("after the rename");
        let rows: Vec<(String, String)> =
            sql::query_as(r#"SELECT "Id", "Name" FROM "BaseItems" WHERE "Type" LIKE '%.Genre'"#)
                .fetch_all(db.pool())
                .await
                .expect("genres");
        let id = "51CEC964-5B89-6084-D12B-259ACD05CCB1".to_owned();
        assert_eq!(rows, [(id, "Quest".to_owned())]);
        // Jellyfin 12.4's ids for the same names.
        assert_eq!(
            by_name_row_id(&db, "Studio", "Pixar").await.as_deref(),
            Some("A1384420-050B-89EA-581E-04C0DD9A83A8")
        );
        assert_eq!(
            by_name_row_id(&db, "MusicGenre", "Ambient")
                .await
                .as_deref(),
            Some("7566EE57-563D-F93E-E76C-CE4F2C4349A7")
        );
        let now = chrono::Utc::now();
        let created = svc
            .ensure_by_name_item(
                BaseItemKind::Genre,
                "Comedy",
                "/config/metadata/Genre/Comedy",
                now,
                now,
            )
            .await
            .expect("ensure")
            .map(guid_to_db);
        assert_eq!(created, derived(BaseItemKind::Genre, "Comedy"));
        svc.save_item_values(movie, &[(2, "Comedy".to_owned())])
            .await
            .expect("rescan");
        let rows: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Type" LIKE '%.Genre' AND "Name" = 'Comedy'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("count");
        assert_eq!(rows, 1, "the scan converges on the row the lookup created");
    }

    /// gl-1624: a track's featured artist with no folder, and an artist a
    /// lookup creates, take the id `CreateItemByName<MusicArtist>` derives
    /// from `{metadata}/artists/<name>` (a stock Jellyfin 12.4's for the same
    /// name), not an `ItemValues` id; the lookup makes no `ItemValues` row, as
    /// `GetArtist` makes none, and a later scan converges on its row. An
    /// artist row stored before under its value id keeps it: nothing moves.
    #[tokio::test]
    async fn a_by_name_artist_takes_the_id_jellyfin_derives() {
        let db = test_db().await;
        let (song, older) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, song, BaseItemKind::Audio).await;
        seed_item(&db, older, BaseItemKind::Audio).await;
        // As an earlier version wrote it: no identity wired.
        FerrofinItemPersistenceService::new(db.clone())
            .save_item_values(older, &[(0, "Old Guest".to_owned())])
            .await
            .expect("older values");
        let old_guest: String = sql::query_scalar(
            r#"SELECT "ItemValueId" FROM "ItemValues" WHERE "Type" = 0 AND "Value" = 'Old Guest'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("value id");
        let identity = crate::test_support::by_name_identity();
        let svc = FerrofinItemPersistenceService::new(db.clone())
            .with_by_name_identity(Some(identity.clone()));
        svc.save_item_values(
            song,
            &[
                (0, "Featured Guy".to_owned()),
                (1, "Featured Guy".to_owned()),
                (0, "Old Guest".to_owned()),
                (1, "Album Artist".to_owned()),
            ],
        )
        .await
        .expect("song values");
        assert_eq!(
            by_name_row_id(&db, "MusicArtist", "Featured Guy")
                .await
                .as_deref(),
            Some("2AECBA0A-30F8-F506-A5A2-19B8A978C384")
        );
        assert_eq!(
            by_name_row_id(&db, "MusicArtist", "Album Artist").await,
            identity
                .id(BaseItemKind::MusicArtist, "Album Artist")
                .map(guid_to_db)
        );
        assert_eq!(
            by_name_row_id(&db, "MusicArtist", "Old Guest").await,
            Some(old_guest),
            "a stored artist keeps its id"
        );

        let now = chrono::Utc::now();
        let created = svc
            .ensure_by_name_item(
                BaseItemKind::MusicArtist,
                "Guest",
                "/config/metadata/artists/Guest",
                now,
                now,
            )
            .await
            .expect("ensure");
        assert_eq!(created, identity.id(BaseItemKind::MusicArtist, "Guest"));
        let values: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "ItemValues" WHERE "Value" = 'Guest'"#)
                .fetch_one(db.pool())
                .await
                .expect("values");
        assert_eq!(values, 0, "the lookup makes no ItemValues row");
        svc.save_item_values(song, &[(0, "Guest".to_owned())])
            .await
            .expect("rescan");
        let rows: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Type" LIKE '%.MusicArtist' AND "Name" = 'Guest'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("count");
        assert_eq!(rows, 1, "the scan converges on the row the lookup created");
    }

    /// gl-1597: a by-name row whose derived id is already stored under another
    /// clean name (one an older version spelled differently) leaves the
    /// insert alone instead of failing the whole save on the primary key.
    #[tokio::test]
    async fn a_by_name_insert_skips_an_id_already_stored() {
        let db = test_db().await;
        let movie = Uuid::new_v4();
        seed_item(&db, movie, BaseItemKind::Movie).await;
        let identity = crate::test_support::by_name_identity();
        let taken = identity
            .id(BaseItemKind::Genre, "Adventure")
            .expect("derived");
        crate::test_support::seed_named_item(&db, taken, BaseItemKind::Genre, "Other").await;
        let svc =
            FerrofinItemPersistenceService::new(db.clone()).with_by_name_identity(Some(identity));
        svc.save_item_values(movie, &[(2, "Adventure".to_owned())])
            .await
            .expect("the save goes through");
        assert_eq!(by_name_row_id(&db, "Genre", "Adventure").await, None);
        assert_eq!(
            by_name_row_id(&db, "Genre", "Other").await,
            Some(guid_to_db(taken))
        );
    }

    /// A padded list entry keeps its text, as upstream's `Value = f.Value`
    /// writes it (gl-1635): `Drama` and ` drama ` are two `ItemValues` rows
    /// and two links but one Genre row, their clean name and derived id being
    /// one; alone, ` Noir ` names its Genre row with the padding
    /// (`CreateItemByName`'s `Name = name`) under the trimmed path's id.
    #[tokio::test]
    async fn a_padded_value_keeps_its_text() {
        use ferrofin_db::entities::base_items::BaseItemEntity;
        let db = test_db().await;
        let (movie, other) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, movie, BaseItemKind::Movie).await;
        seed_item(&db, other, BaseItemKind::Movie).await;
        let identity = crate::test_support::by_name_identity();
        let svc = FerrofinItemPersistenceService::new(db.clone())
            .with_by_name_identity(Some(identity.clone()));
        let values = |genres: &str| {
            ferrofin_db::entities::base_items::item_values_of(&BaseItemEntity {
                genres: Some(genres.to_owned()),
                ..BaseItemEntity::default()
            })
        };
        svc.save_item_values(movie, &values("Drama| drama "))
            .await
            .expect("save");
        let rows: Vec<(String, String)> = sql::query_as(
            r#"SELECT "Value", "CleanValue" FROM "ItemValues" WHERE "Type" = 2 ORDER BY "Value""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("values");
        assert_eq!(
            rows,
            [
                (" drama ".to_owned(), "drama".to_owned()),
                ("Drama".to_owned(), "drama".to_owned())
            ]
        );
        let links: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "ItemValuesMap" WHERE "ItemId" = ?1"#)
                .bind(guid_to_db(movie))
                .fetch_one(db.pool())
                .await
                .expect("links");
        assert_eq!(links, 2);
        let genres: Vec<String> =
            sql::query_scalar(r#"SELECT "Name" FROM "BaseItems" WHERE "Type" LIKE '%.Genre'"#)
                .fetch_all(db.pool())
                .await
                .expect("genres");
        assert_eq!(genres, ["Drama"]);

        svc.save_item_values(other, &values(" Noir "))
            .await
            .expect("save");
        let noir = identity.id(BaseItemKind::Genre, "Noir").expect("derived");
        assert_eq!(
            by_name_row_id(&db, "Genre", " Noir ").await,
            Some(guid_to_db(noir))
        );
    }

    /// The value-id read seeks `IX_ItemValues_Type_Value` for its pairs, and
    /// the by-name insert's guard seeks `IX_BaseItems_Type_CleanName` per row,
    /// as the one-value statements did: neither scans its table (gl-1282).
    #[tokio::test]
    async fn item_value_writes_seek_their_indexes() {
        let db = test_db().await;
        for n in [1, 4] {
            let plan = query_plan(&db, &super::item_value_ids_sql(n), 2 * n).await;
            assert!(
                plan.iter().any(|s| s.starts_with(
                    "SEARCH ItemValues USING INDEX IX_ItemValues_Type_Value (Type=? AND Value=?)"
                )),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN ItemValues")),
                "{plan:?}"
            );
            let plan = query_plan(
                &db,
                &super::by_name_insert_sql(n),
                super::BY_NAME_INSERT_BINDS * n,
            )
            .await;
            assert!(
                plan.iter().any(|s| s.starts_with(
                    "SEARCH b USING COVERING INDEX IX_BaseItems_Type_CleanName (Type=? AND CleanName=?)"
                )),
                "{plan:?}"
            );
            assert!(!plan.iter().any(|s| s.starts_with("SCAN b")), "{plan:?}");
        }
    }

    // The library scan rebuilds entities from disk with no merge link and a
    // scan-time DateCreated. Its save must not clobber either on an existing
    // row (a plain save_items erased every merge-versions link on each scan),
    // while the full save — the merge/split write path — must still set AND
    // clear both.
    /// `column` of `item` set to NULL (`null`) or to a different value.
    /// Booleans and `Type` have no NULL; that mode leaves them equal.
    #[allow(clippy::too_many_lines)]
    fn vary(
        item: &mut ferrofin_db::entities::base_items::BaseItemEntity,
        column: &str,
        null: bool,
        other: &str,
    ) {
        match column {
            "Album" => {
                item.album = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.album.clone().unwrap_or_default()
                    ))
                };
            }
            "AlbumArtists" => {
                item.album_artists = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.album_artists.clone().unwrap_or_default()
                    ))
                };
            }
            "Artists" => {
                item.artists = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.artists.clone().unwrap_or_default()
                    ))
                };
            }
            "Audio" => {
                item.audio = if null {
                    None
                } else {
                    Some(item.audio.unwrap_or(0) + 1)
                };
            }
            "ChannelId" => {
                item.channel_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.channel_id.clone().unwrap_or_default()
                    ))
                };
            }
            "CleanName" => {
                item.clean_name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.clean_name.clone().unwrap_or_default()
                    ))
                };
            }
            "CommunityRating" => {
                item.community_rating = if null {
                    None
                } else {
                    Some(item.community_rating.unwrap_or(0.0) + 0.5)
                };
            }
            "CriticRating" => {
                item.critic_rating = if null {
                    None
                } else {
                    Some(item.critic_rating.unwrap_or(0.0) + 0.5)
                };
            }
            "CustomRating" => {
                item.custom_rating = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.custom_rating.clone().unwrap_or_default()
                    ))
                };
            }
            "Data" => {
                item.data = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.data.clone().unwrap_or_default()
                    ))
                };
            }
            "DateCreated" => {
                item.date_created = if null {
                    None
                } else {
                    item.date_created.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "DateLastMediaAdded" => {
                item.date_last_media_added = if null {
                    None
                } else {
                    item.date_last_media_added
                        .map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "DateLastRefreshed" => {
                item.date_last_refreshed = if null {
                    None
                } else {
                    item.date_last_refreshed
                        .map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "DateLastSaved" => {
                item.date_last_saved = if null {
                    None
                } else {
                    item.date_last_saved.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "DateModified" => {
                item.date_modified = if null {
                    None
                } else {
                    item.date_modified.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "EndDate" => {
                item.end_date = if null {
                    None
                } else {
                    item.end_date.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "EpisodeTitle" => {
                item.episode_title = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.episode_title.clone().unwrap_or_default()
                    ))
                };
            }
            "ExternalId" => {
                item.external_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.external_id.clone().unwrap_or_default()
                    ))
                };
            }
            "ExternalSeriesId" => {
                item.external_series_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.external_series_id.clone().unwrap_or_default()
                    ))
                };
            }
            "ExternalServiceId" => {
                item.external_service_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.external_service_id.clone().unwrap_or_default()
                    ))
                };
            }
            "ExtraType" => {
                item.extra_type = if null {
                    None
                } else {
                    Some(item.extra_type.unwrap_or(0) + 1)
                };
            }
            "ForcedSortName" => {
                item.forced_sort_name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.forced_sort_name.clone().unwrap_or_default()
                    ))
                };
            }
            "Genres" => {
                item.genres = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.genres.clone().unwrap_or_default()
                    ))
                };
            }
            "Height" => {
                item.height = if null {
                    None
                } else {
                    Some(item.height.unwrap_or(0) + 1)
                };
            }
            "IndexNumber" => {
                item.index_number = if null {
                    None
                } else {
                    Some(item.index_number.unwrap_or(0) + 1)
                };
            }
            "InheritedParentalRatingSubValue" => {
                item.inherited_parental_rating_sub_value = if null {
                    None
                } else {
                    Some(item.inherited_parental_rating_sub_value.unwrap_or(0) + 1)
                };
            }
            "InheritedParentalRatingValue" => {
                item.inherited_parental_rating_value = if null {
                    None
                } else {
                    Some(item.inherited_parental_rating_value.unwrap_or(0) + 1)
                };
            }
            "IsFolder" => {
                if !null {
                    item.is_folder.toggle();
                }
            }
            "IsInMixedFolder" => {
                if !null {
                    item.is_in_mixed_folder.toggle();
                }
            }
            "IsLocked" => {
                if !null {
                    item.is_locked.toggle();
                }
            }
            "IsMovie" => {
                if !null {
                    item.is_movie.toggle();
                }
            }
            "IsRepeat" => {
                if !null {
                    item.is_repeat.toggle();
                }
            }
            "IsSeries" => {
                if !null {
                    item.is_series.toggle();
                }
            }
            "IsVirtualItem" => {
                if !null {
                    item.is_virtual_item.toggle();
                }
            }
            "LUFS" => {
                item.lufs = if null {
                    None
                } else {
                    Some(item.lufs.unwrap_or(0.0) + 0.5)
                };
            }
            "MediaType" => {
                item.media_type = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.media_type.clone().unwrap_or_default()
                    ))
                };
            }
            "Name" => {
                item.name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.name.clone().unwrap_or_default()
                    ))
                };
            }
            "NormalizationGain" => {
                item.normalization_gain = if null {
                    None
                } else {
                    Some(item.normalization_gain.unwrap_or(0.0) + 0.5)
                };
            }
            "OfficialRating" => {
                item.official_rating = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.official_rating.clone().unwrap_or_default()
                    ))
                };
            }
            "OriginalLanguage" => {
                item.original_language = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.original_language.clone().unwrap_or_default()
                    ))
                };
            }
            "OriginalTitle" => {
                item.original_title = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.original_title.clone().unwrap_or_default()
                    ))
                };
            }
            "Overview" => {
                item.overview = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.overview.clone().unwrap_or_default()
                    ))
                };
            }
            "OwnerId" => {
                item.owner_id = if null { None } else { Some(other.to_owned()) };
            }
            "ParentId" => {
                item.parent_id = if null { None } else { Some(other.to_owned()) };
            }
            "ParentIndexNumber" => {
                item.parent_index_number = if null {
                    None
                } else {
                    Some(item.parent_index_number.unwrap_or(0) + 1)
                };
            }
            "Path" => {
                item.path = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.path.clone().unwrap_or_default()
                    ))
                };
            }
            "PreferredMetadataCountryCode" => {
                item.preferred_metadata_country_code = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.preferred_metadata_country_code
                            .clone()
                            .unwrap_or_default()
                    ))
                };
            }
            "PreferredMetadataLanguage" => {
                item.preferred_metadata_language = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.preferred_metadata_language.clone().unwrap_or_default()
                    ))
                };
            }
            "PremiereDate" => {
                item.premiere_date = if null {
                    None
                } else {
                    item.premiere_date.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "PresentationUniqueKey" => {
                item.presentation_unique_key = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.presentation_unique_key.clone().unwrap_or_default()
                    ))
                };
            }
            "PrimaryVersionId" => {
                item.primary_version_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.primary_version_id.clone().unwrap_or_default()
                    ))
                };
            }
            "ProductionLocations" => {
                item.production_locations = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.production_locations.clone().unwrap_or_default()
                    ))
                };
            }
            "ProductionYear" => {
                item.production_year = if null {
                    None
                } else {
                    Some(item.production_year.unwrap_or(0) + 1)
                };
            }
            "RunTimeTicks" => {
                item.run_time_ticks = if null {
                    None
                } else {
                    Some(item.run_time_ticks.unwrap_or(0) + 1)
                };
            }
            "SeasonId" => {
                item.season_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.season_id.clone().unwrap_or_default()
                    ))
                };
            }
            "SeasonName" => {
                item.season_name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.season_name.clone().unwrap_or_default()
                    ))
                };
            }
            "SeriesId" => {
                item.series_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.series_id.clone().unwrap_or_default()
                    ))
                };
            }
            "SeriesName" => {
                item.series_name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.series_name.clone().unwrap_or_default()
                    ))
                };
            }
            "SeriesPresentationUniqueKey" => {
                item.series_presentation_unique_key = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.series_presentation_unique_key
                            .clone()
                            .unwrap_or_default()
                    ))
                };
            }
            "ShowId" => {
                item.show_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.show_id.clone().unwrap_or_default()
                    ))
                };
            }
            "Size" => {
                item.size = if null {
                    None
                } else {
                    Some(item.size.unwrap_or(0) + 1)
                };
            }
            "SortName" => {
                item.sort_name = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.sort_name.clone().unwrap_or_default()
                    ))
                };
            }
            "StartDate" => {
                item.start_date = if null {
                    None
                } else {
                    item.start_date.map(|d| d + chrono::TimeDelta::days(1))
                };
            }
            "Studios" => {
                item.studios = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.studios.clone().unwrap_or_default()
                    ))
                };
            }
            "Tagline" => {
                item.tagline = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.tagline.clone().unwrap_or_default()
                    ))
                };
            }
            "Tags" => {
                item.tags = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.tags.clone().unwrap_or_default()
                    ))
                };
            }
            "TopParentId" => {
                item.top_parent_id = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.top_parent_id.clone().unwrap_or_default()
                    ))
                };
            }
            "TotalBitrate" => {
                item.total_bitrate = if null {
                    None
                } else {
                    Some(item.total_bitrate.unwrap_or(0) + 1)
                };
            }
            "Type" => {
                if !null {
                    item.type_ = crate::item_type_lookup::stored_type_name(BaseItemKind::Episode)
                        .unwrap()
                        .to_owned();
                }
            }
            "UnratedType" => {
                item.unrated_type = if null {
                    None
                } else {
                    Some(format!(
                        "{} (changed)",
                        item.unrated_type.clone().unwrap_or_default()
                    ))
                };
            }
            "Width" => {
                item.width = if null {
                    None
                } else {
                    Some(item.width.unwrap_or(0) + 1)
                };
            }
            other_column => panic!("no variation for column {other_column}"),
        }
    }

    /// The differential check of `scan_save_changes_row` against the real
    /// scan upsert: for every written column, over a stored row that is
    /// locked or not, and an incoming value that is NULL, equal or
    /// different, the stored row changes (anything but `DateLastSaved`)
    /// exactly when `scan_save_changes_row` says it would.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn scan_save_changes_row_predicts_the_scan_upsert_column_by_column() {
        use ferrofin_traits::persistence::ItemRepository as _;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let repo = crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            std::sync::Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let (id, parent, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, parent, BaseItemKind::Folder).await;
        seed_item(&db, other, BaseItemKind::Folder).await;
        let at = |s: &str| {
            Some(
                chrono::DateTime::parse_from_rfc3339(s)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            )
        };
        let text = |s: &str| Some(s.to_owned());
        let base = ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(id),
            album: text("Album"),
            album_artists: text("AA"),
            artists: text("A"),
            audio: Some(1),
            channel_id: text("CH"),
            clean_name: None,
            community_rating: Some(7.5),
            critic_rating: Some(80.0),
            custom_rating: text("CR"),
            data: text(r#"{"VideoType":"VideoFile"}"#),
            date_created: at("2020-01-01T00:00:00Z"),
            date_last_media_added: at("2020-01-02T00:00:00Z"),
            date_last_refreshed: at("2020-01-03T00:00:00Z"),
            date_last_saved: at("2020-01-04T00:00:00Z"),
            date_modified: at("2020-01-05T00:00:00Z"),
            end_date: at("2020-01-06T00:00:00Z"),
            episode_title: text("ET"),
            external_id: text("X"),
            external_series_id: text("XS"),
            external_service_id: text("XSV"),
            extra_type: Some(2),
            forced_sort_name: text("Forced"),
            genres: text("Drama"),
            height: Some(1080),
            index_number: Some(3),
            inherited_parental_rating_sub_value: Some(1),
            inherited_parental_rating_value: Some(12),
            is_folder: false,
            is_in_mixed_folder: false,
            is_locked: false,
            is_movie: true,
            is_repeat: false,
            is_series: false,
            is_virtual_item: false,
            lufs: Some(-14.0),
            media_type: text("Video"),
            name: text("Name"),
            normalization_gain: Some(1.5),
            official_rating: text("PG"),
            original_language: text("en"),
            original_title: text("Original"),
            overview: text("Overview"),
            owner_id: Some(guid_to_db(parent)),
            parent_id: Some(guid_to_db(parent)),
            parent_index_number: Some(1),
            path: text("/media/movie.mkv"),
            preferred_metadata_country_code: text("US"),
            preferred_metadata_language: text("en"),
            premiere_date: at("1999-03-30T00:00:00Z"),
            presentation_unique_key: None,
            primary_version_id: None,
            production_locations: text("USA"),
            production_year: Some(1999),
            run_time_ticks: Some(100),
            season_id: text("SEASON"),
            season_name: text("Season 1"),
            series_id: text("SERIES"),
            series_name: text("Series"),
            series_presentation_unique_key: text("SPK"),
            show_id: text("SHOW"),
            size: Some(10),
            sort_name: None,
            start_date: at("2020-01-07T00:00:00Z"),
            studios: text("Studio"),
            tagline: text("Tagline"),
            tags: text("Tag"),
            top_parent_id: text("TOP"),
            total_bitrate: Some(8000),
            type_: stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
            unrated_type: text("UT"),
            width: Some(1920),
        };
        let columns: Vec<&str> = super::written_columns(&base)
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| *name != "Id")
            .collect();
        let snapshot = || async {
            let mut rows =
                ferrofin_db::test_support::rows::sorted_rows(&db, r#"SELECT * FROM "BaseItems""#)
                    .await;
            for row in &mut rows {
                row.remove("DateLastSaved");
            }
            rows
        };
        let other = guid_to_db(other);
        let (mut checked, mut changed_cases) = (0, 0);
        // An owned row as an extra (`FindExtras` names it) and as a stacked
        // part (no `ExtraType`: its stored name stands).
        let shapes = [
            base.clone(),
            ferrofin_db::entities::base_items::BaseItemEntity {
                extra_type: None,
                ..base
            },
        ];
        for base in &shapes {
            for writes_date_created in [false, true] {
                for column in &columns {
                    for locked in [false, true] {
                        for mode in ["null", "equal", "different"] {
                            sql::query(r#"DELETE FROM "BaseItems" WHERE "Id" = ?1"#)
                                .bind(guid_to_db(id))
                                .execute(db.writer())
                                .await
                                .expect("reset");
                            svc.save_items(std::slice::from_ref(base))
                                .await
                                .expect("seed");
                            sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = ?1 WHERE "Id" = ?2"#)
                                .bind(locked)
                                .bind(guid_to_db(id))
                                .execute(db.writer())
                                .await
                                .expect("lock");
                            let stored = repo.retrieve_item(id).await.expect("read").expect("row");
                            let mut incoming = base.clone();
                            if mode != "equal" {
                                vary(&mut incoming, column, mode == "null", &other);
                            }
                            let predicted = super::scan_save_changes_row(
                                &incoming,
                                &stored,
                                writes_date_created,
                            );
                            let before = snapshot().await;
                            if writes_date_created {
                                svc.save_scanned_items_with_date_created(std::slice::from_ref(
                                    &incoming,
                                ))
                                .await
                                .expect("scan save");
                            } else {
                                svc.save_scanned_items(std::slice::from_ref(&incoming))
                                    .await
                                    .expect("scan save");
                            }
                            let row_moved = snapshot().await != before;
                            assert_eq!(
                                row_moved, predicted,
                                "column {column}, locked {locked}, incoming {mode}, \
                         writes DateCreated {writes_date_created}"
                            );
                            checked += 1;
                            changed_cases += usize::from(row_moved);
                        }
                    }
                }
            }
        }
        assert_eq!(checked, columns.len() * 24);
        assert!(
            changed_cases > columns.len(),
            "the cases have teeth: {changed_cases} changed"
        );
    }

    /// The comparison mirrors the statement: its column list is the
    /// statement's, in bind order.
    #[test]
    fn written_columns_follow_the_upsert_column_order() {
        let head = super::UPSERT_SQL
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(cols, _)| cols)
            .expect("column list");
        let statement: Vec<&str> = head
            .split(',')
            .map(|c| c.trim().trim_matches('"'))
            .collect();
        let bound: Vec<&str> =
            super::written_columns(&ferrofin_db::entities::base_items::BaseItemEntity::default())
                .into_iter()
                .map(|(name, _)| name)
                .collect();
        assert_eq!(bound, statement);
    }

    /// `scan_save_changes_row` answers "would the scan save change this
    /// row?" the way the statement does: a row read back after a save is
    /// unchanged by saving it again; any column the scan owns changes it;
    /// the columns the statement guards do not.
    #[tokio::test]
    async fn a_row_read_back_after_a_scan_save_is_unchanged_by_saving_it_again() {
        use ferrofin_traits::persistence::ItemRepository as _;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let repo = crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            std::sync::Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let id = Uuid::new_v4();
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let item = ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
            name: Some("The Matrix".into()),
            path: Some("/media/movies/The Matrix (1999).mkv".into()),
            overview: Some("A hacker learns the truth.".into()),
            community_rating: Some(8.2),
            // Nanosecond precision, as a stat reports it; the table keeps
            // 100 ns.
            date_modified: Some(at("2026-09-01T08:30:00.123456789Z")),
            date_created: Some(at("2026-01-02T03:04:05Z")),
            size: Some(10),
            data: Some(r#"{"VideoType":"VideoFile"}"#.into()),
            ..Default::default()
        };
        svc.save_scanned_items(std::slice::from_ref(&item))
            .await
            .expect("save");
        let stored = repo.retrieve_item(id).await.expect("read").expect("row");
        assert!(!super::scan_save_changes_row(&stored, &stored, false));
        assert!(
            !super::scan_save_changes_row(&item, &stored, false),
            "the row as built (no derived columns, full-precision mtime) \
             saves to the same stored values"
        );

        // A scan-owned column changes it.
        let renamed = ferrofin_db::entities::base_items::BaseItemEntity {
            overview: Some("Reality is a simulation.".into()),
            ..item.clone()
        };
        assert!(super::scan_save_changes_row(&renamed, &stored, false));
        let moved = ferrofin_db::entities::base_items::BaseItemEntity {
            date_modified: Some(at("2026-09-02T08:30:00Z")),
            ..item.clone()
        };
        assert!(super::scan_save_changes_row(&moved, &stored, false));

        // Guarded columns do not: a NULL never clears Size/DateModified/the
        // refresh dates, DateCreated only fills a gap, and DateLastSaved is
        // the save's own stamp.
        let guarded = ferrofin_db::entities::base_items::BaseItemEntity {
            size: None,
            date_modified: None,
            date_last_refreshed: None,
            date_created: Some(at("2026-09-24T00:00:00Z")),
            date_last_saved: Some(at("2026-09-24T00:00:00Z")),
            ..item.clone()
        };
        assert!(!super::scan_save_changes_row(&guarded, &stored, false));
        // A path-less row's `DateModified` (a season with no folder) follows
        // the save, `NULL` too: no stat sets it, the merge does.
        let path_less = ferrofin_db::entities::base_items::BaseItemEntity {
            path: None,
            ..stored.clone()
        };
        let cleared = ferrofin_db::entities::base_items::BaseItemEntity {
            date_modified: None,
            ..path_less.clone()
        };
        assert!(super::scan_save_changes_row(&cleared, &path_less, false));
        assert!(!super::scan_save_changes_row(&path_less, &path_less, false));
        // The re-dating save writes the new DateCreated, and still never
        // clears it.
        assert!(super::scan_save_changes_row(&guarded, &stored, true));
        let undated = ferrofin_db::entities::base_items::BaseItemEntity {
            date_created: None,
            ..item.clone()
        };
        assert!(!super::scan_save_changes_row(&undated, &stored, true));

        // A locked row keeps its user-owned columns, but not the file facts.
        let locked = ferrofin_db::entities::base_items::BaseItemEntity {
            is_locked: true,
            ..stored
        };
        assert!(!super::scan_save_changes_row(&renamed, &locked, false));
        assert!(super::scan_save_changes_row(&moved, &locked, false));
    }

    /// gl-1581: a file under the data directory (a recording) is stored
    /// tokenised, so its file facts compare the tokenised form: an unchanged
    /// file is not reported changed (no re-date, no re-extraction on every
    /// scan), and a changed one keeps the token.
    #[tokio::test]
    async fn update_file_facts_compares_a_tokenised_row_in_its_stored_form() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let paths = crate::app_paths::test_paths(root.path());
        let data = ferrofin_traits::system::ServerApplicationPaths::data_path(&*paths);
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(std::sync::Arc::clone(&paths)),
        );
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let id = Uuid::new_v4();
        let row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Movie).unwrap().to_owned(),
            name: Some("Rec".into()),
            path: Some(format!("{data}/livetv/recordings/Rec/Rec.ts")),
            date_modified: Some(at("2020-01-05T00:00:00Z")),
            size: Some(10),
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("seed");
        assert!(
            !svc.update_file_facts(&row, None).await.expect("unchanged"),
            "the same file is no change"
        );
        let changed = ferrofin_db::entities::base_items::BaseItemEntity {
            size: Some(11),
            ..row.clone()
        };
        assert!(
            svc.update_file_facts(&changed, None)
                .await
                .expect("changed")
        );
        let stored: Option<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(
            stored.as_deref(),
            Some("%AppDataPath%/livetv/recordings/Rec/Rec.ts")
        );
    }

    /// An undecodable row's file-facts write carries `BeforeSaveInternal`'s
    /// re-date: `DateCreated` moves to the given date when the new
    /// `DateModified` drifted from the stored one by more than a second (an
    /// unset one included), never within the second, and never without a
    /// date to move to.
    #[tokio::test]
    async fn update_file_facts_redates_a_changed_file() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let id = Uuid::new_v4();
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Episode).unwrap().to_owned(),
            name: Some("S01E01".into()),
            path: Some("/tv/Show/S01E01.mkv".into()),
            date_created: Some(at("2020-01-01T00:00:00Z")),
            date_modified: Some(at("2020-01-05T00:00:00Z")),
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("seed");
        let created = async || -> Option<String> {
            sql::query_scalar(r#"SELECT "DateCreated" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row")
        };
        let born = at("2019-06-07T08:09:10Z");
        let stat = |mtime: &str| ferrofin_db::entities::base_items::BaseItemEntity {
            date_modified: Some(at(mtime)),
            ..row.clone()
        };

        // Within the second: the mtime is written, the date stays.
        assert!(
            svc.update_file_facts(&stat("2020-01-05T00:00:00.500Z"), Some(born))
                .await
                .expect("write")
        );
        assert_eq!(
            created().await,
            ferrofin_db::store::opt_datetime_to_db(row.date_created)
        );
        // No date to move to (another rule, or a folder): it stays.
        assert!(
            svc.update_file_facts(&stat("2021-01-01T00:00:00Z"), None)
                .await
                .expect("write")
        );
        assert_eq!(
            created().await,
            ferrofin_db::store::opt_datetime_to_db(row.date_created)
        );
        // Drifted past the second: re-dated.
        assert!(
            svc.update_file_facts(&stat("2022-01-01T00:00:00Z"), Some(born))
                .await
                .expect("write")
        );
        assert_eq!(
            created().await,
            ferrofin_db::store::opt_datetime_to_db(Some(born))
        );
        // An unset stored DateModified counts as changed.
        sql::query(r#"UPDATE "BaseItems" SET "DateModified" = NULL WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .execute(db.writer())
            .await
            .expect("clear");
        let later = at("2023-03-03T03:03:03Z");
        assert!(
            svc.update_file_facts(&stat("2022-01-01T00:00:00Z"), Some(later))
                .await
                .expect("write")
        );
        assert_eq!(
            created().await,
            ferrofin_db::store::opt_datetime_to_db(Some(later))
        );
    }

    /// `BaseItemMetadataFields`: the editor's replace-all write (duplicates
    /// written once, an empty set clearing it), the batch read in field
    /// order with the stored discriminants upstream's enum values, and the
    /// scan's window read carrying the set.
    #[tokio::test]
    async fn locked_fields_round_trip_through_base_item_metadata_fields() {
        use ferrofin_model::entities::MetadataField;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (item, other) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [item, other] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        svc.replace_locked_fields(item, &[8, 0])
            .await
            .expect("first set");
        // An id this server has no name for is stored as sent (upstream's
        // enum carries it) and skipped on read.
        svc.replace_locked_fields(item, &[6, 5, 6, 42])
            .await
            .expect("replaced");
        let stored: Vec<(i64, String)> =
            sql::query_as(r#"SELECT "Id", "ItemId" FROM "BaseItemMetadataFields" ORDER BY "Id""#)
                .fetch_all(db.pool())
                .await
                .expect("rows");
        // `MetadataField.Name = 5`, `Overview = 6` (MetadataField.cs).
        assert_eq!(
            stored,
            vec![
                (5, guid_to_db(item)),
                (6, guid_to_db(item)),
                (42, guid_to_db(item))
            ]
        );

        let map = svc
            .locked_fields_for_items(&[item, other])
            .await
            .expect("read");
        assert_eq!(
            map.get(&item),
            Some(&vec![MetadataField::Name, MetadataField::Overview])
        );
        assert!(!map.contains_key(&other));

        let links = svc
            .scan_stored_links(&[item])
            .await
            .expect("read")
            .expect("supported");
        assert_eq!(
            links[&item].locked_fields,
            vec![MetadataField::Name, MetadataField::Overview]
        );

        // The NFO union adds without deleting: the unnamed 42 survives.
        svc.add_locked_fields(item, &[5, 0]).await.expect("added");
        let ids: Vec<i64> = sql::query_scalar(
            r#"SELECT "Id" FROM "BaseItemMetadataFields" WHERE "ItemId" = ?1 ORDER BY "Id""#,
        )
        .bind(guid_to_db(item))
        .fetch_all(db.pool())
        .await
        .expect("rows");
        assert_eq!(ids, vec![0, 5, 6, 42]);

        svc.replace_locked_fields(item, &[]).await.expect("cleared");
        assert!(
            svc.locked_fields_for_items(&[item])
                .await
                .expect("read")
                .is_empty()
        );
    }

    /// Observe the writes themselves: identical final values alone would miss
    /// a DELETE/INSERT replacement or an unconditional UPDATE.
    async fn image_writes(db: &ferrofin_db::Database) -> Vec<(String, String)> {
        let writes = take_writes(db).await;
        writes
            .into_iter()
            .map(|(event, id)| {
                let (op, _) = event.split_once(' ').expect("an event names its table");
                (op.to_owned(), id.expect("image id"))
            })
            .collect()
    }

    /// The batched image write and read: each item gets its own list, in one
    /// pass, and reads back keyed by item.
    #[tokio::test]
    async fn many_items_images_are_written_and_read_in_one_pass() {
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        use ferrofin_traits::persistence::ItemRepository;

        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let repo = crate::item_repository::FerrofinItemRepository::new(
            db.clone(),
            std::sync::Arc::new(crate::item_type_lookup::ItemTypeLookup::new()),
        );
        let (one, two, bare) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for item in [one, two, bare] {
            seed_item(&db, item, BaseItemKind::LiveTvProgram).await;
        }
        let image = |image_type, path: &str| ItemImageInfo {
            path: path.to_owned(),
            image_type,
            ..ItemImageInfo::default()
        };
        svc.save_items_images(&[
            (
                one,
                vec![
                    image(ImageType::Primary, "http://img/1.png"),
                    image(ImageType::Thumb, "http://img/1t.png"),
                ],
            ),
            (two, vec![image(ImageType::Primary, "http://img/2.png")]),
        ])
        .await
        .expect("write");
        // A later write replaces only that item's list.
        svc.save_items_images(&[(one, vec![image(ImageType::Primary, "http://img/1.png")])])
            .await
            .expect("rewrite");

        let read = repo
            .get_image_infos_batch(&[one, two, bare])
            .await
            .expect("read");
        assert_eq!(read.len(), 2, "an item with no images is absent");
        assert_eq!(read[&one], [image(ImageType::Primary, "http://img/1.png")]);
        assert_eq!(
            read[&two],
            repo.get_image_infos(two).await.expect("one item")
        );
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn image_saves_only_write_changed_rows() {
        use ferrofin_db::entities::base_items::BaseItemImageInfoEntity;
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Person).await;
        record_table_writes(&db, "BaseItemImageInfos", r#"ROW."Id""#).await;
        let primary = ItemImageInfo {
            path: "/metadata/person/primary.jpg".to_owned(),
            image_type: ImageType::Primary,
            // Values beyond the database's precision must not trigger writes
            // each time this identical input is passed back to persistence.
            date_modified: chrono::DateTime::from_timestamp(1_700_000_000, 123_456_789).unwrap(),
            width: 48,
            height: 64,
            blur_hash: Some("hash".to_owned()),
        };
        let backdrop = ItemImageInfo {
            path: "/metadata/person/backdrop.jpg".to_owned(),
            image_type: ImageType::Backdrop,
            ..primary.clone()
        };
        let mut images = vec![primary, backdrop.clone(), backdrop];
        svc.save_item_images(item, &images).await.unwrap();
        assert_eq!(image_writes(&db).await.len(), 3);
        let read = || async {
            sql::query_as::<BaseItemImageInfoEntity>(
                r#"SELECT * FROM "BaseItemImageInfos" WHERE "ItemId" = ?1 ORDER BY "Id""#,
            )
            .bind(guid_to_db(item))
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        let before = read().await;
        let primary_id = before
            .iter()
            .find(|r| r.image_type == 0)
            .unwrap()
            .id
            .clone();
        // Even a reordered list with duplicate paths is the same multiset.
        images.reverse();
        svc.save_item_images(item, &images).await.unwrap();
        let found = image_writes(&db).await;
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(read().await, before);
        images.reverse();

        // Each persisted metadata field independently triggers just one UPDATE,
        // retaining the row id. The backdrop rows are untouched throughout.
        for field in ["width", "height", "blurhash", "mtime"] {
            match field {
                "width" => images[0].width += 1,
                "height" => images[0].height += 1,
                "blurhash" => images[0].blur_hash = None,
                "mtime" => images[0].date_modified += chrono::Duration::seconds(1),
                _ => unreachable!(),
            }
            svc.save_item_images(item, &images).await.unwrap();
            assert_eq!(
                image_writes(&db).await,
                vec![("UPDATE".to_owned(), primary_id.clone())],
                "{field}"
            );
            svc.save_item_images(item, &images).await.unwrap();
            assert!(image_writes(&db).await.is_empty(), "{field} settled");
        }
        // Removing one duplicate removes one row, without replacing its twin.
        images.pop();
        svc.save_item_images(item, &images).await.unwrap();
        let removed = image_writes(&db).await;
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].0, "DELETE");
        assert_ne!(removed[0].1, primary_id);
        let retained = read()
            .await
            .into_iter()
            .find(|r| r.image_type == 2)
            .unwrap();

        // A replacement at a different path removes/inserts that image only.
        images[0].path = "/metadata/person/new-primary.jpg".to_owned();
        svc.save_item_images(item, &images).await.unwrap();
        let replaced = image_writes(&db).await;
        assert_eq!(replaced.len(), 2);
        assert_eq!(replaced[0].0, "INSERT");
        assert_eq!(replaced[1], ("DELETE".to_owned(), primary_id));
        assert!(read().await.contains(&retained));
        // A changed type at the same path also replaces just that entry.
        images[0].image_type = ImageType::Thumb;
        svc.save_item_images(item, &images).await.unwrap();
        assert_eq!(image_writes(&db).await.len(), 2);
        assert!(read().await.contains(&retained));
        svc.save_item_images(item, &[]).await.unwrap();
        assert_eq!(image_writes(&db).await.len(), 2);
        let found = read().await;
        assert!(found.is_empty(), "{found:?}");
        svc.save_item_images(item, &[]).await.unwrap();
        let found = image_writes(&db).await;
        assert!(found.is_empty(), "{found:?}");
    }

    type Images = Vec<ferrofin_traits::options::ItemImageInfo>;

    /// A Primary and two backdrops, dated to the database's precision and
    /// beyond.
    fn three_images() -> Images {
        use ferrofin_model::entities::ImageType::{Backdrop, Primary};
        [
            ("/poster.jpg", Primary),
            ("/b.jpg", Backdrop),
            ("/a.jpg", Backdrop),
        ]
        .map(
            |(path, image_type)| ferrofin_traits::options::ItemImageInfo {
                path: path.to_owned(),
                image_type,
                date_modified: chrono::DateTime::from_timestamp(1_700_000_000, 123_456_789)
                    .unwrap(),
                width: 48,
                height: 64,
                blur_hash: Some("hash".to_owned()),
            },
        )
        .to_vec()
    }

    /// The images of `item` as the providers read them.
    async fn listed_images(svc: &FerrofinItemPersistenceService, item: Uuid) -> Images {
        let mut links = svc.scan_stored_links(&[item]).await.unwrap().unwrap();
        links.remove(&item).map_or_default(|links| links.images)
    }

    /// gl-2262: a list made from the images a caller read is saved while they
    /// are still the stored ones, so an image whose file is gone is dropped.
    /// One difference in any of them, and nothing is written: the caller's
    /// list was made from other images.
    #[rstest::rstest]
    #[case::unchanged(|_: &mut Images| (), true)]
    #[case::path(|read: &mut Images| read[1].path.push('x'), false)]
    #[case::image_type(|read: &mut Images| read[0].image_type = ferrofin_model::entities::ImageType::Thumb, false)]
    #[case::order(|read: &mut Images| read.swap(1, 2), false)]
    #[case::date(|read: &mut Images| read[1].date_modified += chrono::Duration::milliseconds(1), false)]
    #[case::width(|read: &mut Images| read[1].width += 1, false)]
    #[case::height(|read: &mut Images| read[1].height += 1, false)]
    #[case::hash(|read: &mut Images| read[1].blur_hash = None, false)]
    #[case::one_was_added(|read: &mut Images| drop(read.pop()), false)]
    #[case::one_was_deleted(|read: &mut Images| read.push(read[2].clone()), false)]
    #[case::all_were_added(Vec::clear, false)]
    #[tokio::test]
    async fn images_are_saved_only_over_the_ones_they_were_made_from(
        #[case] differ: fn(&mut Images),
        #[case] saved: bool,
    ) {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        svc.save_item_images(item, &three_images()).await.unwrap();
        let stored = listed_images(&svc, item).await;
        assert_eq!(stored.len(), 3);

        let mut read = stored.clone();
        differ(&mut read);
        let without_a_backdrop = &stored[..2];
        assert_eq!(
            svc.save_item_images_if_unchanged(item, &read, without_a_backdrop)
                .await
                .unwrap(),
            saved
        );
        let left = if saved {
            without_a_backdrop
        } else {
            &stored[..]
        };
        assert_eq!(listed_images(&svc, item).await, left);
    }

    /// Rows as an adopted database can hold them, a `%MetadataPath%` path, no
    /// date, no blurhash and the same image twice, are the ones that were read
    /// too, so an adopted item's gone images are dropped.
    #[tokio::test]
    async fn an_adopted_items_images_match_the_ones_read() {
        let db = test_db().await;
        let root = tempfile::tempdir().expect("tempdir");
        let svc = FerrofinItemPersistenceService::new(db.clone()).with_virtual_paths(
            crate::virtual_paths::VirtualPathExpander::from_paths(crate::app_paths::test_paths(
                root.path(),
            )),
        );
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        for _ in 0..2 {
            let token = "%MetadataPath%/library/ab/poster.jpg";
            super::seed_primary_image(&db, Uuid::new_v4(), item, token).await;
        }
        sql::query(r#"UPDATE "BaseItemImageInfos" SET "DateModified" = NULL"#)
            .execute(db.writer())
            .await
            .unwrap();
        let read = listed_images(&svc, item).await;
        assert_eq!(read.len(), 2);
        assert!(
            svc.save_item_images_if_unchanged(item, &read, &[])
                .await
                .unwrap()
        );
        assert_eq!(listed_images(&svc, item).await, []);
    }

    /// The images are compared once the write lock is held, so one another
    /// process stores while the save waits for it counts. A deferred
    /// transaction compared before the commit.
    #[tokio::test]
    async fn an_image_another_process_stores_first_is_not_deleted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // A file database opened twice: two processes' connections.
        let file = tmp.path().join("images.db");
        let db = ferrofin_db::test_support::file_db(&file).await;
        let other = ferrofin_db::test_support::file_db(&file).await;
        let svc = std::sync::Arc::new(FerrofinItemPersistenceService::new(db.clone()));
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        svc.save_item_images(item, &three_images()[..1])
            .await
            .unwrap();
        let read = listed_images(&svc, item).await;

        let mut held = other
            .writer()
            .begin_write()
            .await
            .expect("the other process writes");
        super::write_item_images(&mut held, item, &three_images(), &svc.virtual_paths)
            .await
            .expect("the new images");
        let drop_all = tokio::spawn({
            let svc = std::sync::Arc::clone(&svc);
            async move { svc.save_item_images_if_unchanged(item, &read, &[]).await }
        });
        // Long enough for a deferred save to read before the commit.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !drop_all.is_finished(),
            "the save went on while another process held the write lock"
        );
        held.commit().await.expect("commit");
        let saved = tokio::time::timeout(std::time::Duration::from_secs(20), drop_all)
            .await
            .expect("the save finishes")
            .expect("join")
            .expect("the save waits for the other write");
        assert!(!saved);
        assert_eq!(listed_images(&svc, item).await.len(), 3);
    }

    /// The images a save adds list in the order it was given them, after
    /// the ones it keeps: every reader orders an item's images by type, then
    /// `rowid`.
    #[tokio::test]
    async fn added_images_list_in_the_order_saved() {
        use ferrofin_model::entities::ImageType;
        use ferrofin_traits::options::ItemImageInfo;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let backdrop = |path: &str| ItemImageInfo {
            path: path.to_owned(),
            image_type: ImageType::Backdrop,
            date_modified: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
            width: 0,
            height: 0,
            blur_hash: None,
        };
        let item = Uuid::from_u128(0x5100);
        seed_item(&db, item, BaseItemKind::Movie).await;
        let listed = || async {
            sql::query_scalar::<String>(
                r#"SELECT "Path" FROM "BaseItemImageInfos" WHERE "ItemId" = ?1
                   ORDER BY "ImageType", rowid"#,
            )
            .bind(guid_to_db(item))
            .fetch_all(db.pool())
            .await
            .unwrap()
        };
        let mut paths = vec!["/d.jpg", "/a.jpg", "/c.jpg", "/b.jpg"];
        let mut images: Vec<ItemImageInfo> = paths.iter().map(|p| backdrop(p)).collect();
        svc.save_item_images(item, &images).await.unwrap();
        assert_eq!(listed().await, paths);
        // A changed image updates its own row and keeps its index.
        images[1].width = 99;
        svc.save_item_images(item, &images).await.unwrap();
        assert_eq!(listed().await, paths);
        // An appended backdrop takes the next index; the others keep theirs.
        images.push(backdrop("/e.jpg"));
        svc.save_item_images(item, &images).await.unwrap();
        paths.push("/e.jpg");
        assert_eq!(listed().await, paths);
    }

    /// `set_ancestors` replaces the closure with the ancestors given, written
    /// in one statement (gl-1084): none clears it, a repeated ancestor is
    /// stored once, and a rewrite drops the ancestors no longer given.
    #[rstest::rstest]
    #[case::none(&[], &[])]
    #[case::one(&[0], &[0])]
    #[case::several(&[0, 1, 2], &[0, 1, 2])]
    #[case::repeated(&[1, 0, 1], &[0, 1])]
    #[tokio::test]
    async fn set_ancestors_writes_the_closure_it_is_given(
        #[case] given: &[usize],
        #[case] stored: &[usize],
    ) {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        let parents: Vec<Uuid> = Vec::from_fn(3, |_| Uuid::new_v4());
        for id in std::iter::once(item).chain(parents.iter().copied()) {
            seed_item(&db, id, BaseItemKind::Folder).await;
        }
        // A closure from an earlier save, which the rewrite replaces.
        svc.set_ancestors(item, &parents[2..])
            .await
            .expect("earlier closure");
        let given: Vec<Uuid> = given.iter().map(|&i| parents[i]).collect();
        svc.set_ancestors(item, &given).await.expect("ancestors");
        let mut read: Vec<String> =
            sql::query_scalar(r#"SELECT "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1"#)
                .bind(guid_to_db(item))
                .fetch_all(db.pool())
                .await
                .expect("closure");
        read.sort();
        let mut want: Vec<String> = stored.iter().map(|&i| guid_to_db(parents[i])).collect();
        want.sort();
        assert_eq!(read, want);
    }

    /// `set_parent_ancestors` makes an item's ancestors its whole parent chain
    /// (gl-1638): the missing rows added, a stale one removed, an item with no
    /// parent left with none, and a parent with no row skipped. An item not
    /// named keeps its rows, even one its chain does not hold.
    #[tokio::test]
    async fn set_parent_ancestors_writes_the_parent_chain() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let [root, folder, item, orphan, stale, dangling] = [(); 6].map(|()| Uuid::new_v4());
        let row = |id: Uuid, parent: Option<Uuid>| super::BaseItemEntity {
            id: guid_to_db(id),
            type_: "MediaBrowser.Controller.Entities.Folder".to_owned(),
            parent_id: parent.map(guid_to_db),
            is_folder: true,
            ..super::BaseItemEntity::default()
        };
        for (id, parent) in [
            (root, None),
            (stale, None),
            (folder, Some(root)),
            (item, Some(folder)),
            (orphan, None),
            (dangling, None),
        ] {
            svc.save_items(&[row(id, parent)]).await.expect("row");
        }
        svc.set_ancestors(item, &[folder, stale])
            .await
            .expect("earlier");
        svc.set_ancestors(orphan, &[stale]).await.expect("earlier");
        svc.set_ancestors(folder, &[stale]).await.expect("unnamed");

        // A parent row gone with foreign keys off, as an adopted database can
        // hold: its link would fail the key, so it is skipped.
        ferrofin_db::test_support::writes::check_foreign_keys(&db, false).await;
        sql::query(r#"UPDATE "BaseItems" SET "ParentId" = ?1 WHERE "Id" = ?2"#)
            .bind(guid_to_db(Uuid::new_v4()))
            .bind(guid_to_db(dangling))
            .execute(db.writer())
            .await
            .expect("dangling parent");
        ferrofin_db::test_support::writes::check_foreign_keys(&db, true).await;

        svc.set_parent_ancestors(&[item, orphan, dangling])
            .await
            .expect("ancestors");
        let read = |id: Uuid| {
            sql::query_scalar::<String>(
                r#"SELECT "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1 ORDER BY 1"#,
            )
            .bind(guid_to_db(id))
            .fetch_all(db.pool())
        };
        let mut want = vec![guid_to_db(root), guid_to_db(folder)];
        want.sort();
        assert_eq!(read(item).await.expect("item"), want);
        assert_eq!(read(orphan).await.expect("orphan"), Vec::<String>::new());
        assert_eq!(
            read(dangling).await.expect("dangling"),
            Vec::<String>::new()
        );
        assert_eq!(read(folder).await.expect("folder"), vec![guid_to_db(stale)]);
    }

    #[tokio::test]
    async fn scan_stored_links_reads_images_ancestors_and_external_streams() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (parent, item, bare) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [parent, item, bare] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        svc.set_ancestors(item, &[parent]).await.expect("ancestors");
        let poster = ferrofin_traits::options::ItemImageInfo {
            path: "/media/poster.jpg".into(),
            image_type: ferrofin_model::entities::ImageType::Primary,
            date_modified: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            width: 10,
            height: 20,
            blur_hash: Some("hash".into()),
        };
        svc.save_item_images(item, std::slice::from_ref(&poster))
            .await
            .expect("images");
        let streams: Vec<ferrofin_db::entities::base_items::MediaStreamInfoEntity> = [
            (0, 2, true, Some("/media/movie.eng.srt")),
            (1, 0, true, Some("/media/movie.fra.mka")),
            (2, 1, false, Some("/media/movie.mkv")),
            (3, 2, true, None),
        ]
        .into_iter()
        .map(|(stream_index, stream_type, is_external, path)| {
            ferrofin_db::entities::base_items::MediaStreamInfoEntity {
                item_id: guid_to_db(item),
                stream_index,
                stream_type,
                is_external,
                path: path.map(str::to_owned),
                ..Default::default()
            }
        })
        .collect();
        {
            use ferrofin_traits::persistence::MediaStreamRepository as _;
            crate::media_stream_repository::FerrofinMediaStreamRepository::new(db.clone())
                .save_media_streams(item, &streams)
                .await
                .expect("streams");
        }

        let links = svc
            .scan_stored_links(&[item, bare])
            .await
            .expect("read")
            .expect("supported");
        let got = links.get(&item).expect("item links");
        assert_eq!(got.images, vec![poster]);
        assert_eq!(got.ancestors, vec![parent]);
        assert_eq!(
            got.external_subtitles,
            vec!["/media/movie.eng.srt".to_owned()]
        );
        assert_eq!(got.external_audio, vec!["/media/movie.fra.mka".to_owned()]);
        assert!(
            !links.contains_key(&bare),
            "an item with no rows reads as no entry"
        );
    }

    /// A saved series (season) pushes its stored name onto children the scan
    /// does not save; a locked parent's stored name wins over the incoming
    /// one. Editor saves push nothing (the editor has its own cascade).
    #[tokio::test]
    async fn a_saved_parent_pushes_its_stored_name_to_its_children() {
        use ferrofin_db::entities::base_items::BaseItemEntity;
        use ferrofin_db::store::guid_to_db;
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (series, season, episode) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let row = |id: Uuid, kind: &str, name: &str| BaseItemEntity {
            id: guid_to_db(id),
            type_: format!("MediaBrowser.Controller.Entities.TV.{kind}"),
            name: Some(name.to_owned()),
            series_id: (kind != "Series").then(|| guid_to_db(series)),
            season_id: (kind == "Episode").then(|| guid_to_db(season)),
            series_name: (kind != "Series").then(|| "Show 2026".to_owned()),
            season_name: (kind == "Episode").then(|| "Season 1".to_owned()),
            ..BaseItemEntity::default()
        };
        svc.save_items(&[
            row(series, "Series", "Show 2026"),
            row(season, "Season", "Season 1"),
            row(episode, "Episode", "Pilot"),
        ])
        .await
        .expect("seed");
        let names = |id: Uuid| {
            let db = db.clone();
            async move {
                sql::query_as::<(Option<String>, Option<String>, Option<String>)>(
                    r#"SELECT "SeriesName", "SeasonName", "DateLastSaved" FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row")
            }
        };
        let saved_before = names(episode).await.2;

        // An editor save of the series pushes nothing.
        svc.save_items(&[row(series, "Series", "Edited")])
            .await
            .expect("editor save");
        assert_eq!(names(episode).await.0.as_deref(), Some("Show 2026"));

        // A provider renames the series: its season and episode follow.
        svc.save_scanned_items(&[row(series, "Series", "Show")])
            .await
            .expect("rename");
        assert_eq!(names(season).await.0.as_deref(), Some("Show"));
        let (series_name, _, saved) = names(episode).await;
        assert_eq!(series_name.as_deref(), Some("Show"));
        assert_ne!(
            saved, saved_before,
            "the pushed rename stamps DateLastSaved"
        );

        // A renamed season pushes onto its episodes.
        svc.save_scanned_items(&[row(season, "Season", "Specials")])
            .await
            .expect("season rename");
        assert_eq!(names(episode).await.1.as_deref(), Some("Specials"));

        // A locked series keeps its stored name, and pushes that one.
        sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Id" = ?1"#)
            .bind(guid_to_db(series))
            .execute(db.writer())
            .await
            .expect("lock");
        svc.save_scanned_items(&[row(series, "Series", "Incoming")])
            .await
            .expect("locked save");
        assert_eq!(names(episode).await.0.as_deref(), Some("Show"));

        if ferrofin_db::test_support::is_sqlite(&db) {
            // Both pushes stay on their parent-id index.
            for (sql, index) in [
                (super::CHILD_SERIES_NAME_SQL, "IX_BaseItems_SeriesId"),
                (super::CHILD_SEASON_NAME_SQL, "IX_BaseItems_SeasonId"),
            ] {
                let plan = query_plan(&db, sql, 2).await;
                assert!(
                    plan.iter().any(|detail| detail.contains(index)),
                    "{sql}: {plan:?}"
                );
            }
        }
    }

    // One test for the whole scan statement: its guards are derived from one
    // text substitution, so they are asserted together.
    #[allow(clippy::too_many_lines, clippy::items_after_statements)]
    #[tokio::test]
    async fn scan_upsert_preserves_unowned_columns() {
        // Guard the text-substitution derivation of the scan SQL: if the base
        // UPSERT_SQL text drifts, the replacements silently no-op and this
        // catches it before the behavioral asserts do.
        let sql = super::scan_upsert_sql();
        assert!(sql.contains(r#"coalesce("DateCreated", excluded."DateCreated")"#));
        // The re-dating variant differs in that one clause only.
        let redated = super::scan_upsert_date_created_sql();
        assert!(
            redated.contains(r#""DateCreated" = coalesce(excluded."DateCreated", "DateCreated")"#)
        );
        assert_eq!(
            redated.replace(
                r#""DateCreated" = coalesce(excluded."DateCreated", "DateCreated")"#,
                r#""DateCreated" = coalesce("DateCreated", excluded."DateCreated")"#,
            ),
            sql
        );
        assert!(!sql.contains(r#""PrimaryVersionId" = excluded."PrimaryVersionId""#));
        assert!(sql.contains(r#""IsLocked" = max("IsLocked", excluded."IsLocked")"#));
        for col in super::SCAN_NEVER_CLEARED_COLUMNS {
            assert!(
                sql.contains(&format!(r#"coalesce(excluded."{col}", "{col}")"#)),
                "never-cleared guard missing for column {col}"
            );
        }
        // …but a directory's `DateModified` follows the save (D2), and a
        // path-less item's.
        assert!(sql.contains(
            r#""DateModified" = CASE WHEN ?74 THEN excluded."DateModified" ELSE coalesce(excluded."DateModified", "DateModified") END"#
        ));
        for stmt in [sql, super::UPSERT_SQL] {
            assert!(
                stmt.contains(r#""DateLastSaved" = ?73"#),
                "an update stamps DateLastSaved"
            );
        }
        for col in super::LOCKED_PRESERVED_COLUMNS {
            let kept = if super::LOCKED_FILLABLE_COLUMNS.contains(col) {
                format!(r#""IsLocked" = 1 AND nullif(CAST("{col}" AS TEXT), '') IS NOT NULL"#)
            } else {
                r#""IsLocked" = 1"#.to_owned()
            };
            let kept = if ["Name", "CleanName", "SortName"].contains(col) {
                format!(
                    r#"({kept}) AND (excluded."OwnerId" IS NULL OR excluded."ExtraType" IS NULL)"#
                )
            } else {
                kept
            };
            let locked_value = if *col == "Data" {
                super::locked_data_sql().to_owned()
            } else {
                format!(r#""{col}""#)
            };
            assert!(
                sql.contains(&format!(
                    r#""{col}" = CASE WHEN {kept} THEN {locked_value} ELSE"#
                )),
                "locked guard missing for column {col}"
            );
        }

        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let id = Uuid::new_v4();
        let first_import = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        // A merged alternate version: full save sets the link + import date.
        let mut item = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Episode)
                .unwrap()
                .to_owned(),
            name: Some("S01E01".into()),
            primary_version_id: Some("PRIMARY-ID".into()),
            date_created: Some(first_import),
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&item))
            .await
            .expect("full save");

        // The next scan re-saves the same row rebuilt from disk: link gone,
        // DateCreated re-stamped to scan time.
        item.primary_version_id = None;
        item.date_created = Some(chrono::Utc::now());
        item.name = Some("S01E01 rescanned".into());
        svc.save_scanned_items(std::slice::from_ref(&item))
            .await
            .expect("scan save");

        let (name, pvid, created): (Option<String>, Option<String>, Option<String>) =
            sql::query_as(
                r#"SELECT "Name", "PrimaryVersionId", "DateCreated"
                   FROM "BaseItems" WHERE "Id" = ?1"#,
            )
            .bind(ferrofin_db::store::guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("row");
        assert_eq!(name.as_deref(), Some("S01E01 rescanned"), "scan owns Name");
        assert_eq!(pvid.as_deref(), Some("PRIMARY-ID"), "merge link survives");
        assert_eq!(
            created,
            ferrofin_db::store::opt_datetime_to_db(Some(first_import)),
            "first-import DateCreated survives"
        );

        // A file re-dated by `BeforeSaveInternal` writes its DateCreated,
        // the merge link still kept; a NULL one keeps the stored date.
        let created_at = async || -> Option<String> {
            sql::query_scalar(r#"SELECT "DateCreated" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row")
        };
        let born = chrono::DateTime::parse_from_rfc3339("2025-06-07T08:09:10Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        item.date_created = Some(born);
        svc.save_scanned_items_with_date_created(std::slice::from_ref(&item))
            .await
            .expect("re-dating save");
        assert_eq!(
            created_at().await,
            ferrofin_db::store::opt_datetime_to_db(Some(born))
        );
        item.date_created = None;
        svc.save_scanned_items_with_date_created(std::slice::from_ref(&item))
            .await
            .expect("re-dating save");
        assert_eq!(
            created_at().await,
            ferrofin_db::store::opt_datetime_to_db(Some(born)),
            "a NULL never clears it"
        );
        let pvid: Option<String> =
            sql::query_scalar(r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(pvid.as_deref(), Some("PRIMARY-ID"), "merge link survives");

        // Split/unmerge still clears the link through the full save.
        svc.save_items(std::slice::from_ref(&item))
            .await
            .expect("full re-save");
        let pvid: Option<String> =
            sql::query_scalar(r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(pvid, None, "full save still clears the merge link");

        // ── The dates and `Data` (scan plan, Phase 3) ────────────────────
        type Dates = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
        );
        let read = async |id: Uuid| -> Dates {
            sql::query_as(
                r#"SELECT "DateLastSaved", "DateLastRefreshed", "DateLastMediaAdded",
                          "DateModified", "Size", "Data"
                   FROM "BaseItems" WHERE "Id" = ?1"#,
            )
            .bind(ferrofin_db::store::guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("row")
        };
        // A brand-new row keeps a NULL `DateLastSaved` (`CreateItems` never
        // stamps it) — whichever save path inserts it.
        let fresh = Uuid::new_v4();
        let mut row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(fresh),
            path: Some("/media/fresh.mkv".to_owned()),
            ..item.clone()
        };
        svc.save_scanned_items(std::slice::from_ref(&row))
            .await
            .expect("scan insert");
        assert_eq!(
            read(fresh).await.0,
            None,
            "an insert leaves DateLastSaved NULL"
        );

        // A provider pass stamps the refresh date; the folder pass the media
        // date; the save its stat. Every update stamps `DateLastSaved`.
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let trailers = r#"{"RemoteTrailers":[{"Url":"https://youtu.be/x"}]}"#;
        row.date_last_refreshed = Some(at("2026-02-01T00:00:00Z"));
        row.date_last_media_added = Some(at("2026-03-01T00:00:00Z"));
        row.date_modified = Some(at("2026-04-01T00:00:00Z"));
        row.size = Some(1234);
        row.data = Some(trailers.into());
        let before = ferrofin_db::store::datetime_to_db(chrono::Utc::now());
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("full update");
        let saved = read(fresh).await;
        let stamped = saved.0.clone().expect("an update stamps DateLastSaved");
        assert!(stamped >= before, "{stamped} is the save time");

        // A scan save of a row it could not read carries none of them: the
        // scan must still never clear them, and it re-stamps the save time.
        let scanned = ferrofin_db::entities::base_items::BaseItemEntity {
            date_last_refreshed: None,
            date_last_media_added: None,
            date_last_saved: None,
            date_modified: None,
            size: None,
            data: Some(r#"{"VideoType":"VideoFile"}"#.into()),
            ..row.clone()
        };
        svc.save_scanned_items(std::slice::from_ref(&scanned))
            .await
            .expect("scan update");
        let after = read(fresh).await;
        assert!(
            after.0.clone().expect("stamped") >= stamped,
            "re-stamped on the scan save"
        );
        assert_eq!(after.1, saved.1, "DateLastRefreshed survives the scan");
        assert_eq!(after.2, saved.2, "DateLastMediaAdded survives the scan");
        assert_eq!(after.3, saved.3, "DateModified survives an un-stat'ed save");
        assert_eq!(after.4, Some(1234), "Size survives an un-stat'ed save");
        assert_eq!(
            after.5.as_deref(),
            Some(r#"{"VideoType":"VideoFile"}"#),
            "an unlocked row takes the scan's (merged) Data"
        );

        // A locked row keeps its `Data` blob — trailers, series status… —
        // and takes only the resolver's `VideoType` (`UpdateFromResolvedItem`).
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("restore trailers");
        sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(fresh))
            .execute(db.writer())
            .await
            .expect("lock");
        svc.save_scanned_items(std::slice::from_ref(&scanned))
            .await
            .expect("locked scan update");
        assert_eq!(
            read(fresh).await.5.as_deref(),
            Some(r#"{"RemoteTrailers":[{"Url":"https://youtu.be/x"}],"VideoType":"VideoFile"}"#),
            "a locked row's Data survives the scan but for its VideoType"
        );
    }

    /// A locked row's `Data` on a scan save (`locked_data_sql`): only the
    /// resolver's video fields are set in it (`Video.UpdateFromResolvedItem`,
    /// `Video.cs:500-526`, whatever the lock) — its `VideoType`, and its
    /// `AdditionalParts`/`LocalAlternateVersions` the incoming blob carries
    /// when they differ as ordinal sequences, a stored list absent or `null`
    /// being `[]` (one the incoming blob does not carry stays) — and the
    /// probe's keys (`PROBE_OWNED_KEYS`, the pre-refresh probe's, a TS video's
    /// `Timestamp` among them) the incoming blob carries, a `null` being
    /// absent but a `Timestamp`'s, which is kept (gl-2040), and `LyricFiles`
    /// absent when it does not carry them; every
    /// other key keeps its value and its place, though `json_patch`
    /// re-renders the document minified. A blob that is not a JSON object,
    /// video fields in an incoming blob with no `VideoType` (no `Video`), or
    /// one that already matches leave the stored text as it is.
    /// `scan_save_changes_row` agrees with the SQL in every case here (a value
    /// that differs only by a JSON escape it does not: `locked_data_sql`).
    #[rstest::rstest]
    #[case::replaced(
        Some(r#"{"VideoType":"Dvd", "RemoteTrailers":[{"Url":"u"}],"IsoType":"Dvd"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","RemoteTrailers":[{"Url":"u"}],"IsoType":"Dvd"}"#)
    )]
    #[case::added(
        Some(r#"{"Status":"Ended"}"#),
        Some(r#"{"VideoType":"Iso","IsoType":"BluRay"}"#),
        Some(r#"{"Status":"Ended","VideoType":"Iso"}"#)
    )]
    #[case::null_blob(
        None,
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#)
    )]
    #[case::empty_blob(
        Some(""),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#)
    )]
    #[case::same(
        Some(r#"{"VideoType":"VideoFile", "Status":"Ended"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile", "Status":"Ended"}"#)
    )]
    #[case::no_video_type(
        Some(r#"{"VideoType":"Dvd"}"#),
        Some(r#"{"RemoteTrailers":[]}"#),
        Some(r#"{"VideoType":"Dvd"}"#)
    )]
    #[case::no_incoming_blob(Some(r#"{"VideoType":"Dvd"}"#), None, Some(r#"{"VideoType":"Dvd"}"#))]
    #[case::malformed(
        Some("not json"),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some("not json")
    )]
    #[case::array(Some("[1,2]"), Some(r#"{"VideoType":"VideoFile"}"#), Some("[1,2]"))]
    #[case::malformed_incoming(
        Some(r#"{"VideoType":"Dvd"}"#),
        Some("{"),
        Some(r#"{"VideoType":"Dvd"}"#)
    )]
    #[case::lists_added(
        Some(r#"{"VideoType":"VideoFile", "Status":"Ended"}"#),
        Some(
            r#"{"VideoType":"VideoFile","AdditionalParts":["/m/b.mkv"],"LocalAlternateVersions":["/m/x.mkv"]}"#
        ),
        Some(
            r#"{"VideoType":"VideoFile","Status":"Ended","AdditionalParts":["/m/b.mkv"],"LocalAlternateVersions":["/m/x.mkv"]}"#
        )
    )]
    #[case::absent_list_is_empty(
        Some(r#"{"VideoType":"VideoFile", "Status":"Ended"}"#),
        Some(r#"{"VideoType":"VideoFile","AdditionalParts":[]}"#),
        Some(r#"{"VideoType":"VideoFile", "Status":"Ended"}"#)
    )]
    #[case::empty_list_is_absent(
        Some(r#"{"AdditionalParts":[], "VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"AdditionalParts":[], "VideoType":"VideoFile"}"#)
    )]
    #[case::null_list_is_empty(
        Some(r#"{"LocalAlternateVersions":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":[]}"#),
        Some(r#"{"LocalAlternateVersions":null,"VideoType":"VideoFile"}"#)
    )]
    #[case::same_list(
        Some(r#"{"AdditionalParts": ["/m/b.mkv"], "VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","AdditionalParts":["/m/b.mkv"]}"#),
        Some(r#"{"AdditionalParts": ["/m/b.mkv"], "VideoType":"VideoFile"}"#)
    )]
    #[case::list_reordered(
        Some(r#"{"AdditionalParts":["/m/c.mkv","/m/b.mkv"], "Status":"Ended","VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","AdditionalParts":["/m/b.mkv","/m/c.mkv"]}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv","/m/c.mkv"],"Status":"Ended","VideoType":"VideoFile"}"#)
    )]
    #[case::list_ordinal_case(
        Some(r#"{"LocalAlternateVersions":["/m/Heat - 4K.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":["/m/heat - 4k.mkv"]}"#),
        Some(r#"{"LocalAlternateVersions":["/m/heat - 4k.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::list_gone(
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":[]}"#),
        Some(r#"{"LocalAlternateVersions":[],"VideoType":"VideoFile"}"#)
    )]
    #[case::list_not_resolved(
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"], "VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"LocalAlternateVersions":["/m/x.mkv"], "VideoType":"VideoFile"}"#)
    )]
    #[case::list_not_resolved_video_type_moves(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"Dvd"}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":[]}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#)
    )]
    #[case::resolved_null_list_is_empty(
        Some(r#"{"AdditionalParts":["/m/b.mkv"],"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","AdditionalParts":null}"#),
        Some(r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#)
    )]
    #[case::list_not_an_array(
        Some(r#"{"AdditionalParts":"x","VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile","AdditionalParts":[]}"#),
        Some(r#"{"AdditionalParts":[],"VideoType":"VideoFile"}"#)
    )]
    #[case::list_without_video_type(
        Some(r#"{"AdditionalParts":["/m/b.mkv"]}"#),
        Some(r#"{"AdditionalParts":[]}"#),
        Some(r#"{"AdditionalParts":["/m/b.mkv"]}"#)
    )]
    #[case::video_type_and_list(
        Some(r#"{"VideoType":"Dvd"}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":["/m/x.mkv"]}"#),
        Some(r#"{"VideoType":"VideoFile","LocalAlternateVersions":["/m/x.mkv"]}"#)
    )]
    #[case::probe_keys_follow_the_file(
        Some(
            r#"{"Container":"avi","DefaultVideoStreamIndex":2,"HasSubtitles":true,"RemoteTrailers":[{"Url":"u"}],"VideoType":"VideoFile"}"#
        ),
        Some(
            r#"{"Container":"matroska","DefaultVideoStreamIndex":0,"HasSubtitles":false,"RemoteTrailers":[],"VideoType":"VideoFile"}"#
        ),
        Some(
            r#"{"Container":"matroska","DefaultVideoStreamIndex":0,"HasSubtitles":false,"RemoteTrailers":[{"Url":"u"}],"VideoType":"VideoFile"}"#
        )
    )]
    #[case::probe_keys_without_a_video_type(
        Some(r#"{"Container":"mp3","LyricFiles":["/m/a.lrc"],"Status":"Ended"}"#),
        Some(r#"{"Container":"flac"}"#),
        Some(r#"{"Container":"flac","Status":"Ended"}"#)
    )]
    #[case::probe_key_added(
        Some(r#"{"Status":"Ended"}"#),
        Some(r#"{"HasSubtitles":false,"LyricFiles":["/m/a.lrc"]}"#),
        Some(r#"{"Status":"Ended","HasSubtitles":false,"LyricFiles":["/m/a.lrc"]}"#)
    )]
    #[case::probe_null_is_absent(
        Some(r#"{"DefaultVideoStreamIndex":0,"VideoType":"VideoFile"}"#),
        Some(r#"{"DefaultVideoStreamIndex":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#)
    )]
    #[case::probe_null_and_absent_match(
        Some(r#"{"DefaultVideoStreamIndex":null, "VideoType":"VideoFile"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"DefaultVideoStreamIndex":null, "VideoType":"VideoFile"}"#)
    )]
    #[case::probe_keys_same(
        Some(r#"{"HasSubtitles":true, "Container":"mkv","ShortcutPath":"http://a/1"}"#),
        Some(r#"{"Container":"mkv","HasSubtitles":true,"ShortcutPath":"http://a/1"}"#),
        Some(r#"{"HasSubtitles":true, "Container":"mkv","ShortcutPath":"http://a/1"}"#)
    )]
    #[case::shortcut_path_follows(
        Some(r#"{"IsShortcut":true,"ShortcutPath":"http://a/1"}"#),
        Some(r#"{"IsShortcut":true,"ShortcutPath":"http://a/2"}"#),
        Some(r#"{"IsShortcut":true,"ShortcutPath":"http://a/2"}"#)
    )]
    #[case::probe_keys_not_carried_stay(
        Some(
            r#"{"Container":"mkv","DefaultVideoStreamIndex":1,"HasSubtitles":true,"ShortcutPath":"http://a/1","VideoType":"VideoFile"}"#
        ),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(
            r#"{"Container":"mkv","DefaultVideoStreamIndex":1,"HasSubtitles":true,"ShortcutPath":"http://a/1","VideoType":"VideoFile"}"#
        )
    )]
    #[case::probe_key_over_no_blob(
        None,
        Some(r#"{"HasSubtitles":true}"#),
        Some(r#"{"HasSubtitles":true}"#)
    )]
    #[case::probe_keys_in_no_object(
        Some(r#"{"HasSubtitles":true}"#),
        Some(r#"[{"HasSubtitles":false}]"#),
        Some(r#"{"HasSubtitles":true}"#)
    )]
    #[case::probe_keys_with_the_video_fields(
        Some(r#"{"VideoType":"Dvd","HasSubtitles":true,"Status":"Ended"}"#),
        Some(r#"{"VideoType":"VideoFile","HasSubtitles":false}"#),
        Some(r#"{"VideoType":"VideoFile","HasSubtitles":false,"Status":"Ended"}"#)
    )]
    #[case::timestamp_follows_the_file(
        Some(r#"{"Timestamp":"Zero","VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":"Valid","VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":"Valid","VideoType":"VideoFile"}"#)
    )]
    #[case::unread_timestamp_is_kept_null(
        Some(r#"{"Timestamp":"Valid","VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":null,"VideoType":"VideoFile"}"#)
    )]
    #[case::unread_timestamp_marks_a_row_without_one(
        Some(r#"{"VideoType":"VideoFile", "Container":"ts"}"#),
        Some(r#"{"Timestamp":null,"VideoType":"VideoFile","Container":"ts"}"#),
        Some(r#"{"VideoType":"VideoFile","Container":"ts","Timestamp":null}"#)
    )]
    #[case::timestamp_null_and_null_match(
        Some(r#"{"Timestamp":null, "VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":null,"VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":null, "VideoType":"VideoFile"}"#)
    )]
    #[case::timestamp_not_carried_stays_null(
        Some(r#"{"Timestamp":null,"VideoType":"Dvd"}"#),
        Some(r#"{"VideoType":"VideoFile"}"#),
        Some(r#"{"Timestamp":null,"VideoType":"VideoFile"}"#)
    )]
    #[tokio::test]
    async fn a_locked_rows_data_takes_only_the_resolvers_and_the_probes_fields(
        #[case] stored: Option<&str>,
        #[case] incoming: Option<&str>,
        #[case] expected: Option<&str>,
    ) {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let id = Uuid::new_v4();
        let row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .unwrap()
                .to_owned(),
            name: Some("Heat".into()),
            is_locked: true,
            data: stored.map(str::to_owned),
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("seed");
        let row = sql::query_as::<ferrofin_db::entities::base_items::BaseItemEntity>(
            r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(ferrofin_db::store::guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("stored row");
        let scanned = ferrofin_db::entities::base_items::BaseItemEntity {
            data: incoming.map(str::to_owned),
            ..row.clone()
        };
        assert_eq!(
            super::scan_save_changes_row(&scanned, &row, false),
            expected != row.data.as_deref(),
            "the change rule agrees with the SQL"
        );
        svc.save_scanned_items(std::slice::from_ref(&scanned))
            .await
            .expect("scan save");
        let data: Option<String> =
            sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(data.as_deref(), expected);
    }

    /// A locked owned row's name on a scan save: an extra's follows the
    /// planner (`FindExtras` names it), a stacked part's or a local
    /// alternate's — owned, no `ExtraType` — is kept like any locked row's.
    #[rstest::rstest]
    #[case::extra(Some(2), "Deleted Scenes")]
    #[case::part(None, "Heat (Part Two)")]
    #[tokio::test]
    async fn a_locked_owned_rows_name_follows_the_planner_only_for_an_extra(
        #[case] extra_type: Option<i32>,
        #[case] expected: &str,
    ) {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (id, owner) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, owner, BaseItemKind::Movie).await;
        let row = ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Video).unwrap().to_owned(),
            name: Some("Heat (Part Two)".into()),
            owner_id: Some(guid_to_db(owner)),
            extra_type,
            is_locked: true,
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&row))
            .await
            .expect("seed");
        let stored = sql::query_as::<ferrofin_db::entities::base_items::BaseItemEntity>(
            r#"SELECT * FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("stored row");
        let scanned = ferrofin_db::entities::base_items::BaseItemEntity {
            name: Some("Deleted Scenes".into()),
            ..stored.clone()
        };
        assert_eq!(
            super::scan_save_changes_row(&scanned, &stored, false),
            extra_type.is_some(),
            "the change rule agrees with the SQL"
        );
        svc.save_scanned_items(std::slice::from_ref(&scanned))
            .await
            .expect("scan save");
        let name: Option<String> =
            sql::query_scalar(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(name.as_deref(), Some(expected));
    }

    // Merge/split write their link through set_primary_version_id, which must
    // touch ONLY that column: the callers hold rows loaded earlier, and a
    // full-row write would revert concurrent scan/refresh/edit writes to the
    // load-time values.
    #[tokio::test]
    async fn set_primary_version_id_leaves_other_columns_alone() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (id, primary) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, id, BaseItemKind::Episode).await;
        // The primary must exist: the link row's ParentId is a foreign key.
        seed_item(&db, primary, BaseItemKind::Episode).await;
        // A concurrent writer's change, landed after any caller loaded the row.
        sql::query(
            r#"UPDATE "BaseItems" SET "Name" = 'fresh title', "RunTimeTicks" = 42 WHERE "Id" = ?1"#,
        )
        .bind(ferrofin_db::store::guid_to_db(id))
        .execute(db.writer())
        .await
        .expect("concurrent write");

        svc.set_primary_version_id(id, Some(primary))
            .await
            .expect("link");
        let read =
            async |id: Uuid| -> (Option<String>, Option<i64>, Option<String>, Option<String>) {
                sql::query_as(
                    r#"SELECT "Name", "RunTimeTicks", "PrimaryVersionId", "PresentationUniqueKey"
                   FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row")
            };
        let (name, ticks, pvid, key) = read(id).await;
        assert_eq!(pvid, Some(ferrofin_db::store::guid_to_db(primary)));
        // C# `Video.SetPrimaryVersionId` rewrites the presentation key to the
        // PRIMARY's id in "N" form, which is what makes every copy of a film
        // count as one item in "similar", Next Up and the resume rows.
        assert_eq!(
            key.as_deref(),
            Some(primary.as_simple().to_string().as_str())
        );
        assert_eq!(
            name.as_deref(),
            Some("fresh title"),
            "link write must not touch Name"
        );
        assert_eq!(ticks, Some(42), "link write must not touch RunTimeTicks");

        // Unlinking reverts the key to the item's own id, as
        // `base.CreatePresentationUniqueKey()` does.
        svc.set_primary_version_id(id, None).await.expect("unlink");
        let (_, _, pvid, key) = read(id).await;
        assert_eq!(pvid, None);
        assert_eq!(key.as_deref(), Some(id.as_simple().to_string().as_str()));

        svc.set_primary_version_id(id, None).await.expect("unlink");
        let pvid: Option<String> =
            sql::query_scalar(r#"SELECT "PrimaryVersionId" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(pvid, None);
    }

    // A locked row keeps its user-edited metadata through a scan save (which
    // rebuilds the entity from disk), while file-derived columns still update
    // and the scan can never clear the lock itself. Unlocked rows keep taking
    // the scanned values.
    #[tokio::test]
    async fn scan_upsert_keeps_locked_metadata_and_never_unlocks() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let id = Uuid::new_v4();

        // The user's edit: custom title/overview + the editor's LockData flag.
        let mut item = ferrofin_db::entities::base_items::BaseItemEntity {
            id: ferrofin_db::store::guid_to_db(id),
            type_: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .unwrap()
                .to_owned(),
            name: Some("My Custom Title".into()),
            overview: Some("my notes".into()),
            production_year: Some(1999),
            is_locked: true,
            run_time_ticks: Some(100),
            ..Default::default()
        };
        svc.save_items(std::slice::from_ref(&item))
            .await
            .expect("editor save");

        // The next scan rebuilds the row from disk: filename-derived name, TMDB
        // overview/year, fresh probe runtime, and is_locked=false (the scanned
        // entity knows nothing of the lock).
        item.name = Some("Movie.Title.2010.1080p".into());
        item.overview = Some("tmdb overview".into());
        item.production_year = Some(2010);
        item.is_locked = false;
        item.run_time_ticks = Some(4242);
        svc.save_scanned_items(std::slice::from_ref(&item))
            .await
            .expect("scan save");

        let (name, overview, year, locked, ticks): (
            Option<String>,
            Option<String>,
            Option<i64>,
            bool,
            Option<i64>,
        ) = sql::query_as(
            r#"SELECT "Name", "Overview", "ProductionYear", "IsLocked", "RunTimeTicks"
               FROM "BaseItems" WHERE "Id" = ?1"#,
        )
        .bind(ferrofin_db::store::guid_to_db(id))
        .fetch_one(db.pool())
        .await
        .expect("row");
        assert_eq!(name.as_deref(), Some("My Custom Title"), "locked Name kept");
        assert_eq!(
            overview.as_deref(),
            Some("my notes"),
            "locked Overview kept"
        );
        assert_eq!(year, Some(1999), "locked ProductionYear kept");
        assert!(locked, "scan must never clear the lock");
        assert_eq!(ticks, Some(4242), "file-derived RunTimeTicks still updates");

        // Unlocked rows keep scan ownership: same save on a fresh unlocked row
        // takes the scanned values.
        let id2 = Uuid::new_v4();
        item.id = ferrofin_db::store::guid_to_db(id2);
        svc.save_scanned_items(std::slice::from_ref(&item))
            .await
            .expect("scan save unlocked");
        item.name = Some("Renamed.File.2011".into());
        svc.save_scanned_items(std::slice::from_ref(&item))
            .await
            .expect("rescan unlocked");
        let name: Option<String> =
            sql::query_scalar(r#"SELECT "Name" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id2))
                .fetch_one(db.pool())
                .await
                .expect("row");
        assert_eq!(name.as_deref(), Some("Renamed.File.2011"));
    }

    /// A key written with Rust's full lowercase (`ΟΣ` → `ος`, final-sigma
    /// context) is rewritten with .NET's simple invariant casing, and the
    /// 12.0 punctuation rule applies in the same pass.
    #[tokio::test]
    async fn the_clean_value_repair_uses_invariant_casing_and_the_12_0_form() {
        let db = test_db().await;
        let id = Uuid::new_v4();
        crate::test_support::seed_named_item(&db, id, BaseItemKind::Person, "ΟΣ.").await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'ος' WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(id))
            .execute(db.writer())
            .await
            .unwrap();
        let service = FerrofinItemPersistenceService::new(db.clone());
        // This row only: on a native database the placeholder keeps its NULL
        // `CleanName`.
        assert_eq!(service.repair_clean_values().await.unwrap(), 1);
        let clean: String =
            sql::query_scalar(r#"SELECT "CleanName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .unwrap();
        // 12.0's rule: simple invariant lowercase (no final-sigma context), then
        // punctuation to space and trim — so the dot goes too.
        assert_eq!(clean, "οσ");
    }

    /// The placeholder row's `CleanName` from the clean-value repair.
    async fn placeholder_clean_name(db: &ferrofin_db::Database) -> Option<String> {
        sql::query_scalar(r#"SELECT "CleanName" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(super::PLACEHOLDER_ID)
            .fetch_one(db.pool())
            .await
            .expect("placeholder")
    }

    /// gl-1585: Jellyfin runs `RefreshCleanNamesAndValues` on an upgrade only,
    /// so a fresh install keeps the `PLACEHOLDER` row's `CleanName` NULL. A
    /// native database is a fresh install of its own: the repair still runs
    /// (its other rows may predate the 12.0 rule) but leaves the placeholder.
    #[tokio::test]
    async fn the_clean_value_repair_leaves_a_native_placeholder_null() {
        let db = test_db().await;
        let stale = Uuid::from_u128(0xC1F0);
        crate::test_support::seed_named_item(&db, stale, BaseItemKind::Movie, "Dune: Part Two")
            .await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'dune: part two' WHERE "Id" = ?1"#)
            .bind(guid_to_db(stale))
            .execute(db.writer())
            .await
            .expect("10.11.8 clean name");
        let service = FerrofinItemPersistenceService::new(db.clone());
        assert_eq!(service.repair_clean_values().await.expect("repair"), 1);
        assert_eq!(placeholder_clean_name(&db).await, None);
    }

    /// gl-1585: an adopted database whose history records the routine went
    /// through it in Jellyfin (or is a fresh 12.x install, which records it
    /// unrun): the repair leaves every row as Jellyfin left it, the fresh
    /// install's NULL placeholder included.
    #[tokio::test]
    async fn the_clean_value_repair_skips_a_database_jellyfin_already_ran_it_on() {
        let db = test_db().await;
        db.record_adoption("12.2.0").await.expect("adoption");
        // A name and a value in the 10.11.8 form: the whole pass is skipped,
        // not only the placeholder, so both stay as they are.
        let stale = Uuid::from_u128(0xC1F1);
        crate::test_support::seed_named_item(&db, stale, BaseItemKind::Movie, "Dune: Part Two")
            .await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'dune: part two' WHERE "Id" = ?1"#)
            .bind(guid_to_db(stale))
            .execute(db.writer())
            .await
            .expect("10.11.8 clean name");
        sql::query(
            r#"INSERT INTO "ItemValues" ("ItemValueId","Type","Value","CleanValue")
               VALUES ('v1', 3, 'Warner Bros. Pictures', 'warner bros. pictures')"#,
        )
        .execute(db.writer())
        .await
        .expect("10.11.8 clean value");
        sql::query(
            r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT)"#,
        )
        .execute(db.writer())
        .await
        .expect("history table");
        sql::query(
            r#"INSERT INTO "__EFMigrationsHistory"
               VALUES ('20260610120000_RefreshCleanNamesAndValues', '12.0.0')"#,
        )
        .execute(db.writer())
        .await
        .expect("history row");
        let service = FerrofinItemPersistenceService::new(db.clone());
        assert_eq!(service.repair_clean_values().await.expect("repair"), 0);
        assert_eq!(placeholder_clean_name(&db).await, None);
        let name: Option<String> =
            sql::query_scalar(r#"SELECT "CleanName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(stale))
                .fetch_one(db.pool())
                .await
                .expect("name");
        assert_eq!(name.as_deref(), Some("dune: part two"));
        let value: String = sql::query_scalar(
            r#"SELECT "CleanValue" FROM "ItemValues" WHERE "ItemValueId" = 'v1'"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("value");
        assert_eq!(value, "warner bros. pictures");
        assert_eq!(
            db.meta_get("clean_values_v12")
                .await
                .expect("meta")
                .as_deref(),
            Some("1"),
            "the pass is recorded as done"
        );
    }

    /// The port of 12.0's `RefreshCleanNamesAndValues`: a database written
    /// under 10.11.8's rule (fold + lower-case, punctuation kept) is moved to
    /// the 12.0 form once, names and values alike, and a second boot does
    /// nothing. The 10.11.8-era marker must not suppress the pass.
    #[tokio::test]
    async fn the_clean_value_repair_rewrites_10_11_8_columns_once() {
        let db = test_db().await;
        // Adopted from 10.11.8, before the routine: Jellyfin's upgrade runs it.
        db.record_adoption("10.11.8").await.expect("adoption");
        let service = FerrofinItemPersistenceService::new(db.clone());
        // The marker the previous repair (which kept punctuation) left behind.
        db.meta_set("clean_values_keep_punctuation_v1", "1")
            .await
            .expect("old marker");

        let person = Uuid::from_u128(0xC1EA);
        crate::test_support::seed_named_item(&db, person, BaseItemKind::Person, "H. Jon Benjamin")
            .await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'h. jon benjamin' WHERE "Id" = ?1"#)
            .bind(guid_to_db(person))
            .execute(db.writer())
            .await
            .expect("10.11.8 clean name");
        let movie = Uuid::from_u128(0xC1EB);
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "Dune: Part Two")
            .await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'dune: part two' WHERE "Id" = ?1"#)
            .bind(guid_to_db(movie))
            .execute(db.writer())
            .await
            .expect("10.11.8 clean name");
        // Already in the 12.0 form: read, compared, not counted.
        let settled = Uuid::from_u128(0xC1EC);
        crate::test_support::seed_named_item(&db, settled, BaseItemKind::Movie, "Heat").await;
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'heat' WHERE "Id" = ?1"#)
            .bind(guid_to_db(settled))
            .execute(db.writer())
            .await
            .expect("settled clean name");
        sql::query(
            r#"INSERT INTO "ItemValues" ("ItemValueId","Type","Value","CleanValue") VALUES
               ('v1', 3, 'Warner Bros. Pictures', 'warner bros. pictures'),
               ('v2', 2, 'Mötley Crüe', 'motley crue'),
               ('v3', 1, 'Sci-Fi', 'sci-fi')"#,
        )
        .execute(db.writer())
        .await
        .expect("10.11.8 clean values");

        // 2 stale names + 2 stale values, plus migration 0001's placeholder
        // row: it has a `Name` and a NULL `CleanName`, and the upgrade's
        // `Where(!IsNullOrEmpty(Name))` takes it along. The settled rows are
        // read, compared and left alone.
        assert_eq!(service.repair_clean_values().await.expect("repair"), 5);
        let clean = |id: Uuid| {
            let db = db.clone();
            async move {
                sql::query_scalar::<Option<String>>(
                    r#"SELECT "CleanName" FROM "BaseItems" WHERE "Id" = ?1"#,
                )
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("read back")
            }
        };
        assert_eq!(clean(person).await.as_deref(), Some("h jon benjamin"));
        assert_eq!(clean(movie).await.as_deref(), Some("dune part two"));
        assert_eq!(clean(settled).await.as_deref(), Some("heat"));
        assert_eq!(
            clean(Uuid::from_u128(1)).await.as_deref(),
            Some(
                "this is a placeholder item for userdata that has been detached from its original item"
            )
        );
        let values: Vec<(String, String)> = sql::query_as(
            r#"SELECT "ItemValueId", "CleanValue" FROM "ItemValues" ORDER BY "ItemValueId""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("read back");
        assert_eq!(
            values,
            vec![
                ("v1".to_owned(), "warner bros pictures".to_owned()),
                ("v2".to_owned(), "motley crue".to_owned()),
                ("v3".to_owned(), "sci fi".to_owned()),
            ]
        );

        // Once only: the marker means a second boot does no work — even for a
        // row that drifted after the pass.
        sql::query(r#"UPDATE "BaseItems" SET "CleanName" = 'h. jon benjamin' WHERE "Id" = ?1"#)
            .bind(guid_to_db(person))
            .execute(db.writer())
            .await
            .expect("drift");
        assert_eq!(service.repair_clean_values().await.expect("repair"), 0);
        assert_eq!(clean(person).await.as_deref(), Some("h. jon benjamin"));
        assert_eq!(
            db.meta_get("clean_values_v12")
                .await
                .expect("meta")
                .as_deref(),
            Some("1")
        );
    }

    /// The port of 12.0's `RefreshForcedSortNames`: every row with a forced
    /// sort name gets `GetSortName(ForcedSortName, Type != Person)`, written
    /// only when it changed; rows without a forced name are never touched; the
    /// pass runs once.
    #[tokio::test]
    async fn the_forced_sort_name_repair_recomputes_12_0_keys_once() {
        async fn force(db: &ferrofin_db::Database, id: Uuid, forced: &str, sort: &str) {
            sql::query(
                r#"UPDATE "BaseItems" SET "ForcedSortName" = ?2, "SortName" = ?3 WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(forced)
            .bind(sort)
            .execute(db.writer())
            .await
            .expect("forced row");
        }
        async fn sort_name(db: &ferrofin_db::Database, id: Uuid) -> Option<String> {
            sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .fetch_one(db.pool())
                .await
                .expect("read back")
        }

        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        // 10.11.8 stored `ModifySortChunks(forced).ToLowerInvariant()`.
        let movie = Uuid::from_u128(0xF0C1);
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "zzz unrelated")
            .await;
        force(
            &db,
            movie,
            "The Spider-Man: Homecoming",
            "the spider-man: homecoming",
        )
        .await;
        let sequel = Uuid::from_u128(0xF0C2);
        crate::test_support::seed_named_item(&db, sequel, BaseItemKind::Series, "Matrix").await;
        force(&db, sequel, "The Matrix 2", "the matrix 0000000002").await;
        // A person keeps the override verbatim, trimmed at the start only.
        let person = Uuid::from_u128(0xF0C3);
        crate::test_support::seed_named_item(&db, person, BaseItemKind::Person, "Alice Parity")
            .await;
        force(&db, person, "  Parity, Alice", "parity, alice").await;
        // Already the 12.0 key: read, compared, not counted.
        let settled = Uuid::from_u128(0xF0C4);
        crate::test_support::seed_named_item(&db, settled, BaseItemKind::Movie, "Heat").await;
        force(&db, settled, "Heat 2", "heat 0000000002").await;
        // No override: never part of the pass, whatever its SortName holds.
        let plain = Uuid::from_u128(0xF0C5);
        crate::test_support::seed_named_item(&db, plain, BaseItemKind::Movie, "The Plain").await;
        sql::query(r#"UPDATE "BaseItems" SET "SortName" = 'left alone' WHERE "Id" = ?1"#)
            .bind(guid_to_db(plain))
            .execute(db.writer())
            .await
            .expect("plain row");

        assert_eq!(service.repair_forced_sort_names().await.expect("repair"), 3);
        assert_eq!(
            sort_name(&db, movie).await.as_deref(),
            Some("spiderman: homecoming")
        );
        assert_eq!(
            sort_name(&db, sequel).await.as_deref(),
            Some("matrix 0000000002")
        );
        assert_eq!(
            sort_name(&db, person).await.as_deref(),
            Some("Parity, Alice")
        );
        assert_eq!(
            sort_name(&db, settled).await.as_deref(),
            Some("heat 0000000002")
        );
        assert_eq!(sort_name(&db, plain).await.as_deref(), Some("left alone"));

        // Second boot: nothing to do.
        assert_eq!(service.repair_forced_sort_names().await.expect("repair"), 0);
        assert_eq!(
            db.meta_get("forced_sort_names_v12")
                .await
                .expect("meta")
                .as_deref(),
            Some("1")
        );
    }

    /// gl-1582: the keys earlier builds derived for non-Latin names (nothing
    /// romanised, ASCII digit runs only) move to upstream's; Jellyfin's keys,
    /// a person's verbatim name, an episode's numbered key and anything else
    /// stay; the pass runs once.
    #[tokio::test]
    async fn the_transliteration_repair_moves_untransliterated_keys_once() {
        use BaseItemKind::{Audio, Episode, LiveTvChannel, Movie, Person, Season};
        // (kind, name, forced sort name, stored key, key after the repair)
        let rows: [(BaseItemKind, &str, Option<&str>, &str, &str); 12] = [
            (
                Movie,
                "Café Ünïcode 東京",
                None,
                "cafe unicode 東京",
                "cafe unicode dong jing",
            ),
            (Movie, "Movie ٣", None, "movie ٣", "movie 0000000003"),
            (
                Movie,
                "Tokyo",
                Some("東京物語"),
                "東京物語",
                "dong jing wu yu",
            ),
            // Jellyfin's key, and a key no derivation gave: left alone.
            (Movie, "北京", None, "bei jing", "bei jing"),
            (Movie, "北京", None, "custom", "custom"),
            (Movie, "The Matrix", None, "the matrix", "the matrix"),
            // A person keeps its name, and a forced sort name, verbatim.
            (Person, "東京", None, "東京", "東京"),
            (Person, "Tokyo", Some("東京"), "東京", "東京"),
            // The kinds with their own `CreateSortName` keep their keys, and
            // an earlier build's generic key on an episode takes its own.
            (Episode, "東京", None, "東京", "001 - 0002 - 東京"),
            (Season, "東京", None, "0002", "0002"),
            (
                Audio,
                "東京",
                None,
                "0001 - 0002 - 東京",
                "0001 - 0002 - 東京",
            ),
            (LiveTvChannel, "東京", None, "00002.0-東京", "00002.0-東京"),
        ];
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let mut ids = Vec::new();
        for (n, (kind, name, forced, stored, _)) in (0x7A00_u128..).zip(rows) {
            let id = Uuid::from_u128(n);
            crate::test_support::seed_named_item(&db, id, kind, name).await;
            sql::query(
                r#"UPDATE "BaseItems" SET "ForcedSortName" = ?2, "SortName" = ?3,
                       "ParentIndexNumber" = 1, "IndexNumber" = 2
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(forced)
            .bind(stored)
            .execute(db.writer())
            .await
            .expect("sort name");
            ids.push(id);
        }

        assert_eq!(
            service
                .repair_transliterated_sort_names()
                .await
                .expect("repair"),
            4
        );
        for (id, (_, name, _, _, expected)) in ids.into_iter().zip(rows) {
            let stored: Option<String> =
                sql::query_scalar(r#"SELECT "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(guid_to_db(id))
                    .fetch_one(db.pool())
                    .await
                    .expect("read back");
            assert_eq!(stored.as_deref(), Some(expected), "{name}");
        }

        // Second boot: nothing to do.
        assert_eq!(
            service
                .repair_transliterated_sort_names()
                .await
                .expect("repair"),
            0
        );
        assert_eq!(
            db.meta_get("transliterated_sort_names_v1")
                .await
                .expect("meta")
                .as_deref(),
            Some("1")
        );
    }

    /// gl-1908: the `CleanName`, `SortName` and `CleanValue` earlier builds
    /// derived with the NFD fold move to Jellyfin 12.4's; Jellyfin's keys,
    /// keys no derivation gave, a person's verbatim sort name and ASCII names
    /// stay; the pass runs once.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one seeded table, read back row by row
    async fn the_diacritic_repair_moves_nfd_folded_keys_once() {
        use BaseItemKind::{Movie, Person};
        let zoe = "Zoe\u{308} Saldan\u{303}a";
        let shalom = "\u{5E9}\u{5B8}\u{5C1}\u{5DC}\u{5D5}\u{5B9}\u{5DD}";
        let muhammad = "\u{645}\u{64F}\u{62D}\u{64E}\u{645}\u{651}\u{64E}\u{62F}";
        // (kind, name, forced sort name, stored clean, stored sort, clean after, sort after)
        #[allow(clippy::type_complexity)]
        let rows: [(BaseItemKind, &str, Option<&str>, &str, &str, &str, &str); 10] = [
            // The fold dropped the marks; Jellyfin keeps them, and cleans each
            // to a space. A person's sort name is its name, verbatim.
            (Person, zoe, None, "zoe saldana", zoe, "zoe saldan a", zoe),
            // `ß` was split; the table keeps it (transliteration folds it in
            // the sort key either way).
            (
                Movie, "Straße", None, "strasse", "strasse", "straße", "strasse",
            ),
            // Pointed Arabic: the harakat were dropped before both keys.
            (Movie, muhammad, None, "محمد", "mhmd", "م ح م د", "muhamad"),
            // …and the sort key derives from a forced sort name when set.
            (
                Movie,
                "Plain title",
                Some(muhammad),
                "plain title",
                "mhmd",
                "plain title",
                "muhamad",
            ),
            // Pointed Hebrew: ICU4X's Hebrew-Latin drops the points itself, so
            // only the clean name moves.
            (Movie, shalom, None, "שלום", "slwm", "ש לו ם", "slwm"),
            // `Đ` was kept; the table maps it.
            (Movie, "Đorđe", None, "đorđe", "dorde", "dorde", "dorde"),
            // A letter outside the BMP was kept; .NET's regex cleans it away.
            (
                Movie,
                "\u{20000}大",
                None,
                "\u{20000}大",
                "custom",
                "大",
                "custom",
            ),
            // Jellyfin's keys, and keys no derivation gave: left alone.
            (
                Movie,
                zoe,
                None,
                "zoe saldan a",
                "zoe saldana",
                "zoe saldan a",
                "zoe saldana",
            ),
            (
                Movie, "Straße", None, "custom", "custom", "custom", "custom",
            ),
            (Movie, "Plain", None, "plain", "plain", "plain", "plain"),
        ];
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let mut ids = Vec::new();
        for (n, (kind, name, forced, clean, sort, ..)) in (0x7B00_u128..).zip(rows) {
            let id = Uuid::from_u128(n);
            crate::test_support::seed_named_item(&db, id, kind, name).await;
            sql::query(
                r#"UPDATE "BaseItems" SET "ForcedSortName" = ?2, "CleanName" = ?3, "SortName" = ?4
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(forced)
            .bind(clean)
            .bind(sort)
            .execute(db.writer())
            .await
            .expect("keys");
            ids.push(id);
        }
        // (value, stored clean, clean after)
        let values = [
            ("Ciência", "ciencia", "ciencia"),
            ("Saldan\u{303}a", "saldana", "saldan a"),
            ("Ẓāhir", "custom", "custom"),
        ];
        for (n, (value, clean, _)) in values.into_iter().enumerate() {
            sql::query(
                r#"INSERT INTO "ItemValues" ("ItemValueId", "Type", "Value", "CleanValue")
                   VALUES (?1, 2, ?2, ?3)"#,
            )
            .bind(format!("v{n}"))
            .bind(value)
            .bind(clean)
            .execute(db.writer())
            .await
            .expect("value");
        }

        // Six clean names, the two Arabic sort names and Saldaña's clean value.
        assert_eq!(service.repair_diacritic_folds().await.expect("repair"), 9);
        for (id, (_, name, _, _, _, clean, sort)) in ids.into_iter().zip(rows) {
            let stored: (Option<String>, Option<String>) =
                sql::query_as(r#"SELECT "CleanName", "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
                    .bind(guid_to_db(id))
                    .fetch_one(db.pool())
                    .await
                    .expect("read back");
            assert_eq!(
                stored,
                (Some(clean.to_owned()), Some(sort.to_owned())),
                "{name}"
            );
        }
        for (n, (value, _, clean)) in values.into_iter().enumerate() {
            let stored: String = sql::query_scalar(
                r#"SELECT "CleanValue" FROM "ItemValues" WHERE "ItemValueId" = ?1"#,
            )
            .bind(format!("v{n}"))
            .fetch_one(db.pool())
            .await
            .expect("read back");
            assert_eq!(stored, clean, "{value}");
        }

        // Second boot: nothing to do.
        assert_eq!(service.repair_diacritic_folds().await.expect("repair"), 0);
        assert_eq!(
            db.meta_get("diacritics_package_names_v1")
                .await
                .expect("meta")
                .as_deref(),
            Some("1")
        );
    }

    /// Puts row `id` in the shape an older `insert_named_item` left it: no
    /// `DateCreated` or `DateLastSaved`, and the given keys, sort title and
    /// `DateModified`.
    async fn undated_named_row(
        db: &ferrofin_db::Database,
        id: Uuid,
        clean: Option<&str>,
        sort: &str,
        forced: Option<&str>,
        modified: Option<&str>,
    ) {
        sql::query(
            r#"UPDATE "BaseItems" SET "DateCreated" = NULL, "DateLastSaved" = NULL,
                   "CleanName" = ?2, "SortName" = ?3, "ForcedSortName" = ?4,
                   "DateModified" = ?5
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(id))
        .bind(clean)
        .bind(sort)
        .bind(forced)
        .bind(modified)
        .execute(db.writer())
        .await
        .expect("old row");
    }

    /// Row `id`'s stored `CleanName` and `SortName`.
    async fn clean_and_sort_names(
        db: &ferrofin_db::Database,
        id: Uuid,
    ) -> (Option<String>, Option<String>) {
        sql::query_as(r#"SELECT "CleanName", "SortName" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(guid_to_db(id))
            .fetch_one(db.pool())
            .await
            .expect("read back")
    }

    /// A member deleted since it was resolved fails the write, which would else
    /// drop it and shift the places of those after it.
    #[tokio::test]
    async fn a_playlist_is_not_written_without_a_member_that_is_gone() {
        let db = test_db().await;
        let (playlist, track) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, playlist, BaseItemKind::Playlist).await;
        seed_item(&db, track, BaseItemKind::Audio).await;
        let id = guid_to_db(playlist);
        for (last, written) in [(track, true), (Uuid::new_v4(), false)] {
            let mut tx = db.writer().begin_write().await.expect("begin");
            let members = [(track, 0), (last, 0)];
            let result = super::replace_members(&mut tx, &id, &members).await;
            assert_eq!(result.is_ok(), written, "{result:?}");
        }
    }

    /// The box sets and playlists an older `insert_named_item` wrote (no
    /// `DateCreated`) get the columns a save derives (`CleanName` and
    /// `SortName` from the current name) and their missing dates, but no
    /// `DateModified`, which a folder does not have; the pass runs once.
    #[tokio::test]
    async fn the_named_item_repair_fills_created_box_sets_and_playlists_once() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let named =
            |id, kind, name| super::insert_named_item(&db, id, kind, name, true, None, false);
        // Renamed by the old bare `UPDATE "Name"`: both keys hold the old name.
        let renamed = Uuid::from_u128(0xC0A1);
        named(renamed, BaseItemKind::Playlist, "New Name")
            .await
            .expect("renamed");
        undated_named_row(
            &db,
            renamed,
            Some("old name"),
            "old name",
            None,
            Some("2026-01-02 03:04:05.0000000"),
        )
        .await;
        // Created with no `CleanName` after the 12.0 clean-name pass ran.
        let empty = Uuid::from_u128(0xC0A2);
        named(empty, BaseItemKind::BoxSet, "The Box")
            .await
            .expect("empty");
        undated_named_row(&db, empty, None, "box", None, None).await;
        // A sort title outranks the name.
        let forced = Uuid::from_u128(0xC0A3);
        named(forced, BaseItemKind::Playlist, "Mix")
            .await
            .expect("forced");
        undated_named_row(&db, forced, Some("mix"), "mix", Some("Zed"), None).await;

        let before = chrono::Utc::now();
        assert_eq!(service.repair_named_item_rows().await.expect("repair"), 3);
        let after = chrono::Utc::now();

        assert_eq!(
            clean_and_sort_names(&db, renamed).await,
            (Some("new name".to_owned()), Some("new name".to_owned()))
        );
        assert_eq!(
            clean_and_sort_names(&db, empty).await,
            (Some("the box".to_owned()), Some("box".to_owned()))
        );
        assert_eq!(
            clean_and_sort_names(&db, forced).await.1.as_deref(),
            Some("zed")
        );
        for id in [renamed, empty, forced] {
            let row = crate::test_support::fetch_item(&db, id).await;
            let created = row.date_created.expect("dated");
            assert!((before..=after).contains(&created), "{created}");
            assert_eq!(row.date_last_saved, Some(created));
            if id == renamed {
                assert_eq!(
                    row.date_modified.map(|d| d.to_rfc3339()).as_deref(),
                    Some("2026-01-02T03:04:05+00:00"),
                    "a stored date is kept"
                );
            } else {
                // A folder's directory has no `DateModified`, so Jellyfin's
                // save leaves it NULL, as the create path does (gl-1617).
                assert_eq!(row.date_modified, None);
            }
        }

        // Second boot: the marker skips the pass, even over a row it would take.
        let later = Uuid::from_u128(0xC0A6);
        named(later, BaseItemKind::Playlist, "Later")
            .await
            .expect("later");
        undated_named_row(&db, later, Some("later"), "later", None, None).await;
        assert_eq!(service.repair_named_item_rows().await.expect("repair"), 0);
        assert_eq!(
            db.meta_get("named_item_rows_v1")
                .await
                .expect("meta")
                .as_deref(),
            Some("1")
        );
        assert!(
            crate::test_support::fetch_item(&db, later)
                .await
                .date_created
                .is_none()
        );
    }

    /// A dated box set (every one Jellyfin creates) and an undated row of any
    /// other kind are not the repair's to touch.
    #[tokio::test]
    async fn the_named_item_repair_leaves_adopted_rows_and_other_kinds_alone() {
        let db = test_db().await;
        let adopted = Uuid::from_u128(0xC0A4);
        super::insert_named_item(
            &db,
            adopted,
            BaseItemKind::BoxSet,
            "Adopted",
            true,
            None,
            false,
        )
        .await
        .expect("adopted");
        sql::query(
            r#"UPDATE "BaseItems" SET "CleanName" = 'kept',
                   "DateCreated" = '2025-05-05 00:00:00.0000000'
               WHERE "Id" = ?1"#,
        )
        .bind(guid_to_db(adopted))
        .execute(db.writer())
        .await
        .expect("adopted row");
        let movie = Uuid::from_u128(0xC0A5);
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "Heat").await;
        undated_named_row(&db, movie, Some("stale"), "heat", None, None).await;

        let service = FerrofinItemPersistenceService::new(db.clone());
        assert_eq!(service.repair_named_item_rows().await.expect("repair"), 0);
        assert_eq!(
            clean_and_sort_names(&db, adopted).await.0.as_deref(),
            Some("kept")
        );
        assert_eq!(
            clean_and_sort_names(&db, movie).await.0.as_deref(),
            Some("stale")
        );
        assert!(
            crate::test_support::fetch_item(&db, movie)
                .await
                .date_created
                .is_none()
        );
    }

    /// The Playlists folder and the Collections library an older build
    /// created get their missing dates from their directories, a stored date
    /// is kept, a user library is left alone, and the pass runs once.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn the_container_date_repair_fills_only_missing_container_dates_once() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let at = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .expect("date")
                .with_timezone(&chrono::Utc)
        };
        // A directory written at `written` (and changed now), so its .NET
        // creation time is the older of the two: `written`.
        let dir = |name: &str, written: chrono::DateTime<chrono::Utc>| {
            let path = tmp.path().join(name);
            std::fs::create_dir_all(&path).expect("dir");
            std::fs::File::open(&path)
                .expect("open dir")
                .set_modified(written.into())
                .expect("set mtime");
            path.to_string_lossy().into_owned()
        };
        let (playlists, collections, library) = (
            Uuid::from_u128(0xD0A1),
            Uuid::from_u128(0xD0A2),
            Uuid::from_u128(0xD0A3),
        );
        let playlists_written = at("2020-01-02T03:04:05Z");
        let collections_written = at("2021-06-07T08:09:10Z");
        let collections_path = dir("collections", collections_written);
        let movies_path = dir("movies", collections_written);
        let playlists_path = dir("playlists", playlists_written);
        // Playlists: the boot provisioning stored `DateCreated` only.
        // Collections: an older build stored no date at all. Movies: a
        // user library, undated, the same type and not the repair's to touch.
        for (id, kind, name, path, created) in [
            (
                playlists,
                BaseItemKind::PlaylistsFolder,
                "Playlists",
                &playlists_path,
                Some("2026-05-05 00:00:00.0000000"),
            ),
            (
                collections,
                BaseItemKind::CollectionFolder,
                "Collections",
                &collections_path,
                None,
            ),
            (
                library,
                BaseItemKind::CollectionFolder,
                "Movies",
                &movies_path,
                None,
            ),
        ] {
            super::insert_named_item(&db, id, kind, name, true, None, false)
                .await
                .expect("row");
            sql::query(
                r#"UPDATE "BaseItems" SET "Path" = ?2, "DateCreated" = ?3,
                       "DateModified" = NULL, "DateLastSaved" = NULL
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(path)
            .bind(created)
            .execute(db.writer())
            .await
            .expect("undated");
        }

        let service = FerrofinItemPersistenceService::new(db.clone());
        let before = chrono::Utc::now();
        assert_eq!(
            service
                .repair_container_dates(&collections_path)
                .await
                .expect("repair"),
            2
        );
        let after = chrono::Utc::now();

        let row = crate::test_support::fetch_item(&db, playlists).await;
        assert_eq!(
            row.date_created.map(|d| d.to_rfc3339()).as_deref(),
            Some("2026-05-05T00:00:00+00:00"),
            "a stored date is kept"
        );
        assert_eq!(row.date_modified, Some(playlists_written));
        let saved = row.date_last_saved.expect("saved");
        assert!((before..=after).contains(&saved), "{saved}");
        let row = crate::test_support::fetch_item(&db, collections).await;
        assert_eq!(row.date_created, Some(collections_written));
        assert_eq!(row.date_modified, Some(collections_written));
        let saved = row.date_last_saved.expect("saved");
        assert!((before..=after).contains(&saved), "{saved}");
        let row = crate::test_support::fetch_item(&db, library).await;
        assert_eq!(
            (row.date_created, row.date_modified, row.date_last_saved),
            (None, None, None)
        );

        // Second boot: the marker skips the pass.
        sql::query(r#"UPDATE "BaseItems" SET "DateLastSaved" = NULL WHERE "Id" = ?1"#)
            .bind(guid_to_db(collections))
            .execute(db.writer())
            .await
            .expect("undated again");
        assert_eq!(
            service
                .repair_container_dates(&collections_path)
                .await
                .expect("repair"),
            0
        );
        for key in ["container_dates_v2", "container_dates_v1"] {
            assert_eq!(
                db.meta_get(key).await.expect("meta").as_deref(),
                Some("1"),
                "an older build skips its version too: {key}"
            );
        }
        assert!(
            crate::test_support::fetch_item(&db, collections)
                .await
                .date_last_saved
                .is_none(),
            "the marker kept the pass from writing"
        );
    }

    /// A refreshed Playlists folder keeps no `DateModified`, as Jellyfin
    /// stores every folder it refreshed: a NULL one is not filled, and the
    /// boot's time the first version of the pass filled in goes, on a
    /// database that version ran on too. A folder whose directory is gone
    /// keeps its own, as the refresh's restat would (gl-1625).
    #[tokio::test]
    async fn the_container_date_repair_leaves_a_refreshed_folder_without_date_modified() {
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("playlists");
        std::fs::create_dir_all(&dir).expect("dir");
        let dir = dir.to_string_lossy().into_owned();
        let gone = tmp.path().join("gone").to_string_lossy().into_owned();
        // Jellyfin's row, the same row after the first version filled it, one
        // whose directory is gone, and a refreshed one never saved, which the
        // pass selects to date its save.
        let (adopted, filled, moved, unsaved) = (
            Uuid::from_u128(0xD0B1),
            Uuid::from_u128(0xD0B2),
            Uuid::from_u128(0xD0B3),
            Uuid::from_u128(0xD0B4),
        );
        let refreshed = "2026-11-04 07:54:06.7840892";
        let boot = "2026-11-11 02:48:56.7315386";
        for (id, path, modified, saved) in [
            (adopted, &dir, None, Some(refreshed)),
            (filled, &dir, Some(boot), Some(refreshed)),
            (moved, &gone, Some(boot), Some(refreshed)),
            (unsaved, &dir, None, None),
        ] {
            super::insert_named_item(
                &db,
                id,
                BaseItemKind::PlaylistsFolder,
                "Playlists",
                true,
                None,
                false,
            )
            .await
            .expect("row");
            sql::query(
                r#"UPDATE "BaseItems" SET "Path" = ?2, "DateCreated" = ?3, "DateModified" = ?4,
                       "DateLastRefreshed" = ?3, "DateLastSaved" = ?5
                   WHERE "Id" = ?1"#,
            )
            .bind(guid_to_db(id))
            .bind(path)
            .bind(refreshed)
            .bind(modified)
            .bind(saved)
            .execute(db.writer())
            .await
            .expect("dated");
        }
        sql::query(
            r#"INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ('container_dates_v1', '1')"#,
        )
        .execute(db.writer())
        .await
        .expect("the first version ran");

        FerrofinItemPersistenceService::new(db.clone())
            .repair_container_dates(&tmp.path().join("collections").to_string_lossy())
            .await
            .expect("repair");

        for (id, modified) in [(adopted, None), (filled, None), (moved, Some(boot))] {
            let row = crate::test_support::fetch_item(&db, id).await;
            assert_eq!(
                row.date_modified
                    .map(ferrofin_db::store::datetime_to_db)
                    .as_deref(),
                modified,
                "{id}"
            );
            assert_eq!(
                row.date_last_saved
                    .map(ferrofin_db::store::datetime_to_db)
                    .as_deref(),
                Some(refreshed),
                "{id}"
            );
        }
        let row = crate::test_support::fetch_item(&db, unsaved).await;
        assert_eq!(row.date_modified, None, "a refreshed row is not filled");
        assert!(row.date_last_saved.is_some(), "its save is dated");
    }

    /// A stored key that the per-kind rule cannot reproduce is never
    /// overwritten with a guess.
    ///
    /// Two cases the verification library cannot show, because it has neither:
    /// a `Series` on a server with `EnableAutomaticSeriesGrouping` on (upstream
    /// default TRUE, and its key then derives from provider ids + language +
    /// library folders, none of which is ported), and a `Season` whose
    /// `SeriesPresentationUniqueKey` is missing. Overwriting either with the
    /// row's own id orphans every season that points at it.
    #[tokio::test]
    async fn a_key_the_rule_cannot_reproduce_survives_a_save() {
        async fn key(db: &ferrofin_db::Database, id: Uuid) -> Option<String> {
            crate::test_support::fetch_item(db, id)
                .await
                .presentation_unique_key
        }
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let series = Uuid::from_u128(0x5E01);
        let season = Uuid::from_u128(0x5E02);
        let movie = Uuid::from_u128(0x5E03);
        crate::test_support::seed_named_item(&db, series, BaseItemKind::Series, "Breaking Bad")
            .await;
        crate::test_support::seed_named_item(&db, season, BaseItemKind::Season, "Season 2").await;
        crate::test_support::seed_named_item(&db, movie, BaseItemKind::Movie, "Heat").await;
        for id in [series, season, movie] {
            super::seed_presentation_key(&db, id, "grouped-key-from-jellyfin").await;
        }

        for id in [series, season, movie] {
            let row = crate::test_support::fetch_item(&db, id).await;
            service
                .save_items(std::slice::from_ref(&row))
                .await
                .expect("save");
        }

        assert_eq!(
            key(&db, series).await.as_deref(),
            Some("grouped-key-from-jellyfin"),
            "a series keeps the key the server that wrote it derived"
        );
        assert_eq!(
            key(&db, season).await.as_deref(),
            Some("grouped-key-from-jellyfin"),
            "…and so does a season with no series key to rebuild from"
        );
        assert_eq!(
            key(&db, movie).await.as_deref(),
            Some("00000000000000000000000000005e03"),
            "but a movie's key IS reproducible, so it is recomputed"
        );
    }

    /// 12.0 keeps a version group in `LinkedChildren` as well as in
    /// `PrimaryVersionId`; the pointer and the row move together.
    #[tokio::test]
    async fn set_primary_version_id_writes_and_clears_the_version_link() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (alt, primary) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, alt, BaseItemKind::Movie).await;
        seed_item(&db, primary, BaseItemKind::Movie).await;
        for (id, path) in [(alt, "/m/a/x.mkv"), (primary, "/m/b/x.mkv")] {
            sql::query(r#"UPDATE "BaseItems" SET "Path" = ?2 WHERE "Id" = ?1"#)
                .bind(ferrofin_db::store::guid_to_db(id))
                .bind(path)
                .execute(db.writer())
                .await
                .expect("path");
        }
        svc.set_primary_version_id(alt, Some(primary))
            .await
            .expect("link");
        let links: Vec<(String, String, i32)> =
            sql::query_as(r#"SELECT "ParentId", "ChildId", "ChildType" FROM "LinkedChildren""#)
                .fetch_all(db.pool())
                .await
                .expect("links");
        assert_eq!(
            links,
            vec![(
                ferrofin_db::store::guid_to_db(primary),
                ferrofin_db::store::guid_to_db(alt),
                3
            )],
            "different directories → LinkedAlternateVersion"
        );
        svc.set_primary_version_id(alt, None).await.expect("unlink");
        let count: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "LinkedChildren""#)
            .fetch_one(db.pool())
            .await
            .expect("count");
        assert_eq!(count, 0);
    }

    /// `OwnerId` is a foreign key on the 12.0 shape: an item's extras are
    /// deleted with it (upstream `DeleteItem` includes `GetExtras()`), never
    /// left to trip the constraint.
    #[tokio::test]
    async fn delete_items_removes_owned_extras_first() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (movie, extra) = (Uuid::new_v4(), Uuid::new_v4());
        seed_item(&db, movie, BaseItemKind::Movie).await;
        seed_item(&db, extra, BaseItemKind::Trailer).await;
        sql::query(r#"UPDATE "BaseItems" SET "OwnerId" = ?2, "ExtraType" = 1 WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(extra))
            .bind(ferrofin_db::store::guid_to_db(movie))
            .execute(db.writer())
            .await
            .expect("own");
        svc.delete_items(&[movie]).await.expect("delete owner");
        let left: i64 =
            sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems" WHERE "Id" IN (?1, ?2)"#)
                .bind(ferrofin_db::store::guid_to_db(movie))
                .bind(ferrofin_db::store::guid_to_db(extra))
                .fetch_one(db.pool())
                .await
                .expect("count");
        assert_eq!(left, 0);
    }

    /// `ItemPersistencePeopleCleanupTests.DeleteItem_RemovesUnusedPeopleForItemsDescendantsAndExtras`
    /// (v12.4): the person rows only the closure credited (the item, its child
    /// and the child's extra) go with it. A person another item still credits
    /// stays, and so does an unrelated one with no credit, which only the
    /// "Refresh People" task sweeps.
    #[tokio::test]
    async fn delete_items_removes_the_person_rows_only_the_closure_credited() {
        use crate::people_repository::{seed_credit, seed_people_row};
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let ids: Vec<Uuid> = Vec::from_fn(6, |_| Uuid::new_v4());
        let (parent, child, extra, survivor, shared, orphan) =
            (ids[0], ids[1], ids[2], ids[3], ids[4], ids[5]);
        seed_item(&db, parent, BaseItemKind::Folder).await;
        for (id, parent_id, owner) in [
            (child, Some(parent), None),
            (extra, None, Some(child)),
            (survivor, None, None),
        ] {
            seed_item(&db, id, BaseItemKind::Book).await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.parent_id = parent_id.map(guid_to_db);
            row.owner_id = owner.map(guid_to_db);
            crate::test_support::save_item(&db, &row).await;
        }
        for (item, name) in [
            (parent, "Parent credit"),
            (child, "Child credit"),
            (extra, "Extra credit"),
        ] {
            seed_credit(&db, item, Uuid::new_v4(), name).await;
        }
        seed_credit(&db, child, shared, "Shared person").await;
        sql::query(
            r#"INSERT INTO "PeopleBaseItemMap" ("ItemId", "PeopleId", "Role") VALUES (?1, ?2, '')"#,
        )
        .bind(guid_to_db(survivor))
        .bind(guid_to_db(shared))
        .execute(db.writer())
        .await
        .expect("shared credit");
        seed_people_row(&db, orphan, "Unrelated orphan", "Actor").await;

        svc.delete_items(&[parent]).await.expect("delete");

        let items: Vec<String> =
            sql::query_scalar(r#"SELECT "Id" FROM "BaseItems" WHERE "Id" IN (?1, ?2, ?3, ?4)"#)
                .bind(guid_to_db(parent))
                .bind(guid_to_db(child))
                .bind(guid_to_db(extra))
                .bind(guid_to_db(survivor))
                .fetch_all(db.pool())
                .await
                .expect("items");
        assert_eq!(items, [guid_to_db(survivor)]);
        let maps: Vec<String> = sql::query_scalar(r#"SELECT "ItemId" FROM "PeopleBaseItemMap""#)
            .fetch_all(db.pool())
            .await
            .expect("maps");
        assert_eq!(maps, [guid_to_db(survivor)]);
        let mut people: Vec<String> = sql::query_scalar(r#"SELECT "Id" FROM "Peoples""#)
            .fetch_all(db.pool())
            .await
            .expect("people");
        people.sort();
        let mut expected = vec![guid_to_db(shared), guid_to_db(orphan)];
        expected.sort();
        assert_eq!(people, expected);
    }

    /// The rating-level repair (Jellyfin `MigrateRatingLevels`):
    /// every row's inherited rating columns are recomputed from its OWN
    /// `OfficialRating` through `GetRatingScore` — a bare age, a US table
    /// entry with a sub-score, a "Rated R" spelling — and cleared when the
    /// rating is blank or resolves to nothing. It runs once per database, and
    /// only on SQLite.
    #[tokio::test]
    async fn repair_rating_levels_writes_scores_from_each_rows_own_rating() {
        use crate::test_support::{fetch_item, save_item, seed_named_item};
        // (item id, OfficialRating, expected Score, expected SubScore)
        type RatingCase = (u128, Option<&'static str>, Option<i64>, Option<i64>);
        let db = ferrofin_db::test_support::sqlite_test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let localization = crate::localization_manager::LocalizationManager::new("US");
        let cases: [RatingCase; 7] = [
            (0x7A01, Some("12"), Some(12), None),
            (0x7A02, Some("TV-MA"), Some(17), Some(1)),
            (0x7A03, Some("Rated R"), Some(17), Some(0)),
            (0x7A04, Some("unknown-junk"), None, None),
            (0x7A05, None, None, None),
            (0x7A06, Some("FSK-18"), Some(18), None),
            (0x7A07, Some("CA:R"), Some(18), Some(1)),
        ];
        for (id, rating, _, _) in cases {
            let id = Uuid::from_u128(id);
            seed_named_item(&db, id, BaseItemKind::Movie, "Film").await;
            let mut row = fetch_item(&db, id).await;
            row.official_rating = rating.map(str::to_owned);
            // Stale values a pre-12.0 build (or a parent walk) left behind.
            row.inherited_parental_rating_value = Some(99);
            row.inherited_parental_rating_sub_value = Some(99);
            save_item(&db, &row).await;
        }
        let unrated_rows: i64 = sql::query_scalar(
            r#"SELECT count(*) FROM "BaseItems"
               WHERE "OfficialRating" IS NULL OR "OfficialRating" = ''"#,
        )
        .fetch_one(db.pool())
        .await
        .expect("count");

        let updated = service
            .repair_rating_levels(&localization)
            .await
            .expect("repair");

        // Six rated rows plus every unrated one (upstream's blank-rating
        // update matches the migration placeholder too).
        assert_eq!(
            updated,
            6 + u64::try_from(unrated_rows).expect("count fits")
        );
        for (id, rating, score, sub_score) in cases {
            let row = fetch_item(&db, Uuid::from_u128(id)).await;
            assert_eq!(
                (
                    row.inherited_parental_rating_value,
                    row.inherited_parental_rating_sub_value
                ),
                (score, sub_score),
                "{rating:?}"
            );
        }
        assert_eq!(
            service
                .repair_rating_levels(&localization)
                .await
                .expect("second run"),
            0,
            "the repair runs once per database"
        );
    }

    /// Seeds one `BaseItems` row per `(OfficialRating, Score, SubScore)` with
    /// those stored inherited-rating columns, returning the ids in order.
    async fn seed_rated_rows(
        db: &ferrofin_db::Database,
        rows: &[(&str, Option<i64>, Option<i64>)],
        first_id: u128,
    ) -> Vec<Uuid> {
        use crate::test_support::{fetch_item, save_item, seed_named_item};
        let mut ids = Vec::with_capacity(rows.len());
        for (offset, (rating, score, sub_score)) in (0u128..).zip(rows) {
            let id = Uuid::from_u128(first_id + offset);
            seed_named_item(db, id, BaseItemKind::Movie, "Film").await;
            let mut row = fetch_item(db, id).await;
            row.official_rating = Some((*rating).to_owned());
            row.inherited_parental_rating_value = *score;
            row.inherited_parental_rating_sub_value = *sub_score;
            save_item(db, &row).await;
            ids.push(id);
        }
        ids
    }

    /// The 12.2 key is new: a database whose ratings were last recomputed by
    /// the all-countries pass (`rating_levels_all_countries`, rc7 tables and
    /// scoring) recomputes once more, and then not again.
    #[tokio::test]
    async fn repair_rating_levels_reruns_on_a_database_marked_by_the_all_countries_pass() {
        use crate::test_support::fetch_item;
        let db = ferrofin_db::test_support::sqlite_test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let localization = crate::localization_manager::LocalizationManager::new("US");
        service
            .mark_repair_done("rating_levels_all_countries")
            .await
            .expect("mark the previous pass");
        // What the rc7 scoring stored for a French minimum age.
        let ids = seed_rated_rows(&db, &[("-12", Some(-12), None)], 0x7B01).await;

        assert!(
            service
                .repair_rating_levels(&localization)
                .await
                .expect("repair")
                >= 1
        );
        let row = fetch_item(&db, ids[0]).await;
        assert_eq!(
            (
                row.inherited_parental_rating_value,
                row.inherited_parental_rating_sub_value
            ),
            (Some(12), None)
        );
        assert_eq!(
            service
                .repair_rating_levels(&localization)
                .await
                .expect("second run"),
            0
        );
    }

    /// A database Jellyfin 12.2 already migrated keeps every score its own
    /// `MigrateRatingLevels` stored (US server; the fallback walks US first,
    /// then the tables in file-name order). Before the 12.2 port, `-12` was
    /// rewritten to −12 and `SAM 13` (missing from rc7's `ar.json`) to NULL.
    #[tokio::test]
    async fn adopted_jellyfin_12_2_rating_scores_survive_the_repair() {
        use crate::test_support::fetch_item;
        let db = ferrofin_db::test_support::sqlite_test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let localization = crate::localization_manager::LocalizationManager::new("US");
        let stored: [(&str, Option<i64>, Option<i64>); 6] = [
            ("12A", Some(12), Some(0)),   // gb
            ("FSK 16", Some(16), None),   // de
            ("-12", Some(12), None),      // a bare minimum age
            ("MA15+", Some(15), Some(3)), // au
            ("SAM 13", Some(13), None),   // ar, new in 12.2
            ("PG-13", Some(13), Some(0)), // us
        ];
        let ids = seed_rated_rows(&db, &stored, 0x7C01).await;

        service
            .repair_rating_levels(&localization)
            .await
            .expect("repair");

        for (id, (rating, score, sub_score)) in ids.into_iter().zip(stored) {
            let row = fetch_item(&db, id).await;
            assert_eq!(
                (
                    row.inherited_parental_rating_value,
                    row.inherited_parental_rating_sub_value
                ),
                (score, sub_score),
                "{rating}"
            );
        }
    }

    /// Jellyfin runs `MigrateRatingLevels` once, keyed by its id in
    /// `__EFMigrationsHistory`, and its later scans give unrated episodes back
    /// their series' score. An adopted 12.2 database already ran 12.2's
    /// routine, so the repair must leave those scores alone; one that only ran
    /// 12.1's still gets 12.2's pass, which clears them as upstream does.
    #[rstest::rstest]
    #[case::ran_on_jellyfin_12_2("20260915120000_MigrateRatingLevels", Some(13))]
    #[case::ran_on_jellyfin_12_1("20260910120000_MigrateRatingLevels", None)]
    #[tokio::test]
    async fn repair_rating_levels_skips_a_routine_jellyfin_already_ran(
        #[case] recorded_id: &str,
        #[case] expected_score: Option<i64>,
    ) {
        use crate::test_support::{fetch_item, save_item, seed_named_item};
        let db = ferrofin_db::test_support::sqlite_test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let localization = crate::localization_manager::LocalizationManager::new("US");
        sql::query(
            r#"CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT, "ProductVersion" TEXT)"#,
        )
        .execute(db.writer())
        .await
        .expect("history table");
        sql::query(r#"INSERT INTO "__EFMigrationsHistory" VALUES (?1, '10.0.0')"#)
            .bind(recorded_id)
            .execute(db.writer())
            .await
            .expect("history row");
        // An unrated episode carrying its PG-13 series' score, as a 12.2 scan
        // leaves it.
        let episode = Uuid::from_u128(0x7D01);
        seed_named_item(&db, episode, BaseItemKind::Episode, "Pilot").await;
        let mut row = fetch_item(&db, episode).await;
        row.official_rating = None;
        row.inherited_parental_rating_value = Some(13);
        row.inherited_parental_rating_sub_value = None;
        save_item(&db, &row).await;

        service
            .repair_rating_levels(&localization)
            .await
            .expect("repair");

        let row = fetch_item(&db, episode).await;
        assert_eq!(row.inherited_parental_rating_value, expected_score);
        assert_eq!(
            db.meta_get("rating_levels_v122").await.expect("meta"),
            Some("1".to_owned()),
            "either way the key is recorded"
        );
    }

    /// `series_key_scope`: the language falls through row → library → server,
    /// the folders are every library sharing the series' parent directory
    /// (case-insensitively), and a series with no path falls back to its
    /// `TopParentId` library alone.
    #[test]
    fn series_key_scope_resolves_language_and_folders_like_the_library_manager() {
        use ferrofin_model::configuration::LibraryOptions;
        use ferrofin_model::entities_media::VirtualFolderInfo;
        let (a, b, c) = (
            Uuid::from_u128(0xA),
            Uuid::from_u128(0xB),
            Uuid::from_u128(0xC),
        );
        let folder = |id: Uuid, location: &str, options: LibraryOptions| VirtualFolderInfo {
            item_id: Some(id.to_string()),
            locations: vec![location.to_owned()],
            library_options: Some(options),
            ..VirtualFolderInfo::default()
        };
        let folders = [
            folder(a, "/media/TV/", LibraryOptions::default()),
            folder(
                b,
                "/media/tv",
                LibraryOptions {
                    preferred_metadata_language: Some("de".to_owned()),
                    enable_automatic_series_grouping: false,
                    ..LibraryOptions::default()
                },
            ),
            folder(c, "/media/anime", LibraryOptions::default()),
        ];
        let scope = |top: Uuid, path: Option<&str>, own: Option<&str>| {
            super::series_key_scope(&folders, "en", Some(&guid_to_db(top)), path, own)
        };

        let shared = scope(a, Some("/media/tv/Show"), None);
        assert_eq!(shared.collection_folder_ids, vec![a, b]);
        assert!(
            shared.enable_automatic_series_grouping,
            "library A's options"
        );
        assert_eq!(shared.preferred_metadata_language.as_deref(), Some("en"));

        let german = scope(b, Some("/media/tv/Show"), None);
        assert!(
            !german.enable_automatic_series_grouping,
            "library B's options"
        );
        assert_eq!(german.preferred_metadata_language.as_deref(), Some("de"));
        assert_eq!(
            scope(b, Some("/media/tv/Show"), Some("fr"))
                .preferred_metadata_language
                .as_deref(),
            Some("fr"),
            "the row's own language wins"
        );

        let pathless = scope(c, None, None);
        assert_eq!(pathless.collection_folder_ids, vec![c]);
        assert_eq!(
            scope(c, Some("/elsewhere/Show"), None).collection_folder_ids,
            vec![c],
            "under no library: the TopParentId library"
        );
        // Below a sub-folder of the location: still that library's, as the
        // walk up to the top-level folder finds it.
        assert_eq!(
            scope(a, Some("/media/anime/Shows/Show"), None).collection_folder_ids,
            vec![c]
        );
        // A location's folder is the TopParentId of what it holds; it is no
        // library, so it never stands in for one.
        let collection_folder_ids =
            scope(Uuid::from_u128(9), Some("/elsewhere/Show"), None).collection_folder_ids;
        assert!(
            collection_folder_ids.is_empty(),
            "{collection_folder_ids:?}"
        );
    }

    /// The `series_presentation_keys_v12` repair (Jellyfin 12.0
    /// `RecomputeSeriesPresentationKey`) over a seeded series tree: a series
    /// with a provider id in a shared location gets the id + language + both
    /// folders (ordered), one without gets the `series-{name}` fallback, one in
    /// a grouping-off library keeps its own id; every child is re-pointed by
    /// `SeriesId`, indexed seasons get `{key}-{index:000}` (even under an
    /// unchanged series key), an unindexed season keeps its own key. Runs once.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one seeded tree, asserted from every angle
    async fn repair_series_presentation_keys_recomputes_the_tree() {
        use crate::test_support::{
            fetch_item, save_item, seed_item_of_series, seed_provider_id, seed_top_parented_item,
            set_item_path,
        };
        use ferrofin_model::configuration::LibraryOptions;
        use ferrofin_model::entities_media::VirtualFolderInfo;
        async fn key(db: &ferrofin_db::Database, id: Uuid) -> Option<String> {
            fetch_item(db, id).await.presentation_unique_key
        }
        async fn series_key(db: &ferrofin_db::Database, id: Uuid) -> Option<String> {
            fetch_item(db, id).await.series_presentation_unique_key
        }
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (lib_a, lib_b, lib_c) = (
            Uuid::from_u128(0xA),
            Uuid::from_u128(0xB),
            Uuid::from_u128(0xC),
        );
        let folder = |id: Uuid, location: &str, grouping: bool| VirtualFolderInfo {
            item_id: Some(id.to_string()),
            locations: vec![location.to_owned()],
            library_options: Some(LibraryOptions {
                enable_automatic_series_grouping: grouping,
                ..LibraryOptions::default()
            }),
            ..VirtualFolderInfo::default()
        };
        let folders = [
            folder(lib_a, "/media/tv", true),
            folder(lib_b, "/media/tv", true),
            folder(lib_c, "/media/anime", false),
        ];
        let (grouped, named, ungrouped) = (
            Uuid::from_u128(0x5E01),
            Uuid::from_u128(0x5E02),
            Uuid::from_u128(0x5E03),
        );
        for (id, name, lib, path) in [
            (grouped, "Breaking Bad", lib_a, "/media/tv/Breaking Bad"),
            (named, "The Office", lib_a, "/media/tv/The Office"),
            (
                ungrouped,
                "Cowboy Bebop",
                lib_c,
                "/media/anime/Cowboy Bebop",
            ),
        ] {
            seed_top_parented_item(&db, id, BaseItemKind::Series, name, lib).await;
            set_item_path(&db, id, path).await;
        }
        seed_provider_id(&db, grouped, "Tvdb", "81189").await;
        // Children: two indexed seasons + a specials season + an episode under
        // the grouped series, one indexed season under the ungrouped one.
        let (s1, s2, specials, ep, s3) = (
            Uuid::from_u128(0x5A01),
            Uuid::from_u128(0x5A02),
            Uuid::from_u128(0x5A03),
            Uuid::from_u128(0x5A04),
            Uuid::from_u128(0x5A05),
        );
        for (id, kind, name, series, index) in [
            (s1, BaseItemKind::Season, "Season 1", grouped, Some(1)),
            (s2, BaseItemKind::Season, "Season 2", grouped, Some(2)),
            (specials, BaseItemKind::Season, "Specials", grouped, None),
            (ep, BaseItemKind::Episode, "Pilot", grouped, Some(1)),
            (s3, BaseItemKind::Season, "Session 1", ungrouped, Some(1)),
        ] {
            seed_item_of_series(&db, id, kind, name, series).await;
            let mut row = fetch_item(&db, id).await;
            row.index_number = index;
            row.series_presentation_unique_key = Some("stale".to_owned());
            save_item(&db, &row).await;
        }
        // The pre-12.0 state: every series keyed on its own id.
        for id in [grouped, named, ungrouped] {
            super::seed_presentation_key(&db, id, &id.as_simple().to_string()).await;
        }

        let updated = service
            .repair_series_presentation_keys(&folders, "en")
            .await
            .expect("repair");

        let grouped_key = format!("81189-en-{}-{}", lib_a.as_simple(), lib_b.as_simple());
        assert_eq!(
            key(&db, grouped).await.as_deref(),
            Some(grouped_key.as_str())
        );
        assert_eq!(
            key(&db, named).await.as_deref(),
            Some(
                format!(
                    "series-the office-en-{}-{}",
                    lib_a.as_simple(),
                    lib_b.as_simple()
                )
                .as_str()
            )
        );
        let own = ungrouped.as_simple().to_string();
        assert_eq!(key(&db, ungrouped).await.as_deref(), Some(own.as_str()));
        for child in [s1, s2, specials, ep] {
            assert_eq!(
                series_key(&db, child).await.as_deref(),
                Some(grouped_key.as_str())
            );
        }
        assert_eq!(
            key(&db, s1).await.as_deref(),
            Some(format!("{grouped_key}-001").as_str())
        );
        assert_eq!(
            key(&db, s2).await.as_deref(),
            Some(format!("{grouped_key}-002").as_str())
        );
        assert_eq!(
            key(&db, specials).await.as_deref(),
            Some(specials.as_simple().to_string().as_str()),
            "a season without an index number keeps the base key"
        );
        assert_eq!(
            series_key(&db, s3).await.as_deref(),
            Some("stale"),
            "an unchanged series re-points nothing by SeriesId"
        );
        assert_eq!(
            key(&db, s3).await.as_deref(),
            Some(format!("{own}-001").as_str()),
            "…but its indexed season is still recomputed"
        );
        // grouped + named series rows, four children re-pointed, three seasons.
        assert_eq!(updated, 2 + 4 + 3);
        assert_eq!(
            service
                .repair_series_presentation_keys(&folders, "en")
                .await
                .expect("second run"),
            0,
            "the repair runs once per database"
        );
    }

    /// `repoint_series_children` is the scan-time half of the same rule: rows
    /// matched by `SeriesId` take the key, indexed seasons rebuild their own,
    /// another series' children are untouched, and a repeat is a no-op.
    #[tokio::test]
    async fn repoint_series_children_follows_series_id_not_the_old_key() {
        use crate::test_support::{fetch_item, save_item, seed_item_of_series, seed_named_item};
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (series, other) = (Uuid::from_u128(0x5E11), Uuid::from_u128(0x5E12));
        seed_named_item(&db, series, BaseItemKind::Series, "Show").await;
        seed_named_item(&db, other, BaseItemKind::Series, "Other").await;
        let (season, episode, other_season) = (
            Uuid::from_u128(0x5A11),
            Uuid::from_u128(0x5A12),
            Uuid::from_u128(0x5A13),
        );
        for (id, kind, owner) in [
            (season, BaseItemKind::Season, series),
            (episode, BaseItemKind::Episode, series),
            (other_season, BaseItemKind::Season, other),
        ] {
            seed_item_of_series(&db, id, kind, "child", owner).await;
            let mut row = fetch_item(&db, id).await;
            row.index_number = Some(3);
            // Both series' children share the OLD key — the case that made
            // upstream scope by SeriesId.
            row.series_presentation_unique_key = Some("shared-old-key".to_owned());
            save_item(&db, &row).await;
        }

        let updated = service
            .repoint_series_children(series, "81189-en-lib")
            .await
            .expect("repoint");

        assert_eq!(updated, 3, "two children re-pointed, one season rekeyed");
        for id in [season, episode] {
            assert_eq!(
                fetch_item(&db, id)
                    .await
                    .series_presentation_unique_key
                    .as_deref(),
                Some("81189-en-lib")
            );
        }
        assert_eq!(
            fetch_item(&db, season)
                .await
                .presentation_unique_key
                .as_deref(),
            Some("81189-en-lib-003")
        );
        assert_eq!(
            fetch_item(&db, other_season)
                .await
                .series_presentation_unique_key
                .as_deref(),
            Some("shared-old-key"),
            "the other series' child keeps the shared old key"
        );
        assert_eq!(
            service
                .repoint_series_children(series, "81189-en-lib")
                .await
                .expect("repeat"),
            0
        );
    }

    /// The rows [`folder_aggregates_follow_the_ancestor_closure`] seeds: a
    /// music artist over an album over three tracks (one virtual, one with no
    /// runtime) plus a disc folder, and a series over a season over two
    /// episodes (one virtual, newer than the real one).
    async fn seed_folder_tree(
        db: &ferrofin_db::Database,
    ) -> (Uuid, Uuid, Uuid, chrono::DateTime<chrono::Utc>) {
        use chrono::TimeZone as _;
        use ferrofin_db::entities::base_items::BaseItemEntity;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (artist, album, disc) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (series, season) = (Uuid::new_v4(), Uuid::new_v4());
        let at = |d| chrono::Utc.with_ymd_and_hms(2024, 1, d, 0, 0, 0).unwrap();
        let row = |id: Uuid, kind, folder: bool| BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(kind).unwrap().to_owned(),
            is_folder: folder,
            ..BaseItemEntity::default()
        };
        let mut rows = vec![
            row(artist, BaseItemKind::MusicArtist, true),
            BaseItemEntity {
                run_time_ticks: Some(7),
                ..row(album, BaseItemKind::MusicAlbum, true)
            },
            row(disc, BaseItemKind::Folder, true),
            row(series, BaseItemKind::Series, true),
            row(season, BaseItemKind::Season, true),
        ];
        let mut tracks = Vec::new();
        for (ticks, virtual_item) in [(Some(10), false), (None, false), (Some(5), true)] {
            let id = Uuid::new_v4();
            tracks.push(id);
            rows.push(BaseItemEntity {
                run_time_ticks: ticks,
                is_virtual_item: virtual_item,
                ..row(id, BaseItemKind::Audio, false)
            });
        }
        let mut episodes = Vec::new();
        for (day, virtual_item) in [(3, false), (9, true)] {
            let id = Uuid::new_v4();
            episodes.push(id);
            rows.push(BaseItemEntity {
                date_created: Some(at(day)),
                is_virtual_item: virtual_item,
                ..row(id, BaseItemKind::Episode, false)
            });
        }
        service.save_items(&rows).await.expect("seed");
        service.set_ancestors(album, &[artist]).await.unwrap();
        service.set_ancestors(disc, &[album, artist]).await.unwrap();
        for track in tracks {
            service
                .set_ancestors(track, &[disc, album, artist])
                .await
                .unwrap();
        }
        service.set_ancestors(season, &[series]).await.unwrap();
        for episode in episodes {
            service
                .set_ancestors(episode, &[season, series])
                .await
                .unwrap();
        }
        (artist, album, series, at(3))
    }

    /// A series' last-media date takes the children `GetCachedChildren`
    /// lists: a local version (owned, no extra) and a version merged onto a
    /// primary in the same library are not among them; a version merged onto
    /// a primary in another library is (`ApplyAlternateVersionFiltering`
    /// hides only a same-library one).
    #[tokio::test]
    async fn last_media_added_skips_versions_of_a_same_library_primary() {
        use chrono::TimeZone as _;
        use ferrofin_db::entities::base_items::BaseItemEntity;
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let at = |d| chrono::Utc.with_ymd_and_hms(2024, 2, d, 0, 0, 0).unwrap();
        let (library, other_library) = (Uuid::new_v4(), Uuid::new_v4());
        let (series, primary, local, merged, elsewhere) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let episode = |id: Uuid, day: u32, top: Uuid| BaseItemEntity {
            id: guid_to_db(id),
            type_: stored_type_name(BaseItemKind::Episode).unwrap().to_owned(),
            date_created: Some(at(day)),
            top_parent_id: Some(guid_to_db(top)),
            ..BaseItemEntity::default()
        };
        let rows = vec![
            BaseItemEntity {
                id: guid_to_db(series),
                type_: stored_type_name(BaseItemKind::Series).unwrap().to_owned(),
                is_folder: true,
                ..BaseItemEntity::default()
            },
            episode(primary, 1, library),
            BaseItemEntity {
                owner_id: Some(guid_to_db(primary)),
                primary_version_id: Some(guid_to_db(primary)),
                ..episode(local, 5, library)
            },
            BaseItemEntity {
                primary_version_id: Some(guid_to_db(primary)),
                ..episode(merged, 6, library)
            },
        ];
        service.save_items(&rows).await.expect("seed");
        for id in [primary, local, merged] {
            service.set_ancestors(id, &[series]).await.unwrap();
        }
        let added = |service: &FerrofinItemPersistenceService| {
            let service = service.clone();
            async move { service.folder_last_media_added(&[series]).await.unwrap()[&series].aggregate }
        };
        assert_eq!(added(&service).await, Some(at(1)), "versions skipped");

        // A version merged onto the primary from another library counts.
        service
            .save_items(&[BaseItemEntity {
                primary_version_id: Some(guid_to_db(primary)),
                ..episode(elsewhere, 7, other_library)
            }])
            .await
            .expect("seed");
        service.set_ancestors(elsewhere, &[series]).await.unwrap();
        assert_eq!(added(&service).await, Some(at(7)));
    }

    /// `UpdateCumulativeRunTimeTicks` / `UpdateDateLastMediaAdded`
    /// (`MetadataService.cs:485-541`) as one aggregate read each: the runtime
    /// sums every non-folder descendant (a missing runtime counts 0, a virtual
    /// track counts), the last-media date takes the latest `DateCreated` of the
    /// non-folder, NON-VIRTUAL descendants, a folder with neither answers 0 /
    /// `None`, and an unknown id is absent. The targeted writes change only
    /// their own column, and only when it moved.
    #[tokio::test]
    async fn folder_aggregates_follow_the_ancestor_closure() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (artist, album, series, newest) = seed_folder_tree(&db).await;
        let unknown = Uuid::new_v4();

        let sums = service
            .folder_run_time_sums(
                &[artist, album, series, unknown],
                &[BaseItemKind::Audio, BaseItemKind::AudioBook],
            )
            .await
            .expect("sums");
        assert_eq!(sums[&artist].aggregate, Some(15));
        assert_eq!(sums[&artist].stored, None);
        assert_eq!(sums[&album].aggregate, Some(15));
        assert_eq!(sums[&album].stored, Some(7));
        assert_eq!(
            sums[&series].aggregate,
            Some(0),
            "no runtime under the series"
        );
        assert!(!sums.contains_key(&unknown));

        let added = service
            .folder_last_media_added(&[series, artist, unknown])
            .await
            .expect("dates");
        assert_eq!(
            added[&series].aggregate,
            Some(newest),
            "the virtual episode is skipped"
        );
        assert_eq!(added[&series].stored, None);
        assert_eq!(
            added[&artist].aggregate, None,
            "tracks carry no DateCreated"
        );
        assert!(!added.contains_key(&unknown));

        assert!(service.update_run_time_ticks(album, 15).await.unwrap());
        assert!(
            !service.update_run_time_ticks(album, 15).await.unwrap(),
            "unchanged"
        );
        assert!(
            service
                .update_date_last_media_added(series, Some(newest))
                .await
                .unwrap()
        );
        assert!(
            !service
                .update_date_last_media_added(series, Some(newest))
                .await
                .unwrap()
        );
        let row = crate::test_support::fetch_item(&db, series).await;
        assert_eq!(row.date_last_media_added, Some(newest));
        assert!(
            row.date_last_saved.is_some(),
            "a write that moves the value stamps DateLastSaved, as upstream's save does"
        );
        let saved = row.date_last_saved;
        assert!(
            !service
                .update_date_last_media_added(series, Some(newest))
                .await
                .unwrap()
        );
        assert_eq!(
            crate::test_support::fetch_item(&db, series)
                .await
                .date_last_saved,
            saved,
            "an unmoved value writes nothing"
        );
        assert!(
            crate::test_support::fetch_item(&db, album)
                .await
                .date_last_saved
                .is_some(),
            "the runtime write stamps it too"
        );

        let at = newest + chrono::TimeDelta::days(1);
        assert_eq!(
            service
                .stamp_date_last_refreshed(&[artist, album, unknown], at)
                .await
                .unwrap(),
            2
        );
        let row = crate::test_support::fetch_item(&db, artist).await;
        assert_eq!(row.date_last_refreshed, Some(at));
        assert_eq!(
            row.date_last_saved,
            Some(at),
            "the refresh's save: upstream saves a first refresh"
        );
    }

    #[tokio::test]
    async fn setting_the_refresh_stamp_moves_nothing_else() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let item = Uuid::new_v4();
        seed_item(&db, item, BaseItemKind::Movie).await;
        let at = chrono::Utc::now();
        service
            .stamp_date_last_refreshed(&[item], at)
            .await
            .unwrap();
        let stamped = crate::test_support::fetch_item(&db, item).await;
        assert!(stamped.date_last_refreshed.is_some());

        assert!(service.set_date_last_refreshed(item, None).await.unwrap());

        let row = crate::test_support::fetch_item(&db, item).await;
        assert_eq!(row.date_last_refreshed, None);
        assert_eq!(row.date_last_saved, stamped.date_last_saved);

        // At the stored precision, as a stamp the scan read back is.
        let earlier = stamped.date_last_refreshed.unwrap() - chrono::TimeDelta::days(3);
        assert!(
            service
                .set_date_last_refreshed(item, Some(earlier))
                .await
                .unwrap()
        );
        let row = crate::test_support::fetch_item(&db, item).await;
        assert_eq!(row.date_last_refreshed, Some(earlier), "put back");
        assert_eq!(row.date_last_saved, stamped.date_last_saved);
        assert!(
            !service
                .set_date_last_refreshed(Uuid::new_v4(), None)
                .await
                .unwrap(),
            "no such row"
        );
    }

    /// `EXPLAIN QUERY PLAN` for `sql` with `binds` parameters, one `detail`
    /// per step, outer to inner.
    async fn query_plan(db: &ferrofin_db::Database, sql: &str, binds: usize) -> Vec<String> {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut query =
            sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain.as_str()));
        for _ in 0..binds {
            query = query.bind("x");
        }
        query
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect()
    }

    /// A series' path-less seasons are read from its children, sought on
    /// `IX_BaseItems_ParentId` — never from the path index (every path-less
    /// row) or the type index (every season).
    #[tokio::test]
    async fn pathless_seasons_seek_by_parent() {
        let db = test_db().await;
        for n in [1, 3] {
            let plan = query_plan(&db, &super::pathless_seasons_sql(n), n + 1).await;
            assert!(
                plan.iter()
                    .any(|s| s.starts_with("SEARCH") && s.contains("IX_BaseItems_ParentId")),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")
                    || s.contains("IX_BaseItems_Path")
                    || s.contains("Type")),
                "{plan:?}"
            );
        }
    }

    #[tokio::test]
    async fn owned_extra_pruning_seeks_only_its_scope() {
        let db = test_db().await;
        for roots in [0, 1, 3] {
            let plan =
                query_plan(&db, &super::owned_extra_items_sql(2, roots), 2 + 3 * roots).await;
            let (owner_key, extra_key) = if roots == 0 {
                ("TopParentId=?", "OwnerId=?")
            } else {
                ("Id=?", "IX_BaseItems_Path")
            };
            assert!(
                plan.iter()
                    .any(|s| s.contains("SEARCH p") && s.contains(owner_key)),
                "{plan:?}"
            );
            assert!(
                plan.iter()
                    .any(|s| s.contains("SEARCH e") && s.contains(extra_key)),
                "{plan:?}"
            );
            assert!(!plan.iter().any(|s| s.starts_with("SCAN")), "{plan:?}");
        }
    }

    /// Both folder aggregates must reach each folder by its primary key and
    /// sum its descendants from the ANCESTOR CLOSURE — `AncestorIds` sought by
    /// `ParentItemId`, each child by its id — never from a `BaseItems` index
    /// (`IsFolder`, `TopParentId`, …), which would walk every item in the
    /// library per folder. The `CROSS JOIN` in the statements pins it.
    #[tokio::test]
    async fn folder_aggregates_seek_from_the_ancestor_closure() {
        let db = test_db().await;
        for (sql, binds) in [
            (super::folder_run_time_sums_sql(3, 2), 5),
            (super::folder_last_media_added_sql(3), 3),
        ] {
            let plan = query_plan(&db, &sql, binds).await;
            assert!(
                plan.iter().any(|s| s.starts_with("SEARCH f USING")
                    && s.contains("sqlite_autoindex_BaseItems_1")
                    && s.contains("Id=?")),
                "the folders by primary key, got: {plan:?}"
            );
            let a = plan
                .iter()
                .position(|s| {
                    s.starts_with("SEARCH a USING") && s.contains("IX_AncestorIds_ParentItemId")
                })
                .unwrap_or_else(|| panic!("AncestorIds by ParentItemId, got: {plan:?}"));
            let c = plan
                .iter()
                .position(|s| {
                    s.starts_with("SEARCH c USING")
                        && s.contains("sqlite_autoindex_BaseItems_1")
                        && s.contains("Id=?")
                })
                .unwrap_or_else(|| panic!("each child by its id, got: {plan:?}"));
            assert!(a < c, "the closure drives the children, got: {plan:?}");
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan of any table, got: {plan:?}"
            );
        }
    }

    /// The selections every library validation's closing passes run
    /// (never-refreshed by-name artists and studios, superseded by-name
    /// artists), and the lookup of a by-name row, seek `BaseItems` by `Type`
    /// — never a scan of the table,
    /// which on an unchanged rescan of a large library would be the pass's
    /// whole cost.
    #[tokio::test]
    async fn the_closing_pass_selections_seek_by_type() {
        let db = test_db().await;
        for (sql, binds) in [
            (super::never_refreshed_ids_sql(true), 1),
            (super::never_refreshed_ids_sql(false), 1),
            (super::SUPERSEDED_BY_NAME_ARTISTS_SQL, 1),
            (super::BY_NAME_ID_SQL, 2),
        ] {
            let plan = query_plan(&db, sql, binds).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan of any table, got: {plan:?}"
            );
            assert!(
                plan.iter()
                    .filter(|s| s.starts_with("SEARCH"))
                    .all(|s| s.contains("(Type=?")),
                "every read sought by Type, got: {plan:?}"
            );
        }
        let plan = query_plan(&db, super::BY_NAME_ID_SQL, 2).await;
        assert!(
            plan.iter()
                .any(|s| s.contains("IX_BaseItems_Type_CleanName (Type=? AND CleanName=?)")),
            "the by-name row by Type and CleanName, got: {plan:?}"
        );
        let plan = query_plan(&db, super::SUPERSEDED_BY_NAME_ARTISTS_SQL, 1).await;
        assert!(
            // SQLite 3.50+ words a correlated subquery's seek `SEARCH f EXISTS
            // USING …`; older versions `SEARCH f USING …`.
            plan.iter().any(|s| s.starts_with("SEARCH f ")
                && s.contains("IX_BaseItems_Type_CleanName")
                && s.contains("CleanName=?")),
            "the folder twin by Type and CleanName, got: {plan:?}"
        );

        // The dead by-name artists: the artists by Type, each one's values
        // by Type and CleanValue, and each value's maps by its id.
        let plan = query_plan(&db, super::DEAD_BY_NAME_ARTISTS_SQL, 1).await;
        assert!(
            !plan.iter().any(|s| s.starts_with("SCAN")),
            "no scan of any table, got: {plan:?}"
        );
        for (table, index) in [
            ("b ", "(Type=?"),
            (
                "v ",
                "IX_ItemValues_Type_CleanValue (Type=? AND CleanValue=?)",
            ),
            ("m ", "(ItemValueId=?)"),
        ] {
            assert!(
                plan.iter()
                    .any(|s| s.starts_with("SEARCH") && s.contains(table) && s.contains(index)),
                "{table}sought by {index}, got: {plan:?}"
            );
        }
    }

    /// The `ItemValues` prune every deletion runs reads each value's maps
    /// through the map's primary key, never a scan of `ItemValuesMap`.
    #[tokio::test]
    async fn the_item_values_prune_seeks_each_values_maps() {
        let db = test_db().await;
        let plan = query_plan(&db, super::PRUNE_ORPHAN_ITEM_VALUES_SQL, 0).await;
        assert!(
            plan.iter()
                .any(|s| s.starts_with("SEARCH m") && s.contains("(ItemValueId=?)")),
            "the maps sought by ItemValueId, got: {plan:?}"
        );
        assert!(
            !plan.iter().any(|s| s.starts_with("SCAN m")),
            "never a scan of the maps, got: {plan:?}"
        );
    }

    /// `set_parent_ancestors`' two statements walk the chain once, never once
    /// per stored row, and seek the items' rows by id.
    #[tokio::test]
    async fn the_parent_ancestor_writes_walk_the_chain_once() {
        let db = test_db().await;
        for sql in [
            super::REMOVE_STALE_PARENT_ANCESTORS_SQL,
            super::ADD_PARENT_ANCESTORS_SQL,
        ] {
            let plan = query_plan(&db, sql, 1).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("CORRELATED")),
                "the chain walked once, got: {plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|s| s.starts_with("SCAN BaseItems") || s.starts_with("SCAN AncestorIds")),
                "never a scan of the items or the ancestors, got: {plan:?}"
            );
        }
        let plan = query_plan(&db, super::REMOVE_STALE_PARENT_ANCESTORS_SQL, 1).await;
        assert!(
            plan.iter()
                .any(|s| s.starts_with("SEARCH AncestorIds") && s.contains("(ItemId=?)")),
            "the items' ancestor rows sought by ItemId, got: {plan:?}"
        );
    }

    /// The credits read before a deletion seeks each closure item's credit
    /// rows by `ItemId`, never a scan of every credit in the library.
    #[tokio::test]
    async fn the_closure_credits_read_seeks_each_items_credits() {
        let db = test_db().await;
        let plan = query_plan(&db, super::CLOSURE_CREDITS_SQL, 1).await;
        assert!(
            plan.iter()
                .any(|s| s.starts_with("SEARCH PeopleBaseItemMap") && s.contains("(ItemId=?)")),
            "the credits sought by ItemId, got: {plan:?}"
        );
        assert!(
            !plan.iter().any(|s| s.starts_with("SCAN PeopleBaseItemMap")),
            "never a scan of the credits, got: {plan:?}"
        );
    }

    /// The two persisted selections over real rows: a never-refreshed row of
    /// the kind (in no library, when asked), and a by-name artist whose
    /// `CleanName` a library artist carries.
    #[tokio::test]
    async fn the_closing_pass_selections_pick_the_rows_they_name() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let library = Uuid::from_u128(0x10);
        let row = |id: u128, kind: BaseItemKind, name: &str, top: Option<Uuid>, refreshed: bool| {
            ferrofin_db::entities::base_items::BaseItemEntity {
                id: guid_to_db(Uuid::from_u128(id)),
                type_: stored_type_name(kind).unwrap_or_default().to_owned(),
                name: Some(name.to_owned()),
                clean_name: Some(crate::text_util::get_clean_value(name)),
                is_folder: true,
                top_parent_id: top.map(guid_to_db),
                date_last_refreshed: refreshed.then(chrono::Utc::now),
                ..Default::default()
            }
        };
        svc.save_items(&[
            row(0x10, BaseItemKind::CollectionFolder, "Music", None, true),
            row(
                0x21,
                BaseItemKind::MusicArtist,
                "Miles Davis",
                Some(library),
                false,
            ),
            row(0x22, BaseItemKind::MusicArtist, "Miles Davis", None, true),
            row(0x23, BaseItemKind::MusicArtist, "Gil Evans", None, false),
            row(0x31, BaseItemKind::Studio, "Blue Note", None, false),
            row(0x32, BaseItemKind::Studio, "Columbia", None, true),
        ])
        .await
        .expect("seed");
        assert_eq!(
            svc.never_refreshed_ids(BaseItemKind::MusicArtist, true)
                .await
                .unwrap(),
            vec![Uuid::from_u128(0x23)],
            "the by-name artist never refreshed, not the library one"
        );
        assert_eq!(
            svc.never_refreshed_ids(BaseItemKind::MusicArtist, false)
                .await
                .unwrap(),
            vec![Uuid::from_u128(0x21), Uuid::from_u128(0x23)]
        );
        assert_eq!(
            svc.never_refreshed_ids(BaseItemKind::Studio, false)
                .await
                .unwrap(),
            vec![Uuid::from_u128(0x31)]
        );
        assert_eq!(
            svc.superseded_by_name_artists().await.unwrap(),
            vec![Uuid::from_u128(0x22)],
            "only the by-name twin of a library artist"
        );
    }

    /// A deletion drops the `ItemValues` rows only the deleted items mapped
    /// to (`ItemPersistenceService.cs:149`), and the dead-artist selection
    /// then names the by-name artist no item credits any more: never one a
    /// remaining item credits, a locked one, or a library artist.
    #[tokio::test]
    async fn a_deletion_prunes_unmapped_values_and_the_dead_artists_follow() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let row = |id: u128, kind: BaseItemKind, name: &str, parent: Option<u128>| {
            ferrofin_db::entities::base_items::BaseItemEntity {
                id: guid_to_db(Uuid::from_u128(id)),
                type_: stored_type_name(kind).unwrap_or_default().to_owned(),
                name: Some(name.to_owned()),
                clean_name: Some(crate::text_util::get_clean_value(name)),
                is_folder: kind != BaseItemKind::Audio,
                parent_id: parent.map(|p| guid_to_db(Uuid::from_u128(p))),
                ..Default::default()
            }
        };
        let (kept, gone) = (Uuid::from_u128(0x41), Uuid::from_u128(0x42));
        svc.save_items(&[
            row(0x10, BaseItemKind::Folder, "Jazz", None),
            row(0x41, BaseItemKind::Audio, "So What", Some(0x10)),
            row(0x42, BaseItemKind::Audio, "Alone Together", Some(0x10)),
            row(0x43, BaseItemKind::MusicArtist, "Art Pepper", Some(0x10)),
        ])
        .await
        .expect("seed");
        svc.save_item_values(kept, &[(1, "Miles Davis".to_owned())])
            .await
            .expect("values");
        svc.save_item_values(gone, &[(0, "Chet Baker".to_owned())])
            .await
            .expect("values");
        let now = chrono::Utc::now();
        let by_name = |name: &'static str| {
            let svc = &svc;
            async move {
                svc.ensure_by_name_item(
                    BaseItemKind::MusicArtist,
                    name,
                    "/metadata/artists",
                    now,
                    now,
                )
                .await
                .expect("by-name artist")
                .expect("an id")
            }
        };
        let chet = by_name("Chet Baker").await;
        by_name("Miles Davis").await;
        let bill = by_name("Bill Evans").await;
        sql::query(r#"UPDATE "BaseItems" SET "IsLocked" = 1 WHERE "Id" = ?1"#)
            .bind(guid_to_db(bill))
            .execute(db.pool())
            .await
            .expect("lock");
        assert_eq!(
            svc.dead_by_name_artists().await.unwrap(),
            Vec::<Uuid>::new(),
            "every unlocked by-name artist is still credited"
        );

        svc.delete_items(&[gone]).await.expect("delete");

        let values: Vec<String> =
            sql::query_scalar(r#"SELECT "Value" FROM "ItemValues" ORDER BY 1"#)
                .fetch_all(db.pool())
                .await
                .expect("values");
        assert_eq!(
            values,
            ["Miles Davis"],
            "only the value an item still maps to stays"
        );
        assert_eq!(
            svc.dead_by_name_artists().await.unwrap(),
            vec![chet],
            "the artist only the deleted track credited"
        );
    }

    /// A folder with no media stores `DateLastMediaAdded` as `NULL` —
    /// upstream's `DateTime.MinValue`, which its mapper persists as `NULL`
    /// (`BaseItemMapper.cs:418`) — and a write of the same value is none.
    #[tokio::test]
    async fn an_unset_last_media_date_is_stored_as_null() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let series = Uuid::from_u128(0x51);
        let at = chrono::DateTime::parse_from_rfc3339("2026-09-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        svc.save_items(&[ferrofin_db::entities::base_items::BaseItemEntity {
            id: guid_to_db(series),
            type_: stored_type_name(BaseItemKind::Series)
                .unwrap_or_default()
                .to_owned(),
            name: Some("Charlie".to_owned()),
            is_folder: true,
            date_last_media_added: Some(at),
            ..Default::default()
        }])
        .await
        .expect("seed");
        assert!(
            svc.update_date_last_media_added(series, None)
                .await
                .unwrap()
        );
        assert_eq!(
            crate::test_support::fetch_item(&db, series)
                .await
                .date_last_media_added,
            None
        );
        assert!(
            !svc.update_date_last_media_added(series, None)
                .await
                .unwrap()
        );
        assert!(
            svc.update_date_last_media_added(series, Some(at))
                .await
                .unwrap()
        );
        assert!(
            !svc.update_date_last_media_added(series, Some(at))
                .await
                .unwrap()
        );
    }

    /// The path-scoped scan's reads seek by path (and a path-less row by its
    /// parent) — never a walk of `BaseItems` or of the library's
    /// `TopParentId` rows: the library monitor's changed-path lookup
    /// (`FindByPath`), and the pruning of a watcher/webhook or folder scan,
    /// whose rows are the scanned roots' only. The same whether the library
    /// is read by its collection folder alone (a native library) or with
    /// the physical folders an adopted one's rows may still carry.
    #[tokio::test]
    async fn the_path_scoped_reads_seek_by_path() {
        let db = test_db().await;
        // An alternate version's primary is a primary-key probe of `p`
        // (`prune_candidate_terms`), never a walk.
        let primary_probe = |s: &String| {
            s.starts_with("SEARCH p ") && s.contains("sqlite_autoindex_BaseItems_1 (Id=?)")
        };
        // Up to the largest chunk each read binds: 166 roots (three binds
        // each, after the library's top parents), 500 paths and parent ids.
        for (tops, roots) in [(1, 1), (1, 3), (1, 166), (2, 1), (2, 3), (2, 166), (4, 165)] {
            let binds = tops + 3 * roots;
            let n = format!("{tops} top parents, {roots} roots");
            let plan = query_plan(&db, &super::items_under_roots_sql(tops, roots), binds).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan (n={n}), got: {plan:?}"
            );
            let seeks: Vec<&String> = plan
                .iter()
                .filter(|s| s.starts_with("SEARCH") && !primary_probe(s))
                .collect();
            assert!(
                !seeks.is_empty()
                    && seeks.iter().all(|s| s.starts_with("SEARCH bi ")
                        && s.contains("IX_BaseItems_Path")
                        && (s.contains("Path=?") || s.contains("Path>? AND Path<?"))),
                "each root and range an IX_BaseItems_Path seek (n={n}), got: {plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.contains("TopParentId")),
                "never through a TopParentId index (n={n}), got: {plan:?}"
            );

            let plan = query_plan(&db, &super::pathless_children_sql(tops, roots), binds).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan (n={n}), got: {plan:?}"
            );
            assert!(
                plan.iter().any(|s| s.starts_with("SEARCH")
                    && s.contains("IX_BaseItems_ParentId")
                    && s.contains("ParentId=?")),
                "the children by IX_BaseItems_ParentId (n={n}), got: {plan:?}"
            );
            assert!(
                plan.iter()
                    .filter(|s| s.starts_with("SEARCH") && !primary_probe(s))
                    .all(|s| s.contains("IX_BaseItems_ParentId")
                        || (s.contains("IX_BaseItems_Path")
                            && (s.contains("Path=?") || s.contains("Path>? AND Path<?")))),
                "the parents by the roots' IX_BaseItems_Path seeks (n={n}), got: {plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "no sort (n={n}), got: {plan:?}"
            );
        }
        for n in [1, 3, 500] {
            let plan = query_plan(&db, &super::items_at_paths_sql(n), n).await;
            assert!(
                plan.iter()
                    .all(|s| s.starts_with("SEARCH") && s.contains("IX_BaseItems_Path")),
                "every path an IX_BaseItems_Path seek (n={n}), got: {plan:?}"
            );
            let plan = query_plan(&db, &super::child_links_sql(n), n).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan (n={n}), got: {plan:?}"
            );
            let seeks: Vec<&String> = plan.iter().filter(|s| s.starts_with("SEARCH")).collect();
            assert!(
                seeks
                    .iter()
                    .any(|s| s.contains("IX_BaseItems_ParentId") && s.contains("ParentId=?"))
                    && seeks
                        .iter()
                        .any(|s| s.contains("IX_BaseItems_SeasonId") && s.contains("SeasonId=?"))
                    && seeks
                        .iter()
                        .any(|s| s.contains("IX_BaseItems_OwnerId") && s.contains("OwnerId=?"))
                    && seeks.iter().all(|s| s.contains("IX_BaseItems_ParentId")
                        || s.contains("IX_BaseItems_SeasonId")
                        || s.contains("IX_BaseItems_OwnerId")),
                "the children by ParentId, SeasonId and OwnerId (n={n}), got: {plan:?}"
            );
        }
    }

    /// The library scan's prune read (`library_items`) seeks each top parent
    /// by a `TopParentId` index and filters the rest — an alternate's
    /// primary a primary-key probe — with no sort: ordering some 20,000
    /// rows, as the item repository's library read did, spilled to a temp
    /// file on every scan (0.2 MB → 20.1 MB written by an unchanged
    /// rescan).
    #[tokio::test]
    async fn the_library_read_seeks_by_top_parent() {
        let db = test_db().await;
        for tops in [1, 2, 4] {
            let plan = query_plan(&db, &super::library_items_sql(tops), tops).await;
            assert!(
                !plan.iter().any(|s| s.starts_with("SCAN")),
                "no scan ({tops} top parents), got: {plan:?}"
            );
            assert!(
                !plan.iter().any(|s| s.contains("TEMP B-TREE")),
                "no sort ({tops} top parents), got: {plan:?}"
            );
            let seeks: Vec<&String> = plan.iter().filter(|s| s.starts_with("SEARCH")).collect();
            assert!(
                seeks
                    .iter()
                    .any(|s| s.starts_with("SEARCH bi ") && s.contains("(TopParentId=?")),
                "the library by a TopParentId seek ({tops} top parents), got: {plan:?}"
            );
            assert!(
                seeks.iter().all(
                    |s| (s.starts_with("SEARCH bi ") && s.contains("(TopParentId=?"))
                        || (s.starts_with("SEARCH p ")
                            && s.contains("sqlite_autoindex_BaseItems_1 (Id=?)"))
                ),
                "nothing else sought ({tops} top parents), got: {plan:?}"
            );
        }
    }

    /// `items_in_scope` returns the library's rows at or under the roots
    /// (component-wise: not a sibling whose name starts alike, whatever byte
    /// follows the prefix, nor one differing in case) and the path-less
    /// children of those rows — nothing else of the library, and nothing of
    /// another library under the same path. `child_links` returns the rows
    /// under the given parents.
    #[tokio::test]
    async fn items_in_scope_reads_the_rows_under_the_roots_and_the_pathless_children() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (library, other) = (Uuid::from_u128(0x10), Uuid::from_u128(0x11));
        let rows = [
            (0x1, "/tv/Show", Some(library), None),
            (0x2, "/tv/Show/Season 1", Some(library), Some(0x1)),
            (0x3, "/tv/Show/Season 1/e1.mkv", Some(library), Some(0x2)),
            (0x4, "/tv/Show (2019)", Some(library), None),
            (0x5, "/tv/Show2/e.mkv", Some(library), None),
            (0x6, "/tv/Other/e.mkv", Some(library), None),
            (0x7, "/tv/Show/Season 1/e2.mkv", Some(other), None),
            (0x8, "", Some(library), Some(0x1)),
            (0x9, "", Some(library), Some(0x6)),
            (0xA, "/tv/Show-2/e.mkv", Some(library), None),
            (0xB, "/tv/Show.2/e.mkv", Some(library), None),
            (0xC, "/tv/Show0/e.mkv", Some(library), None),
            (0xD, "/tv/show/e.mkv", Some(library), None),
            (0xE, "/tv/Show/", Some(library), None),
            (0xF, "/tv/Show\te.mkv", Some(library), None),
        ];
        let id = |n: u128| Uuid::from_u128(0x5C0_0000 + n);
        for (n, path, top, parent) in rows {
            let id = id(n);
            let kind = if path.is_empty() {
                BaseItemKind::Season
            } else {
                BaseItemKind::Episode
            };
            seed_item(&db, id, kind).await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.path = (!path.is_empty()).then(|| path.to_owned());
            row.top_parent_id = top.map(guid_to_db);
            row.parent_id = parent.map(|p| guid_to_db(Uuid::from_u128(0x5C0_0000 + p)));
            crate::test_support::save_item(&db, &row).await;
        }
        let ids = |rows: Vec<ferrofin_traits::persistence::ItemPathRow>| {
            let mut ids: Vec<u128> = rows
                .into_iter()
                .map(|r| r.id.as_u128() - 0x5C0_0000)
                .collect();
            ids.sort_unstable();
            ids
        };

        let roots = ["/tv/Show/".to_owned(), "/tv/Show/Season 1".to_owned()];
        let found = svc
            .items_in_scope(&[library], &roots)
            .await
            .unwrap()
            .expect("answers");
        assert_eq!(ids(found), vec![0x1, 0x2, 0x3, 0x8, 0xE]);
        let children = svc
            .child_links(&[id(0x1), id(0x2)])
            .await
            .unwrap()
            .expect("answers");
        let mut children: Vec<(u128, Option<u128>)> = children
            .into_iter()
            .map(|c| {
                (
                    c.id.as_u128() - 0x5C0_0000,
                    c.parent_id.map(|p| p.as_u128() - 0x5C0_0000),
                )
            })
            .collect();
        children.sort_unstable();
        assert_eq!(
            children,
            vec![(0x2, Some(0x1)), (0x3, Some(0x2)), (0x8, Some(0x1))]
        );

        let at = svc
            .items_at_paths(&[
                "/tv/Show/Season 1".to_owned(),
                "/tv/Show/Season 1/e9.mkv".to_owned(),
            ])
            .await
            .unwrap()
            .expect("answers");
        assert_eq!(ids(at), vec![0x2]);
        assert_eq!(
            super::path_prefix_range("/tv/Show/", |c| c == '/'),
            (
                "/tv/Show".to_owned(),
                "/tv/Show/".to_owned(),
                "/tv/Show0".to_owned()
            )
        );
    }

    /// With Windows' separators, `items_in_scope` reads the rows under a root
    /// joined by `\` (or `/`), and the path-less children of those rows, but
    /// no sibling that sorts inside the wider range (`Show2`, `ShowAgain`,
    /// `Show[x]`) and no path-less child of one. A scoped scan that missed
    /// the rows under a root kept a deleted file's row until a full scan;
    /// one that took a sibling's would prune another series' rows.
    #[tokio::test]
    async fn items_in_scope_reads_the_rows_under_windows_roots() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let library = Uuid::from_u128(0x10);
        let rows = [
            (0x1, r"D:\tv\Show", None),
            (0x2, r"D:\tv\Show\Season 1", Some(0x1)),
            (0x3, r"D:\tv\Show\Season 1\e1.mkv", Some(0x2)),
            (0x4, r"D:\tv\Show2\e.mkv", None),
            (0x5, r"D:\tv\ShowAgain", None),
            (0x6, r"D:\tv\ShowAgain\e.mkv", Some(0x5)),
            (0x7, r"D:\tv\Show/e2.mkv", Some(0x1)),
            (0x8, "", Some(0x1)),
            (0x9, "", Some(0x5)),
            (0xA, r"D:\tv\Show[x]\e.mkv", None),
            (0xB, r"D:\tv\Show (2019)\e.mkv", None),
        ];
        let id = |n: u128| Uuid::from_u128(0x5D0_0000 + n);
        for (n, path, parent) in rows {
            let id = id(n);
            let kind = if path.is_empty() {
                BaseItemKind::Season
            } else {
                BaseItemKind::Episode
            };
            seed_item(&db, id, kind).await;
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.path = (!path.is_empty()).then(|| path.to_owned());
            row.top_parent_id = Some(guid_to_db(library));
            row.parent_id = parent.map(|p| guid_to_db(Uuid::from_u128(0x5D0_0000 + p)));
            crate::test_support::save_item(&db, &row).await;
        }
        let windows: fn(char) -> bool = |c| matches!(c, '/' | '\\');
        let roots = [r"D:\tv\Show\".to_owned(), r"D:\tv\Show\Season 1".to_owned()];
        let found = svc
            .items_in_scope_with(&[library], &roots, windows)
            .await
            .unwrap()
            .expect("answers");
        let mut ids: Vec<u128> = found
            .into_iter()
            .map(|r| r.id.as_u128() - 0x5D0_0000)
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![0x1, 0x2, 0x3, 0x7, 0x8]);
        assert_eq!(
            super::path_prefix_range(r"D:\tv\Show\", windows),
            (
                r"D:\tv\Show".to_owned(),
                r"D:\tv\Show/".to_owned(),
                r"D:\tv\Show]".to_owned()
            )
        );
    }

    /// `items_in_scope` over an adopted library's top parents — its
    /// collection folder and its physical folder — reads the rows under the
    /// roots that carry either (one a scan saved, and an episode and a
    /// virtual season that still carry Jellyfin's physical folder), and
    /// still nothing of another library under the same path; over the
    /// collection folder alone, only the saved one; over none, nothing.
    #[tokio::test]
    async fn items_in_scope_reads_an_adopted_library_by_each_top_parent() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (library, physical, other) = (
            Uuid::from_u128(0x20),
            Uuid::from_u128(0x21),
            Uuid::from_u128(0x22),
        );
        let id = |n: u128| Uuid::from_u128(0x5C1_0000 + n);
        for (n, path, top, parent) in [
            (0x1, "/tv/Show", library, None),
            (0x2, "/tv/Show/Season 1/e1.mkv", physical, Some(0x1)),
            (0x3, "", physical, Some(0x1)),
            (0x4, "/tv/Show/Season 1/e2.mkv", other, Some(0x1)),
        ] {
            let kind = if path.is_empty() {
                BaseItemKind::Season
            } else {
                BaseItemKind::Episode
            };
            seed_item(&db, id(n), kind).await;
            let mut row = crate::test_support::fetch_item(&db, id(n)).await;
            row.path = (!path.is_empty()).then(|| path.to_owned());
            row.top_parent_id = Some(guid_to_db(top));
            row.parent_id = parent.map(|p| guid_to_db(id(p)));
            crate::test_support::save_item(&db, &row).await;
        }
        let found = |tops: Vec<Uuid>| {
            let svc = &svc;
            async move {
                let mut ids: Vec<u128> = svc
                    .items_in_scope(&tops, &["/tv/Show".to_owned()])
                    .await
                    .unwrap()
                    .expect("answers")
                    .into_iter()
                    .map(|r| r.id.as_u128() - 0x5C1_0000)
                    .collect();
                ids.sort_unstable();
                ids
            }
        };
        assert_eq!(found(vec![library, physical]).await, vec![0x1, 0x2, 0x3]);
        assert_eq!(found(vec![library]).await, vec![0x1]);
        let ids = found(Vec::new()).await;
        assert!(ids.is_empty(), "{ids:?}");
    }

    /// `library_top_parents`: an adopted library (a collection folder whose
    /// `Data` names `PhysicalFolderIds`, N-format as Jellyfin writes them)
    /// answers itself first, then its physical folders; a native one (no
    /// `PhysicalFolderIds`, only the `CollectionType` Ferrofin stamps) and an
    /// id that is not a library answer themselves alone.
    #[tokio::test]
    async fn library_top_parents_is_the_library_and_its_physical_folders() {
        let db = test_db().await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (adopted, native, physical, other) = (
            Uuid::from_u128(0xA0),
            Uuid::from_u128(0xA1),
            Uuid::from_u128(0xA2),
            Uuid::from_u128(0xA3),
        );
        seed_item(&db, adopted, BaseItemKind::CollectionFolder).await;
        seed_item(&db, native, BaseItemKind::CollectionFolder).await;
        seed_item(&db, physical, BaseItemKind::Folder).await;
        seed_item(&db, other, BaseItemKind::Movie).await;
        for (id, data) in [
            (
                adopted,
                format!(
                    r#"{{"CollectionType":"movies","PhysicalFolderIds":["{}"]}}"#,
                    physical.simple()
                ),
            ),
            (native, r#"{"CollectionType":"movies"}"#.to_owned()),
        ] {
            sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
                .bind(guid_to_db(id))
                .bind(data)
                .execute(db.writer())
                .await
                .expect("stamp data");
        }
        let tops = |id| {
            let svc = &svc;
            async move { svc.library_top_parents(id).await.unwrap().expect("answers") }
        };
        assert_eq!(tops(adopted).await, vec![adopted, physical]);
        assert_eq!(tops(native).await, vec![native]);
        assert_eq!(tops(other).await, vec![other]);
    }

    /// A season with an episode in a playlist and a collection, the episode
    /// owning an extra filed under the series (an adopted shape), the season
    /// owning one too. Seeded parent to child; returns `(series, season,
    /// episode, episode's extra, season's extra, playlist, collection)`.
    async fn season_with_links(
        db: &ferrofin_db::Database,
    ) -> (Uuid, Uuid, Uuid, Uuid, Uuid, Uuid, Uuid) {
        let ids: Vec<Uuid> = Vec::from_fn(7, |_| Uuid::new_v4());
        let (series, season, episode, extra, season_extra, playlist, boxset) =
            (ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6]);
        seed_item(db, series, BaseItemKind::Series).await;
        for (id, kind, parent, owner) in [
            (season, BaseItemKind::Season, series, None),
            (episode, BaseItemKind::Episode, season, None),
            (extra, BaseItemKind::Video, series, Some(episode)),
            (season_extra, BaseItemKind::Video, series, Some(season)),
        ] {
            seed_item(db, id, kind).await;
            let mut row = crate::test_support::fetch_item(db, id).await;
            row.parent_id = Some(guid_to_db(parent));
            row.owner_id = owner.map(guid_to_db);
            row.extra_type = owner.map(|_| 1);
            crate::test_support::save_item(db, &row).await;
        }
        seed_item(db, playlist, BaseItemKind::Playlist).await;
        seed_item(db, boxset, BaseItemKind::BoxSet).await;
        let links = FerrofinLinkedChildrenService::new(db.clone());
        for container in [playlist, boxset] {
            links
                .upsert_linked_child(container, episode, 0)
                .await
                .expect("link");
        }
        (
            series,
            season,
            episode,
            extra,
            season_extra,
            playlist,
            boxset,
        )
    }

    async fn rows_and_links(db: &ferrofin_db::Database) -> (i64, i64) {
        let rows: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItems""#)
            .fetch_one(db.pool())
            .await
            .expect("rows");
        let links: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "LinkedChildren""#)
            .fetch_one(db.pool())
            .await
            .expect("links");
        (rows, links)
    }

    /// `rekey_items` moves an item to a new id and type with everything that
    /// names it — its owned extra, the playlist and collection that link it,
    /// its user data (the guid-keyed row renamed too) — leaves the foreign
    /// keys whole, and skips a move whose source is gone or whose target is
    /// already stored.
    #[tokio::test]
    async fn rekey_items_moves_an_item_with_everything_that_names_it() {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        let (series, _season, episode, extra, _, playlist, boxset) = season_with_links(&db).await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        crate::test_support::seed_user_data(&db, user, episode, true, None).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let to = Uuid::new_v4();
        let video = crate::item_type_lookup::stored_type_name(BaseItemKind::Video)
            .expect("type")
            .to_owned();
        let moves = [
            ItemRekey {
                from: episode,
                to,
                type_name: video.clone(),
                dirs: Vec::new(),
                merged: Vec::new(),
                extra: false,
            },
            // The target already stored: skipped.
            ItemRekey {
                from: extra,
                to: series,
                type_name: video.clone(),
                dirs: Vec::new(),
                merged: Vec::new(),
                extra: false,
            },
        ];
        let done = svc.rekey_items(&moves).await.expect("rekey");
        assert_eq!(done, vec![moves[0].clone()]);

        assert!(
            crate::test_support::fetch_item_opt(&db, episode)
                .await
                .is_none()
        );
        let rekeyed = crate::test_support::fetch_item(&db, to).await;
        assert_eq!(rekeyed.type_, video);
        let extra_row = crate::test_support::fetch_item(&db, extra).await;
        assert_eq!(extra_row.owner_id, Some(guid_to_db(to)));
        for container in [playlist, boxset] {
            let linked: i64 = sql::query_scalar(
                r#"SELECT COUNT(*) FROM "LinkedChildren" WHERE "ParentId" = ?1 AND "ChildId" = ?2"#,
            )
            .bind(guid_to_db(container))
            .bind(guid_to_db(to))
            .fetch_one(db.pool())
            .await
            .expect("links");
            assert_eq!(linked, 1);
        }
        let user_data: Vec<(String, String)> =
            sql::query_as(r#"SELECT "ItemId", "CustomDataKey" FROM "UserData""#)
                .fetch_all(db.pool())
                .await
                .expect("user data");
        assert_eq!(user_data, vec![(guid_to_db(to), to.to_string())]);
        ferrofin_db::test_support::writes::assert_foreign_keys(&db).await;
        assert!(
            svc.rekey_items(&moves[..1])
                .await
                .expect("again")
                .is_empty(),
            "the source is gone"
        );
    }

    /// A move that fails half-way is undone alone, and the rest are made.
    #[tokio::test]
    async fn a_rekey_that_fails_is_undone_alone() {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        let (_, _, episode, extra, _, _, _) = season_with_links(&db).await;
        // The episode has two links, the extra none: only the episode may have
        // two, so its new id is refused at the second.
        let refuse = format!(
            r#"CREATE UNIQUE INDEX "refuse" ON "LinkedChildren" ("ChildId")
               WHERE "ChildId" <> '{}'"#,
            guid_to_db(episode)
        );
        ferrofin_db::test_support::writes::run_ddl(&db, &refuse).await;
        let video = crate::item_type_lookup::stored_type_name(BaseItemKind::Video).expect("type");
        let moves = [episode, extra].map(|from| ItemRekey {
            from,
            to: Uuid::new_v4(),
            type_name: video.to_owned(),
            dirs: Vec::new(),
            merged: Vec::new(),
            extra: false,
        });
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let done = svc.rekey_items(&moves).await.expect("rekey");
        assert_eq!(done, vec![moves[1].clone()]);
        for (id, stored) in [
            (moves[0].from, true),
            (moves[0].to, false),
            (moves[1].from, false),
            (moves[1].to, true),
        ] {
            let row = crate::test_support::fetch_item_opt(&db, id).await;
            assert_eq!(row.is_some(), stored, "{id}");
        }
    }

    /// `rekey_items` folds a row standing for the same item into a stored
    /// target (`from` = `to`): a user-data row the loser played later
    /// replaces the target's, one the target played later stays, one the
    /// target has none for moves (its guid key renamed), and each user's rows
    /// then take the values of the one the DTO reads (the guid key: the
    /// target has no provider ids); a container already
    /// holding the target drops the loser, another re-points to the target;
    /// the loser's extra follows; the loser is deleted, the foreign keys
    /// whole. `item_user_weights` reads what users made of each row.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // One fixture: every reference a fold carries.
    async fn rekey_items_folds_a_row_standing_for_the_same_item_into_it() {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        let (target, loser, extra, playlist, boxset) = (
            Uuid::from_u128(0xF001),
            Uuid::from_u128(0xF002),
            Uuid::from_u128(0xF003),
            Uuid::from_u128(0xF004),
            Uuid::from_u128(0xF005),
        );
        seed_item(&db, target, BaseItemKind::Movie).await;
        seed_item(&db, loser, BaseItemKind::Video).await;
        seed_item(&db, extra, BaseItemKind::Video).await;
        let mut row = crate::test_support::fetch_item(&db, extra).await;
        row.owner_id = Some(guid_to_db(loser));
        row.extra_type = Some(1);
        crate::test_support::save_item(&db, &row).await;
        seed_item(&db, playlist, BaseItemKind::Playlist).await;
        seed_item(&db, boxset, BaseItemKind::BoxSet).await;
        let links = FerrofinLinkedChildrenService::new(db.clone());
        for (container, child) in [(playlist, target), (playlist, loser), (boxset, loser)] {
            links
                .upsert_linked_child(container, child, 0)
                .await
                .expect("link");
        }
        let (first, second) = (Uuid::from_u128(0xF010), Uuid::from_u128(0xF020));
        crate::test_support::seed_named_user(&db, first, "first").await;
        crate::test_support::seed_named_user(&db, second, "second").await;
        for (item, user, key, played, count) in [
            (target, first, target.to_string(), "2020-01-01 00:00:00", 1),
            (loser, first, loser.to_string(), "2024-01-01 00:00:00", 3),
            (target, first, "shared".to_owned(), "2023-01-01 00:00:00", 1),
            (loser, first, "shared".to_owned(), "2022-01-01 00:00:00", 9),
            (loser, second, loser.to_string(), "2021-01-01 00:00:00", 2),
        ] {
            sql::query(
                r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                   "LastPlayedDate", "PlayCount", "PlaybackPositionTicks", "Played")
                   VALUES (?1, ?2, ?3, 0, ?4, ?5, 0, 1)"#,
            )
            .bind(guid_to_db(item))
            .bind(guid_to_db(user))
            .bind(key)
            .bind(played)
            .bind(count)
            .execute(db.writer())
            .await
            .expect("user data");
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let mut weights = svc
            .item_user_weights(&[loser, target, Uuid::from_u128(0x99)])
            .await
            .expect("weights")
            .expect("answered");
        weights.sort_by_key(|w| w.id);
        assert_eq!(weights.len(), 2, "an id not stored is left out");
        assert!(weights.iter().all(|w| w.has_user_data && w.linked));
        assert_eq!(
            (weights[1].id, weights[1].play_count),
            (loser, 9),
            "the highest play count"
        );
        assert!(
            weights[1].keep_rank() > weights[0].keep_rank(),
            "played later"
        );

        let movie = crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
            .expect("type")
            .to_owned();
        let merge = [ItemRekey {
            from: target,
            to: target,
            type_name: movie,
            dirs: Vec::new(),
            merged: vec![loser],
            extra: false,
        }];
        assert_eq!(
            svc.rekey_items(&merge).await.expect("merge"),
            merge.to_vec()
        );
        assert!(
            crate::test_support::fetch_item_opt(&db, loser)
                .await
                .is_none()
        );
        let mut user_data: Vec<(String, String, String, i32)> = sql::query_as(
            r#"SELECT "ItemId", "UserId", "CustomDataKey", "PlayCount" FROM "UserData""#,
        )
        .fetch_all(db.pool())
        .await
        .expect("user data");
        user_data.sort();
        let mut expected = vec![
            (guid_to_db(target), guid_to_db(first), target.to_string(), 3),
            // The target's row stayed under this key (played later), then
            // took the guid-keyed row's values, the loser's later play.
            (
                guid_to_db(target),
                guid_to_db(first),
                "shared".to_owned(),
                3,
            ),
            (
                guid_to_db(target),
                guid_to_db(second),
                target.to_string(),
                2,
            ),
        ];
        expected.sort();
        assert_eq!(user_data, expected);
        for (container, children) in [(playlist, 1), (boxset, 1)] {
            let linked: Vec<String> = sql::query_scalar(
                r#"SELECT "ChildId" FROM "LinkedChildren" WHERE "ParentId" = ?1"#,
            )
            .bind(guid_to_db(container))
            .fetch_all(db.pool())
            .await
            .expect("links");
            assert_eq!(linked, vec![guid_to_db(target); children]);
        }
        assert_eq!(
            crate::test_support::fetch_item(&db, extra).await.owner_id,
            Some(guid_to_db(target))
        );
        ferrofin_db::test_support::writes::assert_foreign_keys(&db).await;
        assert!(
            svc.rekey_items(&[ItemRekey {
                to: Uuid::from_u128(0x98),
                from: Uuid::from_u128(0x98),
                ..merge[0].clone()
            }])
            .await
            .expect("absent")
            .is_empty(),
            "a merge into a target not stored is not made"
        );
    }

    /// The shape of one item row for the fold tests: (id, kind, primary
    /// version, owner, presentation key).
    type FoldRow = (Uuid, BaseItemKind, Option<Uuid>, Option<Uuid>, Option<Uuid>);

    /// Seeds `rows` and `links` (container, child, child type) in a fresh
    /// database, folds `loser` into `kept` (an extra when `extra`), and
    /// returns the database.
    async fn fold(
        rows: &[FoldRow],
        links: &[(Uuid, Uuid, i32)],
        (loser, kept): (Uuid, Uuid),
        extra: bool,
    ) -> ferrofin_db::Database {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        for &(id, kind, ..) in rows {
            seed_item(&db, id, kind).await;
        }
        for &(id, _, primary, owner, key) in rows {
            let mut row = crate::test_support::fetch_item(&db, id).await;
            row.primary_version_id = primary.map(guid_to_db);
            row.owner_id = owner.map(guid_to_db);
            row.presentation_unique_key = Some(key.unwrap_or(id).simple().to_string());
            crate::test_support::save_item(&db, &row).await;
        }
        let service = FerrofinLinkedChildrenService::new(db.clone());
        for &(container, child, child_type) in links {
            service
                .upsert_linked_child(container, child, child_type)
                .await
                .expect("link");
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let merge = ItemRekey {
            from: kept,
            to: kept,
            type_name: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .expect("type")
                .to_owned(),
            dirs: Vec::new(),
            merged: vec![loser],
            extra,
        };
        assert_eq!(svc.rekey_items(&[merge]).await.expect("fold").len(), 1);
        ferrofin_db::test_support::writes::assert_foreign_keys(&db).await;
        db
    }

    /// `kept`'s (primary version, owner, presentation key) and the links
    /// (container, child, child type) that remain.
    async fn folded(
        db: &ferrofin_db::Database,
        kept: Uuid,
    ) -> (
        (Option<String>, Option<String>, Option<String>),
        Vec<(String, String, i32)>,
    ) {
        let row = crate::test_support::fetch_item(db, kept).await;
        let mut links: Vec<(String, String, i32)> =
            sql::query_as(r#"SELECT "ParentId", "ChildId", "ChildType" FROM "LinkedChildren""#)
                .fetch_all(db.pool())
                .await
                .expect("links");
        links.sort();
        (
            (
                row.primary_version_id,
                row.owner_id,
                row.presentation_unique_key,
            ),
            links,
        )
    }

    /// Two rows linked to each other fold into one that names itself
    /// nowhere: a merged version of the kept row (merge-versions shape:
    /// `PrimaryVersionId`, key and a linked-version entry), the kept row a
    /// version of the merged one, and an owned version either way round.
    #[tokio::test]
    async fn a_fold_of_two_linked_rows_leaves_no_self_reference() {
        let (kept, loser) = (Uuid::from_u128(0xF101), Uuid::from_u128(0xF102));
        let own_key = Some(kept.simple().to_string());
        for (rows, links) in [
            (
                [
                    (kept, BaseItemKind::Movie, None, None, None),
                    (loser, BaseItemKind::Video, Some(kept), None, Some(kept)),
                ],
                vec![(kept, loser, 3)],
            ),
            (
                [
                    (kept, BaseItemKind::Movie, Some(loser), None, Some(loser)),
                    (loser, BaseItemKind::Video, None, None, None),
                ],
                vec![(loser, kept, 3)],
            ),
            (
                [
                    (kept, BaseItemKind::Movie, None, None, None),
                    (
                        loser,
                        BaseItemKind::Video,
                        Some(kept),
                        Some(kept),
                        Some(kept),
                    ),
                ],
                vec![(kept, loser, 2)],
            ),
            (
                [
                    (
                        kept,
                        BaseItemKind::Movie,
                        Some(loser),
                        Some(loser),
                        Some(loser),
                    ),
                    (loser, BaseItemKind::Video, None, None, None),
                ],
                vec![(loser, kept, 2)],
            ),
        ] {
            let db = fold(&rows, &links, (loser, kept), false).await;
            assert_eq!(
                folded(&db, kept).await,
                ((None, None, own_key.clone()), Vec::new()),
                "{rows:?}"
            );
        }
    }

    /// A merged row that is another item's version hands its link to a kept
    /// row that is none — primary, key and version owner — so the
    /// container's entry re-pointed to the kept row agrees with it; a kept
    /// row that is already another item's version, or an extra, keeps its
    /// own, and the container's version entry for the merged row goes.
    #[tokio::test]
    async fn a_fold_carries_the_merged_rows_version_link_or_drops_its_entry() {
        let (kept, loser, primary, other) = (
            Uuid::from_u128(0xF201),
            Uuid::from_u128(0xF202),
            Uuid::from_u128(0xF203),
            Uuid::from_u128(0xF204),
        );
        let base = [
            (primary, BaseItemKind::Movie, None, None, None),
            (other, BaseItemKind::Movie, None, None, None),
            (
                loser,
                BaseItemKind::Video,
                Some(primary),
                Some(primary),
                Some(primary),
            ),
        ];
        let rows = [
            base[0],
            base[1],
            base[2],
            (kept, BaseItemKind::Movie, None, None, None),
        ];
        let db = fold(&rows, &[(primary, loser, 2)], (loser, kept), false).await;
        let key = |id: Uuid| Some(id.simple().to_string());
        assert_eq!(
            folded(&db, kept).await,
            (
                (
                    Some(guid_to_db(primary)),
                    Some(guid_to_db(primary)),
                    key(primary)
                ),
                vec![(guid_to_db(primary), guid_to_db(kept), 2)]
            )
        );

        let rows = [
            base[0],
            base[1],
            base[2],
            (kept, BaseItemKind::Movie, Some(other), None, Some(other)),
        ];
        let db = fold(
            &rows,
            &[(primary, loser, 2), (other, kept, 3)],
            (loser, kept),
            false,
        )
        .await;
        assert_eq!(
            folded(&db, kept).await,
            (
                (Some(guid_to_db(other)), None, key(other)),
                vec![(guid_to_db(other), guid_to_db(kept), 3)]
            )
        );
        // An extra takes no version link: the entry goes.
        let rows = [
            base[0],
            base[1],
            base[2],
            (kept, BaseItemKind::Video, None, None, None),
        ];
        let db = fold(&rows, &[(primary, loser, 2)], (loser, kept), true).await;
        assert_eq!(
            folded(&db, kept).await,
            ((None, None, key(kept)), Vec::new())
        );
    }

    /// A merged row holding two user-data rows for one user that meet on
    /// renaming — its own guid-keyed row and one under the target's guid key
    /// — folds without meeting the primary key: the one played later stays.
    #[tokio::test]
    async fn a_fold_keeps_one_of_a_users_rows_that_meet_on_renaming() {
        let (kept, loser, user) = (
            Uuid::from_u128(0xF401),
            Uuid::from_u128(0xF402),
            Uuid::from_u128(0xF410),
        );
        let db = test_db().await;
        seed_item(&db, kept, BaseItemKind::Movie).await;
        seed_item(&db, loser, BaseItemKind::Video).await;
        crate::test_support::seed_named_user(&db, user, "user").await;
        for (key, played, count) in [
            (loser.to_string(), "2024-01-01 00:00:00", 1),
            (kept.to_string(), "2020-01-01 00:00:00", 5),
        ] {
            sql::query(
                r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                   "LastPlayedDate", "PlayCount", "PlaybackPositionTicks", "Played")
                   VALUES (?1, ?2, ?3, 0, ?4, ?5, 0, 1)"#,
            )
            .bind(guid_to_db(loser))
            .bind(guid_to_db(user))
            .bind(key)
            .bind(played)
            .bind(count)
            .execute(db.writer())
            .await
            .expect("user data");
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let merge = ferrofin_traits::persistence::ItemRekey {
            from: kept,
            to: kept,
            type_name: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .expect("type")
                .to_owned(),
            dirs: Vec::new(),
            merged: vec![loser],
            extra: false,
        };
        assert_eq!(svc.rekey_items(&[merge]).await.expect("fold").len(), 1);
        let rows: Vec<(String, String, i32)> =
            sql::query_as(r#"SELECT "ItemId", "CustomDataKey", "PlayCount" FROM "UserData""#)
                .fetch_all(db.pool())
                .await
                .expect("user data");
        assert_eq!(rows, vec![(guid_to_db(kept), kept.to_string(), 1)]);
    }

    /// `user`'s user-data rows of `item`: each key and its nine user fields
    /// as one text, sorted by key.
    async fn user_fields(
        db: &ferrofin_db::Database,
        item: Uuid,
        user: Uuid,
    ) -> Vec<(String, String)> {
        type Row = (
            String,
            Option<i32>,
            bool,
            Option<String>,
            Option<bool>,
            i64,
            i32,
            bool,
            Option<f64>,
            Option<i32>,
        );
        let rows: Vec<Row> = sql::query_as(
            r#"SELECT "CustomDataKey", "AudioStreamIndex", "IsFavorite", "LastPlayedDate",
                 "Likes", "PlaybackPositionTicks", "PlayCount", "Played", "Rating",
                 "SubtitleStreamIndex"
               FROM "UserData" WHERE "ItemId" = ?1 AND "UserId" = ?2 ORDER BY 1"#,
        )
        .bind(guid_to_db(item))
        .bind(guid_to_db(user))
        .fetch_all(db.pool())
        .await
        .expect("user data");
        // The key leaves the row first, so the text is the nine fields alone.
        rows.into_iter()
            .map(|mut row| (std::mem::take(&mut row.0), format!("{row:?}")))
            .collect()
    }

    /// A fold leaves each user's rows of the kept item agreeing with the row
    /// its DTO reads, the first of its keys the user holds (a movie with a
    /// TMDB id: `["603", <its id>]`), in all nine user fields. Where that
    /// row is the loser's play, the kept row's resume position takes it;
    /// where it is an unplay, it stands against the loser's later play,
    /// which the per-key rule alone keeps under the guid key. A user holding
    /// none of the keys takes the latest play among their rows, here not the
    /// row the DTO reads before the fold, the one with the lowest key. No row is
    /// deleted, and a user's only row is left as it is.
    #[tokio::test]
    async fn a_fold_brings_each_users_rows_into_agreement_with_the_row_its_dto_reads() {
        let (kept, loser) = (Uuid::from_u128(0xF501), Uuid::from_u128(0xF502));
        let [played, unplayed, unkeyed, single] =
            [0xF510_u128, 0xF520, 0xF530, 0xF540].map(Uuid::from_u128);
        let db = test_db().await;
        seed_item(&db, kept, BaseItemKind::Movie).await;
        seed_item(&db, loser, BaseItemKind::Video).await;
        crate::test_support::seed_provider_id(&db, kept, "Tmdb", "603").await;
        for (user, name) in [
            (played, "p"),
            (unplayed, "u"),
            (unkeyed, "k"),
            (single, "s"),
        ] {
            crate::test_support::seed_named_user(&db, user, name).await;
        }
        let (kept_key, loser_key) = (kept.to_string(), loser.to_string());
        let (kept_key, loser_key) = (kept_key.as_str(), loser_key.as_str());
        // (item, user, key, favourite, played, play count, ticks, the month
        // of 2026 it was last played); each row's place numbers its stream
        // indexes, rating and likes.
        for (n, (item, user, key, favourite, was_played, count, ticks, month)) in [
            (loser, played, "603", true, true, 2, 0, 1),
            (kept, played, kept_key, false, false, 1, 4200, 6),
            (kept, unplayed, "603", false, false, 0, 0, 1),
            (loser, unplayed, loser_key, true, true, 3, 0, 6),
            (loser, unkeyed, "tt0133093", true, true, 1, 0, 3),
            (loser, unkeyed, "old-key", false, false, 1, 300, 2),
            (loser, single, loser_key, false, true, 1, 0, 1),
        ]
        .into_iter()
        .enumerate()
        {
            let n = i64::try_from(n).expect("index");
            sql::query(
                r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey",
                   "AudioStreamIndex", "IsFavorite", "LastPlayedDate", "Likes", "PlayCount",
                   "PlaybackPositionTicks", "Played", "Rating", "SubtitleStreamIndex")
                   VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?4, ?4)"#,
            )
            .bind(guid_to_db(item))
            .bind(guid_to_db(user))
            .bind(key)
            .bind(n)
            .bind(favourite)
            .bind(format!("2026-{month:02}-01 00:00:00"))
            .bind(n % 2 == 0)
            .bind(count)
            .bind(ticks)
            .bind(was_played)
            .execute(db.writer())
            .await
            .expect("user data");
        }
        // Each user's row the fold must copy, and the keys it leaves them.
        let mut expected = Vec::new();
        for (user, from, source, keys) in [
            (played, loser, "603", vec!["603", kept_key]),
            (unplayed, kept, "603", vec!["603", kept_key]),
            (unkeyed, loser, "tt0133093", vec!["old-key", "tt0133093"]),
            (single, loser, loser_key, vec![kept_key]),
        ] {
            let fields = user_fields(&db, from, user).await;
            let (_, values) = fields
                .into_iter()
                .find(|(key, _)| key == source)
                .expect("row");
            let rows: Vec<(String, String)> = keys
                .into_iter()
                .map(|key| (key.to_owned(), values.clone()))
                .collect();
            expected.push((user, rows));
        }

        let merge = ferrofin_traits::persistence::ItemRekey {
            from: kept,
            to: kept,
            type_name: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .expect("type")
                .to_owned(),
            dirs: Vec::new(),
            merged: vec![loser],
            extra: false,
        };
        let svc = FerrofinItemPersistenceService::new(db.clone());
        assert_eq!(svc.rekey_items(&[merge]).await.expect("fold").len(), 1);
        for (user, mut rows) in expected {
            rows.sort();
            assert_eq!(user_fields(&db, kept, user).await, rows, "{user}");
        }
    }

    /// A move that first folds its stored target into the moved row (the
    /// target among `merged`), then moves that row to the target's id, brings
    /// the rows into agreement after the move, with the keys the item has
    /// then. A kind change (`RekeyKind::Changed`, the scanner) has dropped
    /// the unlocked item's provider ids, so its guid-keyed row is the one
    /// the DTO reads and the one the others take; a boot repair's move
    /// (`RekeyKind::Represented`) keeps them, so its TMDB-keyed row is.
    #[rstest::rstest]
    #[case::changed(crate::item_persistence_service::RekeyKind::Changed, true)]
    #[case::represented(crate::item_persistence_service::RekeyKind::Represented, false)]
    #[tokio::test]
    async fn a_move_that_folds_its_target_agrees_on_the_moved_items_keys(
        #[case] kind: super::RekeyKind,
        #[case] guid_row_read: bool,
    ) {
        let (from, to, user) = (
            Uuid::from_u128(0xF601),
            Uuid::from_u128(0xF602),
            Uuid::from_u128(0xF610),
        );
        let db = test_db().await;
        seed_item(&db, from, BaseItemKind::Video).await;
        seed_item(&db, to, BaseItemKind::Movie).await;
        crate::test_support::seed_provider_id(&db, from, "Tmdb", "603").await;
        crate::test_support::seed_named_user(&db, user, "user").await;
        let guid_key = to.to_string();
        // The moved row's play under its TMDB key; the stored target's
        // resume position under its guid key.
        for (item, key, played, count, ticks, month) in [
            (from, "603", true, 2, 0, 1),
            (to, guid_key.as_str(), false, 1, 4200, 6),
        ] {
            sql::query(
                r#"INSERT INTO "UserData" ("ItemId", "UserId", "CustomDataKey", "IsFavorite",
                   "LastPlayedDate", "PlayCount", "PlaybackPositionTicks", "Played")
                   VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7)"#,
            )
            .bind(guid_to_db(item))
            .bind(guid_to_db(user))
            .bind(key)
            .bind(format!("2026-{month:02}-01 00:00:00"))
            .bind(count)
            .bind(ticks)
            .bind(played)
            .execute(db.writer())
            .await
            .expect("user data");
        }
        let (source_item, source_key) = if guid_row_read {
            (to, guid_key.as_str())
        } else {
            (from, "603")
        };
        let (_, values) = user_fields(&db, source_item, user)
            .await
            .into_iter()
            .find(|(key, _)| key == source_key)
            .expect("source row");

        let movie = crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
            .expect("type")
            .to_owned();
        let moves = [ferrofin_traits::persistence::ItemRekey {
            from,
            to,
            type_name: movie,
            dirs: Vec::new(),
            merged: vec![to],
            extra: false,
        }];
        assert_eq!(
            super::rekey_rows(&db, &moves, kind)
                .await
                .expect("move")
                .len(),
            1
        );
        let mut expected = vec![("603".to_owned(), values.clone()), (guid_key, values)];
        expected.sort();
        assert_eq!(user_fields(&db, to, user).await, expected);
    }

    /// `delete_items` takes the rows no foreign key reaches with the item —
    /// its display preferences, published media segments and trickplay
    /// (`ItemPersistenceService.cs:142-143,151,155`) — and leaves another
    /// item's.
    #[tokio::test]
    async fn delete_items_takes_the_rows_no_foreign_key_reaches_with_the_item() {
        let (gone, kept) = (Uuid::from_u128(0xD401), Uuid::from_u128(0xD402));
        let user = Uuid::from_u128(0xD4AA);
        let db = test_db().await;
        crate::test_support::seed_user(&db, user).await;
        for item in [gone, kept] {
            seed_item(&db, item, BaseItemKind::Episode).await;
            sql::query(
                r#"INSERT INTO "ItemDisplayPreferences" ("Client", "ItemId", "RememberIndexing",
                   "RememberSorting", "SortBy", "SortOrder", "UserId", "ViewType")
                   VALUES ('c', ?1, 0, 0, 'SortName', 0, ?2, 0)"#,
            )
            .bind(guid_to_db(item))
            .bind(guid_to_db(user))
            .execute(db.writer())
            .await
            .expect("display preferences");
            sql::query(
                r#"INSERT INTO "CustomItemDisplayPreferences" ("Client", "ItemId", "Key",
                   "UserId", "Value") VALUES ('c', ?1, 'k', ?2, 'v')"#,
            )
            .bind(guid_to_db(item))
            .bind(guid_to_db(user))
            .execute(db.writer())
            .await
            .expect("custom display preferences");
            sql::query(
                r#"INSERT INTO "MediaSegments" ("Id", "EndTicks", "ItemId", "SegmentProviderId",
                   "StartTicks", "Type") VALUES (?1, 10, ?2, 'p', 0, 5)"#,
            )
            .bind(item.simple().to_string())
            .bind(guid_to_db(item))
            .execute(db.writer())
            .await
            .expect("segment");
            sql::query(
                r#"INSERT INTO "TrickplayInfos" ("ItemId", "Width", "Height", "TileWidth",
                   "TileHeight", "ThumbnailCount", "Interval", "Bandwidth")
                   VALUES (?1, 320, 180, 10, 10, 1, 10000, 1)"#,
            )
            .bind(guid_to_db(item))
            .execute(db.writer())
            .await
            .expect("trickplay");
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        assert_eq!(svc.delete_items(&[gone]).await.expect("delete"), vec![gone]);
        for table in [
            "ItemDisplayPreferences",
            "CustomItemDisplayPreferences",
            "MediaSegments",
            "TrickplayInfos",
        ] {
            let owners: Vec<String> = sql::query_scalar(sql::AssertSqlSafe(format!(
                r#"SELECT "ItemId" FROM "{table}""#
            )))
            .fetch_all(db.pool())
            .await
            .expect("rows");
            assert_eq!(owners, vec![guid_to_db(kept)], "{table}");
        }
    }

    /// What a merged row has keyed by its id without a cascading foreign key
    /// moves to the kept row where it has none in that table (media
    /// segments), else goes (trickplay): nothing is left orphaned.
    #[tokio::test]
    async fn a_fold_moves_keyed_rows_the_kept_row_lacks_and_drops_the_rest() {
        let (kept, loser) = (Uuid::from_u128(0xF301), Uuid::from_u128(0xF302));
        let db = test_db().await;
        seed_item(&db, kept, BaseItemKind::Movie).await;
        seed_item(&db, loser, BaseItemKind::Video).await;
        sql::query(
            r#"INSERT INTO "MediaSegments" ("Id", "EndTicks", "ItemId", "SegmentProviderId",
               "StartTicks", "Type") VALUES ('S1', 10, ?1, 'p', 0, 1)"#,
        )
        .bind(guid_to_db(loser))
        .execute(db.writer())
        .await
        .expect("segment");
        for item in [kept, loser] {
            sql::query(
                r#"INSERT INTO "TrickplayInfos" ("ItemId", "Width", "Height", "TileWidth",
                   "TileHeight", "ThumbnailCount", "Interval", "Bandwidth")
                   VALUES (?1, 320, 180, 10, 10, 1, 10000, 1)"#,
            )
            .bind(guid_to_db(item))
            .execute(db.writer())
            .await
            .expect("trickplay");
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let merge = ferrofin_traits::persistence::ItemRekey {
            from: kept,
            to: kept,
            type_name: crate::item_type_lookup::stored_type_name(BaseItemKind::Movie)
                .expect("type")
                .to_owned(),
            dirs: Vec::new(),
            merged: vec![loser],
            extra: false,
        };
        assert_eq!(svc.rekey_items(&[merge]).await.expect("fold").len(), 1);
        for (table, expected) in [("MediaSegments", 1), ("TrickplayInfos", 1)] {
            let owners: Vec<String> = sql::query_scalar(sql::AssertSqlSafe(format!(
                r#"SELECT "ItemId" FROM "{table}""#
            )))
            .fetch_all(db.pool())
            .await
            .expect("rows");
            assert_eq!(owners, vec![guid_to_db(kept); expected], "{table}");
        }
    }

    /// A move clears what a pruned item left keyed by the new id (media
    /// segments, trickplay rows — no foreign key removes them), moves the
    /// item's own segments, trickplay and ancestors, rewrites stored paths
    /// under a moved folder, drops its provider ids (a match for the old
    /// kind), and carries a merged version's presentation key with it.
    // Seeds and reads back one row in each of six tables: one straight line.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn rekey_items_clears_stale_rows_and_carries_versions() {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        let (movie, alternate, folder, to) = (
            Uuid::from_u128(0xA1),
            Uuid::from_u128(0xA2),
            Uuid::from_u128(0xA3),
            Uuid::from_u128(0xA4),
        );
        seed_item(&db, folder, BaseItemKind::Folder).await;
        seed_item(&db, movie, BaseItemKind::Movie).await;
        seed_item(&db, alternate, BaseItemKind::Video).await;
        crate::test_support::seed_provider_id(&db, movie, "Tmdb", "603").await;
        let exec = |sql: &'static str, binds: Vec<String>| {
            let db = db.clone();
            async move {
                let mut query = sql::query(sql);
                for bind in binds {
                    query = query.bind(bind);
                }
                query.execute(db.writer()).await.expect("seed");
            }
        };
        exec(
            r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = ?1 WHERE "Id" = ?2"#,
            vec![movie.simple().to_string(), guid_to_db(alternate)],
        )
        .await;
        exec(
            r#"INSERT INTO "AncestorIds" ("ItemId", "ParentItemId") VALUES (?1, ?2)"#,
            vec![guid_to_db(movie), guid_to_db(folder)],
        )
        .await;
        for (id, item) in [("S1", movie), ("S2", to)] {
            exec(
                r#"INSERT INTO "MediaSegments" ("Id", "EndTicks", "ItemId", "SegmentProviderId",
                   "StartTicks", "Type") VALUES (?1, 10, ?2, 'p', 0, 1)"#,
                vec![id.to_owned(), guid_to_db(item)],
            )
            .await;
        }
        for item in [movie, to] {
            exec(
                r#"INSERT INTO "TrickplayInfos" ("ItemId", "Width", "Height", "TileWidth",
                   "TileHeight", "ThumbnailCount", "Interval", "Bandwidth")
                   VALUES (?1, 320, 180, 10, 10, 1, 10000, 1)"#,
                vec![guid_to_db(item)],
            )
            .await;
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let video = crate::item_type_lookup::stored_type_name(BaseItemKind::Video)
            .expect("type")
            .to_owned();
        exec(
            r#"INSERT INTO "BaseItemImageInfos" ("Id", "ItemId", "Path", "DateModified",
               "ImageType", "Width", "Height") VALUES ('I1', ?1, ?2, '2026-01-01 00:00:00', 0, 0, 0)"#,
            vec![guid_to_db(movie), "/meta/OLD/poster.jpg".to_owned()],
        )
        .await;
        let moves = [ItemRekey {
            from: movie,
            to,
            type_name: video,
            dirs: vec![("/meta/OLD".to_owned(), "/meta/NEW".to_owned())],
            merged: Vec::new(),
            extra: false,
        }];
        assert_eq!(svc.rekey_items(&moves).await.expect("rekey").len(), 1);

        let segments: Vec<(String, String)> =
            sql::query_as(r#"SELECT "Id", "ItemId" FROM "MediaSegments""#)
                .fetch_all(db.pool())
                .await
                .expect("segments");
        assert_eq!(segments, vec![("S1".to_owned(), guid_to_db(to))]);
        let trickplay: Vec<String> = sql::query_scalar(r#"SELECT "ItemId" FROM "TrickplayInfos""#)
            .fetch_all(db.pool())
            .await
            .expect("trickplay");
        assert_eq!(
            trickplay,
            vec![guid_to_db(to)],
            "its own moved, the stale one gone"
        );
        let image: String = sql::query_scalar(r#"SELECT "Path" FROM "BaseItemImageInfos""#)
            .fetch_one(db.pool())
            .await
            .expect("image");
        assert_eq!(
            image, "/meta/NEW/poster.jpg",
            "a path in a moved folder follows"
        );
        let providers: i64 = sql::query_scalar(r#"SELECT COUNT(*) FROM "BaseItemProviders""#)
            .fetch_one(db.pool())
            .await
            .expect("providers");
        assert_eq!(providers, 0);
        let ancestors: Vec<String> =
            sql::query_scalar(r#"SELECT "ParentItemId" FROM "AncestorIds" WHERE "ItemId" = ?1"#)
                .bind(guid_to_db(to))
                .fetch_all(db.pool())
                .await
                .expect("ancestors");
        assert_eq!(ancestors, vec![guid_to_db(folder)]);
        assert_eq!(
            crate::test_support::fetch_item(&db, alternate)
                .await
                .presentation_unique_key,
            Some(to.simple().to_string())
        );
    }

    /// A stream file in the item's metadata folder follows a re-key in the
    /// form saves store it: with the metadata directory inside the data
    /// directory, `reverse` stores it as `%AppDataPath%/…`, as upstream's
    /// `ReverseVirtualPath` does (the data directory is replaced first).
    #[tokio::test]
    async fn a_rekey_moves_a_stream_path_stored_under_the_data_token() {
        use ferrofin_traits::persistence::ItemRekey;
        let db = test_db().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().to_string_lossy().into_owned();
        let app_paths = std::sync::Arc::new(crate::FerrofinServerApplicationPaths::new(
            &root,
            format!("{root}/log"),
            format!("{root}/config"),
            format!("{root}/cache"),
            format!("{root}/web"),
        ));
        app_paths.set_internal_metadata_path(Some(format!("{root}/data/meta").as_str()));
        let paths = crate::virtual_paths::VirtualPathExpander::from_paths(app_paths);
        let art = std::path::PathBuf::from(format!("{root}/data/meta/library"));
        let (movie, to) = (Uuid::from_u128(0xB1), Uuid::from_u128(0xB2));
        seed_item(&db, movie, BaseItemKind::Movie).await;
        // Jellyfin's `{xx}/{id:N}` folder, where a subtitle saved for the item lives.
        let [old_folder, ..] = crate::item_folders::item_art_folders(&art, movie);
        let [new_folder, ..] = crate::item_folders::item_art_folders(&art, to);
        std::fs::create_dir_all(&old_folder).expect("folder");
        let subtitle =
            |folder: &std::path::Path| paths.reverse(&folder.join("A.en.srt").to_string_lossy());
        assert!(subtitle(&old_folder).starts_with("%AppDataPath%/meta/library/"));
        sql::query(
            r#"INSERT INTO "MediaStreamInfos"
               ("ItemId", "StreamIndex", "StreamType", "IsDefault", "IsExternal", "IsForced", "Path")
               VALUES (?1, 2, 2, 0, 1, 0, ?2)"#,
        )
        .bind(guid_to_db(movie))
        .bind(subtitle(&old_folder))
        .execute(db.writer())
        .await
        .expect("stream");

        let (folders, dirs) = crate::item_folders::move_item_folders(
            &paths,
            Some(&art),
            None,
            (movie, to),
            "",
            false,
        );
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let moves = [ItemRekey {
            from: movie,
            to,
            type_name: crate::item_type_lookup::stored_type_name(BaseItemKind::Video)
                .expect("type")
                .to_owned(),
            dirs,
            merged: Vec::new(),
            extra: false,
        }];
        assert_eq!(svc.rekey_items(&moves).await.expect("rekey").len(), 1);
        folders.commit();
        assert!(new_folder.is_dir(), "the folder moved");

        let stored: Option<String> =
            sql::query_scalar(r#"SELECT "Path" FROM "MediaStreamInfos" WHERE "ItemId" = ?1"#)
                .bind(guid_to_db(to))
                .fetch_one(db.pool())
                .await
                .expect("stream");
        assert_eq!(
            stored,
            Some(subtitle(&new_folder)),
            "the stream path follows"
        );
    }

    /// Upstream's `DeleteItem` (`ItemPersistenceService.cs:51-157`): the
    /// closure — the season, its episode (`ParentId`), the extras they own
    /// (`OwnerId`) wherever those are filed — goes in one transaction, the
    /// playlist and collection membership naming any of it first, and the
    /// ids deleted are returned exactly. Before, the season went first, the
    /// cascade reached the episode still named by `LinkedChildren` and by its
    /// extra's `OwnerId`, and the delete failed on the foreign key.
    #[tokio::test]
    async fn delete_items_takes_the_whole_closure_in_one_transaction() {
        let db = test_db().await;
        let (series, season, episode, extra, season_extra, playlist, boxset) =
            season_with_links(&db).await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        for item in [series, season, episode, extra, season_extra] {
            crate::test_support::seed_user_data(&db, user, item, true, None).await;
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let (rows, links) = rows_and_links(&db).await;
        assert_eq!(links, 2);

        let mut deleted = svc
            .delete_items(&[season, Uuid::new_v4()])
            .await
            .expect("delete");
        deleted.sort_unstable();
        let mut expected = vec![season, episode, extra, season_extra];
        expected.sort_unstable();
        assert_eq!(deleted, expected, "the closure, and no id without a row");
        assert_eq!(rows_and_links(&db).await, (rows - 4, 0));
        let detached: i64 = sql::query_scalar(
            r#"SELECT COUNT(*) FROM "UserData" WHERE "ItemId" = ?1 AND "Played" = 1"#,
        )
        .bind(super::PLACEHOLDER_ID)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(detached, 4, "the entire deletion closure retains history");
        for kept in [series, playlist, boxset] {
            assert!(
                crate::test_support::fetch_item_opt(&db, kept)
                    .await
                    .is_some(),
                "{kept} kept"
            );
        }
        assert!(
            svc.delete_items(&[season]).await.expect("again").is_empty(),
            "nothing left to delete"
        );
    }

    /// `deletion_closure` reads exactly what `delete_items` deletes — the
    /// same closure, with each row's path — and deletes nothing.
    #[tokio::test]
    async fn the_deletion_closure_is_what_delete_items_takes() {
        let db = test_db().await;
        let (series, season, episode, extra, season_extra, _, _) = season_with_links(&db).await;
        crate::test_support::set_item_path(&db, episode, "/media/Show/S1/e1.mkv").await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        let before = rows_and_links(&db).await;

        let closure = svc
            .deletion_closure(&[season, Uuid::new_v4()])
            .await
            .expect("closure");
        let closure_ids = svc
            .deletion_closure_ids(&[season, Uuid::new_v4()])
            .await
            .expect("closure ids");
        assert_eq!(rows_and_links(&db).await, before, "nothing deleted");
        assert_eq!(closure[0].id, guid_to_db(season), "the item first");
        let mut ids: Vec<Uuid> = closure
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        assert_eq!(closure_ids, ids, "the same rows' ids, in the same order");
        ids.sort_unstable();
        let mut deleted = svc.delete_items(&[season]).await.expect("delete");
        deleted.sort_unstable();
        assert_eq!(ids, deleted);
        let mut expected = vec![season, episode, extra, season_extra];
        expected.sort_unstable();
        assert_eq!(ids, expected);
        assert!(
            closure.iter().any(|row| row.id == guid_to_db(episode)
                && row.path.as_deref() == Some("/media/Show/S1/e1.mkv")),
            "each row in full"
        );
        let deletion_closure = svc.deletion_closure(&[]).await.expect("empty");
        assert!(deletion_closure.is_empty(), "{deletion_closure:?}");
        let deletion_closure_ids = svc.deletion_closure_ids(&[]).await.expect("empty");
        assert!(deletion_closure_ids.is_empty(), "{deletion_closure_ids:?}");
        assert!(
            crate::test_support::fetch_item_opt(&db, series)
                .await
                .is_some()
        );
    }

    /// Upstream's `ItemPersistenceDeleteItemTests`
    /// (`tests/Jellyfin.Server.Implementations.Tests/Item/
    /// ItemPersistenceDeleteItemTests.cs`), transliterated: each seeds
    /// `(Id, OwnerId, ParentId)` rows, deletes the first, and expects every
    /// seeded row gone.
    ///
    /// - `DeleteItem_OwnerIdChain_DeletesWholeChain`: an extra that owns an
    ///   extra of its own;
    /// - `DeleteItem_ExtraOwnedByCascadedChild_DeletesExtraToo`: a child
    ///   reached by `ParentId` owns an extra;
    /// - `DeleteItem_OwnershipCycle_Terminates`: two rows that own each
    ///   other.
    #[rstest::rstest]
    #[case::owner_id_chain(&[(0, None, None), (1, Some(0), None), (2, Some(1), None)], None)]
    #[case::extra_owned_by_cascaded_child(&[(0, None, None), (1, None, Some(0)), (2, Some(1), None)], None)]
    #[case::ownership_cycle(&[(0, None, None), (1, Some(0), None)], Some(1))]
    #[tokio::test]
    async fn upstream_delete_item_closure(
        #[case] rows: &[(usize, Option<usize>, Option<usize>)],
        #[case] owner_of_first: Option<usize>,
    ) {
        let db = test_db().await;
        let ids: Vec<Uuid> = Vec::from_fn(rows.len(), |_| Uuid::new_v4());
        for (index, _, _) in rows {
            seed_item(&db, ids[*index], BaseItemKind::Movie).await;
        }
        for (index, owner, parent) in rows {
            let mut row = crate::test_support::fetch_item(&db, ids[*index]).await;
            row.owner_id = owner.map(|o| guid_to_db(ids[o]));
            row.parent_id = parent.map(|p| guid_to_db(ids[p]));
            crate::test_support::save_item(&db, &row).await;
        }
        if let Some(owner) = owner_of_first {
            let mut row = crate::test_support::fetch_item(&db, ids[0]).await;
            row.owner_id = Some(guid_to_db(ids[owner]));
            crate::test_support::save_item(&db, &row).await;
        }
        let svc = FerrofinItemPersistenceService::new(db.clone());
        svc.delete_items(&ids[..1]).await.expect("delete");
        for id in ids {
            assert!(
                crate::test_support::fetch_item_opt(&db, id).await.is_none(),
                "{id} deleted"
            );
        }
    }

    /// A failure part-way through the delete leaves everything as it was: no
    /// row and no playlist or collection link half-deleted.
    #[tokio::test]
    async fn a_failure_mid_delete_rolls_the_whole_delete_back() {
        let db = test_db().await;
        let (_, season, episode, extra, _, _, _) = season_with_links(&db).await;
        let user = Uuid::new_v4();
        crate::test_support::seed_user(&db, user).await;
        for item in [season, episode, extra] {
            crate::test_support::seed_user_data(&db, user, item, true, None).await;
        }
        let history_before: Vec<ferrofin_db::entities::playback::UserDataEntity> =
            sql::query_as(r#"SELECT * FROM "UserData" ORDER BY "ItemId""#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        let before = rows_and_links(&db).await;
        super::fail_deletes_of(&db, extra).await;
        let svc = FerrofinItemPersistenceService::new(db.clone());
        assert!(svc.delete_items(&[season]).await.is_err());
        assert_eq!(rows_and_links(&db).await, before, "nothing half-deleted");
        let history_after: Vec<ferrofin_db::entities::playback::UserDataEntity> =
            sql::query_as(r#"SELECT * FROM "UserData" ORDER BY "ItemId""#)
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(history_after, history_before, "detachment rolls back too");
    }
}

/// [`ItemPersistenceService::copy_metadata_to_owned_videos`] at the row
/// level: what a local version and a stacked part each take, and that a
/// second copy writes nothing.
#[cfg(test)]
mod owned_video_copy_tests {
    use ferrofin_db::entities::base_items::BaseItemEntity;
    use ferrofin_db::sql;
    use ferrofin_db::store::guid_to_db;
    use ferrofin_model::data::BaseItemKind;
    use ferrofin_model::entities::ImageType;
    use ferrofin_traits::options::ItemImageInfo;
    use ferrofin_traits::persistence::ItemPersistenceService;
    use uuid::Uuid;

    use super::FerrofinItemPersistenceService;
    use crate::test_support::{fetch_item, save_item, seed_item, test_db};

    fn image(path: &str, image_type: ImageType) -> ItemImageInfo {
        ItemImageInfo {
            path: path.to_owned(),
            image_type,
            date_modified: "2026-01-01T00:00:00Z".parse().unwrap(),
            width: 1000,
            height: 1500,
            blur_hash: None,
        }
    }

    async fn image_paths(db: &ferrofin_db::Database, id: Uuid) -> Vec<(i32, String)> {
        sql::query_as(
            r#"SELECT "ImageType", "Path" FROM "BaseItemImageInfos" WHERE "ItemId" = ?1
               ORDER BY rowid"#,
        )
        .bind(guid_to_db(id))
        .fetch_all(db.pool())
        .await
        .unwrap()
    }

    async fn owned_by(db: &ferrofin_db::Database, id: Uuid, owner: Uuid, version: bool) {
        let mut row: BaseItemEntity = fetch_item(db, id).await;
        row.owner_id = Some(guid_to_db(owner));
        row.primary_version_id = version.then(|| guid_to_db(owner));
        row.overview = Some("Its own".to_owned());
        row.studios = Some("Own Studio".to_owned());
        row.production_year = Some(2001);
        save_item(db, &row).await;
    }

    /// An owner with no genres, studios or production locations gives its versions and parts
    /// the empty lists upstream's mapper stores, not NULL (gl-1580).
    #[tokio::test]
    async fn an_owners_empty_lists_copy_as_empty_lists() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (primary, version, part) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [primary, version, part] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        let mut row: BaseItemEntity = fetch_item(&db, primary).await;
        row.overview = Some("A heist.".to_owned());
        save_item(&db, &row).await;
        owned_by(&db, version, primary, true).await;
        owned_by(&db, part, primary, false).await;
        assert_eq!(
            service
                .copy_metadata_to_owned_videos(&[primary], true, true)
                .await
                .unwrap(),
            2
        );
        for id in [version, part] {
            let copied: BaseItemEntity = fetch_item(&db, id).await;
            assert_eq!(copied.overview.as_deref(), Some("A heist."));
            assert_eq!(
                super::null_mapper_columns(&db, id).await,
                Vec::<&str>::new()
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_primarys_versions_and_parts_take_its_metadata_once() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (primary, version, part) = (
            Uuid::from_u128(0x5C_0001),
            Uuid::from_u128(0x5C_0002),
            Uuid::from_u128(0x5C_0003),
        );
        for id in [primary, version, part] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        let mut row: BaseItemEntity = fetch_item(&db, primary).await;
        row.overview = Some("A heist.".to_owned());
        row.genres = Some("Crime|Drama".to_owned());
        row.studios = Some("Warner".to_owned());
        row.critic_rating = Some(87.0);
        row.community_rating = Some(8.3);
        row.production_year = None;
        save_item(&db, &row).await;
        owned_by(&db, version, primary, true).await;
        owned_by(&db, part, primary, false).await;
        service
            .replace_provider_ids(primary, &[("Imdb".to_owned(), "tt0113277".to_owned())])
            .await
            .unwrap();
        service
            .replace_provider_ids(version, &[("Tmdb".to_owned(), "1".to_owned())])
            .await
            .unwrap();
        service
            .save_item_images(
                primary,
                &[
                    image("/m/poster.jpg", ImageType::Primary),
                    image("/m/fanart.jpg", ImageType::Backdrop),
                ],
            )
            .await
            .unwrap();
        service
            .save_item_images(version, &[image("/m/other.jpg", ImageType::Primary)])
            .await
            .unwrap();

        assert_eq!(
            service
                .copy_metadata_to_owned_videos(&[primary], true, true)
                .await
                .unwrap(),
            2
        );

        let v: BaseItemEntity = fetch_item(&db, version).await;
        assert_eq!(v.overview.as_deref(), Some("A heist."));
        assert_eq!(v.genres.as_deref(), Some("Crime|Drama"));
        assert_eq!(v.community_rating, Some(8.3));
        assert_eq!(v.production_year, None, "taken as it is");
        assert_eq!(
            v.studios.as_deref(),
            Some("Own Studio"),
            "not a version field"
        );
        assert_eq!(v.critic_rating, None, "not a version field");
        assert_eq!(
            image_paths(&db, version).await,
            image_paths(&db, primary).await
        );
        let ids: Vec<(String, String)> = sql::query_as(
            r#"SELECT "ProviderId", "ProviderValue" FROM "BaseItemProviders" WHERE "ItemId" = ?1"#,
        )
        .bind(guid_to_db(version))
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(ids, [("Imdb".to_owned(), "tt0113277".to_owned())]);

        let p: BaseItemEntity = fetch_item(&db, part).await;
        assert_eq!(p.overview.as_deref(), Some("A heist."));
        assert_eq!(p.studios.as_deref(), Some("Warner"));
        assert_eq!(p.critic_rating, Some(87.0));
        assert_eq!(
            p.production_year,
            Some(2001),
            "the owner has no year to give"
        );
        assert!(
            image_paths(&db, part).await.is_empty(),
            "a part takes no images"
        );

        assert_eq!(
            service
                .copy_metadata_to_owned_videos(&[primary], true, true)
                .await
                .unwrap(),
            0,
            "a second copy writes nothing"
        );
        // An edit's save copies to the versions only.
        let mut row: BaseItemEntity = fetch_item(&db, primary).await;
        row.overview = Some("Edited.".to_owned());
        save_item(&db, &row).await;
        assert_eq!(
            service
                .copy_metadata_to_owned_videos(&[primary], true, false)
                .await
                .unwrap(),
            1
        );
        let p: BaseItemEntity = fetch_item(&db, part).await;
        assert_eq!(p.overview.as_deref(), Some("A heist."));
    }

    /// A scorer that cannot read the rows' hierarchy, as a cycle or a storage failure.
    struct FailingScorer;

    #[async_trait::async_trait]
    impl ferrofin_traits::providers::ParentalRatingScorer for FailingScorer {
        async fn update_rating_scores(
            &self,
            _: &mut [BaseItemEntity],
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            Err(ferrofin_traits::error::ServiceError::backend("cycle"))
        }
    }

    /// A score that cannot be found leaves the stored one alone, and the copy still writes
    /// what the owner gives: the boot repair that copies to re-homed versions must not fail
    /// the boot on a row whose hierarchy loops.
    #[tokio::test]
    async fn an_unscored_copy_keeps_the_stored_score() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        service.set_rating_scorer(std::sync::Arc::new(FailingScorer));
        let (primary, version) = (Uuid::from_u128(0x5C_0011), Uuid::from_u128(0x5C_0012));
        for id in [primary, version] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        let mut row: BaseItemEntity = fetch_item(&db, primary).await;
        row.official_rating = Some("R".to_owned());
        save_item(&db, &row).await;
        owned_by(&db, version, primary, true).await;
        let mut row: BaseItemEntity = fetch_item(&db, version).await;
        row.inherited_parental_rating_value = Some(5);
        save_item(&db, &row).await;

        assert_eq!(
            service
                .copy_metadata_to_owned_videos(&[primary], true, false)
                .await
                .unwrap(),
            1
        );
        let v: BaseItemEntity = fetch_item(&db, version).await;
        assert_eq!(v.official_rating.as_deref(), Some("R"));
        assert_eq!(v.inherited_parental_rating_value, Some(5));
    }

    /// A scorer that gives every row the same score.
    struct FixedScorer(Option<i64>);

    #[async_trait::async_trait]
    impl ferrofin_traits::providers::ParentalRatingScorer for FixedScorer {
        async fn update_rating_scores(
            &self,
            items: &mut [BaseItemEntity],
        ) -> Result<(), ferrofin_traits::error::ServiceError> {
            for item in items {
                item.inherited_parental_rating_value = self.0;
                item.inherited_parental_rating_sub_value = None;
            }
            Ok(())
        }
    }

    /// An owned row that already holds what its owner gives, but a score the rule no longer
    /// gives it (one an earlier copy stored by its own country), is rewritten for the score
    /// alone; the next copy writes nothing.
    #[tokio::test]
    async fn a_stale_score_alone_is_rewritten_once() {
        let db = test_db().await;
        let service = FerrofinItemPersistenceService::new(db.clone());
        let (primary, version) = (Uuid::from_u128(0x5C_0021), Uuid::from_u128(0x5C_0022));
        for id in [primary, version] {
            seed_item(&db, id, BaseItemKind::Movie).await;
        }
        owned_by(&db, version, primary, true).await;
        service
            .copy_metadata_to_owned_videos(&[primary], true, false)
            .await
            .unwrap();
        let mut row: BaseItemEntity = fetch_item(&db, version).await;
        row.inherited_parental_rating_value = Some(10);
        save_item(&db, &row).await;
        service.set_rating_scorer(std::sync::Arc::new(FixedScorer(Some(8))));

        let owners = [primary];
        let copy = || service.copy_metadata_to_owned_videos(&owners, true, false);
        assert_eq!(copy().await.unwrap(), 1);
        let v: BaseItemEntity = fetch_item(&db, version).await;
        assert_eq!(v.inherited_parental_rating_value, Some(8));
        assert_eq!(copy().await.unwrap(), 0, "a second copy writes nothing");
    }

    /// The score found for a planned row is stored only on a copy of that same row: one a
    /// save changed between the two plans keeps its stored score, and with nothing else to
    /// write is not written.
    #[test]
    fn a_score_is_stored_only_on_the_row_it_was_found_for() {
        let copy = |rating: &str| super::OwnedCopy {
            row: BaseItemEntity {
                id: "a".to_owned(),
                official_rating: Some(rating.to_owned()),
                inherited_parental_rating_value: Some(10),
                ..BaseItemEntity::default()
            },
            local: true,
            columns: false,
            values: false,
            provider_ids: None,
            images: None,
        };
        let planned = [copy("PG")];
        let scores = [(Some(8), None)];
        let mut same = vec![copy("PG")];
        super::settle_scores(&mut same, &planned, Some(&scores));
        let stored: Vec<_> = same
            .iter()
            .map(|c| c.row.inherited_parental_rating_value)
            .collect();
        assert_eq!(stored, [Some(8)]);
        let mut saved_since = vec![copy("R")];
        super::settle_scores(&mut saved_since, &planned, Some(&scores));
        assert!(saved_since.is_empty(), "nothing to write");
    }
}
