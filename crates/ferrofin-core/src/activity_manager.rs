//! [`FerrofinActivityManager`] — the concrete [`ActivityManager`] over `ferrofin-db`.
//!
//! Port of the query surface of
//! `Jellyfin.Server.Implementations.Activity.ActivityManager.GetPagedResultAsync`.
//! Entries live in the `ActivityLogs` table; the C# left-joins `Users` to expose
//! a `Username` filter, applies a set of `LIKE`/range/equality predicates, orders
//! by the requested keys, and pages the result.
//!
//! Port rules applied:
//! - EF's `LeftJoin(Users)` on `Username` becomes a SQL `LEFT JOIN "Users"` so
//!   the `username` `LIKE` predicate can filter on the joined column.
//! - `EF.Functions.Like(x, "%v%")` becomes a `LIKE '%' || ? || '%'` binding,
//!   which is case-insensitive for ASCII in SQLite (matching EF's default
//!   collation on the reference schema).
//! - `HasUserId` compares the stored `UserId` against the empty `Guid`
//!   (`00000000-0000-0000-0000-000000000000`): "has a user" means it differs.
//! - The default page size is 100 and the default ordering is `DateCreated`
//!   descending (the C# `ApplyOrdering` default), so a bare query returns the
//!   most recent entries first.
//! - `LogSeverity` is stored as the `Microsoft.Extensions.Logging.LogLevel`
//!   integer discriminant (`Trace`=0 … `None`=6), which the [`LogLevel`] wire
//!   enum maps (an undefined stored value is kept, as C# reads it).

use async_trait::async_trait;
use chrono::Utc;
use ferrofin_db::Database;
use ferrofin_db::entities::activity::ActivityLogEntity;
use ferrofin_db::sql;
use ferrofin_db::store::{datetime_to_db, guid_to_db};
use ferrofin_model::activity::{ActivityLogEntry, LogLevel};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::activity::{
    ActivityLogCreate, ActivityLogQuery, ActivityLogSortBy, ActivityManager, SortOrder,
};
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use crate::db_error::db_err;

/// The empty `Guid` string a user-less activity entry stores in `UserId`.
const EMPTY_GUID: &str = "00000000-0000-0000-0000-000000000000";

/// The default page size when a query sets no `limit` (C# `query.Limit ?? 100`).
const DEFAULT_LIMIT: i32 = 100;

/// Capacity of the entry-created broadcast; a fixed constant, not a setting
/// (owner decision). A subscriber that falls further behind sees `Lagged`,
/// which still means "entries were created": the stream sends no entries,
/// only a signal to refetch them, so a lag loses nothing.
const ENTRY_CREATED_CAPACITY: usize = 64;

/// The concrete activity-log manager over the `ActivityLogs` table.
#[derive(Clone)]
pub struct FerrofinActivityManager {
    db: Database,
    /// The C# `EntryCreated` event
    /// ([`ActivityManager::subscribe_entry_created`]); clones share it.
    entry_created: tokio::sync::broadcast::Sender<()>,
}

impl std::fmt::Debug for FerrofinActivityManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinActivityManager")
            .finish_non_exhaustive()
    }
}

impl FerrofinActivityManager {
    /// Creates an activity-log manager over the given database.
    #[must_use]
    pub fn new(db: Database) -> Self {
        Self {
            db,
            entry_created: tokio::sync::broadcast::channel(ENTRY_CREATED_CAPACITY).0,
        }
    }
}

/// Projects a stored [`ActivityLogEntity`] into an [`ActivityLogEntry`] DTO.
///
/// Mirrors the C# `Select` projection: name/type/user/overviews/date/severity
/// are copied; the deprecated `UserPrimaryImageTag` stays `None`.
fn to_entry(row: ActivityLogEntity) -> ActivityLogEntry {
    #[allow(deprecated)]
    ActivityLogEntry {
        id: row.id,
        name: row.name,
        overview: row.overview,
        short_overview: row.short_overview,
        type_: row.type_,
        item_id: row.item_id,
        date: row.date_created,
        user_id: Uuid::parse_str(&row.user_id).unwrap_or_default(),
        user_primary_image_tag: None,
        severity: LogLevel::from_json_value(row.log_severity),
    }
}

