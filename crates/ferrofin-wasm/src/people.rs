//! The people on the server, read for a plugin: who they are, what they are
//! playing, and what the one asking may not open.
//!
//! What leaves here names no device, address or token.

use std::collections::HashMap;

use ferrofin_model::users::UserPolicy;
use ferrofin_traits::error::ServiceError;
use uuid::Uuid;

use crate::access::{Caller, View};
use crate::bindings::HostState;
use crate::bindings::types::{PlayingInfo, UserInfo, UserLimits};
use crate::capabilities::{block_on_until, parse_uuid, rows_of, user_row};
use crate::surroundings::open_to;

/// The most users one call lists. Documented in the WIT contract.
const USERS_MAX: usize = 10_000;

/// The most playing sessions one call lists. Documented in the WIT contract.
const PLAYING_MAX: usize = 1_000;

/// Executes `users` for a guest: the user a web request is held to, or all of
/// them by name.
///
/// # Errors
/// More than [`USERS_MAX`] users, a manager failure, or
/// [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the guest-visible
/// string.
pub(crate) fn users(view: &View<'_>) -> Result<Vec<UserInfo>, String> {
    let failed = |e| format!("user lookup failed: {e}");
    let rows = match &view.user {
        Some(own) => vec![own.as_ref().clone()],
        None => {
            block_on_until(view.cx, view.deadline, view.cx.users.get_users())?.map_err(failed)?
        }
    };
    if rows.len() > USERS_MAX {
        return Err(format!("the server has more than {USERS_MAX} users"));
    }
    let users = async {
        let mut users = Vec::with_capacity(rows.len());
        for row in &rows {
            let user = view.cx.users.get_user_dto(row, None).await?;
            let policy = policy_of(user.policy)?;
            users.push(UserInfo {
                id: user.id.to_string(),
                name: user.name.unwrap_or_default(),
                is_administrator: policy.is_administrator,
                is_disabled: policy.is_disabled,
            });
        }
        Ok::<_, ServiceError>(users)
    };
    block_on_until(view.cx, view.deadline, users)?.map_err(failed)
}

/// A user's permissions, or an error rather than none when there are none to
/// read.
fn policy_of(policy: Option<UserPolicy>) -> Result<UserPolicy, ServiceError> {
    policy.ok_or_else(|| ServiceError::backend("the user has no policy"))
}

/// Executes `now-playing` for a guest: the sessions that play something, the
/// one active last first, as `GET /Sessions` lists them, but for a user only
/// those they signed in to.
///
/// # Errors
/// A manager failure, or [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as
/// the guest-visible string.
pub(crate) fn now_playing(view: &View<'_>) -> Result<Vec<PlayingInfo>, String> {
    let own = view
        .user
        .as_ref()
        .map(|user| parse_uuid("user-id", &user.id));
    let own = own.transpose()?;
    let sessions =
        view.cx
            .sessions
            .get_sessions(own.unwrap_or_default(), None, None, None, own.is_none());
    let mut sessions = block_on_until(view.cx, view.deadline, sessions)?
        .map_err(|e| format!("session read failed: {e}"))?;
    // The list also has the sessions nobody signed in to, and those of others
    // the user has joined.
    sessions.retain(|session| {
        session.now_playing_item.is_some() && own.is_none_or(|own| session.user_id == own)
    });
    sessions.truncate(PLAYING_MAX);

    let items = sessions
        .iter()
        .filter_map(|session| session.now_playing_item.as_ref());
    let items = items.map(|item| item.id).collect();
    let open = open_to(view, items)?;
    // The library's names: the session's may be one the client made up.
    let names: HashMap<Uuid, Option<String>> = rows_of(view.cx, view.deadline, &open)?
        .into_iter()
        .filter_map(|row| Some((Uuid::parse_str(&row.id).ok()?, row.name)))
        .collect();
    Ok(sessions
        .into_iter()
        .map(|session| {
            let item = session
                .now_playing_item
                .and_then(|item| names.get_key_value(&item.id));
            let state = session.play_state.unwrap_or_default();
            PlayingInfo {
                user_id: (!session.user_id.is_nil()).then(|| session.user_id.to_string()),
                user_name: session.user_name,
                item_id: item.map(|(id, _)| id.to_string()),
                item_name: item.and_then(|(_, name)| name.clone()),
                client: session.client.unwrap_or_default(),
                position_ticks: state.position_ticks,
                is_paused: state.is_paused,
                is_transcoding: session.transcoding_info.is_some(),
            }
        })
        .collect())
}

/// Executes `caller-limits` for a guest: what the person behind the running web
/// request may not open, by their policy. It names no user and needs no access
/// group, so it answers for nobody else.
///
/// # Errors
/// While the plugin loads, outside a web request, for a request nobody signed
/// in for, a user who is gone, a manager failure, or
/// [`OUT_OF_TIME`](crate::capabilities::OUT_OF_TIME), as the guest-visible
/// string.
pub(crate) fn caller_limits(host: &HostState) -> Result<UserLimits, String> {
    let cx = host
        .collaborators
        .get()
        .ok_or("caller-limits is not available during plugin load")?;
    let user = match host.caller {
        Caller::Nobody => return Err("caller-limits needs a signed-in user".to_owned()),
        Caller::Background => return Err("caller-limits answers only a web request".to_owned()),
        // An API key is no person, and reaches everything.
        Caller::Administrator(None) => {
            return Ok(UserLimits {
                libraries_limited: false,
                max_parental_rating: None,
                max_parental_sub_rating: None,
                blocks_unrated: Vec::new(),
                tags_limited: false,
            });
        }
        Caller::User(id) | Caller::Administrator(Some(id)) => user_row(cx, host.call_deadline, id)?,
    };
    let policy = async { policy_of(cx.users.get_user_dto(&user, None).await?.policy) };
    let policy = block_on_until(cx, host.call_deadline, policy)?
        .map_err(|e| format!("user lookup failed: {e}"))?;
    let blocked_libraries = policy.blocked_media_folders.unwrap_or_default();
    Ok(UserLimits {
        libraries_limited: !policy.enable_all_folders || !blocked_libraries.is_empty(),
        max_parental_rating: policy.max_parental_rating,
        max_parental_sub_rating: policy.max_parental_sub_rating,
        blocks_unrated: policy
            .block_unrated_items
            .iter()
            .map(|kind| kind.json_name().into_owned())
            .collect(),
        tags_limited: !policy.blocked_tags.is_empty() || !policy.allowed_tags.is_empty(),
    })
}
