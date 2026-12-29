// SPDX-License-Identifier: AGPL-3.0-only
//
// Ported from jellyfin-smartlists-plugin (https://github.com/jyourstone/jellyfin-smartlists-plugin)
// at v12.3.1.0, Copyright (c) jyourstone and the SmartLists contributors, licensed under the
// GNU Affero General Public License version 3. This file stays under the AGPL-3.0 inside
// Ferrofin's GPL-3.0-only binary, which section 13 of both licenses permits
// (`docs/EXTENSIONS.md`, "SmartLists").

//! The **SmartLists** extension — a compiled-in port of
//! [`jellyfin-smartlists-plugin`](https://github.com/jyourstone/jellyfin-smartlists-plugin)
//! (GUID `a0a2a7b2-747a-4113-8b39-757a9d267c79`), faithful to upstream
//! `v12.3.1.0` (`1572053`): rule-based playlists that keep themselves up to
//! date.
//!
//! Unlike the rest of Ferrofin, the code ported from the plugin stays under
//! the plugin's license, the **AGPL-3.0** (every such file says so in its
//! header); `docs/EXTENSIONS.md` explains the combination.
//!
//! Ported so far:
//! - [`SmartListsExtension`] — the `/Plugins` presentation (off until an
//!   administrator enables it), the seed configuration (upstream
//!   `PluginConfiguration`), and the vendored upstream admin page with every
//!   script and stylesheet its `GetPages` registers;
//! - [`model`] — the saved list, byte-compatible with the plugin's
//!   `config.json`;
//! - [`store`] — the list folders under `{data}/smartlists/`, the older
//!   layouts and their one-shot migration, run at startup by [`start`];
//! - [`operand`] — the per-item rule data (upstream `Operand`);
//! - [`factory`] — the operand factory (`OperandFactory.GetMediaType` and its
//!   extractors) over a refresh cache filled in batches through the
//!   [`SmartListCatalog`](ferrofin_traits::smart_lists::SmartListCatalog)
//!   seam, with [`ancestors`] (the parent-value walk) and [`aspect_ratio`]
//!   (`AspectRatioTypes`);
//! - [`fields`] — the field registry (`FieldRegistry`), the field-requirement
//!   analysis and the API's field document;
//! - [`engine`] — rule compilation and the operators (`Engine`), with
//!   [`name_formatter`] (the list-name prefix and suffix the engine strips);
//! - [`prefilters`] — the candidate-set builder and its seven resolvers
//!   (`Core/QueryEngine/Prefilters`);
//! - [`orders`] — the sorts (`Core/Orders`), the order factory, the
//!   multi-sort pipeline and the count and runtime limits, with
//!   [`orders::natural`] (the natural string order);
//! - [`smart_list`] — one list's evaluation (`Core/SmartList.cs`): the
//!   saved list's orders, the chunked two-phase rule evaluation with the
//!   prefilters and alternate versions, the container matching, the
//!   series expansion, the grouping into collections, and the per-group
//!   limits, the sort and the limits over the orders' sort data;
//! - [`validation`] — the list checks (`InputValidator`) and the
//!   controller's regex and user checks;
//! - [`playlists`] — the playlist service's pure parts (`PlaylistService`:
//!   bumpers, per-user copies, media types, `PlaylistUserResolver`,
//!   `MediaTypesKey`);
//! - [`collections`] — the collection service (`CollectionService`): one
//!   locked, tethered box set per list, refreshed in its owner's context;
//! - [`service`] — the `/Plugins/SmartLists` admin routes
//!   (`SmartListController`'s list, field, user and library actions), behind
//!   the [`SmartListsApi`](ferrofin_traits::smart_lists_api::SmartListsApi)
//!   seam;
//! - [`refresh`] — the refresh queue, its status, manual, automatic and
//!   scheduled refreshes, and the weekly cleanup task.
//!
//! The plugin's `Jellyfin.Plugin.SmartLists.xml` is adopted and exported by
//! the server's plugin counterparts (`export_cmd::plugins`), under
//! [`CONFIGURATION_FILE_NAME`].
//!
//! Open work items, in order, each marked `TODO(smart-lists)` where it hooks
//! in: the user page, the round-robin, similarity,
//! rule-block and external-list orders, external lists (the factory leaves
//! `ExternalList` and `SimilarTo` for them), images, and backups.

