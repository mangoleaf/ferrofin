//! `ActivityLogController` — paged retrieval of server activity entries.
//!
//! Ports `GET /System/ActivityLog/Entries` (elevation-gated): binds the query
//! filters into an [`ActivityLogQuery`] and returns a
//! [`QueryResult<ActivityLogEntry>`], delegating to the
//! [`ActivityManager`](ferrofin_traits::activity::ActivityManager).
//!
//! The OpenAPI contract surfaces only `startIndex`/`limit`/`minDate`/`hasUserId`
//! for this route; the handler still accepts the full C# filter/sort set (the
//! richer manager query is honoured when a client sends them).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use ferrofin_model::activity::{ActivityLogEntry, LogLevel};
use ferrofin_model::querying::QueryResult;
use ferrofin_traits::activity::{ActivityLogQuery, ActivityLogSortBy, SortOrder};
use serde::Deserialize as _;
use uuid::Uuid;

use crate::auth::RequireAdmin;
use crate::error::ApiError;
use crate::extract::{ProblemDetails, Query};
use crate::handlers::query_parse::{defined_enum, get_order_by};
use crate::query::value::{UNDEFINED_ENUM, Value};
use crate::query::{ENUM_DEFAULT, collection_values};
use crate::state::AppState;

/// Query parameters for `GET /System/ActivityLog/Entries`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetLogEntriesQuery {
    /// The record index to start at.
    #[serde(default)]
    start_index: Option<i32>,
    /// The maximum number of records to return.
    #[serde(default)]
    limit: Option<i32>,
    /// The minimum entry date (inclusive).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_date_time::deserialize_optional_date_time"
    )]
    min_date: Option<DateTime<Utc>>,
    /// The maximum entry date (inclusive).
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_date_time::deserialize_optional_date_time"
    )]
    max_date: Option<DateTime<Utc>>,
    /// Keep only entries that have (or lack) a user id.
    #[serde(default)]
    has_user_id: Option<bool>,
    /// Filter by name (substring).
    #[serde(default)]
    name: Option<String>,
    /// Filter by overview (substring).
    #[serde(default)]
    overview: Option<String>,
    /// Filter by short overview (substring).
    #[serde(default)]
    short_overview: Option<String>,
    /// Filter by type (substring).
    #[serde(default, rename = "type")]
    type_: Option<String>,
    /// Filter by item id.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::empty_as_none_uuid"
    )]
    item_id: Option<Uuid>,
    /// Filter by username (substring).
    #[serde(default)]
    username: Option<String>,
    /// Filter by log severity.
    #[serde(
        default,
        deserialize_with = "crate::handlers::query_parse::nullable_enum"
    )]
    severity: Option<LogLevel>,
}

