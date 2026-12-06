/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::fs;

use serde_json::json;
use watchman::persistence::{restore_statefile, save_statefile};
use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
use watchman::trigger::TriggerRegistry;
use watchman::watcher::WatcherOutcome;

mod common;

#[test]
fn statefile_stores_watched_roots_and_triggers_under_compatible_keys() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let statefile = common::subdir(&dir, "state").join("state.json");

    let mut roots = RootRegistry::default();
    roots.watch_path(&root).unwrap();
    let mut triggers = TriggerRegistry::default();
    triggers
        .register(
            &std::fs::canonicalize(&root).unwrap(),
            json!({"name":"build","command":["echo","ok"],"append_files":true}),
        )
        .unwrap();

    save_statefile(&statefile, &roots, &triggers).unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&statefile).unwrap()).unwrap();
    assert_eq!(saved["watched"][0]["triggers"][0]["name"], "build");
}

#[test]
fn restore_skips_a_trigger_rejected_by_validation_without_disabling_persistence() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let statefile = common::subdir(&dir, "state").join("state.json");
    fs::write(
        &statefile,
        serde_json::to_vec(&json!({
            "version": "0.1",
            "watched": [{
                "path": root,
                "triggers": [
                    {"name":"bad-chdir","command":["echo"],"chdir":7},
                    {"name":"bad-max","command":["echo"],"max_files_stdin":"5"},
                    {"name":"good","command":["echo"]}
                ]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let mut roots = RootRegistry::default();
    let mut triggers = TriggerRegistry::default();
    let report = restore_statefile(&statefile, &mut roots, &mut triggers).unwrap();

    assert!(report.can_persist);
    assert_eq!(report.warnings.len(), 2, "{:?}", report.warnings);
    assert!(report.warnings[0].contains("bad-chdir"));
    assert!(report.warnings[0].contains("chdir must be a string"));
    assert!(report.warnings[1].contains("bad-max"));
    assert!(report.warnings[1].contains("max_files_stdin must be an integer"));
    let listed = triggers.list(&fs::canonicalize(root).unwrap());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["name"], "good");
}

#[test]
fn restore_continues_after_invalid_root_or_trigger_entries() {
    let dir = common::tempdir();
    let valid_root = common::subdir(&dir, "valid-root");
    let missing_root = dir.path().join("missing-root");
    let statefile = common::subdir(&dir, "state").join("state.json");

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
    assert!(report.can_persist, "a skipped root does not stop saving");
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
    let dir = common::tempdir();
    let valid_root = common::subdir(&dir, "valid-root");
    let statefile = common::subdir(&dir, "state").join("state.json");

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
    assert_eq!(
        triggers.list(&std::fs::canonicalize(valid_root).unwrap()),
        [] as [serde_json::Value; 0]
    );
}

#[test]
fn removed_or_canceled_root_is_not_restored_from_the_statefile() {
    for cancel in [false, true] {
        let name = if cancel { "cancel" } else { "watch-del" };
        let dir = common::tempdir();
        let kept_root = common::subdir(&dir, "kept-root");
        let removed_root = common::subdir(&dir, "removed-root");
        let statefile = common::subdir(&dir, "state").join("state.json");

        let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
        state.handle_request(&[json!("watch"), json!(kept_root)]);
        state.handle_request(&[json!("watch"), json!(removed_root)]);
        if cancel {
            assert!(state.apply_watcher_outcome(&removed_root, WatcherOutcome::CancelRoot));
        } else {
            let response = state.handle_request(&[json!("watch-del"), json!(removed_root)]);
            assert!(response[0].get("error").is_none(), "{}", response[0]);
        }

        let (mut restored, warnings) =
            ProtocolState::restore_from_statefile(Some(statefile), "/tmp/sock").unwrap();
        assert_eq!(warnings, [] as [String; 0], "{name}");

        let watch_list = restored.handle_request(&[json!("watch-list")]);
        assert_eq!(
            watch_list[0]["roots"],
            json!([fs::canonicalize(kept_root).unwrap()]),
            "{name}"
        );
        let triggers = restored.handle_request(&[json!("trigger-list"), json!(removed_root)]);
        let error = triggers[0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("is not watched"), "{name}: {}", triggers[0]);
    }
}

#[test]
fn restore_treats_unreadable_statefile_as_warning_instead_of_fatal_error() {
    // A directory in place of the statefile cannot be read as a file.
    let dir = common::tempdir();
    let statefile = common::subdir(&dir, "state-is-a-directory");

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
fn unusable_statefile_is_never_overwritten() {
    let dir = common::tempdir();
    let restored_root = common::subdir(&dir, "restored-root");
    let new_root = common::subdir(&dir, "new-root");

    let cases = [
        (
            "corrupt",
            b"{not-json\n".to_vec(),
            "failed to parse statefile",
            0,
        ),
        (
            "unsupported",
            serde_json::to_vec_pretty(&json!({
                "version": "0.2",
                "watched": [{"path": restored_root, "triggers": []}]
            }))
            .unwrap(),
            "unsupported statefile version '0.2'",
            0,
        ),
    ];

    for (name, original, expected_warning, restored_roots) in cases {
        let statefile = common::subdir(&dir, name).join("state.json");
        fs::write(&statefile, &original).unwrap();

        let (mut state, warnings) =
            ProtocolState::restore_from_statefile(Some(statefile.clone()), "/tmp/sock").unwrap();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains(expected_warning)),
            "{name}: unexpected warnings {warnings:?}"
        );

        let watch_list = state.handle_request(&[json!("watch-list")]);
        assert_eq!(
            watch_list[0]["roots"].as_array().unwrap().len(),
            restored_roots,
            "{name}"
        );

        let response = state.handle_request(&[json!("watch"), json!(new_root)]);
        assert!(response[0].get("error").is_none(), "{name}");
        state.persist_state().unwrap();

        assert_eq!(fs::read(statefile).unwrap(), original, "{name}");
    }
}

#[test]
fn missing_statefile_is_created_after_protocol_mutation() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let statefile = common::subdir(&dir, "state").join("state.json");

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone()), "/tmp/sock").unwrap();
    assert_eq!(warnings, [] as [std::string::String; 0]);
    assert!(!statefile.exists());

    let response = state.handle_request(&[json!("watch"), json!(root.clone())]);
    assert!(response[0].get("error").is_none());

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(statefile).unwrap()).unwrap();
    assert_eq!(
        saved["watched"][0]["path"],
        json!(std::fs::canonicalize(root).unwrap())
    );
}

