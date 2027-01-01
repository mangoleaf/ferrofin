//! [`SimilarItemsRepository`] — the raw SQL behind [`FerrofinSimilarItemsManager`].
//!
//! Keeps the weighted-overlap scorer, the watch-state user lookup, and the
//! people-name query behind the repository boundary; the manager orchestrates,
//! this queries. No trait: a single in-crate impl with no dependency-injection
//! seam, used only by the similar-items manager.

use ferrofin_db::Database;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_db::enums::{PermissionKind, PreferenceKind};
use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use uuid::Uuid;

use ferrofin_traits::error::ServiceError;

use crate::db_error::db_err;
use crate::translate_query::ALTERNATE_VERSION_HIDDEN;
use crate::user_entity_ext::{cached_guid_preference, cached_permission};

/// A score-pass row: the candidate and its weighted-overlap score.
#[derive(sqlx::FromRow)]
struct ScoredRow {
    #[sqlx(flatten)]
    item: BaseItemEntity,
    #[sqlx(rename = "_Score")]
    score: i64,
}

/// Raw-SQL data access for similar items and movie recommendations.
#[derive(Clone)]
pub(crate) struct SimilarItemsRepository {
    db: Database,
}

impl SimilarItemsRepository {
    /// Creates the repository over the database handle.
    pub(crate) fn new(db: Database) -> Self {
        Self { db }
    }

    /// Weighted-overlap similar items to `seed_id`, restricted to the stored
    /// `candidate_types` and excluding the seed + `exclude_ids`, ranked by score,
    /// ties by item `Id`, each with its score. This is phase 1 of the local
    /// provider — the score pass; the manager runs the per-kind access/played
    /// filter over the ids it returns, and phase 3 re-reads the scores.
    ///
    /// Ports `MovieSimilarItemsProvider`'s per-dimension weights: each shared
    /// genre +10, tag +5, studio +5 (`ItemValues` type 2/3/4); each shared
    /// director +50, actor/guest-star +15 (`Peoples.PersonType`). `ItemValues`
    /// rows are deduped per `(Type, CleanValue)`, so a shared value ⇒ a shared
    /// `ItemValueId`, and people are deduped per `(Name, Type)` ⇒ a shared
    /// `PeopleId` across credits — both join on the shared id. A person holds
    /// one map row per credited role, so the seed's side is its distinct
    /// people (upstream's `HashSet` of `PeopleId` per item): an actor in two
    /// parts on the seed counts once. The candidate side keeps every row, as
    /// upstream's candidate list does. A version whose primary is in its own
    /// library is never a candidate (upstream's `hiddenVersionIds`), so it
    /// takes no place in the window.
    ///
    /// An empty `candidate_types` matches nothing (C# has no provider for the
    /// kind, so nothing is scored).
    pub(crate) async fn weighted_similar_items(
        &self,
        seed_id: Uuid,
        candidate_types: &[&str],
        exclude_ids: &[Uuid],
        limit: i32,
    ) -> Result<Vec<(BaseItemEntity, i64)>, ServiceError> {
        if candidate_types.is_empty() {
            return Ok(Vec::new());
        }
        let seed = guid_to_db(seed_id);
        let exclude_ids = ferrofin_db::padded_in_list(exclude_ids);
        let sql = weighted_similar_sql(candidate_types.len(), exclude_ids.len());
        let mut query = sql::query_as::<ScoredRow>(sql::AssertSqlSafe(sql)).bind(&seed);
        for type_name in candidate_types {
            query = query.bind((*type_name).to_owned());
        }
        for id in exclude_ids {
            query = query.bind(guid_to_db(*id));
        }
        query = query.bind(i64::from(limit.max(0)));
        let rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;
        Ok(rows.into_iter().map(|row| (row.item, row.score)).collect())
    }