/// Appends the `ORDER BY` clause for the query's sort keys, defaulting to
/// `DateCreated DESC` (the C# `ApplyOrdering` fallback) when none are given.
///
/// No last key, like upstream: it would cost SQLite the index of the dates when
/// the date comes first of several, and SQLite puts entries that tie in one order
/// for every page. For PostgreSQL, which does not, the renderer adds the key.
fn order_by_clause(order_by: &[(ActivityLogSortBy, SortOrder)]) -> String {
    if order_by.is_empty() {
        return r#" ORDER BY a."DateCreated" DESC"#.to_owned();
    }
    let mut clauses = Vec::with_capacity(order_by.len());
    for (key, dir) in order_by {
        // `ActivityManager.MapOrderBy`.
        let column = match key {
            ActivityLogSortBy::Name => r#"a."Name""#,
            ActivityLogSortBy::Overview => r#"a."Overview""#,
            ActivityLogSortBy::ShortOverview => r#"a."ShortOverview""#,
            ActivityLogSortBy::Type => r#"a."Type""#,
            ActivityLogSortBy::DateCreated => r#"a."DateCreated""#,
            ActivityLogSortBy::Username => r#"u."Username""#,
            ActivityLogSortBy::LogSeverity => r#"a."LogSeverity""#,
        };
        let direction = match dir {
            SortOrder::Ascending => "ASC",
            SortOrder::Descending => "DESC",
        };
        clauses.push(format!("{column} {direction}"));
    }
    format!(" ORDER BY {}", clauses.join(", "))
}