pub mod ancestors;
pub mod aspect_ratio;
pub mod collections;
pub mod engine;
pub mod factory;
pub mod fields;
pub mod model;
pub mod name_formatter;
pub mod operand;
pub mod orders;
pub mod playlists;
pub mod prefilters;
pub mod refresh;
pub mod service;
pub mod smart_list;
pub mod store;
pub mod validation;

use std::sync::Arc;

use ferrofin_traits::plugins::{PluginConfigPage, PluginDescriptor};
use ferrofin_traits::tasks::ScheduledTask;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Extension, ExtensionContext};
use model::{AutoRefreshMode, DayOfWeek, ScheduleTrigger, SmartListType, TimeSpan, UserAgentMode};

/// The SmartLists plugin's stable id — the **upstream plugin's GUID**
/// (`Plugin.Id`), so the vendored page (which asks for the configuration of
/// this exact id) and an adopted install's links keep working.
pub const EXTENSION_ID: Uuid = Uuid::from_u128(0xa0a2_a7b2_747a_4113_8b39_757a_9d26_7c79);

/// The plugin's settings file in Jellyfin's `plugins/configurations`, named
/// after its assembly (`BasePlugin<T>.ConfigurationFileName`).
pub const CONFIGURATION_FILE_NAME: &str = "Jellyfin.Plugin.SmartLists.xml";

/// The plugin's name (`Plugin.Name`), also its main page's.
pub const PLUGIN_NAME: &str = "SmartLists";

/// The plugin version the port and its vendored page track.
pub const UPSTREAM_VERSION: &str = "12.3.1.0";

/// The plugin configuration — upstream `PluginConfiguration`, member for
/// member in its order, at its initializers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
#[allow(clippy::struct_excessive_bools)]
pub struct SmartListsConfig {
    /// A new list's sort (`NoOrder` lets the rules pick).
    pub default_sort_by: String,
    /// A new list's sort direction.
    pub default_sort_order: String,
    /// A new list's kind.
    pub default_list_type: SmartListType,
    /// The media types a new list starts with.
    pub default_media_types: Option<Vec<String>>,
    /// Whether a new playlist is public.
    pub default_make_public: bool,
    /// A new list's fewest items to exist.
    pub default_min_items: Option<i32>,
    /// Legacy, migrated into `DefaultMinItems` ([`normalize_config`]).
    pub default_hide_when_empty: Option<bool>,
    /// Stamps the smart list badge onto covers.
    pub show_smart_list_badge: bool,
    /// A new list's most items.
    pub default_max_items: i32,
    /// A new playlist's longest runtime, in minutes.
    pub default_max_play_time_minutes: i32,
    /// Put before every Jellyfin list's name.
    pub playlist_name_prefix: String,
    /// Put after every Jellyfin list's name.
    pub playlist_name_suffix: String,
    /// A new list's automatic refresh.
    pub default_auto_refresh: AutoRefreshMode,
    /// A new list's schedule; none by default.
    pub default_schedule_trigger: Option<ScheduleTrigger>,
    /// A new schedule's time of day.
    pub default_schedule_time: TimeSpan,
    /// A new weekly schedule's day.
    pub default_schedule_day_of_week: DayOfWeek,
    /// A new monthly or yearly schedule's day.
    pub default_schedule_day_of_month: i32,
    /// A new yearly schedule's month.
    pub default_schedule_month: i32,
    /// A new interval schedule's period.
    pub default_schedule_interval: TimeSpan,
    /// Items per batch of a refresh (at least 1, else 300).
    pub processing_batch_size: i32,
    /// Whether users have the user page.
    pub enable_user_page: bool,
    /// The users with the user page (lower case); none for everyone.
    pub allowed_user_page_users: Option<Vec<String>>,
    /// The `MDBList` API key.
    pub mdb_list_api_key: Option<String>,
    /// The Trakt client id.
    pub trakt_client_id: Option<String>,
    /// The TMDB API key.
    pub tmdb_api_key: Option<String>,
    /// The `ListenBrainz` user token.
    pub listen_brainz_user_token: Option<String>,
    /// The Scrob server's address.
    pub scrob_server_url: Option<String>,
    /// The Scrob API key.
    pub scrob_api_key: Option<String>,
    /// How external list requests pick their `User-Agent`.
    pub user_agent_mode: UserAgentMode,
    /// The `Custom` `User-Agent`.
    pub custom_user_agent: Option<String>,
    /// The browser's `User-Agent` the clone modes captured.
    pub cloned_user_agent: Option<String>,
    /// Whether a backup is made daily.
    pub backup_enabled: bool,
    /// How many backups are kept.
    pub backup_retention_count: i32,
    /// Where backups go; none for `{data}/smartlists/backups/`.
    pub backup_custom_path: Option<String>,
}