    /// Phase 1 of C# `GetBatchSimilarItemsAsync` (`ComputeBatchScoresAsync`):
    /// every seed's weighted-overlap score of every candidate of the stored
    /// `candidate_types` other than the seed itself, as
    /// `(seed, candidate, score)`, in one statement for all `seed_ids`. The
    /// weights, the seed-side person de-dup and the hidden versions are
    /// [`Self::weighted_similar_items`]'s.
    ///
    /// Unranked and uncut: the manager takes each seed's top `limit * 3` and
    /// their union itself, because a SQL window function cost more than the
    /// per-seed statements this replaces. An empty `seed_ids` or
    /// `candidate_types` matches nothing.
    pub(crate) async fn weighted_scores(
        &self,
        seed_ids: &[Uuid],
        candidate_types: &[&str],
    ) -> Result<Vec<(Uuid, Uuid, i64)>, ServiceError> {
        if seed_ids.is_empty() || candidate_types.is_empty() {
            return Ok(Vec::new());
        }
        let seeds = ferrofin_db::padded_in_list(seed_ids);
        let sql = weighted_scores_sql(seeds.len(), candidate_types.len());
        let mut query = sql::query_as::<(String, String, i64)>(sql::AssertSqlSafe(sql));
        for seed in seeds {
            query = query.bind(guid_to_db(*seed));
        }
        for type_name in candidate_types {
            query = query.bind((*type_name).to_owned());
        }
        let rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|(seed, candidate, score)| {
                Some((
                    Uuid::parse_str(&seed).ok()?,
                    Uuid::parse_str(&candidate).ok()?,
                    score,
                ))
            })
            .collect())
    }

    /// One item's provider ids, keyed by provider name.
    ///
    /// A remote similarity provider is keyed by the seed's external id (TMDB,
    /// MusicBrainz), which lives in `BaseItemProviders` rather than on the row.
    pub(crate) async fn provider_ids(
        &self,
        item_id: Uuid,
    ) -> Result<std::collections::HashMap<String, String>, ServiceError> {
        let rows = sql::query_as::<(String, String)>(
            r#"SELECT "ProviderId", "ProviderValue" FROM "BaseItemProviders"
               WHERE "ItemId" = ?1"#,
        )
        .bind(guid_to_db(item_id))
        .fetch_all(self.db.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().collect())
    }

    /// The items whose `provider_key` id is one of `values`, as
    /// `(item_id, value)` pairs, by item id: matches with the same score keep
    /// this order.
    ///
    /// The targeted form of `ItemRepository::get_items_with_provider_id`: a
    /// remote provider returns tens of ids, and loading every item that has a
    /// TMDB id to intersect them would read the whole library.
    pub(crate) async fn items_with_provider_values(
        &self,
        provider_key: &str,
        values: &[String],
    ) -> Result<Vec<(Uuid, String)>, ServiceError> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        // Under `COLLATE NOCASE`: PostgreSQL gets no array.
        for chunk in ferrofin_db::padded_in_chunks(values, ferrofin_db::PADDED_LIST_MAX) {
            let placeholders = ferrofin_db::numbered_placeholders(2..=chunk.len() + 1);
            let sql = format!(
                // COLLATE binds to the whole comparison, so it must sit on the
                // *operand* to apply to each `IN` element — `IN (…) COLLATE
                // NOCASE` is a silent no-op. And a collation on `ProviderId`
                // defeats the ("ProviderId","ProviderValue","ItemId") index,
                // turning every resolve into a full table scan.
                r#"SELECT "ItemId", "ProviderValue" FROM "BaseItemProviders"
                   WHERE "ProviderId" = ?1
                     AND "ProviderValue" COLLATE NOCASE IN ({placeholders})"#,
            );
            let mut query =
                sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql)).bind(provider_key);
            for value in chunk {
                query = query.bind(value);
            }
            for (item_id, value) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                if let Ok(id) = Uuid::parse_str(&item_id) {
                    out.push((id, value));
                }
            }
        }
        // SQLite's index already gives each chunk in this order; PostgreSQL gives none.
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    /// Loads the full user row for the watch-state (`IsPlayed`/`IsFavorite`)
    /// predicates, which are sub-selects scoped to the query's user.
    pub(crate) async fn fetch_user(
        &self,
        user_id: Uuid,
    ) -> Result<Option<UserEntity>, ServiceError> {
        sql::query_as::<UserEntity>(r#"SELECT * FROM "Users" WHERE "Id" = ?1"#)
            .bind(guid_to_db(user_id))
            .fetch_optional(self.db.pool())
            .await
            .map_err(db_err)
    }

    /// The libraries `user` may see, as the `TopParentId`s a query is scoped
    /// to — `None` when every library is visible and no scope is needed.
    ///
    /// Port of the library-access half of `LibraryManager.AddUserToQuery`
    /// (`ConfigureUserAccess`), which turns the user's visible views into
    /// `TopParentIds`. Visibility is `Folder.IsVisible` over the collection
    /// folders: a non-empty `BlockedMediaFolders` preference hides exactly
    /// those folders; otherwise a user without the `EnableAllFolders`
    /// permission sees only the `EnabledFolders` preference. C# guards an
    /// empty scope with a fresh `Guid.NewGuid()` so the query matches nothing
    /// rather than everything; the caller does the same with `Some(vec![])`.
    ///
    /// The permission and preferences come from the cross-request policy
    /// cache ([`Database::user_policy`]), as upstream reads them off the `User`
    /// it holds.
    pub(crate) async fn accessible_top_parents(
        &self,
        user: &UserEntity,
    ) -> Result<Option<Vec<Uuid>>, ServiceError> {
        let blocked =
            cached_guid_preference(&self.db, &user.id, PreferenceKind::BlockedMediaFolders).await?;
        if !blocked.is_empty() {
            // The rows a `BlockedMediaFolders` preference names are the
            // libraries' collection folders.
            let folders = crate::item_repository::library_ids(&self.db).await?;
            return Ok(Some(
                folders
                    .iter()
                    .filter_map(|id| Uuid::parse_str(id).ok())
                    .filter(|id| !blocked.contains(id))
                    .collect(),
            ));
        }
        if cached_permission(&self.db, &user.id, PermissionKind::EnableAllFolders).await? {
            return Ok(None);
        }
        Ok(Some(
            cached_guid_preference(&self.db, &user.id, PreferenceKind::EnabledFolders).await?,
        ))
    }

    /// Distinct names of the people of `person_types` credited on any of
    /// `item_ids`, in billing order (C# `GetPeopleNamesByItems` +
    /// `GetPeopleNames`), used to seed the director/actor categories.
    pub(crate) async fn people_names_of(
        &self,
        item_ids: &[Uuid],
        person_types: &[&str],
    ) -> Result<Vec<String>, ServiceError> {
        if item_ids.is_empty() || person_types.is_empty() {
            return Ok(Vec::new());
        }
        let db_ids: Vec<String> = item_ids.iter().map(|id| guid_to_db(*id)).collect();
        let binds = ferrofin_db::padded_in_list(&db_ids);
        let mut sql = String::from(
            r#"SELECT pm."ItemId", p."Name", pm."ListOrder" FROM "PeopleBaseItemMap" pm
               JOIN "Peoples" p ON p."Id" = pm."PeopleId" WHERE pm."ItemId" IN ("#,
        );
        for i in 0..binds.len() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
        }
        sql.push_str(r#") AND p."PersonType" IN ("#);
        for i in 0..person_types.len() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
        }
        sql.push(')');

        let mut query =
            sql::query_as::<(String, Option<String>, Option<i64>)>(sql::AssertSqlSafe(sql));
        for id in binds {
            query = query.bind(id);
        }
        for t in person_types {
            query = query.bind((*t).to_owned());
        }
        let mut rows = query.fetch_all(self.db.pool()).await.map_err(db_err)?;

        // `GetPeopleNamesByItems`: credits in billing (`ListOrder`) order,
        // grouped per item in first-appearance order. Equal `ListOrder`s across
        // items come back as upstream's statement returns them: SQLite walks its
        // `IN` list in sorted `ItemId` order and its sorter keeps that order for
        // ties, so the lower item id comes first, whatever order the caller
        // passed the items in (the plan is recorded on gl-1799).
        rows.sort_by(|(a_item, _, a_order), (b_item, _, b_order)| {
            a_order.cmp(b_order).then_with(|| a_item.cmp(b_item))
        });
        let mut groups: Vec<(String, Vec<String>)> = Vec::new();
        for (item, name, _) in rows {
            let index = if let Some(index) = groups.iter().position(|(id, _)| *id == item) {
                index
            } else {
                groups.push((item, Vec::new()));
                groups.len() - 1
            };
            if let Some(name) = name.filter(|n| !n.is_empty()) {
                groups[index].1.push(name);
            }
        }
        // `GetPeopleNames`: flatten, keeping each name's first appearance.
        let mut seen = std::collections::HashSet::new();
        Ok(groups
            .into_iter()
            .flat_map(|(_, names)| names)
            .filter(|name| seen.insert(name.clone()))
            .collect())
    }

    /// The IMDb ids of `item_ids`, for the person-recommendation de-dup
    /// (`DistinctBy(i => i.GetProviderId(MetadataProvider.Imdb) ?? …)`).
    pub(crate) async fn imdb_ids_of(
        &self,
        item_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>, ServiceError> {
        let mut out = std::collections::HashMap::new();
        // The client's `ItemLimit` is unbounded, so the ids are chunked like
        // every other bound list in this file.
        for chunk in ferrofin_db::padded_in_chunks(item_ids, self.db.backend().list_max()) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                r#"SELECT "ItemId", "ProviderValue" FROM "BaseItemProviders"
                   WHERE "ProviderId" = 'Imdb' AND "ItemId" IN ({placeholders})"#
            );
            let mut query = sql::query_as::<(String, String)>(sql::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(guid_to_db(*id));
            }
            for (item, value) in query.fetch_all(self.db.pool()).await.map_err(db_err)? {
                // `GetProviderId` treats an empty value as absent.
                if let (Ok(id), false) = (Uuid::parse_str(&item), value.is_empty()) {
                    out.insert(id, value);
                }
            }
        }
        Ok(out)
    }
}

