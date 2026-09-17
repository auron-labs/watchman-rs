/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::path::PathBuf;

use serde_json::json;
use watchman::persistence::{restore_statefile, save_statefile};
use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
use watchman::trigger::TriggerRegistry;
use watchman::watcher::WatcherOutcome;

pub mod byte_paths;

#[test]
fn statefile_stores_watched_roots_and_triggers_under_compatible_keys() {
    let root = temp_root("shape-root");
    let statefile = temp_root("shape-state").join("state.json");

    let mut roots = RootRegistry::default();
    let watched = roots.watch_path(&root).unwrap();
    let mut triggers = TriggerRegistry::default();
    triggers
        .register(
            &std::fs::canonicalize(&root).unwrap(),
            json!({"name":"build","command":["echo","ok"],"append_files":true}),
            watched.current_clock_string(),
        )
        .unwrap();

    save_statefile(&statefile, &roots, &triggers).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&statefile).unwrap()).unwrap();
    assert!(saved.get("watched").is_some());
    assert_eq!(
        saved["watched"][0]["path"],
        json!(std::fs::canonicalize(&root).unwrap())
    );
    assert_eq!(saved["watched"][0]["triggers"][0]["name"], "build");
}

#[test]
fn statefile_writes_replace_live_file_via_temp_then_rename() {
    let root = temp_root("atomic-root");
    let state_dir = temp_root("atomic-state");
    let statefile = state_dir.join("state.json");

    let mut roots = RootRegistry::default();
    roots.watch_path(&root).unwrap();
    let triggers = TriggerRegistry::default();

    save_statefile(&statefile, &roots, &triggers).unwrap();
    assert!(!state_dir.join("state.json.tmp").exists());
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&statefile).unwrap()).unwrap();
    assert!(saved.get("watched").is_some());
}

#[test]
fn restore_continues_after_invalid_root_or_trigger_entries() {
    let valid_root = temp_root("restore-valid");
    let missing_root = temp_root("restore-missing");
    std::fs::remove_dir_all(&missing_root).unwrap();
    let statefile = temp_root("restore-state").join("state.json");

    fs::create_dir_all(statefile.parent().unwrap()).unwrap();
    fs::write(
        &statefile,
        serde_json::to_vec_pretty(&json!({
            "version": "0.1",
            "watched": [
                {
                    "path": valid_root,
                    "triggers": [
                        {"name":"good","command":["echo","ok"]},
                        {"command":["echo","missing-name"]}
                    ]
                },
                {
                    "path": missing_root,
                    "triggers": []
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to restore watched root"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to restore trigger"))
    );
    assert_eq!(roots.list_roots().len(), 1);
    assert_eq!(
        triggers
            .list(&std::fs::canonicalize(valid_root).unwrap())
            .len(),
        1
    );
}

#[test]
fn restore_skips_corrupt_statefile_without_partial_restore() {
    let valid_root = temp_root("restore-malformed-valid");
    let statefile = temp_root("restore-malformed-state").join("state.json");

    fs::create_dir_all(statefile.parent().unwrap()).unwrap();
    fs::write(
        &statefile,
        serde_json::to_vec_pretty(&json!({
            "version": "0.1",
            "watched": [
                {
                    "path": valid_root,
                    "triggers": [
                        {"name":"good","command":["echo","ok"]}
                    ]
                },
                {
                    "path": 42,
                    "triggers": []
                },
                {
                    "triggers": []
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to parse statefile"))
    );
    assert_eq!(roots.list_roots(), Vec::<std::path::PathBuf>::new());
    assert!(
        triggers
            .list(&std::fs::canonicalize(valid_root).unwrap())
            .is_empty()
    );
}

#[test]
fn watch_deletion_updates_statefile_so_restart_does_not_restore_stale_root() {
    let first_root = temp_root("restart-delete-first");
    let second_root = temp_root("restart-delete-second");
    let statefile = temp_root("restart-delete-state").join("state.json");

    let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = state.handle_request(&[json!("watch"), json!(first_root.clone())], "/tmp/sock");
    let _ = state.handle_request(&[json!("watch"), json!(second_root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[json!("watch-del"), json!(first_root.clone())],
        "/tmp/sock",
    );

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(warnings.is_empty());

    let watch_list = restored.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(
        watch_list[0]["roots"],
        json!([std::fs::canonicalize(second_root).unwrap()])
    );

    let deleted_root_triggers =
        restored.handle_request(&[json!("trigger-list"), json!(first_root)], "/tmp/sock");
    assert_eq!(
        deleted_root_triggers[0]["error"],
        json!(format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {}: failed to resolve root: directory {} is not watched",
            first_root.display(),
            first_root.display()
        ))
    );
}

#[test]
fn canceled_root_updates_statefile_so_restart_does_not_restore_stale_root() {
    let root = temp_root("restart-cancel-root");
    let statefile = temp_root("restart-cancel-state").join("state.json");

    let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(state.apply_watcher_outcome_for_test(&root, WatcherOutcome::CancelRoot));

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(warnings.is_empty());

    let watch_list = restored.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));

    let deleted_root = restored.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(
        deleted_root[0]["error"],
        json!(format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {}: failed to resolve root: directory {} is not watched",
            root.display(),
            root.display()
        ))
    );
}

#[test]
fn restore_treats_corrupt_statefile_as_warning_instead_of_fatal_error() {
    let statefile = temp_root("restore-corrupt-state").join("state.json");
    fs::write(&statefile, b"{not-json\n").unwrap();

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to parse statefile"))
    );
    assert_eq!(roots.list_roots(), Vec::<std::path::PathBuf>::new());
    assert!(
        triggers
            .list(std::path::Path::new("/tmp/missing"))
            .is_empty()
    );
}

#[test]
fn restore_treats_unreadable_statefile_as_warning_instead_of_fatal_error() {
    let statefile = temp_root("restore-unreadable-state");

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("failed to read statefile"))
    );
    assert_eq!(roots.list_roots(), Vec::<std::path::PathBuf>::new());
}

#[test]
fn restore_skips_unsupported_state_version_without_restoring() {
    let root = temp_root("restore-unsupported-root");
    let statefile = temp_root("restore-unsupported-state").join("state.json");

    fs::write(
        &statefile,
        serde_json::to_vec_pretty(&json!({
            "version": "0.2",
            "watched": [{"path": root, "triggers": []}]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("unsupported statefile version '0.2'"))
    );
    assert_eq!(roots.list_roots(), Vec::<std::path::PathBuf>::new());
}

#[test]
fn corrupt_statefile_is_not_overwritten_after_protocol_mutation_or_shutdown() {
    let root = temp_root("preserve-corrupt-root");
    let statefile = temp_root("preserve-corrupt-state").join("state.json");
    let original = b"{not-json\n";
    fs::write(&statefile, original).unwrap();

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone())).unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("failed to parse statefile"))
    );

    let response = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    assert!(response[0].get("error").is_none());
    state.persist_and_sync().unwrap();

    assert_eq!(fs::read(statefile).unwrap(), original);
}

#[test]
fn unsupported_statefile_is_not_overwritten_after_protocol_mutation_or_shutdown() {
    let root = temp_root("preserve-unsupported-root");
    let statefile = temp_root("preserve-unsupported-state").join("state.json");
    let original = serde_json::to_vec_pretty(&json!({
        "version": "0.2",
        "watched": []
    }))
    .unwrap();
    fs::write(&statefile, &original).unwrap();

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone())).unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("unsupported statefile version '0.2'"))
    );

    let response = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    assert!(response[0].get("error").is_none());
    state.persist_and_sync().unwrap();

    assert_eq!(fs::read(statefile).unwrap(), original);
}