#[test]
fn usable_same_version_statefile_is_updated_after_protocol_mutation() {
    let dir = common::tempdir();
    let first_root = common::subdir(&dir, "first-root");
    let second_root = common::subdir(&dir, "second-root");
    let statefile = common::subdir(&dir, "state").join("state.json");

    let mut initial = ProtocolState::with_statefile(Some(statefile.clone()));
    let response = initial.handle_request(&[json!("watch"), json!(first_root)]);
    assert!(response[0].get("error").is_none());

    let (mut restored, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone()), "/tmp/sock").unwrap();
    assert_eq!(warnings, [] as [std::string::String; 0]);
    let response = restored.handle_request(&[json!("watch"), json!(second_root.clone())]);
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

// APFS rejects non-UTF-8 path components, so the scenario only exists elsewhere.
#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn non_utf8_root_does_not_prevent_persisting_representable_roots_and_triggers() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = common::tempdir();
    let valid_root = common::subdir(&dir, "valid-root");
    let byte_root_parent = common::subdir(&dir, "byte-root-parent");
    let byte_root = byte_root_parent.join(OsStr::from_bytes(b"root\xff"));
    fs::create_dir(&byte_root).unwrap();
    let statefile = common::subdir(&dir, "state").join("state.json");

    let mut roots = RootRegistry::default();
    roots.watch_path(&valid_root).unwrap();
    roots.watch_path(&byte_root).unwrap();
    let mut triggers = TriggerRegistry::default();
    triggers
        .register(
            &fs::canonicalize(&valid_root).unwrap(),
            json!({"name":"build","command":["echo","ok"]}),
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

#[test]
fn unrestorable_root_is_dropped_at_the_next_save() {
    let dir = common::tempdir();
    let restored_root = common::subdir(&dir, "restored-root");
    let new_root = common::subdir(&dir, "new-root");
    let missing_root = dir.path().join("missing-root");
    let statefile = common::subdir(&dir, "state").join("state.json");
    fs::write(
        &statefile,
        serde_json::to_vec_pretty(&json!({
            "version": "0.1",
            "watched": [
                {"path": restored_root, "triggers": []},
                {"path": missing_root, "triggers": []}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let (mut state, warnings) =
        ProtocolState::restore_from_statefile(Some(statefile.clone()), "/tmp/sock").unwrap();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("failed to restore watched root")),
        "{warnings:?}"
    );

    let response = state.handle_request(&[json!("watch"), json!(new_root)]);
    assert!(response[0].get("error").is_none(), "{response:?}");

    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&statefile).unwrap()).unwrap();
    let mut saved_roots: Vec<_> = saved["watched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| std::path::PathBuf::from(root["path"].as_str().unwrap()))
        .collect();
    saved_roots.sort();
    let mut expected = vec![
        fs::canonicalize(&restored_root).unwrap(),
        fs::canonicalize(&new_root).unwrap(),
    ];
    expected.sort();
    assert_eq!(saved_roots, expected);
}