/// `MovieSimilarItemsProvider`'s item-value weights over `ItemValues` row
/// `iv0`: a shared genre 10, studio 5, tag 5 (`Type` 2, 3, 4).
const ITEM_VALUE_WEIGHT: &str =
    r#"CASE iv0."Type" WHEN 2 THEN 10 WHEN 3 THEN 5 WHEN 4 THEN 5 ELSE 0 END"#;

/// Its people weights over `Peoples` row `p0`: a shared director 50, an actor
/// or guest star 15.
const PERSON_WEIGHT: &str = r#"CASE p0."PersonType" WHEN 'Director' THEN 50 ELSE 15 END"#;

/// The weighted-overlap statement of [`SimilarItemsRepository::weighted_similar_items`]
/// for `type_count` candidate types and `exclude_count` excluded ids. Binds:
/// `?1` the seed, then the types, then the excludes, then the limit.
fn weighted_similar_sql(type_count: usize, exclude_count: usize) -> String {
    // `+bi."Type"`: the scored candidate set drives the join through the
    // `Id` primary key. Without the pin the planner (no 12.0 index leads
    // with `Id`+`Type` any more) walks every row of the candidate types
    // and builds an automatic index over `s` — `detail:similar` went from
    // 4.9 ms to 7.8 ms p50 on the bench corpus before the pin.
    let mut sql = format!(
        r#"SELECT bi.*, s.score AS "_Score" FROM (
               SELECT scored."cand" AS id, SUM(scored."w") AS score FROM (
                   SELECT ivm2."ItemId" AS "cand", {ITEM_VALUE_WEIGHT} AS "w"
                   FROM "ItemValuesMap" ivm0
                   JOIN "ItemValues" iv0 ON iv0."ItemValueId" = ivm0."ItemValueId"
                   JOIN "ItemValuesMap" ivm2 ON ivm2."ItemValueId" = ivm0."ItemValueId"
                   WHERE ivm0."ItemId" = ?1 AND iv0."Type" IN (2, 3, 4)
                   UNION ALL
                   SELECT pm2."ItemId" AS "cand", {PERSON_WEIGHT} AS "w"
                   FROM (SELECT DISTINCT "PeopleId" FROM "PeopleBaseItemMap"
                         WHERE "ItemId" = ?1) pm0
                   JOIN "Peoples" p0 ON p0."Id" = pm0."PeopleId"
                   JOIN "PeopleBaseItemMap" pm2 ON pm2."PeopleId" = pm0."PeopleId"
                   WHERE p0."PersonType" IN ('Director', 'Actor', 'GuestStar')
               ) scored
               WHERE scored."cand" <> ?1
               GROUP BY scored."cand"
           ) s
           JOIN "BaseItems" bi ON bi."Id" = s.id
           WHERE +bi."Type" IN ("#,
    );
    // Bind order: ?1 seed, then the candidate types, then the excludes,
    // then the limit.
    let mut next = 2;
    for i in 0..type_count {
        if i > 0 {
            sql.push(',');
        }
        sql.push('?');
        sql.push_str(&(next + i).to_string());
    }
    sql.push(')');
    // `hiddenVersionIds`: a version behind a primary in its own library
    // scores nothing (`ComputeBatchScoresAsync`).
    sql.push_str(ALTERNATE_VERSION_HIDDEN);
    next += type_count;
    if exclude_count > 0 {
        sql.push_str(r#" AND bi."Id" NOT IN ("#);
        for i in 0..exclude_count {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
            sql.push_str(&(next + i).to_string());
        }
        sql.push(')');
        next += exclude_count;
    }
    // Ties by `Id`: Jellyfin's stable sort keeps its unordered candidate
    // query's row order, in practice ascending id (owner decision 2026-10-24).
    sql.push_str(r#" ORDER BY s.score DESC, bi."Id" ASC LIMIT ?"#);
    sql.push_str(&next.to_string());
    sql
}

/// The statement of [`SimilarItemsRepository::weighted_scores`] for
/// `seed_count` seeds and `type_count` candidate types. Binds: the seeds
/// (`?1`…, both arms read them), then the types.
fn weighted_scores_sql(seed_count: usize, type_count: usize) -> String {
    let seeds = ferrofin_db::numbered_placeholders(1..=seed_count);
    let types = ferrofin_db::numbered_placeholders(seed_count + 1..=seed_count + type_count);
    // `CROSS JOIN`: each seed's own values drive the genre arm. From 8
    // (padded) seeds on, the planner otherwise starts from every genre, tag
    // and studio row and probes the map for each seed. The type set filters
    // the grouped pairs, outside `s`: written into the arms' `WHERE`, it
    // became an `ItemId` seek per movie for every shared value, about 5x
    // slower on 3,000 movies. The plan test catches both shapes. The hidden
    // versions (`hiddenVersionIds`, a version behind a primary in its own
    // library) are one set built off the partial `PrimaryVersionId` index,
    // the versions alone; it must stay the rule `ALTERNATE_VERSION_HIDDEN`
    // states, which `a_version_hidden_behind_its_primary_is_never_scored`
    // checks on both passes.
    format!(
        r#"SELECT s."seed", s."cand", s."score" FROM (
               SELECT scored."seed", scored."cand", SUM(scored."w") AS "score" FROM (
                   SELECT ivm0."ItemId" AS "seed", ivm2."ItemId" AS "cand",
                          {ITEM_VALUE_WEIGHT} AS "w"
                   FROM "ItemValuesMap" ivm0
                   CROSS JOIN "ItemValues" iv0 ON iv0."ItemValueId" = ivm0."ItemValueId"
                   CROSS JOIN "ItemValuesMap" ivm2 ON ivm2."ItemValueId" = ivm0."ItemValueId"
                   WHERE ivm0."ItemId" IN ({seeds}) AND iv0."Type" IN (2, 3, 4)
                   UNION ALL
                   SELECT pm0."ItemId", pm2."ItemId", {PERSON_WEIGHT}
                   FROM (SELECT DISTINCT "ItemId", "PeopleId" FROM "PeopleBaseItemMap"
                         WHERE "ItemId" IN ({seeds})) pm0
                   JOIN "Peoples" p0 ON p0."Id" = pm0."PeopleId"
                   JOIN "PeopleBaseItemMap" pm2 ON pm2."PeopleId" = pm0."PeopleId"
                   WHERE p0."PersonType" IN ('Director', 'Actor', 'GuestStar')
               ) scored
               WHERE scored."cand" <> scored."seed"
               GROUP BY scored."seed", scored."cand"
           ) s
           WHERE s."cand" IN (SELECT "Id" FROM "BaseItems" WHERE "Type" IN ({types}))
             AND s."cand" NOT IN (SELECT v."Id" FROM "BaseItems" v
                                  WHERE v."PrimaryVersionId" IS NOT NULL
                                    AND EXISTS (SELECT 1 FROM "BaseItems" p
                                                WHERE p."Id" = v."PrimaryVersionId"
                                                  AND p."TopParentId" IS v."TopParentId"))"#
    )
}

/// Test hooks for the manager's tests.
#[cfg(test)]
pub(crate) mod test_hooks {
    use ferrofin_db::Database;
    use ferrofin_db::sql;
    use ferrofin_db::test_support::writes::run_ddl;

    /// Drops `PeopleBaseItemMap`, so the score pass fails while the item and
    /// provider-id reads still work: a database error confined to the local
    /// scorer.
    pub(crate) async fn break_the_score_pass(db: &Database) {
        run_ddl(db, r#"DROP TABLE "PeopleBaseItemMap""#).await;
    }

    /// Clears `id`'s `PresentationUniqueKey`, the keyless shape v12.4 writes
    /// for a guide programme and an adopted row can carry. The writer always
    /// fills the key in, so a test needs the raw update.
    pub(crate) async fn clear_presentation_key(db: &Database, id: uuid::Uuid) {
        sql::query(r#"UPDATE "BaseItems" SET "PresentationUniqueKey" = NULL WHERE "Id" = ?1"#)
            .bind(ferrofin_db::store::guid_to_db(id))
            .execute(db.writer())
            .await
            .expect("clear presentation key");
    }
}

#[cfg(test)]
mod tests {
    use ferrofin_db::Database;
    use ferrofin_db::sql;

    /// The people arm reads the seed's distinct people straight off the
    /// `PeopleBaseItemMap` primary key (`ItemId`, `PeopleId`, `Role`), whose
    /// order already makes them distinct, so the `DISTINCT` adds no temp
    /// B-tree; the candidate side still seeks by `PeopleId`. The genre arm and
    /// the `Id`-driven `BaseItems` join are unchanged, and a version's primary
    /// is one primary-key probe.
    #[tokio::test]
    async fn the_seed_people_are_read_distinct_off_the_map_key() {
        let db = Database::connect_in_memory().await.expect("db");
        db.run_migrations().await.expect("migrations");
        let explain = format!("EXPLAIN QUERY PLAN {}", super::weighted_similar_sql(1, 0));
        let plan: Vec<String> =
            sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain))
                .bind("seed")
                .bind("type")
                .bind(1_i64)
                .fetch_all(db.pool())
                .await
                .expect("explain query plan")
                .into_iter()
                .map(|(_, _, _, detail)| detail)
                .collect();
        for step in [
            "SEARCH PeopleBaseItemMap USING COVERING INDEX sqlite_autoindex_PeopleBaseItemMap_1 (ItemId=?)",
            "SEARCH pm2 USING COVERING INDEX IX_PeopleBaseItemMap_PeopleId_ItemId (PeopleId=?)",
            "SEARCH ivm0 USING INDEX IX_ItemValuesMap_ItemId (ItemId=?)",
            "SEARCH bi USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)",
            // A version's primary, for the hidden-version rule.
            "SEARCH p USING INDEX sqlite_autoindex_BaseItems_1 (Id=?)",
        ] {
            assert!(plan.iter().any(|d| d == step), "{step} not in {plan:#?}");
        }
        assert!(
            !plan.iter().any(|d| d.contains("FOR DISTINCT")),
            "{plan:#?}"
        );
    }

    /// The batched score pass seeks each seed's values and people by
    /// `ItemId`, fans out by value and person id alone, and reads the type
    /// set off the covering `Type` index once: no `BaseItems` row per pair and
    /// no `ItemId` seek per candidate. The hidden versions come off the
    /// partial `PrimaryVersionId` index, never a scan of `BaseItems`.
    #[tokio::test]
    async fn the_batched_scores_start_from_each_seed_and_read_the_types_once() {
        let db = Database::connect_in_memory().await.expect("db");
        db.run_migrations().await.expect("migrations");
        // Eight seeds: the padded list a default request (5 + 5 baselines)
        // binds, and the size from which an unpinned join order flips.
        let explain = format!("EXPLAIN QUERY PLAN {}", super::weighted_scores_sql(8, 3));
        let mut query = sql::query_as::<(i64, i64, i64, String)>(sql::AssertSqlSafe(explain));
        for seed in 0..8 {
            query = query.bind(format!("seed-{seed}"));
        }
        for kind in ["Movie", "Trailer", "LiveTvProgram"] {
            query = query.bind(kind);
        }
        let plan: Vec<String> = query
            .fetch_all(db.pool())
            .await
            .expect("explain query plan")
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect();
        for step in [
            "SEARCH ivm0 USING INDEX IX_ItemValuesMap_ItemId (ItemId=?)",
            "SEARCH ivm2 USING COVERING INDEX sqlite_autoindex_ItemValuesMap_1 (ItemValueId=?)",
            "SEARCH PeopleBaseItemMap USING COVERING INDEX sqlite_autoindex_PeopleBaseItemMap_1 (ItemId=?)",
            "SEARCH pm2 USING COVERING INDEX IX_PeopleBaseItemMap_PeopleId_ItemId (PeopleId=?)",
            "SEARCH BaseItems USING COVERING INDEX IX_BaseItems_Type_TopParentId_Id (Type=?)",
            // The hidden versions: the versions alone, each primary by id.
            "SEARCH v USING INDEX IX_BaseItems_PrimaryVersionId (PrimaryVersionId>?)",
            "SEARCH p EXISTS USING COVERING INDEX IX_BaseItems_TopParentId_Id (TopParentId=? AND Id=?)",
        ] {
            assert!(plan.iter().any(|d| d == step), "{step} not in {plan:#?}");
        }
        assert!(
            !plan.iter().any(|d| d.contains("FOR DISTINCT")
                || d.contains("SCAN BaseItems")
                // Not `SCAN pm0`, the seed's people off the map key.
                || ["SCAN v", "SCAN p"]
                    .iter()
                    .any(|scan| d == scan || d.starts_with(&format!("{scan} ")))),
            "{plan:#?}"
        );
    }
}
