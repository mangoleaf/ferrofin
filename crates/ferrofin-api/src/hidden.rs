//! What plugins hide from the user an answer is for, where its text is not in an
//! item's response: the DTO service takes it out of those itself.

use std::collections::HashMap;

use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_traits::options::InternalItemsQuery;
use ferrofin_traits::page_rules::{HiddenDetails, hidden_title};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// An item, and what of it is hidden.
pub(crate) type Hidden = (BaseItemEntity, HiddenDetails);

/// Whether plugins hide anything from `user`. Reads nothing.
pub(crate) async fn hides_from(
    state: &AppState,
    user: Option<&UserEntity>,
) -> Result<bool, ApiError> {
    let (Some(page_rules), Some(user)) = (&state.page_rules, user) else {
        return Ok(false);
    };
    let user = crate::handlers::items::user_uuid(user)?;
    let rules = page_rules.in_effect().await?;
    Ok(rules.iter().any(|rules| rules.hidden.contains_key(&user)))
}

/// Those of the items `ids` that plugins hide something of from `user` now, by
/// id. Reads nothing when they hide nothing from them.
pub(crate) async fn hidden_items(
    state: &AppState,
    user: Option<&UserEntity>,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Hidden>, ApiError> {
    let Some(user) = user.filter(|_| !ids.is_empty()) else {
        return Ok(HashMap::new());
    };
    if !hides_from(state, Some(user)).await? {
        return Ok(HashMap::new());
    }
    let query = InternalItemsQuery {
        item_ids: ids.to_vec(),
        include_owned_items: true,
        group_by_presentation_unique_key: false,
        ..InternalItemsQuery::default()
    };
    let rows = state.library.get_item_list(&query).await?;
    let hidden = state.dto.hidden_from(&rows, user).await?;
    Ok(rows
        .into_iter()
        .zip(hidden)
        .filter(|(_, hidden)| !hidden.is_empty())
        .filter_map(|(row, hidden)| Some((Uuid::parse_str(&row.id).ok()?, (row, hidden))))
        .collect())
}

/// What is shown for the title of `id` among `hidden`, if that is hidden.
pub(crate) fn title_shown(hidden: &HashMap<Uuid, Hidden>, id: Uuid) -> Option<String> {
    let (row, details) = hidden.get(&id)?;
    details.title.then(|| hidden_title(row))
}