impl Default for SmartListsConfig {
    fn default() -> Self {
        Self {
            default_sort_by: "NoOrder".to_owned(),
            default_sort_order: "Ascending".to_owned(),
            default_list_type: SmartListType::Playlist,
            default_media_types: None,
            default_make_public: false,
            default_min_items: Some(1),
            default_hide_when_empty: None,
            show_smart_list_badge: true,
            default_max_items: 500,
            default_max_play_time_minutes: 0,
            playlist_name_prefix: String::new(),
            playlist_name_suffix: "[Smart]".to_owned(),
            default_auto_refresh: AutoRefreshMode::OnLibraryChanges,
            default_schedule_trigger: None,
            default_schedule_time: TimeSpan::default(),
            default_schedule_day_of_week: DayOfWeek::Sunday,
            default_schedule_day_of_month: 1,
            default_schedule_month: 1,
            default_schedule_interval: TimeSpan::from_minutes(15),
            processing_batch_size: 300,
            enable_user_page: true,
            allowed_user_page_users: None,
            mdb_list_api_key: None,
            trakt_client_id: None,
            tmdb_api_key: None,
            listen_brainz_user_token: None,
            scrob_server_url: None,
            scrob_api_key: None,
            user_agent_mode: UserAgentMode::Default,
            custom_user_agent: None,
            cloned_user_agent: None,
            backup_enabled: false,
            backup_retention_count: 7,
            backup_custom_path: None,
        }
    }
}

/// The name of the enum value a text reads as, if any.
type EnumName = fn(&str) -> Option<&'static str>;

/// The enum members of the configuration with their names: Jellyfin's
/// `JsonStringEnumConverter` reads a name in any case or a number, and the
/// configuration is written back by name.
const ENUM_MEMBERS: &[(&str, EnumName)] = &[
    ("DefaultListType", |t| {
        SmartListType::parse(t).map(SmartListType::name)
    }),
    ("DefaultAutoRefresh", |t| {
        AutoRefreshMode::parse(t).map(AutoRefreshMode::name)
    }),
    ("DefaultScheduleTrigger", |t| {
        ScheduleTrigger::parse(t).map(ScheduleTrigger::name)
    }),
    ("DefaultScheduleDayOfWeek", |t| {
        DayOfWeek::parse(t).map(DayOfWeek::name)
    }),
    ("UserAgentMode", |t| {
        UserAgentMode::parse(t).map(UserAgentMode::name)
    }),
];

/// What upstream's configuration class does to a document it binds, run on
/// every save and every read (the read covers a configuration adopted from
/// Jellyfin):
/// - `Plugin.MigrateLegacyConfiguration`: a `DefaultHideWhenEmpty` becomes
///   `DefaultMinItems` (1 for true, none for false) and is cleared;
/// - the `AllowedUserPageUsers` setter lower-cases every id;
/// - the `ProcessingBatchSize` setter turns a value below 1 into 300;
/// - an enum member is stored by its name. The settings page posts
///   `DefaultScheduleDayOfWeek` as its number, which the plugin manager
///   binds into the name's text field as `"0"`; Jellyfin's enum converter
///   reads it, and returns `"Sunday"`. A value no member has is left as
///   posted.
pub fn normalize_config(config: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    if let Some(Value::Bool(hide)) = config.get("DefaultHideWhenEmpty") {
        let min = if *hide { Value::from(1) } else { Value::Null };
        config.insert("DefaultMinItems".to_owned(), min);
        config.insert("DefaultHideWhenEmpty".to_owned(), Value::Null);
    }
    if let Some(Value::Array(users)) = config.get_mut("AllowedUserPageUsers") {
        for user in users {
            if let Value::String(id) = user {
                *id = id.to_lowercase();
            }
        }
    }
    if let Some(size) = config.get("ProcessingBatchSize").and_then(Value::as_i64)
        && size < 1
    {
        config.insert("ProcessingBatchSize".to_owned(), Value::from(300));
    }
    for (key, name_of) in ENUM_MEMBERS {
        let text = match config.get(*key) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        if let Some(name) = name_of(&text) {
            config.insert((*key).to_owned(), Value::String(name.to_owned()));
        }
    }
}