/// Binds one `[FromQuery] T[]` member the way `ArrayModelBinder` +
/// `EnumTypeModelBinder` do: each of its [`collection_values`] is an enum name
/// in any case or its C# value; every empty, unknown or undefined one is named
/// in the model-state `400`.
///
/// One divergence: upstream binds a single `sortBy=Name,Type` with
/// `Enum.Parse`'s bitwise OR (`Type`), contradicting its own documented
/// `SortBy=Name,Type` format; here it is the documented two keys.
fn parse_enum_array<T>(
    key: &str,
    pairs: &[(String, String)],
    bind: impl Fn(Value<'static>) -> Result<T, serde_urlencoded::de::Error>,
) -> Result<Vec<T>, ProblemDetails> {
    let mut bound = Vec::new();
    let mut complaints = Vec::new();
    for value in collection_values(pairs, key) {
        let value = value.unwrap_or(ENUM_DEFAULT);
        let parts: Result<Vec<T>, _> = value
            .split(',')
            .map(|part| bind(Value::nullable(part.to_owned())))
            .collect();
        match parts {
            Ok(parts) => bound.extend(parts),
            Err(error) if value.trim().is_empty() || error.to_string() == UNDEFINED_ENUM => {
                complaints.push(format!("The value '{value}' is invalid."));
            }
            Err(_) => complaints.push(format!("The value '{value}' is not valid.")),
        }
    }
    if complaints.is_empty() {
        return Ok(bound);
    }
    Err(ProblemDetails {
        errors: Some([(key.to_owned(), complaints)].into()),
        ..ProblemDetails::member_validation(key, "")
    })
}

/// Binds `sortBy` / `sortOrder` strictly, then pairs them with
/// [`get_order_by`] (`RequestHelpers.GetOrderBy`).
fn build_order_by(
    pairs: &[(String, String)],
) -> Result<Vec<(ActivityLogSortBy, SortOrder)>, ProblemDetails> {
    let keys = parse_enum_array("sortBy", pairs, ActivityLogSortBy::deserialize)?;
    let orders = parse_enum_array("sortOrder", pairs, |value| {
        // `defined_enum` refuses a value no member has.
        defined_enum(value).map(|order| match order {
            ferrofin_model::dto::SortOrder::Descending => SortOrder::Descending,
            _ => SortOrder::Ascending,
        })
    })?;
    Ok(get_order_by(keys, &orders))
}

/// `GET /System/ActivityLog/Entries` — a page of activity-log entries.
///
/// Port of `ActivityLogController.GetLogEntries`.
#[utoipa::path(
    get,
    path = "/System/ActivityLog/Entries",
    params(
        ("startIndex" = Option<i32>, Query, description = "The record index to start at."),
        ("limit" = Option<i32>, Query, description = "The maximum number of records to return."),
        ("minDate" = Option<String>, Query, description = "The minimum date."),
        ("hasUserId" = Option<bool>, Query, description = "Filter log entries if it has a user id.")
    ),
    responses((status = 200, description = "Activity log returned", body = QueryResult<ActivityLogEntry>)),
    tag = "ferrofin"
)]
async fn get_log_entries(
    State(state): State<AppState>,
    RequireAdmin(auth): RequireAdmin,
    Query(query): Query<GetLogEntriesQuery>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Result<Json<QueryResult<ActivityLogEntry>>, ApiError> {
    let order_by = build_order_by(&pairs)?;
    let manager_query = ActivityLogQuery {
        start_index: query.start_index,
        limit: query.limit,
        min_date: query.min_date,
        max_date: query.max_date,
        has_user_id: query.has_user_id,
        name: query.name,
        overview: query.overview,
        short_overview: query.short_overview,
        type_: query.type_,
        item_id: query.item_id,
        username: query.username,
        severity: query.severity,
        order_by,
    };
    let mut result = state.activity.get_paged_result(&manager_query).await?;
    hide_titles(&state, auth.user.as_deref(), &mut result.items).await?;
    Ok(Json(result))
}

/// Takes the titles plugins hide from `viewer` out of `entries` such as "Ada is
/// playing The Cold Ocean - Sour Secret on TV".
async fn hide_titles(
    state: &AppState,
    viewer: Option<&ferrofin_db::entities::users::UserEntity>,
    entries: &mut [ActivityLogEntry],
) -> Result<(), ApiError> {
    let item = |entry: &ActivityLogEntry| uuid::Uuid::parse_str(entry.item_id.as_deref()?).ok();
    let items: Vec<_> = entries.iter().filter_map(item).collect();
    let hidden = crate::hidden::hidden_items(state, viewer, &items).await?;
    for entry in entries {
        let Some(id) = item(entry) else { continue };
        let Some(shown) = crate::hidden::title_shown(&hidden, id) else {
            continue;
        };
        let title = hidden[&id].0.name.as_deref().unwrap_or_default();
        // The title may have been another then.
        entry.name = with_shown(&entry.name, title, &shown).unwrap_or_else(|| shown.clone());
        for text in [&mut entry.overview, &mut entry.short_overview] {
            if let Some(told) = with_shown(text.as_deref().unwrap_or_default(), title, &shown) {
                *text = Some(told);
            }
        }
    }
    Ok(())
}

/// `text` with `shown` for the words `title`, or `None` without those. A film
/// called "Up" is not in "Upstairs TV".
fn with_shown(text: &str, title: &str, shown: &str) -> Option<String> {
    if title.is_empty() {
        return None;
    }
    let goes_on = |next: Option<char>| next.is_some_and(char::is_alphanumeric);
    let mut told = String::new();
    let mut from = 0;
    for (at, _) in text.match_indices(title) {
        let end = at + title.len();
        if !goes_on(text[..at].chars().next_back()) && !goes_on(text[end..].chars().next()) {
            told.push_str(&text[from..at]);
            told.push_str(shown);
            from = end;
        }
    }
    (from > 0).then(|| told + &text[from..])
}

/// Registers this controller's real routes onto `router`.
pub fn register(router: Router<AppState>) -> Router<AppState> {
    router.route("/System/ActivityLog/Entries", get(get_log_entries))
}
crate::query::query_parameters! {
    GetLogEntriesQuery {} => [("get", "/System/ActivityLog/Entries")];
}

#[cfg(test)]
mod tests {
    use super::with_shown;

    #[test]
    fn a_title_goes_as_words_and_not_as_letters() {
        let shown = |text, title| with_shown(text, title, "Movie");
        let told = shown("Ada is playing Up on Upstairs TV", "Up");
        assert_eq!(told.as_deref(), Some("Ada is playing Movie on Upstairs TV"));
        let told = shown("Ünal: «Ü», Ü", "Ü");
        assert_eq!(told.as_deref(), Some("Ünal: «Movie», Movie"));
        assert_eq!(shown("Ada is playing It on Upstairs TV", "Up"), None);
        assert_eq!(shown("Ada is playing It", ""), None);
    }
}
