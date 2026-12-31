//! The HA SyncPlay tables' SQL: groups and their member sessions.
//!
//! The tables are created by migration `0069_cluster_syncplay_quickconnect.sql`;
//! the runtime that drives them lives in `ferrofin-core`'s SyncPlay manager
//! (`docs/investigations/postgres-ha-state-design.md`, section 4.5). Everything
//! here runs through [`crate::sql`] so the same statements run on SQLite and
//! PostgreSQL, and every time value is the database clock
//! ([`crate::dialect::now_ms`]), never a process clock.
//!
//! On SQLite the tables exist and the functions work, but the server keeps its
//! single-process registry; the single process keeps its in-process behaviour.

use crate::dialect::now_ms_sql;
use crate::sql::{self, Conn};
use crate::{DbError, Result};

/// One row of `FerrofinSyncPlayGroups`: a group's durable state.
///
/// `state` and `play_queue` are JSON written by the SyncPlay manager; times are
/// database milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct GroupRecord {
    /// The group id, as the hyphenated GUID text the manager holds.
    pub id: String,
    /// The user-facing group name.
    pub name: Option<String>,
    /// The group state JSON (state, position, wait deadline, member extras).
    pub state: String,
    /// The play queue JSON.
    pub play_queue: String,
    /// When the group was created, in database milliseconds.
    pub created_at_ms: i64,
    /// When it was last written, in database milliseconds.
    pub updated_at_ms: i64,
    /// The optimistic-concurrency version, only ever increased.
    pub row_version: i64,
}

/// One row of `FerrofinSyncPlayMembers`: a session's membership in a group.
///
/// The unique index on `SessionId` is the design's "one session, one group".
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
#[sqlx(rename_all = "PascalCase")]
pub struct MemberRecord {
    /// The group the session belongs to.
    pub group_id: String,
    /// The session id.
    pub session_id: String,
    /// The signed-in user behind the session, in Jellyfin's stored GUID form.
    pub user_id: Option<String>,
    /// The user's name (`None` for an API key's session).
    pub user_name: Option<String>,
    /// When the session joined, in database milliseconds.
    pub joined_at_ms: i64,
}