/// The admin page's resources, in `Plugin.GetPages` order after the page.
const PAGE_RESOURCES: &[(&str, &[u8])] = &[
    (
        "config-core.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-core.js")),
    ),
    (
        "config-formatters.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-formatters.js")),
    ),
    (
        "config-schedules.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-schedules.js")),
    ),
    (
        "config-images.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-images.js")),
    ),
    (
        "config-sorts.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-sorts.js")),
    ),
    (
        "config-multi-select.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/smartlists/config-multi-select.js"
        )),
    ),
    (
        "config-multi-select.css",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/smartlists/config-multi-select.css"
        )),
    ),
    (
        "config-searchable-select.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/smartlists/config-searchable-select.js"
        )),
    ),
    (
        "config-user-select.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/smartlists/config-user-select.js"
        )),
    ),
    (
        "config-rules.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-rules.js")),
    ),
    (
        "config-lists.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-lists.js")),
    ),
    (
        "config-templates.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-templates.js")),
    ),
    (
        "config-filters.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-filters.js")),
    ),
    (
        "config-bulk-actions.js",
        include_bytes!(concat!(
            env!("OUT_DIR"),
            "/smartlists/config-bulk-actions.js"
        )),
    ),
    (
        "config-status.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-status.js")),
    ),
    (
        "config-api.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-api.js")),
    ),
    (
        "config-init.js",
        include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config-init.js")),
    ),
];

/// The `/Plugins` surface of the SmartLists extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct SmartListsExtension;

impl Extension for SmartListsExtension {
    fn id(&self) -> Uuid {
        EXTENSION_ID
    }

    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: EXTENSION_ID,
            name: PLUGIN_NAME.to_owned(),
            version: UPSTREAM_VERSION.to_owned(),
            description: "Create smart, rule-based playlists and collections in Jellyfin — for \
                          movies, shows, music, or anything your library holds. A single genre \
                          rule takes seconds; stack rules into groups and you can express almost \
                          anything. Either way, they keep themselves up to date."
                .to_owned(),
            // Off until an administrator enables it: it writes playlists into
            // users' libraries, which nobody asked for by upgrading.
            enabled: false,
            has_image: false,
            can_uninstall: false,
            configuration_file_name: Some(CONFIGURATION_FILE_NAME.to_owned()),
        }
    }

    fn default_config(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(&SmartListsConfig::default()).unwrap_or_else(|_| b"{}".to_vec())
    }

    fn config_pages(&self) -> Vec<PluginConfigPage> {
        // The upstream plugin's own admin page (vendored by `build.rs`), in
        // the main menu as `GetPages` declares it, then its resources.
        let mut pages = vec![PluginConfigPage {
            name: PLUGIN_NAME.to_owned(),
            bytes: include_bytes!(concat!(env!("OUT_DIR"), "/smartlists/config.html")).to_vec(),
            enable_in_main_menu: true,
            content_type: None,
            display_name: None,
            menu_icon: None,
        }];
        pages.extend(PAGE_RESOURCES.iter().map(|(name, bytes)| PluginConfigPage {
            name: (*name).to_owned(),
            bytes: bytes.to_vec(),
            enable_in_main_menu: false,
            content_type: None,
            display_name: None,
            menu_icon: None,
        }));
        pages
    }

    fn config_save(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        Some(normalize_config)
    }

    fn config_view(&self) -> Option<fn(&mut serde_json::Map<String, serde_json::Value>)> {
        Some(normalize_config)
    }

    fn tasks(&self, cx: &ExtensionContext) -> Vec<Arc<dyn ScheduledTask>> {
        // Upstream registers the cleanup and backup tasks; refreshes run on
        // the refresh queue and auto-refresh's timers, not as tasks.
        // TODO(smart-lists): backups, follow-up 7 — `BackupTask`.
        match store::SmartListFileSystem::new(&cx.data_dir) {
            Ok(fs) => vec![Arc::new(refresh::cleanup::CleanupTask::new(
                Arc::new(store::SmartListStore::new(fs)),
                Arc::clone(&cx.smart_playlists),
                Arc::clone(&cx.plugins),
            )) as Arc<dyn ScheduledTask>],
            Err(error) => {
                tracing::error!(%error, "SmartLists: could not open the list folders; the cleanup task is not registered");
                Vec::new()
            }
        }
    }
}

