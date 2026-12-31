//! The in-memory [`PageRuleStore`]: what plugins put on item pages.

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::page_rules::{IsRunning, ItemLink, PageRuleStore, PageRules};
use ferrofin_traits::plugins::PluginManager;
use uuid::Uuid;

/// One plugin's rules, and what tells whether they count.
#[derive(Clone)]
struct Entry {
    plugin: Uuid,
    rules: Arc<PageRules>,
    is_running: IsRunning,
}

/// The [`PageRuleStore`] of the server.
pub struct FerrofinPageRuleStore {
    plugins: Arc<dyn PluginManager>,
    /// Swapped whole on a change, so a page being built keeps the rules it
    /// started with.
    entries: RwLock<Arc<Vec<Entry>>>,
}

impl std::fmt::Debug for FerrofinPageRuleStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FerrofinPageRuleStore")
            .finish_non_exhaustive()
    }
}

impl FerrofinPageRuleStore {
    /// An empty store; `plugins` tells which plugins are enabled.
    #[must_use]
    pub fn new(plugins: Arc<dyn PluginManager>) -> Self {
        Self {
            plugins,
            entries: RwLock::default(),
        }
    }

    fn change(&self, change: impl FnOnce(&mut Vec<Entry>)) {
        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let mut changed = entries.as_ref().clone();
        change(&mut changed);
        *entries = Arc::new(changed);
    }
}

#[async_trait]
impl PageRuleStore for FerrofinPageRuleStore {
    fn add_plugin(&self, plugin: Uuid, rules: PageRules, is_running: IsRunning) {
        self.change(|entries| {
            entries.push(Entry {
                plugin,
                rules: Arc::new(rules),
                is_running,
            });
        });
    }

    fn set_item_links(&self, plugin: Uuid, links: Vec<ItemLink>) {
        self.change(|entries| {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.plugin == plugin) {
                entry.rules = Arc::new(PageRules { item_links: links });
            }
        });
    }

    async fn in_effect(&self) -> Result<Vec<Arc<PageRules>>, ServiceError> {
        let entries = Arc::clone(&self.entries.read().unwrap_or_else(PoisonError::into_inner));
        let mut rules = Vec::new();
        for entry in entries.iter() {
            if *entry.rules != PageRules::default()
                && (entry.is_running)()
                && self
                    .plugins
                    .get_plugin(entry.plugin)
                    .await?
                    .is_some_and(|plugin| plugin.enabled)
            {
                rules.push(Arc::clone(&entry.rules));
            }
        }
        Ok(rules)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ferrofin_traits::plugins::{PluginDescriptor, RegisteredPlugin};

    use super::*;
    use crate::plugin_manager::FerrofinPluginManager;

    fn rules(name: &str) -> PageRules {
        PageRules {
            item_links: vec![ItemLink {
                name: name.to_owned(),
                item_kinds: Vec::new(),
                provider: "HelloDb".to_owned(),
                template: "https://example.org/{id}".to_owned(),
            }],
        }
    }

    #[tokio::test]
    async fn only_plugins_that_are_on_and_running_have_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids = [1, 2, 3].map(Uuid::from_u128);
        // The third is not installed, as a plugin is not once it was removed.
        let installed = ids[..2].iter().map(|&id| {
            let descriptor = PluginDescriptor {
                id,
                enabled: true,
                ..PluginDescriptor::default()
            };
            RegisteredPlugin::new(descriptor, None)
        });
        let plugins: Arc<dyn PluginManager> = Arc::new(FerrofinPluginManager::new(
            installed.collect(),
            dir.path().to_path_buf(),
        ));
        let store = FerrofinPageRuleStore::new(Arc::clone(&plugins));
        let names = async || -> Vec<String> {
            let rules = store.in_effect().await.expect("the rules");
            let links = rules.iter().flat_map(|rules| &rules.item_links);
            links.map(|link| link.name.clone()).collect()
        };
        assert!(names().await.is_empty(), "no plugin");

        let running = Arc::new(AtomicBool::new(true));
        store.add_plugin(ids[0], rules("One"), {
            let running = Arc::clone(&running);
            Arc::new(move || running.load(Ordering::Relaxed))
        });
        store.add_plugin(ids[1], PageRules::default(), Arc::new(|| true));
        store.add_plugin(ids[2], rules("Removed"), Arc::new(|| true));
        assert_eq!(names().await, ["One"]);
        store.set_item_links(ids[1], rules("Two").item_links);
        assert_eq!(names().await, ["One", "Two"]);

        plugins.disable_plugin(ids[0]).await.expect("disabled");
        assert_eq!(names().await, ["Two"]);
        plugins.enable_plugin(ids[0]).await.expect("enabled");
        assert_eq!(names().await, ["One", "Two"]);

        running.store(false, Ordering::Relaxed);
        assert_eq!(names().await, ["Two"], "the first failed for good");
    }
}
