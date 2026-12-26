//! Adopting a Jellyfin install's plugin settings: those of the metadata plugins
//! Jellyfin builds in (TMDb, OMDb, MusicBrainz, `AudioDB`, Studio Images) and of
//! the plugins Ferrofin has a compiled-in counterpart of, which the composition
//! root names. Each one's `PluginConfiguration` document comes across once from
//! Jellyfin's `{program data}/plugins/configurations/<assembly>.xml`
//! (`BasePlugin<T>.ConfigurationFilePath`, `BasePluginOfT.cs:125,131`) into the
//! plugin's `config.json`, so an adopted server keeps the settings its admin
//! chose instead of coming up at the defaults.
//!
//! The document is read with the server configuration's importer
//! ([`crate::config_import`]) over the plugin's default configuration: a
//! member Ferrofin does not store is skipped, and one the document leaves out
//! keeps its default, as upstream's constructor value would. The XML file is
//! never changed or removed.
//!
//! A list's entries are read as text unless the plugin declares an entry of
//! that list ([`AdoptedDocument::entries`]), and a member the plugin skips
//! ([`AdoptedDocument::skipped`]) keeps its default.
//!
//! The import runs per plugin, and only while that plugin has no
//! `config.json`, so a second boot, or an admin's later edit, is never
//! overwritten. The file it writes is what marks it done. The previous
//! version, running beside this one in a rolling update, writes a plugin's
//! `config.json` only when an admin saves it, so it cannot undo the import.

use std::path::Path;

use ferrofin_common::config_import::{Node, parse};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::plugins::PluginManager;
use uuid::Uuid;

use crate::config_import;

/// The document element of every plugin configuration upstream writes: the
/// class is `PluginConfiguration` in each plugin's own namespace.
const ROOT_ELEMENT: &str = "PluginConfiguration";

/// A plugin's settings document, as adoption reads it.
#[derive(Debug, Clone)]
pub struct AdoptedDocument {
    /// The plugin's id.
    pub id: Uuid,
    /// The document's file name in Jellyfin's `plugins/configurations`.
    pub file: &'static str,
    /// For each list whose entries hold more than text, an entry with every
    /// member at the value upstream's class starts it at: the document's
    /// entries are read as its types, and a member an entry leaves out takes
    /// its value. The entries of every other list are read as text.
    pub entries: Vec<(&'static str, serde_json::Value)>,
    /// Members never imported: they keep the plugin's default whatever the
    /// document holds.
    pub skipped: &'static [&'static str],
    /// The `TimeSpan` members, which the document holds as `xs:duration`
    /// (`PT15M`) and the plugin keeps in .NET's constant format
    /// (`00:15:00`); one that is no duration keeps the plugin's default.
    pub durations: &'static [&'static str],
}

impl AdoptedDocument {
    /// The document `file` of the plugin `id`, every list's entries read as
    /// text and every member imported.
    #[must_use]
    pub const fn new(id: Uuid, file: &'static str) -> Self {
        Self {
            id,
            file,
            entries: Vec::new(),
            skipped: &[],
            durations: &[],
        }
    }
}

/// For each plugin of `adopted`, imports its document in `configurations`
/// (Jellyfin's `plugins/configurations` directory) while the plugin has no
/// configuration in `plugin_state_dir` (the plugin manager's directory,
/// holding `{id}/config.json`).
///
/// A plugin that is not registered, or a document that is not there, is
/// skipped. A document that cannot be read or parsed, or a write that fails,
/// is logged, and the next boot tries again: this never stops the server
/// starting.
pub async fn import_adopted_plugin_configs(
    configurations: &Path,
    plugin_state_dir: &Path,
    plugins: &dyn PluginManager,
    adopted: &[AdoptedDocument],
) {
    for document in adopted {
        let id = document.id;
        let xml_path = configurations.join(document.file);
        match import(&xml_path, plugin_state_dir, plugins, document).await {
            Ok(false) => {}
            Ok(true) => tracing::info!(
                path = %xml_path.display(),
                plugin_id = %id,
                "imported the plugin configuration of the adopted Jellyfin"
            ),
            Err(error) => tracing::warn!(
                path = %xml_path.display(),
                plugin_id = %id,
                %error,
                "the adopted plugin configuration could not be imported; the next boot tries again"
            ),
        }
    }
}

