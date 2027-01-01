//! What plugins put on item pages and hide there: rules they hand over ahead of
//! time and the server applies itself, so no plugin code runs because somebody
//! browses.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use ferrofin_db::entities::base_items::BaseItemEntity;
use ferrofin_model::data::BaseItemKind;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ServiceError;

/// The place in an [`ItemLink::template`] an item's id goes into.
pub const ID_SLOT: &str = "{id}";

/// A link a plugin puts on item pages, beside those to TheMovieDb and the
/// others (what a plugin's `IExternalUrlProvider` is upstream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemLink {
    /// What the link is called.
    pub name: String,
    /// The kinds of item it is for; empty for every kind.
    pub item_kinds: Vec<BaseItemKind>,
    /// The provider id it is made of; an item without one has no link.
    pub provider: String,
    /// The address, with [`ID_SLOT`] where the id goes.
    pub template: String,
}

/// What of an item a user does not want to see before they watched it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct HiddenDetails {
    /// Its title, with the original and the sort title.
    pub title: bool,
    /// Its description and tagline.
    pub description: bool,
}

impl HiddenDetails {
    /// Whether nothing is hidden.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

impl std::ops::BitOr for HiddenDetails {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self {
            title: self.title || other.title,
            description: self.description || other.description,
        }
    }
}

/// What one user wants hidden, by the id of the movie, episode, season or
/// series it is hidden of.
pub type HiddenItems = HashMap<Uuid, HiddenDetails>;

/// What `rules` hide of `item`: those on a movie or an episode itself, or on
/// the video it is another version of, and those on the season and the series
/// it is in. A season or series named by a rule is what the user picked from a
/// list, so the rule hides what is in it and not itself.
#[must_use]
pub fn hidden_details(rules: &HiddenItems, item: &BaseItemEntity) -> HiddenDetails {
    let (id, version_of) = (Some(&item.id), item.primary_version_id.as_ref());
    let (season, series) = (item.season_id.as_ref(), item.series_id.as_ref());
    let covering = match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(BaseItemKind::Movie) => [id, version_of, None, None],
        Some(BaseItemKind::Episode) => [id, version_of, season, series],
        Some(BaseItemKind::Season) => [series, None, None, None],
        _ => return HiddenDetails::default(),
    };
    covering
        .into_iter()
        .flatten()
        .filter_map(|id| rules.get(&Uuid::parse_str(id).ok()?))
        .fold(HiddenDetails::default(), |all, one| all | *one)
}

/// What a client shows for the hidden title of `item`: "Episode 5", "Movie".
#[must_use]
pub fn hidden_title(item: &BaseItemEntity) -> String {
    match BaseItemKind::from_stored_type_name(&item.type_) {
        Some(BaseItemKind::Episode) => numbered("Episode", item.index_number),
        Some(BaseItemKind::Season) => hidden_season_title(item.index_number),
        _ => "Movie".to_owned(),
    }
}

/// What a client shows for the hidden title of the season `number`.
#[must_use]
pub fn hidden_season_title(number: Option<i64>) -> String {
    match number {
        Some(0) => "Specials".to_owned(),
        number => numbered("Season", number),
    }
}

fn numbered(what: &str, number: Option<i64>) -> String {
    number.map_or_else(|| what.to_owned(), |number| format!("{what} {number}"))
}

/// Everything one plugin does to item pages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageRules {
    /// The links it puts there; of those with one name, an item gets the first
    /// it has the id for.
    pub item_links: Vec<ItemLink>,
    /// What it hides from each user, by the user's id.
    pub hidden: HashMap<Uuid, Arc<HiddenItems>>,
}

/// Whether a plugin still runs: `false` once it failed for good.
pub type IsRunning = Arc<dyn Fn() -> bool + Send + Sync>;

/// The page rules of every plugin, kept in memory. Saving them, and checking
/// what a plugin hands over, is the plugin host's.
#[async_trait]
pub trait PageRuleStore: Send + Sync {
    /// Adds `plugin` with the `rules` saved for it. Once per plugin, at start.
    fn add_plugin(&self, plugin: Uuid, rules: PageRules, is_running: IsRunning);