#[async_trait]
impl ActivityManager for FerrofinActivityManager {
    async fn get_paged_result(
        &self,
        query: &ActivityLogQuery,
    ) -> Result<QueryResult<ActivityLogEntry>, ServiceError> {
        // Build the shared WHERE clause (and bindings) once, then reuse it for
        // both the COUNT and the paged SELECT. Placeholders are positional (`?`).
        let mut wheres: Vec<String> = Vec::new();
        // A boxed list of string bindings, applied in order at query time.
        let mut binds: Vec<String> = Vec::new();

        if let Some(has_user_id) = query.has_user_id {
            if has_user_id {
                wheres.push(r#"a."UserId" <> ?"#.to_owned());
            } else {
                wheres.push(r#"a."UserId" = ?"#.to_owned());
            }
            binds.push(EMPTY_GUID.to_owned());
        }
        if let Some(min_date) = query.min_date {
            wheres.push(r#"a."DateCreated" >= ?"#.to_owned());
            binds.push(datetime_to_db(min_date));
        }
        if let Some(max_date) = query.max_date {
            wheres.push(r#"a."DateCreated" <= ?"#.to_owned());
            binds.push(datetime_to_db(max_date));
        }
        for (col, value) in [
            (r#"a."Name""#, &query.name),
            (r#"a."Overview""#, &query.overview),
            (r#"a."ShortOverview""#, &query.short_overview),
            (r#"a."Type""#, &query.type_),
            (r#"u."Username""#, &query.username),
        ] {
            if let Some(v) = value.as_deref().filter(|v| !v.is_empty()) {
                wheres.push(format!("{col} LIKE '%' || ? || '%'"));
                binds.push(v.to_owned());
            }
        }
        if let Some(item_id) = query.item_id {
            // C# formats the item id with "N" (hyphen-free) to match storage.
            wheres.push(r#"a."ItemId" = ?"#.to_owned());
            binds.push(item_id.simple().to_string());
        }
        // The only number, so it is the last condition and binds after `binds`.
        let severity = query.severity.map(LogLevel::json_value);
        if severity.is_some() {
            wheres.push(r#"a."LogSeverity" = ?"#.to_owned());
        }

        let where_sql = if wheres.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", wheres.join(" AND "))
        };

        let count_sql = format!(
            r#"SELECT COUNT(*) FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id"{where_sql}"#
        );
        let mut count_q = sql::query_scalar::<i64>(sql::AssertSqlSafe(count_sql));
        for b in &binds {
            count_q = count_q.bind(b);
        }
        if let Some(severity) = severity {
            count_q = count_q.bind(severity);
        }
        let total: i64 = count_q.fetch_one(self.db.pool()).await.map_err(db_err)?;

        let skip = query.start_index.unwrap_or(0).max(0);
        let limit = query.limit.unwrap_or(DEFAULT_LIMIT).max(0);
        // The count is a literal, as in `translate_query`'s `append_paging`.
        let select_sql = format!(
            r#"SELECT a.* FROM "ActivityLogs" a LEFT JOIN "Users" u ON a."UserId" = u."Id"{where_sql}{order}
               LIMIT {limit} OFFSET ?"#,
            order = order_by_clause(&query.order_by)
        );
        let mut select_q = sql::query_as::<ActivityLogEntity>(sql::AssertSqlSafe(select_sql));
        for b in &binds {
            select_q = select_q.bind(b);
        }
        if let Some(severity) = severity {
            select_q = select_q.bind(severity);
        }
        select_q = select_q.bind(i64::from(skip));
        let rows: Vec<ActivityLogEntity> =
            select_q.fetch_all(self.db.pool()).await.map_err(db_err)?;

        let items: Vec<ActivityLogEntry> = rows.into_iter().map(to_entry).collect();
        Ok(QueryResult::new(
            Some(skip),
            Some(i32::try_from(total).unwrap_or(i32::MAX)),
            items,
        ))
    }

    async fn create_entry(&self, entry: ActivityLogCreate) -> Result<(), ServiceError> {
        // A user-less entry stores the empty guid (the `has_user_id` filter keys
        // off it); a real user stores the hyphenated guid so the Users join
        // resolves the username. ItemId matches the hyphen-free "N" storage the
        // read-side item filter binds against.
        let user_id = entry
            .user_id
            .map_or_else(|| EMPTY_GUID.to_owned(), guid_to_db);
        let item_id = entry.item_id.map(|i| i.simple().to_string());
        sql::query(
            r#"INSERT INTO "ActivityLogs"
               ("Name", "Type", "UserId", "Overview", "ShortOverview",
                "ItemId", "LogSeverity", "DateCreated", "RowVersion")
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)"#,
        )
        .bind(entry.name)
        .bind(entry.type_)
        .bind(user_id)
        .bind(entry.overview)
        .bind(entry.short_overview)
        .bind(item_id)
        .bind(entry.severity.json_value())
        .bind(datetime_to_db(Utc::now()))
        .execute(self.db.writer())
        .await
        .map_err(db_err)?;
        // `CreateAsync` raises `EntryCreated` only once `SaveChangesAsync` has
        // succeeded. Nobody subscribed is not an error.
        let _ = self.entry_created.send(());
        Ok(())
    }

    fn subscribe_entry_created(&self) -> Option<tokio::sync::broadcast::Receiver<()>> {
        Some(self.entry_created.subscribe())
    }

    async fn clean(&self, before: chrono::DateTime<Utc>) -> Result<u64, ServiceError> {
        // Port of `ActivityManager.CleanAsync`: bulk-delete the entries dated
        // at or before the cutoff (`DateCreated <= startDate`). `DateCreated`
        // is stored as canonical `yyyy-MM-dd HH:mm:ss.FFFFFFF` text, which
        // orders lexicographically for UTC timestamps, so a text comparison is
        // exact for rows in that form. A row an older build wrote padded
        // (`….0000000`) sorts after the same instant's trimmed cutoff and
        // waits for the next run.
        let result = sql::query(r#"DELETE FROM "ActivityLogs" WHERE "DateCreated" <= ?1"#)
            .bind(datetime_to_db(before))
            .execute(self.db.writer())
            .await
            .map_err(db_err)?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use chrono::{TimeZone, Utc};
    use ferrofin_db::Database;
    use ferrofin_db::test_support::{sqlite_test_db, test_db};

    use crate::test_support::seed_named_user;

    /// Inserts a raw activity-log row for the tests.
    async fn insert_entry(
        db: &Database,
        name: &str,
        type_: &str,
        user_id: &str,
        severity: i32,
        date: &str,
        item_id: Option<&str>,
    ) {
        sql::query(
            r#"INSERT INTO "ActivityLogs"
               ("DateCreated", "ItemId", "LogSeverity", "Name", "Overview",
                "RowVersion", "ShortOverview", "Type", "UserId")
               VALUES (?1, ?2, ?3, ?4, NULL, 0, NULL, ?5, ?6)"#,
        )
        .bind(date)
        .bind(item_id)
        .bind(severity)
        .bind(name)
        .bind(type_)
        .bind(user_id)
        .execute(db.writer())
        .await
        .expect("insert entry");
    }

    /// C# `CleanAsync` deletes `DateCreated <= startDate`: an entry dated at
    /// the cutoff goes with the older ones.
    #[tokio::test]
    async fn clean_deletes_the_entries_up_to_and_at_the_cutoff() {
        let db = test_db().await;
        let cutoff = Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).unwrap()
            + chrono::Duration::microseconds(123_456);
        let user = "11111111-1111-1111-1111-111111111111";
        for (name, date) in [
            ("older", cutoff - chrono::Duration::seconds(1)),
            ("at", cutoff),
            ("newer", cutoff + chrono::Duration::microseconds(1)),
        ] {
            insert_entry(&db, name, "T", user, 2, &datetime_to_db(date), None).await;
        }
        let manager = FerrofinActivityManager::new(db);

        assert_eq!(manager.clean(cutoff).await.expect("clean"), 2);
        let page = manager
            .get_paged_result(&ActivityLogQuery::default())
            .await
            .expect("query");
        let left: Vec<_> = page.items.into_iter().map(|e| e.name).collect();
        assert_eq!(left, ["newer"]);
    }

    #[tokio::test]
    async fn orders_by_every_upstream_key_and_keeps_undefined_severities() {
        let db = test_db().await;
        let user = "11111111-1111-1111-1111-111111111111";
        insert_entry(
            &db,
            "b",
            "T2",
            user,
            99,
            "2024-01-01 00:00:00.0000000",
            None,
        )
        .await;
        insert_entry(&db, "a", "T2", user, 1, "2024-01-02 00:00:00.0000000", None).await;
        insert_entry(&db, "c", "T1", user, 3, "2024-01-03 00:00:00.0000000", None).await;
        let manager = FerrofinActivityManager::new(db);
        let names = |order_by: Vec<(ActivityLogSortBy, SortOrder)>| {
            let manager = &manager;
            async move {
                let query = ActivityLogQuery {
                    order_by,
                    ..ActivityLogQuery::default()
                };
                let page = manager.get_paged_result(&query).await.expect("query");
                page.items.into_iter().map(|e| e.name).collect::<Vec<_>>()
            }
        };
        assert_eq!(
            names(vec![(ActivityLogSortBy::Name, SortOrder::Ascending)]).await,
            ["a", "b", "c"]
        );
        // `ThenBy`: type first, then name descending within a type.
        assert_eq!(
            names(vec![
                (ActivityLogSortBy::Type, SortOrder::Ascending),
                (ActivityLogSortBy::Name, SortOrder::Descending),
            ])
            .await,
            ["c", "b", "a"]
        );
        assert_eq!(
            names(vec![(
                ActivityLogSortBy::LogSeverity,
                SortOrder::Descending
            )])
            .await,
            ["b", "c", "a"]
        );
        // A severity no `LogLevel` member names reads back and filters as C#
        // keeps it, instead of turning into `Information`.
        let query = ActivityLogQuery {
            severity: Some(LogLevel::from_json_value(99)),
            ..ActivityLogQuery::default()
        };
        let page = manager.get_paged_result(&query).await.expect("query");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].severity, LogLevel::Unrecognized(99));
        // With another filter, each value goes to its own condition.
        let query = ActivityLogQuery {
            type_: Some("T2".to_owned()),
            severity: Some(LogLevel::from_json_value(1)),
            ..ActivityLogQuery::default()
        };
        let page = manager.get_paged_result(&query).await.expect("query");
        assert_eq!(page.total_record_count, 1);
        assert_eq!(page.items[0].name, "a");
    }

    #[tokio::test]
    async fn returns_entries_ordered_newest_first() {
        let db = test_db().await;
        insert_entry(
            &db,
            "old",
            "T1",
            "11111111-1111-1111-1111-111111111111",
            2,
            "2024-01-01 00:00:00.0000000",
            None,
        )
        .await;
        insert_entry(
            &db,
            "new",
            "T2",
            EMPTY_GUID,
            4,
            "2025-01-01 00:00:00.0000000",
            None,
        )
        .await;

        let mgr = FerrofinActivityManager::new(db);
        let result = mgr
            .get_paged_result(&ActivityLogQuery::default())
            .await
            .expect("query");
        assert_eq!(result.total_record_count, 2);
        assert_eq!(result.items[0].name, "new");
        assert_eq!(result.items[0].severity, LogLevel::Error);
        assert_eq!(result.items[1].name, "old");
    }

    #[tokio::test]
    async fn create_entry_persists_and_reads_back() {
        let db = test_db().await;
        let mgr = FerrofinActivityManager::new(db);
        let user = Uuid::from_u128(0x42);
        let item = Uuid::from_u128(0x99);
        mgr.create_entry(ActivityLogCreate {
            name: "Ken is playing Dune on Firefox".to_owned(),
            type_: "VideoPlayback".to_owned(),
            user_id: Some(user),
            item_id: Some(item),
            severity: LogLevel::Information,
            ..Default::default()
        })
        .await
        .expect("create");

        // It comes back through the query surface, tagged with its user + item.
        let all = mgr
            .get_paged_result(&ActivityLogQuery::default())
            .await
            .expect("query");
        assert_eq!(all.total_record_count, 1);
        assert_eq!(all.items[0].name, "Ken is playing Dune on Firefox");
        assert_eq!(all.items[0].type_, "VideoPlayback");
        assert_eq!(all.items[0].user_id, user);

        // The has-user filter sees it as a user entry, and the item filter (which
        // binds the hyphen-free id) matches — proving the storage format lines up.
        let by_item = ActivityLogQuery {
            item_id: Some(item),
            has_user_id: Some(true),
            ..ActivityLogQuery::default()
        };
        assert_eq!(
            mgr.get_paged_result(&by_item)
                .await
                .expect("by item")
                .total_record_count,
            1
        );
    }

    /// `CreateAsync` raises `EntryCreated` once per saved entry, after the
    /// save: an insert that fails (here, on a closed database) raises
    /// nothing.
    #[tokio::test]
    async fn create_entry_raises_entry_created_only_once_saved() {
        let entry = || ActivityLogCreate {
            name: "n".to_owned(),
            type_: "T".to_owned(),
            ..Default::default()
        };
        let mgr = FerrofinActivityManager::new(test_db().await);
        let mut created = mgr.subscribe_entry_created().expect("raises events");
        mgr.create_entry(entry()).await.expect("create");
        assert_eq!(created.try_recv(), Ok(()));
        assert!(created.try_recv().is_err(), "raised once");

        let closed = test_db().await;
        closed.close().await;
        let mgr = FerrofinActivityManager::new(closed);
        let mut created = mgr.subscribe_entry_created().expect("raises events");
        mgr.create_entry(entry()).await.unwrap_err();
        assert!(
            created.try_recv().is_err(),
            "a failed insert raises nothing"
        );
    }

    #[tokio::test]
    async fn filters_by_has_user_id_and_min_date() {
        let db = test_db().await;
        insert_entry(
            &db,
            "with-user",
            "T",
            "22222222-2222-2222-2222-222222222222",
            2,
            "2025-06-01 00:00:00.0000000",
            None,
        )
        .await;
        insert_entry(
            &db,
            "no-user",
            "T",
            EMPTY_GUID,
            2,
            "2025-06-02 00:00:00.0000000",
            None,
        )
        .await;

        let mgr = FerrofinActivityManager::new(db);

        let with_user = mgr
            .get_paged_result(&ActivityLogQuery {
                has_user_id: Some(true),
                ..Default::default()
            })
            .await
            .expect("query");
        assert_eq!(with_user.total_record_count, 1);
        assert_eq!(with_user.items[0].name, "with-user");

        let after = mgr
            .get_paged_result(&ActivityLogQuery {
                min_date: Some(Utc.with_ymd_and_hms(2025, 6, 2, 0, 0, 0).unwrap()),
                ..Default::default()
            })
            .await
            .expect("query");
        assert_eq!(after.total_record_count, 1);
        assert_eq!(after.items[0].name, "no-user");
    }

    /// Entries that tie on every key asked for are on one page each, in the order
    /// SQLite has them. Compared with SQLite, whatever database the tests run on.
    #[tokio::test]
    async fn equal_entries_are_on_the_pages_sqlite_has_them_on() {
        use ActivityLogSortBy::{
            DateCreated, LogSeverity, Name, Overview, ShortOverview, Type, Username,
        };
        use SortOrder::{Ascending, Descending};
        let mut managers = Vec::new();
        for db in [sqlite_test_db().await, test_db().await] {
            let ann = seed_named_user(&db, Uuid::from_u128(1), "ann").await.id;
            let bob = seed_named_user(&db, Uuid::from_u128(2), "bob").await.id;
            // Enough for PostgreSQL to lose some between pages of 5 without a last key.
            for i in 0..120 {
                let date = format!("2024-01-0{} 00:00:00", 1 + i / 40);
                let type_ = ["T1", "T2"][i % 2];
                let user = [ann.as_str(), &bob, EMPTY_GUID][i % 3];
                insert_entry(&db, "n", type_, user, [2, 4][i % 2], &date, None).await;
            }
            managers.push(FerrofinActivityManager::new(db));
        }
        let mut orders = vec![
            vec![],
            vec![(DateCreated, Descending), (Type, Ascending)],
            vec![(DateCreated, Ascending), (Type, Descending)],
            vec![(Type, Ascending), (DateCreated, Descending)],
        ];
        for key in [
            Name,
            Overview,
            ShortOverview,
            Type,
            DateCreated,
            Username,
            LogSeverity,
        ] {
            orders.extend([vec![(key, Ascending)], vec![(key, Descending)]]);
        }
        for order_by in orders {
            let mut answers = Vec::new();
            for manager in &managers {
                let mut entries = Vec::new();
                for start in (0..120).step_by(5) {
                    let query = ActivityLogQuery {
                        order_by: order_by.clone(),
                        start_index: Some(start),
                        limit: Some(5),
                        ..ActivityLogQuery::default()
                    };
                    let page = manager.get_paged_result(&query).await.expect("query");
                    entries.extend(page.items);
                }
                let ids: BTreeSet<_> = entries.iter().map(|entry| entry.id).collect();
                assert_eq!(ids.len(), 120, "{order_by:?}");
                answers.push(entries);
            }
            assert_eq!(answers[0], answers[1], "{order_by:?}");
        }
    }

    #[tokio::test]
    async fn name_like_and_paging() {
        let db = test_db().await;
        for i in 0..5 {
            insert_entry(
                &db,
                &format!("scan-{i}"),
                "LibraryScan",
                EMPTY_GUID,
                2,
                &format!("2025-01-0{} 00:00:00.0000000", i + 1),
                None,
            )
            .await;
        }
        insert_entry(
            &db,
            "unrelated",
            "Other",
            EMPTY_GUID,
            2,
            "2025-02-01 00:00:00.0000000",
            None,
        )
        .await;

        let mgr = FerrofinActivityManager::new(db);
        let page = mgr
            .get_paged_result(&ActivityLogQuery {
                name: Some("scan".to_owned()),
                start_index: Some(1),
                limit: Some(2),
                ..Default::default()
            })
            .await
            .expect("query");
        // Total counts all matches; the page holds only the requested slice.
        assert_eq!(page.total_record_count, 5);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.start_index, 1);
    }
}