/// [`import_adopted_plugin_configs`]' work for one plugin: whether it imported.
async fn import(
    xml_path: &Path,
    plugin_state_dir: &Path,
    plugins: &dyn PluginManager,
    document: &AdoptedDocument,
) -> Result<bool, ServiceError> {
    let id = document.id;
    if plugins.get_plugin(id).await?.is_none() {
        return Ok(false);
    }
    let config_file = plugin_state_dir.join(id.to_string()).join("config.json");
    // `try_exists`, not `exists`: a configuration that cannot be checked must
    // not be taken for a missing one and overwritten.
    if tokio::fs::try_exists(&config_file)
        .await
        .map_err(|e| ServiceError::backend(format!("check {}: {e}", config_file.display())))?
    {
        return Ok(false);
    }
    let xml = match tokio::fs::read_to_string(xml_path).await {
        Ok(xml) => xml,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(ServiceError::backend(format!("read: {e}"))),
    };
    let default: serde_json::Value =
        serde_json::from_slice(&plugins.get_plugin_configuration(id).await?)
            .map_err(|e| ServiceError::backend(format!("default configuration: {e}")))?;
    // The parser's message can quote the document's text (an unknown `&name;`
    // entity), a key or a password included, so none of it is logged.
    let unreadable = |_| ServiceError::backend("not a readable PluginConfiguration document");
    let shape = list_shapes(&default, &parse(&xml).map_err(unreadable)?, document);
    // No member is denied: no document holds a path into Jellyfin's container
    // (Merge Versions' and Intro Skipper's excluded paths are the libraries',
    // which adoption keeps as they are), and a key or an account is the admin's
    // own, kept in the same `config.json` the settings page writes.
    let mut imported = config_import::import_over(&shape, &xml, ROOT_ELEMENT, document.skipped)
        .map_err(unreadable)?;
    empty_untouched_lists(&default, &mut imported);
    for setting in durations_read(&default, &mut imported, document.durations) {
        tracing::warn!(
            path = %xml_path.display(),
            plugin_id = %id,
            setting,
            "the adopted plugin configuration holds a duration XmlSerializer cannot read; \
             it keeps the plugin's default"
        );
    }
    // Only a Ferrofin export of a fraction v1.6.0 or v1.6.1 saved holds one
    // for an `int` (Jellyfin resets such a file): it is read as the plugin
    // manager reads the saved fraction, rounded, rather than refused (gl-2163).
    if let (serde_json::Value::Object(defaults), serde_json::Value::Object(members)) =
        (&default, &mut imported)
    {
        for setting in crate::plugin_manager::round_stored_fractions(defaults, members) {
            tracing::warn!(
                path = %xml_path.display(),
                plugin_id = %id,
                setting,
                "the adopted plugin configuration holds a fraction for a whole-number setting; \
                 it is imported rounded to the nearest whole number"
            );
        }
    }
    let bytes = serde_json::to_vec(&imported)
        .map_err(|e| ServiceError::backend(format!("serialize: {e}")))?;
    plugins.set_plugin_configuration(id, bytes).await?;
    Ok(true)
}

/// `default` with an entry in each empty list, to type the document's entries
/// by: the importer types a list's entries after the default's. A list
/// `adopted` declares an entry of takes that entry while the document has the
/// list (JavaScript Injector's scripts hold flags), and a skipped list stays
/// empty. Every other list holds text, either a `string[]` (TMDb's library
/// ids, Intro Skipper's exclusions) or objects whose members are all text
/// (File Transformation's `PluginDefinedTransformation`, a `Guid` and three
/// strings). So its entry is an empty string, or an object holding each member
/// the document's entries have, empty, and an id or a search text that looks
/// like a number or a bool is still read as text.
fn list_shapes(
    default: &serde_json::Value,
    document: &Node,
    adopted: &AdoptedDocument,
) -> serde_json::Value {
    let mut shape = default.clone();
    if let serde_json::Value::Object(members) = &mut shape {
        for (name, value) in members.iter_mut() {
            if !value.as_array().is_some_and(Vec::is_empty)
                || adopted.skipped.contains(&name.as_str())
            {
                continue;
            }
            // Only while the document has the list: a declared entry the
            // import did not replace would be left in it.
            let declared = adopted
                .entries
                .iter()
                .find(|(list, _)| list == name)
                .filter(|_| document.children.iter().any(|list| list.name == *name));
            if let Some((_, entry)) = declared {
                *value = serde_json::json!([entry]);
                continue;
            }
            let entry: serde_json::Map<String, serde_json::Value> = document
                .children
                .iter()
                .filter(|list| list.name == *name)
                .flat_map(|list| &list.children)
                .flat_map(|entry| &entry.children)
                .map(|member| (member.name.clone(), serde_json::json!("")))
                .collect();
            *value = if entry.is_empty() {
                serde_json::json!([""])
            } else {
                serde_json::json!([entry])
            };
        }
    }
    shape
}

/// Turns each of `durations` in `imported` from the document's
/// `xs:duration` into the constant format the plugin keeps; one that is no
/// duration takes its value in `default`, and is returned.
fn durations_read(
    default: &serde_json::Value,
    imported: &mut serde_json::Value,
    durations: &[&'static str],
) -> Vec<&'static str> {
    let mut unreadable = Vec::new();
    if let serde_json::Value::Object(members) = imported {
        for name in durations {
            let Some(value) = members.get_mut(*name) else {
                continue;
            };
            if value == default.get(*name).unwrap_or(&serde_json::Value::Null) {
                continue;
            }
            if let Some(constant) = value
                .as_str()
                .and_then(ferrofin_common::xsd_duration::from_xsd)
            {
                *value = serde_json::Value::String(constant);
            } else {
                *value = default.get(*name).cloned().unwrap_or_default();
                unreadable.push(*name);
            }
        }
    }
    unreadable
}

/// Puts back empty each list [`list_shapes`] gave an entry that the document
/// did not replace.
fn empty_untouched_lists(default: &serde_json::Value, imported: &mut serde_json::Value) {
    if let (serde_json::Value::Object(defaults), serde_json::Value::Object(members)) =
        (default, imported)
    {
        for (key, value) in members.iter_mut() {
            let empty_by_default = defaults
                .get(key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty);
            if empty_by_default && *value == serde_json::json!([""]) {
                *value = serde_json::json!([]);
            }
        }
    }
}
