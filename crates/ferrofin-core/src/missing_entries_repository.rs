//! The entries of a playlist's file that name no stored item (gl-2290).
//!
//! ACCEPTED DIVERGENCE (gl-2290): upstream drops them when it reads the file
//! (`PlaylistItemsProvider.TryResolvePlaylistItem`, and the save of a
//! `playlist.xml`'s links), so a track stored later never joins the playlist,
//! and a `playlist.xml` written back has lost it for good. Here the playlist's
//! `Data` keeps them under [`KEY`] while there are any, each with its place in
//! the list. `playlist.xml` is written with them, and a library scan adds each
//! once its item is stored (`library_scan/playlists.rs`), after the entry it
//! follows in the file, and leaves the rest of the list as it is. Jellyfin
//! reads past a key it does not know, and `export-jellyfin` leaves it out.
//! A playlist last read by a version without this module has none until its
//! file is read again: it changed, or a full refresh.

use std::collections::{HashMap, HashSet, VecDeque};

use ferrofin_db::sql;
use ferrofin_db::store::guid_to_db;
use ferrofin_traits::error::ServiceError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use unicode_normalization::UnicodeNormalization as _;
use uuid::Uuid;

use crate::db_error::db_err;
use crate::item_data::{merge_data_fields, parse_data};

/// The `Data` key.
const KEY: &str = "FerrofinMissingEntries";

/// One of the entries, as the file names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct MissingEntry {
    /// Its path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    /// Its `<ItemId>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_id: Option<Uuid>,
    /// The `SortOrder` of the member in front of it; `None` at the start.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) after: Option<i64>,
}

/// A stored member: its `SortOrder`, `ChildId`, `ChildType` and `Path`.
pub(crate) type Member = (i64, String, i32, Option<String>);

/// Whether `data` keeps any, from its text alone: a scan asks this of every
/// playlist it leaves unread.
pub(crate) fn any(data: Option<&str>) -> bool {
    data.is_some_and(|data| data.contains(KEY))
}

/// `path` as written, then in both Unicode normal forms (`TryNormalizePath`).
pub(crate) fn forms(path: &str) -> Vec<String> {
    // Both forms of ASCII are itself, and a scan asks this of every entry.
    if path.is_ascii() {
        return vec![path.to_owned()];
    }
    let mut forms = vec![path.to_owned(), path.nfc().collect(), path.nfd().collect()];
    forms.dedup();
    forms
}

/// How many of `members` come before an entry whose place is `after`. Their
/// orders have a gap where a member's item was deleted.
pub(crate) fn place(after: Option<i64>, members: &[Member]) -> usize {
    members.partition_point(|member| Some(member.0) <= after)
}

/// `playlist`'s missing entries in the order of their places, and its members;
/// `None` when it has no missing entry. One that does not read is left out, and
/// gone once the entries are stored again.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails.
pub(crate) async fn read_in(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
) -> Result<Option<(Vec<MissingEntry>, Vec<Member>)>, ServiceError> {
    let data = data_in(conn, playlist).await?;
    if !any(data.as_deref()) {
        return Ok(None);
    }
    let entries = match parse_data(data.as_deref()).remove(KEY) {
        Some(Value::Array(entries)) => entries,
        other => other.into_iter().collect(),
    };
    let stored = entries.len();
    let mut missing: Vec<MissingEntry> = entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .filter(|entry: &MissingEntry| entry.path.is_some() || entry.item_id.is_some())
        .collect();
    if missing.len() < stored {
        tracing::warn!(
            item_id = playlist,
            skipped = stored - missing.len(),
            "skipped entries of a playlist's file that were stored unreadable"
        );
    }
    missing.sort_by_key(|entry| entry.after);
    let members = members_in(conn, playlist).await?;
    drop_listed(&mut missing, &members);
    Ok(Some((missing, members)))
}

/// Stores `missing` as `playlist`'s missing entries after its members were
/// written, each at its place in the list `old` until then: it follows the
/// member it came after, or the nearest one before that is still there. An
/// entry that names a member by now (one the user added) is no longer missing,
/// so it does not come back once the user takes that member out.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails.
pub(crate) async fn keep_in(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
    mut missing: Vec<MissingEntry>,
    old: &[(i64, &str)],
) -> Result<(), ServiceError> {
    if !missing.is_empty() {
        let members = members_in(conn, playlist).await?;
        let new: Vec<(i64, &str)> = members.iter().map(|m| (m.0, m.1.as_str())).collect();
        follow(&mut missing, old, &new);
        drop_listed(&mut missing, &members);
    }
    store_in(conn, playlist, &missing).await
}

