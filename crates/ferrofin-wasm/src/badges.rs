//! `set-badges`: the short labels a plugin puts on posters and thumbnails. The
//! host saves them with the plugin's state, marks the pictures and draws them
//! itself ([`PageRuleStore`](ferrofin_traits::page_rules::PageRuleStore)).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use ferrofin_traits::page_rules::{Badge, BadgeCorner, BadgedItems};
use uuid::Uuid;

use crate::bindings::types;
use crate::capabilities::{
    Collaborators, change_state, from_hex, get_state, hold_files, parse_uuid, to_hex,
};

/// The most items one plugin may have badges on, and may name in a call.
const ITEMS_MAX: usize = 50_000;
/// The most badges one plugin may have on an item.
const BADGES_MAX: usize = 4;
/// The longest text of a badge, in characters.
const TEXT_MAX: usize = 12;

/// Where the badges are kept in the plugin's state (host-reserved): each set of
/// badges with the ids of the items it is on.
const BADGES_KEY: &str = "host:badges";

/// Executes `set-badges`: each of `entries` replaces the badges of its item, and
/// those of the other items stay. All of them count, or none does.
///
/// # Errors
/// Too many items or badges, an id that is none, a text that is too long, an
/// uninstalled plugin, or a failure to save.
pub(crate) fn set_badges(
    cx: &Collaborators,
    plugin_id: &str,
    state_path: Option<&Path>,
    total_cap: usize,
    entries: Vec<types::ItemBadges>,
) -> Result<(), String> {
    if entries.len() > ITEMS_MAX {
        return Err(format!("at most {ITEMS_MAX} items per call"));
    }
    let entries = entries
        .into_iter()
        .map(checked)
        .collect::<Result<Vec<_>, _>>()?;
    let id = parse_uuid("plugin id", plugin_id)?;
    let path = state_path.ok_or("state is not available in this context")?;
    let _hold = hold_files(cx.plugins.as_ref(), plugin_id)?;
    let all = change_state(path, total_cap, true, |state| {
        let saved = state.get(BADGES_KEY).and_then(|saved| from_hex(saved));
        // What cannot be read counted for nothing since the start, which said so.
        let mut all = saved.map_or_default(|saved| read(&saved).unwrap_or_default());
        for (item, badges) in entries {
            if badges.is_empty() {
                all.remove(&item);
            } else {
                all.insert(item, badges.into());
            }
        }
        if all.len() > ITEMS_MAX {
            return Err(format!("at most {ITEMS_MAX} items with badges per plugin"));
        }
        if all.is_empty() {
            state.remove(BADGES_KEY);
        } else {
            state.insert(BADGES_KEY.to_owned(), to_hex(&written(&all)?));
        }
        Ok(all)
    })?;
    cx.page_rules.set_badges(id, all);
    Ok(())
}

/// The badges saved for a plugin, for the start of the server.
pub(crate) fn saved(plugin: &str, plugin_id: Uuid, state_path: &Path) -> BadgedItems {
    let Some(saved) = get_state(Some(state_path), BADGES_KEY) else {
        return BadgedItems::new();
    };
    read(&saved).unwrap_or_else(|error| {
        tracing::warn!(
            plugin,
            %plugin_id,
            %error,
            "could not read the plugin's saved badges; an item has none until it sets them again"
        );
        BadgedItems::new()
    })
}

/// The item of `entry` and its badges, or why they are refused.
fn checked(entry: types::ItemBadges) -> Result<(Uuid, Vec<Badge>), String> {
    let item = parse_uuid("item-id", &entry.item_id)?;
    if entry.badges.len() > BADGES_MAX {
        return Err(format!("at most {BADGES_MAX} badges per item"));
    }
    let mut badges = Vec::new();
    for badge in entry.badges {
        let text = badge.text.trim();
        if text.chars().count() > TEXT_MAX {
            return Err(format!("a badge's text exceeds {TEXT_MAX} characters"));
        }
        if !text.is_empty() {
            badges.push(Badge {
                text: text.to_owned(),
                corner: match badge.corner {
                    types::BadgeCorner::TopLeft => BadgeCorner::TopLeft,
                    types::BadgeCorner::TopRight => BadgeCorner::TopRight,
                    types::BadgeCorner::BottomLeft => BadgeCorner::BottomLeft,
                    types::BadgeCorner::BottomRight => BadgeCorner::BottomRight,
                },
            });
        }
    }
    Ok((item, badges))
}

/// `all` as it is saved. A library has few different sets of badges, so each is
/// written once.
fn written(all: &BadgedItems) -> Result<Vec<u8>, String> {
    let mut sets: HashMap<&[Badge], Vec<Uuid>> = HashMap::new();
    for (item, badges) in all {
        sets.entry(badges).or_default().push(*item);
    }
    let sets: Vec<_> = sets.into_iter().collect();
    serde_json::to_vec(&sets).map_err(|e| format!("serialize badges: {e}"))
}

/// The badges in `saved`; items with the same ones share them.
fn read(saved: &[u8]) -> Result<BadgedItems, serde_json::Error> {
    let sets: Vec<(Vec<Badge>, Vec<Uuid>)> = serde_json::from_slice(saved)?;
    let items = sets.into_iter().flat_map(|(badges, items)| {
        let badges: Arc<[Badge]> = badges.into();
        items.into_iter().map(move |id| (id, Arc::clone(&badges)))
    });
    Ok(items.collect())
}