#[test]
fn partial_restore_statefile_is_not_overwritten_after_protocol_mutation() {
    let restored_root = temp_root("preserve-partial-restored-root");
    let new_root = temp_root("preserve-partial-new-root");
    let missing_root = temp_root("preserve-partial-missing-root");
    std::fs::remove_dir_all(&missing_root).unwrap();
    let statefile = temp_root("preserve-partial-state").join("state.json");
    let original = serde_json::to_vec_pretty(&json!({
        "version": "0.1",
        "watched": [
            {"path": restored_root, "triggers": []},
            {"path": missing_root, "triggers": []}
        ]
    }))
    .unwrap();
    fs::write(&statefile, &original).unwrap();

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone())).unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("failed to restore watched root"))
    );

    let response = state.handle_request(&[json!("watch"), json!(new_root)], "/tmp/sock");
    assert!(response[0].get("error").is_none());

    assert_eq!(fs::read(statefile).unwrap(), original);
}

#[test]
fn missing_statefile_is_created_after_protocol_mutation() {
    let root = temp_root("create-missing-root");
    let statefile = temp_root("create-missing-state").join("state.json");

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone())).unwrap();
    assert!(warnings.is_empty());
    assert!(!statefile.exists());

    let response = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(response[0].get("error").is_none());

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(statefile).unwrap()).unwrap();
    assert_eq!(
        saved["watched"][0]["path"],
        json!(std::fs::canonicalize(root).unwrap())
    );
}

#[test]
fn usable_same_version_statefile_is_updated_after_protocol_mutation() {
    let first_root = temp_root("update-usable-first-root");
    let second_root = temp_root("update-usable-second-root");
    let statefile = temp_root("update-usable-state").join("state.json");

    let mut initial = ProtocolState::with_statefile(Some(statefile.clone()));
    let response = initial.handle_request(&[json!("watch"), json!(first_root)], "/tmp/sock");
    assert!(response[0].get("error").is_none());

    let (mut restored, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone())).unwrap();
    assert!(warnings.is_empty());
    let response =
        restored.handle_request(&[json!("watch"), json!(second_root.clone())], "/tmp/sock");
    assert!(response[0].get("error").is_none());

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(statefile).unwrap()).unwrap();
    let canonical_second_root = std::fs::canonicalize(second_root).unwrap();
    assert!(
        saved["watched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|root| root["path"] == json!(canonical_second_root))
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_root_does_not_prevent_persisting_representable_roots_and_triggers() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let valid_root = temp_root("persist-valid-root");
    let byte_root_parent = temp_root("persist-byte-root-parent");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&byte_root_parent) {
        return;
    }
    let byte_root = byte_root_parent.join(OsStr::from_bytes(b"root\xff"));
    fs::create_dir(&byte_root).unwrap();
    let statefile = temp_root("persist-byte-root-state").join("state.json");

    let mut roots = RootRegistry::default();
    roots.watch_path(&valid_root).unwrap();
    roots.watch_path(&byte_root).unwrap();
    let mut triggers = TriggerRegistry::default();
    triggers
        .register(
            &fs::canonicalize(&valid_root).unwrap(),
            json!({"name":"build","command":["echo","ok"]}),
            "c:0:0".to_string(),
        )
        .unwrap();

    save_statefile(&statefile, &roots, &triggers).unwrap();

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(statefile).unwrap()).unwrap();
    let watched = saved["watched"].as_array().unwrap();
    assert_eq!(watched.len(), 1);
    assert_eq!(
        watched[0]["path"],
        json!(fs::canonicalize(&valid_root).unwrap())
    );
    assert_eq!(watched[0]["triggers"][0]["name"], "build");
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "watchman-server-persistence-state-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}