/// What upstream's `StartAsync` does at startup that has been ported: while
/// the extension is on, every list moves into the newest storage layout
/// ([`store::migrate_storage`], one-shot, on a blocking thread). An
/// extension switched on later migrates at the next start; until then every
/// read still finds the older layouts.
pub async fn start(cx: &ExtensionContext) {
    let enabled = cx
        .plugins
        .get_plugin(EXTENSION_ID)
        .await
        .ok()
        .flatten()
        .is_some_and(|p| p.enabled);
    if !enabled {
        return;
    }
    let data_dir = cx.data_dir.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || store::migrate_storage(&data_dir)).await
    {
        tracing::error!(%error, "SmartLists storage migration did not finish");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn descriptor_uses_the_upstream_guid_and_is_off_by_default() {
        let d = SmartListsExtension.descriptor();
        assert_eq!(d.id.to_string(), "a0a2a7b2-747a-4113-8b39-757a9d267c79");
        assert_eq!(d.name, "SmartLists");
        assert_eq!(d.version, "12.3.1.0");
        assert!(!d.enabled);
        assert_eq!(
            d.configuration_file_name.as_deref(),
            Some("Jellyfin.Plugin.SmartLists.xml")
        );
    }

    /// The seed configuration is upstream's `PluginConfiguration` as
    /// Jellyfin's JSON writes it.
    #[test]
    fn the_seed_configuration_is_upstreams() {
        let seed: serde_json::Value =
            serde_json::from_slice(&SmartListsExtension.default_config()).expect("json");
        assert_eq!(
            seed,
            json!({
                "DefaultSortBy": "NoOrder",
                "DefaultSortOrder": "Ascending",
                "DefaultListType": "Playlist",
                "DefaultMediaTypes": null,
                "DefaultMakePublic": false,
                "DefaultMinItems": 1,
                "DefaultHideWhenEmpty": null,
                "ShowSmartListBadge": true,
                "DefaultMaxItems": 500,
                "DefaultMaxPlayTimeMinutes": 0,
                "PlaylistNamePrefix": "",
                "PlaylistNameSuffix": "[Smart]",
                "DefaultAutoRefresh": "OnLibraryChanges",
                "DefaultScheduleTrigger": null,
                "DefaultScheduleTime": "00:00:00",
                "DefaultScheduleDayOfWeek": "Sunday",
                "DefaultScheduleDayOfMonth": 1,
                "DefaultScheduleMonth": 1,
                "DefaultScheduleInterval": "00:15:00",
                "ProcessingBatchSize": 300,
                "EnableUserPage": true,
                "AllowedUserPageUsers": null,
                "MdbListApiKey": null,
                "TraktClientId": null,
                "TmdbApiKey": null,
                "ListenBrainzUserToken": null,
                "ScrobServerUrl": null,
                "ScrobApiKey": null,
                "UserAgentMode": "Default",
                "CustomUserAgent": null,
                "ClonedUserAgent": null,
                "BackupEnabled": false,
                "BackupRetentionCount": 7,
                "BackupCustomPath": null,
            })
        );
        // In the class's order.
        let text = String::from_utf8(SmartListsExtension.default_config()).expect("utf8");
        assert!(text.starts_with("{\n  \"DefaultSortBy\": "), "{text}");
        assert!(text.ends_with("\"BackupCustomPath\": null\n}"), "{text}");
    }

    /// The configuration reads back into its type, as the extension's own
    /// code reads it.
    #[test]
    fn the_seed_configuration_reads_back() {
        let read: SmartListsConfig =
            serde_json::from_slice(&SmartListsExtension.default_config()).expect("reads");
        assert_eq!(read, SmartListsConfig::default());
    }

    #[test]
    fn the_admin_page_and_every_resource_are_registered_in_upstream_order() {
        let pages = SmartListsExtension.config_pages();
        let names: Vec<&str> = pages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "SmartLists",
                "config-core.js",
                "config-formatters.js",
                "config-schedules.js",
                "config-images.js",
                "config-sorts.js",
                "config-multi-select.js",
                "config-multi-select.css",
                "config-searchable-select.js",
                "config-user-select.js",
                "config-rules.js",
                "config-lists.js",
                "config-templates.js",
                "config-filters.js",
                "config-bulk-actions.js",
                "config-status.js",
                "config-api.js",
                "config-init.js",
            ]
        );
        assert!(pages[0].enable_in_main_menu);
        assert!(pages[1..].iter().all(|p| !p.enable_in_main_menu));
        let html = String::from_utf8(pages[0].bytes.clone()).expect("utf8");
        assert!(
            html.contains("config-init.js"),
            "the page loads its scripts"
        );
        assert!(pages.iter().all(|p| !p.bytes.is_empty()));
    }

    #[test]
    fn the_page_asks_for_this_plugins_configuration() {
        let core = PAGE_RESOURCES
            .iter()
            .find(|(name, _)| *name == "config-core.js")
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).to_lowercase())
            .expect("config-core.js");
        assert!(
            core.contains("a0a2a7b2-747a-4113-8b39-757a9d267c79"),
            "config-core.js names the plugin id"
        );
    }

    #[test]
    fn a_legacy_hide_when_empty_becomes_default_min_items() {
        for (hide, min) in [(true, json!(1)), (false, json!(null))] {
            let mut config = json!({ "DefaultHideWhenEmpty": hide, "DefaultMinItems": 5 });
            normalize_config(config.as_object_mut().expect("object"));
            assert_eq!(
                config,
                json!({ "DefaultHideWhenEmpty": null, "DefaultMinItems": min })
            );
        }
        let mut untouched = json!({ "DefaultHideWhenEmpty": null, "DefaultMinItems": 5 });
        normalize_config(untouched.as_object_mut().expect("object"));
        assert_eq!(untouched["DefaultMinItems"], 5);
    }

    #[test]
    fn the_setters_run_on_a_saved_configuration() {
        let mut config = json!({
            "AllowedUserPageUsers": ["ABCDEF", "abc"],
            "ProcessingBatchSize": 0,
            "DefaultScheduleDayOfWeek": "5",
            "DefaultListType": "collection",
            "DefaultAutoRefresh": 2,
            "DefaultScheduleTrigger": "Weekly",
            "UserAgentMode": "Nonsense",
        });
        normalize_config(config.as_object_mut().expect("object"));
        assert_eq!(
            config,
            json!({
                "AllowedUserPageUsers": ["abcdef", "abc"],
                "ProcessingBatchSize": 300,
                "DefaultScheduleDayOfWeek": "Friday",
                "DefaultListType": "Collection",
                "DefaultAutoRefresh": "OnAllChanges",
                "DefaultScheduleTrigger": "Weekly",
                "UserAgentMode": "Nonsense",
            })
        );
        let mut kept = json!({ "ProcessingBatchSize": 50, "DefaultScheduleTrigger": null });
        normalize_config(kept.as_object_mut().expect("object"));
        assert_eq!(
            kept,
            json!({ "ProcessingBatchSize": 50, "DefaultScheduleTrigger": null })
        );
    }

    #[test]
    fn the_extension_has_both_config_hooks() {
        assert!(SmartListsExtension.config_save().is_some());
        assert!(SmartListsExtension.config_view().is_some());
    }
}