/// Forgets `playlist`'s missing entries when `list`, about to take the place
/// of its members, is another list: it has members and none of them is one now.
/// An emptied list keeps the entries, which no client showed the user.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails.
pub(crate) async fn forget_replaced_in(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
    list: &[(String, i32)],
) -> Result<(), ServiceError> {
    let Some((_, members)) = read_in(conn, playlist).await? else {
        return Ok(());
    };
    let members: HashSet<&str> = members.iter().map(|m| m.1.as_str()).collect();
    if list.is_empty() || list.iter().any(|(id, _)| members.contains(id.as_str())) {
        return Ok(());
    }
    store_in(conn, playlist, &[]).await
}

/// Takes the entries that name one of `members` out of `missing`.
// shortcut: a member stored under a virtual path (`%AppDataPath%`) is not known by its path; expand it
// if libraries ever keep media in the server's own directories.
fn drop_listed(missing: &mut Vec<MissingEntry>, members: &[Member]) {
    let ids: HashSet<&str> = members.iter().map(|m| m.1.as_str()).collect();
    let paths: HashSet<&str> = members.iter().filter_map(|m| m.3.as_deref()).collect();
    missing.retain(|entry| {
        let path = entry.path.as_deref();
        !path.is_some_and(|path| forms(path).iter().any(|form| paths.contains(&**form)))
            && !entry
                .item_id
                .is_some_and(|id| ids.contains(&*guid_to_db(id)))
    });
}

/// Stores `missing`, their places in the list as it is, as `playlist`'s
/// missing entries.
///
/// # Errors
/// Returns [`ServiceError`] if a query fails.
pub(crate) async fn store_in(
    conn: &mut sql::Conn<'_>,
    playlist: &str,
    missing: &[MissingEntry],
) -> Result<(), ServiceError> {
    let value = (!missing.is_empty())
        .then(|| serde_json::to_value(missing))
        .transpose()
        .map_err(|e| ServiceError::Backend(format!("serialize missing entries: {e}")))?;
    let stored = data_in(conn, playlist).await?;
    let Some(data) = merge_data_fields(stored.as_deref(), &[(KEY, value)]) else {
        return Ok(());
    };
    sql::query(r#"UPDATE "BaseItems" SET "Data" = ?2 WHERE "Id" = ?1"#)
        .bind(playlist)
        .bind(data)
        .execute(conn)
        .await
        .map_err(db_err)?;
    Ok(())
}

async fn data_in(conn: &mut sql::Conn<'_>, playlist: &str) -> Result<Option<String>, ServiceError> {
    let data: Option<Option<String>> =
        sql::query_scalar(r#"SELECT "Data" FROM "BaseItems" WHERE "Id" = ?1"#)
            .bind(playlist)
            .fetch_optional(conn)
            .await
            .map_err(db_err)?;
    Ok(data.flatten())
}

async fn members_in(conn: &mut sql::Conn<'_>, playlist: &str) -> Result<Vec<Member>, ServiceError> {
    sql::query_as(
        r#"SELECT l."SortOrder", l."ChildId", l."ChildType", b."Path"
           FROM "LinkedChildren" l JOIN "BaseItems" b ON b."Id" = l."ChildId"
           WHERE l."ParentId" = ?1 ORDER BY l."SortOrder""#,
    )
    .bind(playlist)
    .fetch_all(conn)
    .await
    .map_err(db_err)
}

/// Moves the places in `missing` from the list `old` to the list `new`. The
/// nth time one names an item is the nth time the other does.
fn follow(missing: &mut [MissingEntry], old: &[(i64, &str)], new: &[(i64, &str)]) {
    let mut orders: HashMap<&str, VecDeque<i64>> = HashMap::new();
    for (order, id) in new {
        orders.entry(id).or_default().push_back(*order);
    }
    let kept: Vec<(i64, i64)> = old
        .iter()
        .filter_map(|(order, id)| Some((*order, orders.get_mut(id)?.pop_front()?)))
        .collect();
    for entry in missing {
        let before = kept.partition_point(|(order, _)| Some(*order) <= entry.after);
        entry.after = before.checked_sub(1).map(|last| kept[last].1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries follow the member in front of them, wherever it went, else the
    /// nearest one before it that stayed; a repeat follows its own copy.
    #[rstest::rstest]
    #[case::unchanged(&["a", "b", "a"], [None, Some(0), Some(2)])]
    #[case::moved(&["b", "a", "a"], [None, Some(1), Some(2)])]
    #[case::removed(&["b"], [None, None, Some(0)])]
    #[case::one_copy_left(&["a", "b"], [None, Some(0), Some(1)])]
    #[case::emptied(&[], [None, None, None])]
    fn places_follow_the_list(#[case] new: &[&str], #[case] places: [Option<i64>; 3]) {
        let old = [(0, "a"), (4, "b"), (7, "a")];
        let new: Vec<(i64, &str)> = (0..).zip(new.iter().copied()).collect();
        let mut missing = [None, Some(0), Some(7)].map(|after| MissingEntry {
            path: None,
            item_id: None,
            after,
        });
        follow(&mut missing, &old, &new);
        assert_eq!(missing.map(|entry| entry.after), places);
    }
}
