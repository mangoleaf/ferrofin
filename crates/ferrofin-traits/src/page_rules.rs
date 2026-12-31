//! What plugins put on item pages: rules they hand over ahead of time and the
//! server applies itself, so no plugin code runs because somebody browses.

use std::sync::Arc;

use async_trait::async_trait;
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

/// Everything one plugin does to item pages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageRules {
    /// The links it puts there; of those with one name, an item gets the first
    /// it has the id for.
    pub item_links: Vec<ItemLink>,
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

    /// The rules of the plugins that are installed, enabled and running, in
    /// the order the plugins were added.
    ///
    /// # Errors
    /// The plugins' enabled flags could not be read.
    async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError>;
}

/// Compile-time guarantee that the trait stays usable as `Arc<dyn PageRuleStore>`.
fn _assert_object_safe(_: &dyn PageRuleStore) {}
