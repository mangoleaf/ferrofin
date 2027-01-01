//! `set-hidden-details`: what a plugin hides from a user until they watched it.
//! The host saves the rules with the plugin's state and applies them itself
//! ([`PageRuleStore`](ferrofin_traits::page_rules::PageRuleStore)).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ferrofin_traits::page_rules::{HiddenDetails, HiddenItems};
use uuid::Uuid;

use crate::bindings::types;
use crate::capabilities::{
    Collaborators, hold_files, parse_uuid, set_state_capped, state_under, user_row,
};

/// The most rules one plugin may have for a user.
const RULES_MAX: usize = 5000;

/// Where a user's rules are kept in the plugin's state (host-reserved): under
/// this and the user's id, the ids by what is hidden of them.
const HIDDEN_KEY: &str = "host:hidden:";

/// Executes `set-hidden-details` for a user the call may act for: all of
/// `rules` replace what the plugin had for them, or none does.
///
/// # Errors
/// Too many rules, an id that is none, an unknown user, an uninstalled plugin,
/// or a failure to save.
pub(crate) fn set_hidden_details(
    cx: &Collaborators,
    deadline: std::time::Instant,
    plugin_id: &str,
    state_path: Option<&Path>,
    total_cap: usize,
    user_id: &str,
    rules: &[types::HideRule],
) -> Result<(), String> {
    if rules.len() > RULES_MAX {
        return Err(format!("at most {RULES_MAX} rules per user"));
    }
    let user = parse_uuid("user-id", user_id)?;
    let mut items = HiddenItems::new();
    for rule in rules {
        let hidden = HiddenDetails {
            title: rule.hide.contains(types::HiddenDetails::TITLE),
            description: rule.hide.contains(types::HiddenDetails::DESCRIPTION),
            cast: rule.hide.contains(types::HiddenDetails::CAST),
            chapters: rule.hide.contains(types::HiddenDetails::CHAPTERS),
            images: rule.hide.contains(types::HiddenDetails::IMAGES),
        };
        let id = parse_uuid("item-id", &rule.item_id)?;
        if !hidden.is_empty() {
            let all = items.entry(id).or_default();
            *all = *all | hidden;
        }
    }
    // The rules of a user who was deleted can still be taken away.
    if !items.is_empty() {
        user_row(cx, deadline, user)?;
    }
    let mut saved: HashMap<HiddenDetails, Vec<Uuid>> = HashMap::new();
    for (id, hidden) in &items {
        saved.entry(*hidden).or_default().push(*id);
    }
    let saved: Vec<_> = saved.into_iter().collect();
    let saved = serde_json::to_vec(&saved).map_err(|e| format!("serialize rules: {e}"))?;
    let saved = (!items.is_empty()).then_some(saved);
    let id = parse_uuid("plugin id", plugin_id)?;
    let _hold = hold_files(cx.plugins.as_ref(), plugin_id)?;
    set_state_capped(state_path, &format!("{HIDDEN_KEY}{user}"), saved, total_cap)?;
    cx.page_rules.set_hidden_items(id, user, items);
    Ok(())
}

/// The rules saved for a plugin, for the start of the server.
pub(crate) fn saved(
    plugin: &str,
    plugin_id: Uuid,
    state_path: &Path,
) -> HashMap<Uuid, Arc<HiddenItems>> {
    let read = |user: &str, rules: &[u8]| -> Result<_, String> {
        let user = parse_uuid("user-id", user)?;
        let rules: Vec<(HiddenDetails, Vec<Uuid>)> =
            serde_json::from_slice(rules).map_err(|e| e.to_string())?;
        let items = rules
            .into_iter()
            .flat_map(|(hidden, ids)| ids.into_iter().map(move |id| (id, hidden)));
        Ok((user, Arc::new(items.collect::<HiddenItems>())))
    };
    state_under(state_path, HIDDEN_KEY)
        .unwrap_or_else(|error| {
            tracing::warn!(
                plugin,
                %plugin_id,
                %error,
                "could not read what the plugin hides; nothing is until it sets it again"
            );
            Vec::new()
        })
        .into_iter()
        .filter_map(|(user, rules)| match read(&user, &rules) {
            Ok(rules) => Some(rules),
            Err(error) => {
                tracing::warn!(
                    plugin,
                    %plugin_id,
                    user_id = user,
                    %error,
                    "could not read what the plugin hides from a user; nothing is until it sets it again"
                );
                None
            }
        })
        .collect()
}
