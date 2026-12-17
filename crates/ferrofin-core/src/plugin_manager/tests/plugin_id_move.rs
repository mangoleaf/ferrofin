//! A compiled-in plugin that changes id keeps what was stored under the old
//! one (gl-2109, OpenSubtitles taking upstream's id): the first start copies
//! it, so the previous version beside it in a rolling update still reads the
//! old directory, and a later start removes the old copy.

use super::*;
use std::path::Path;

const FROM: Uuid = Uuid::from_u128(0x4a3f_8e21_6c94_4d17_a2b8_0f5e_9c3d_7a10);
const TO: Uuid = Uuid::from_u128(0x4b9e_d42f_5185_48b5_9803_6ff2_9890_14c4);

/// Writes `files` into the plugin directory of `id`.
fn store(plugins_dir: &Path, id: Uuid, files: &[(&str, &str)]) {
    let dir = plugins_dir.join(id.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    for (name, contents) in files {
        std::fs::write(dir.join(name), contents).unwrap();
    }
}

/// The files of the plugin directory of `id`, sorted, or `None` without one.
fn stored(plugins_dir: &Path, id: Uuid) -> Option<Vec<(String, String)>> {
    let entries = std::fs::read_dir(plugins_dir.join(id.to_string())).ok()?;
    let mut files: Vec<(String, String)> = entries
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    Some(files)
}

/// The enabled overrides `state.json` holds.
fn enabled(plugins_dir: &Path) -> serde_json::Value {
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(plugins_dir.join("state.json")).unwrap()).unwrap();
    state["enabled"].clone()
}

fn write_enabled(plugins_dir: &Path, enabled: &serde_json::Value) {
    std::fs::create_dir_all(plugins_dir).unwrap();
    std::fs::write(
        plugins_dir.join("state.json"),
        serde_json::json!({ "enabled": enabled }).to_string(),
    )
    .unwrap();
}

const ACCOUNT: &[(&str, &str)] = &[
    ("config.json", r#"{"Username":"someone"}"#),
    ("private.json", r#"{"token":"t"}"#),
    ("image.png", "png"),
];

fn files(files: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = files
        .iter()
        .map(|(name, contents)| ((*name).to_owned(), (*contents).to_owned()))
        .collect();
    files.sort();
    files
}

#[test]
fn the_first_start_copies_the_directory_and_flag_and_keeps_the_old() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    write_enabled(dir, &serde_json::json!({ FROM.to_string(): false }));

    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert_eq!(stored(dir, TO), Some(files(ACCOUNT)));
    assert_eq!(
        stored(dir, FROM),
        Some(files(ACCOUNT)),
        "the previous version reads it"
    );
    assert!(!dir.join(format!("{TO}.partial")).exists());
    assert_eq!(
        enabled(dir),
        serde_json::json!({ FROM.to_string(): false, TO.to_string(): false })
    );
    // The flag reaches the manager under the new id.
    let manager = FerrofinPluginManager::new(
        vec![RegisteredPlugin::new(descriptor(TO, "Moved", true), None)],
        dir.to_path_buf(),
    );
    let state = manager.state.lock().unwrap();
    assert!(!FerrofinPluginManager::effective_enabled(
        &state,
        &manager.plugins[0]
    ));
}

#[test]
fn a_later_start_removes_the_old_and_keeps_the_new() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    store(dir, TO, ACCOUNT);
    store(
        dir,
        TO,
        &[("config.json", r#"{"Username":"changed since"}"#)],
    );
    write_enabled(
        dir,
        &serde_json::json!({ FROM.to_string(): false, TO.to_string(): true }),
    );

    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert_eq!(stored(dir, FROM), None);
    assert_eq!(
        stored(dir, TO),
        Some(files(&[
            ("config.json", r#"{"Username":"changed since"}"#),
            ("private.json", r#"{"token":"t"}"#),
            ("image.png", "png"),
        ]))
    );
    assert_eq!(enabled(dir), serde_json::json!({ TO.to_string(): true }));
}

/// A new directory the copy did not make (something wrote it after a failed
/// copy) gets what only the old one holds before the old one goes.
#[test]
fn a_later_start_keeps_what_only_the_old_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    store(dir, TO, &[("image.png", "another")]);

    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert_eq!(stored(dir, FROM), None);
    assert_eq!(
        stored(dir, TO),
        Some(files(&[
            ("config.json", r#"{"Username":"someone"}"#),
            ("private.json", r#"{"token":"t"}"#),
            ("image.png", "another"),
        ]))
    );
}

#[test]
fn nothing_under_the_old_id_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);

    store(dir, TO, ACCOUNT);
    write_enabled(dir, &serde_json::json!({ TO.to_string(): false }));
    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));
    assert_eq!(stored(dir, TO), Some(files(ACCOUNT)));
    assert_eq!(enabled(dir), serde_json::json!({ TO.to_string(): false }));
}

#[test]
fn an_interrupted_copy_is_made_again() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    let partial = dir.join(format!("{TO}.partial"));
    std::fs::create_dir_all(&partial).unwrap();
    std::fs::write(partial.join("config.json"), "{").unwrap();
    std::fs::write(partial.join("stale.json"), "{}").unwrap();

    assert!(FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert_eq!(stored(dir, TO), Some(files(ACCOUNT)));
    assert!(!partial.exists());
}

#[test]
fn a_failed_copy_leaves_the_old_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    // Not a directory, so it cannot be cleared for the copy.
    std::fs::write(dir.join(format!("{TO}.partial")), "").unwrap();

    assert!(!FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert_eq!(stored(dir, TO), None);
    assert_eq!(stored(dir, FROM), Some(files(ACCOUNT)));
}

/// A later start that cannot copy what only the old directory holds keeps
/// it, and its flag, for the next start.
#[test]
fn a_later_start_that_cannot_copy_keeps_the_old() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    store(dir, FROM, ACCOUNT);
    std::fs::create_dir_all(dir.join(FROM.to_string()).join("pages")).unwrap();
    // A file where the old directory has a directory: it cannot be filled.
    store(dir, TO, &[("pages", "")]);
    write_enabled(
        dir,
        &serde_json::json!({ FROM.to_string(): false, TO.to_string(): false }),
    );

    assert!(!FerrofinPluginManager::move_plugin_state(dir, FROM, TO));

    assert!(dir.join(FROM.to_string()).join("config.json").is_file());
    assert_eq!(
        enabled(dir),
        serde_json::json!({ FROM.to_string(): false, TO.to_string(): false })
    );
}