    /// Replaces the links of `plugin`, which was [added](Self::add_plugin).
    fn set_item_links(&self, plugin: Uuid, links: Vec<ItemLink>);

    /// Replaces what `plugin`, which was [added](Self::add_plugin), hides from
    /// `user`.
    fn set_hidden_items(&self, plugin: Uuid, user: Uuid, items: HiddenItems);

    /// What of `item` any plugin hides from anyone, whether they watched it or
    /// not. A plugin that is off counts too: somebody may have opened the
    /// item for editing while it was on, with the hidden text left out.
    fn hidden_from_anyone(&self, item: &BaseItemEntity) -> HiddenDetails;

    /// The rules of the plugins that are installed and enabled, in
    /// the order the plugins were added.
    ///
    /// # Errors
    /// The plugins' enabled flags could not be read.
    async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError>;
}

/// Compile-time guarantee that the trait stays usable as `Arc<dyn PageRuleStore>`.
fn _assert_object_safe(_: &dyn PageRuleStore) {}

#[cfg(test)]
mod tests {
    use super::*;

    const TITLE: HiddenDetails = HiddenDetails {
        title: true,
        description: false,
    };
    const DESCRIPTION: HiddenDetails = HiddenDetails {
        title: false,
        description: true,
    };

    fn row(id: u128, kind: BaseItemKind) -> BaseItemEntity {
        BaseItemEntity {
            // As it is stored.
            id: Uuid::from_u128(id).to_string().to_uppercase(),
            type_: kind.stored_type_name().expect("a stored kind").to_owned(),
            index_number: Some(5),
            ..BaseItemEntity::default()
        }
    }

    #[test]
    fn a_rule_covers_an_item_its_versions_and_what_is_below_it() {
        let above = |id: u128| Some(Uuid::from_u128(id).to_string().to_uppercase());
        let movie = row(1, BaseItemKind::Movie);
        let version = BaseItemEntity {
            primary_version_id: above(1),
            ..row(2, BaseItemKind::Movie)
        };
        let series = row(3, BaseItemKind::Series);
        let season = BaseItemEntity {
            series_id: above(3),
            ..row(4, BaseItemKind::Season)
        };
        let episode = BaseItemEntity {
            series_id: above(3),
            season_id: above(4),
            ..row(5, BaseItemKind::Episode)
        };
        let set = row(6, BaseItemKind::BoxSet);
        let covered = |rule: u128| {
            let rules = HiddenItems::from([(Uuid::from_u128(rule), TITLE)]);
            [&movie, &version, &series, &season, &episode, &set]
                .map(|item| hidden_details(&rules, item) == TITLE)
        };
        assert_eq!(covered(1), [true, true, false, false, false, false]);
        assert_eq!(covered(2), [false, true, false, false, false, false]);
        assert_eq!(covered(3), [false, false, false, true, true, false]);
        assert_eq!(covered(4), [false, false, false, false, true, false]);
        assert_eq!(covered(5), [false, false, false, false, true, false]);
        assert_eq!(covered(6), [false; 6]);

        // What the rules above an episode hide adds up.
        let rules = HiddenItems::from([
            (Uuid::from_u128(3), DESCRIPTION),
            (Uuid::from_u128(5), TITLE),
        ]);
        assert_eq!(hidden_details(&rules, &episode), TITLE | DESCRIPTION);
        assert_eq!(hidden_details(&rules, &season), DESCRIPTION);
    }

    #[test]
    fn a_hidden_title_is_the_kind_and_the_number() {
        let unnumbered = BaseItemEntity {
            index_number: None,
            ..row(1, BaseItemKind::Episode)
        };
        let specials = BaseItemEntity {
            index_number: Some(0),
            ..row(1, BaseItemKind::Season)
        };
        let titles = [
            row(1, BaseItemKind::Movie),
            row(1, BaseItemKind::Season),
            row(1, BaseItemKind::Episode),
            unnumbered,
            specials,
        ];
        assert_eq!(
            titles.each_ref().map(hidden_title),
            ["Movie", "Season 5", "Episode 5", "Episode", "Specials"]
        );
    }
}