/// Every group row, by id.
///
/// # Errors
/// A database error.
pub async fn groups(conn: &mut Conn<'_>) -> Result<Vec<GroupRecord>> {
    sql::query_as::<GroupRecord>(
        r#"SELECT "Id", "Name", "State", "PlayQueue", "CreatedAtMs", "UpdatedAtMs", "RowVersion"
           FROM "FerrofinSyncPlayGroups" ORDER BY "Id""#,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// Every member row, by group and session.
///
/// # Errors
/// A database error.
pub async fn members(conn: &mut Conn<'_>) -> Result<Vec<MemberRecord>> {
    sql::query_as::<MemberRecord>(
        r#"SELECT "GroupId", "SessionId", "UserId", "UserName", "JoinedAtMs"
           FROM "FerrofinSyncPlayMembers" ORDER BY "GroupId", "SessionId""#,
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(DbError::from)
}

/// How many groups there are.
///
/// # Errors
/// A database error.
pub async fn group_count(conn: &mut Conn<'_>) -> Result<i64> {
    sql::query_scalar::<i64>(r#"SELECT COUNT(*) FROM "FerrofinSyncPlayGroups""#)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Writes the whole registry: upserts every group (bumping `RowVersion`),
/// deletes the groups that are gone, and replaces the member rows.
///
/// The caller holds the cross-pod `syncplay` lock, so the registry it saved is
/// the only writer: replacing the member table wholesale is safe and keeps the
/// unique `SessionId` index satisfied while a session moves groups.
///
/// # Errors
/// A database error.
pub async fn save_all(
    conn: &mut Conn<'_>,
    groups: &[(GroupRecord, Vec<MemberRecord>)],
) -> Result<()> {
    const UPSERT_GROUP: &str = concat!(
        r#"INSERT INTO "FerrofinSyncPlayGroups"
               ("Id", "Name", "State", "PlayQueue", "CreatedAtMs", "UpdatedAtMs", "RowVersion")
           VALUES (?1, ?2, ?3, ?4, ?5, "#,
        now_ms_sql!(),
        r#", 0)
           ON CONFLICT ("Id") DO UPDATE SET
               "Name" = excluded."Name",
               "State" = excluded."State",
               "PlayQueue" = excluded."PlayQueue",
               "UpdatedAtMs" = "#,
        now_ms_sql!(),
        r#",
               "RowVersion" = "FerrofinSyncPlayGroups"."RowVersion" + 1"#
    );
    const DELETE_GROUP: &str = r#"DELETE FROM "FerrofinSyncPlayGroups" WHERE "Id" = ?1"#;
    const CLEAR_MEMBERS: &str = r#"DELETE FROM "FerrofinSyncPlayMembers""#;
    const INSERT_MEMBER: &str = r#"INSERT INTO "FerrofinSyncPlayMembers"
           ("GroupId", "SessionId", "UserId", "UserName", "JoinedAtMs")
           VALUES (?1, ?2, ?3, ?4, ?5)"#;

    let existing: Vec<String> =
        sql::query_scalar::<String>(r#"SELECT "Id" FROM "FerrofinSyncPlayGroups""#)
            .fetch_all(&mut *conn)
            .await?;
    for (group, _) in groups {
        sql::query(UPSERT_GROUP)
            .bind(group.id.as_str())
            .bind(group.name.as_deref())
            .bind(group.state.as_str())
            .bind(group.play_queue.as_str())
            .bind(group.created_at_ms)
            .execute(&mut *conn)
            .await?;
    }
    // Delete the groups the registry no longer has (members cascade).
    let kept: std::collections::HashSet<&str> =
        groups.iter().map(|(group, _)| group.id.as_str()).collect();
    for id in &existing {
        if !kept.contains(id.as_str()) {
            sql::query(DELETE_GROUP)
                .bind(id.as_str())
                .execute(&mut *conn)
                .await?;
        }
    }
    // Members: one session is in at most one group, so replace them together.
    sql::query(CLEAR_MEMBERS).execute(&mut *conn).await?;
    for (_, members) in groups {
        for member in members {
            sql::query(INSERT_MEMBER)
                .bind(member.group_id.as_str())
                .bind(member.session_id.as_str())
                .bind(member.user_id.as_deref())
                .bind(member.user_name.as_deref())
                .bind(member.joined_at_ms)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// Deletes one group (its members cascade).
///
/// # Errors
/// A database error.
pub async fn delete_group(conn: &mut Conn<'_>, id: &str) -> Result<u64> {
    Ok(
        sql::query(r#"DELETE FROM "FerrofinSyncPlayGroups" WHERE "Id" = ?1"#)
            .bind(id)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Removes the members whose session is gone or past its idle window: a pod
/// that died leaves its members behind, and the session row's expiry is what
/// says they are gone (section 4.2 of the design).
///
/// # Errors
/// A database error.
pub async fn prune_expired_members(conn: &mut Conn<'_>) -> Result<u64> {
    const SQL: &str = concat!(
        r#"DELETE FROM "FerrofinSyncPlayMembers"
            WHERE "SessionId" NOT IN (
                SELECT "Id" FROM "FerrofinSessions" WHERE "ExpiresAtMs" > "#,
        now_ms_sql!(),
        r#")"#
    );
    Ok(sql::query(SQL)
        .execute(&mut *conn)
        .await
        .map_err(DbError::from)?
        .rows_affected())
}

/// Deletes the groups no member is left in.
///
/// # Errors
/// A database error.
pub async fn delete_empty_groups(conn: &mut Conn<'_>) -> Result<u64> {
    Ok(sql::query(
        r#"DELETE FROM "FerrofinSyncPlayGroups"
            WHERE "Id" NOT IN (SELECT "GroupId" FROM "FerrofinSyncPlayMembers")"#,
    )
    .execute(&mut *conn)
    .await?
    .rows_affected())
}
