/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::fs;

use notify::event::{CreateKind, ModifyKind, RenameMode};
use notify::{Event, EventKind};

use watchman::watcher::{FileChange, FileChangeKind, WatcherKind, WatcherOutcome};

mod common;

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires the CI-created APFS case-sensitive and case-insensitive roots"]
fn native_fsevents_observes_case_rename_churn_and_recrawl() {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use watchman::root::RootRegistry;
    use watchman::root::fs_detect::detect_case_sensitivity;
    for (variable, expected_case_sensitive) in [
        ("FSEVENTS_CASE_INSENSITIVE_ROOT", false),
        ("FSEVENTS_CASE_SENSITIVE_ROOT", true),
    ] {
        let mount = std::env::var_os(variable).unwrap_or_else(|| panic!("{variable} is required"));
        let root = PathBuf::from(mount).join(format!("watchman-fsevents-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert_eq!(
            detect_case_sensitivity(&root).expect("detect APFS case sensitivity"),
            expected_case_sensitive,
            "{variable} has the wrong case-sensitivity mode"
        );

        let mut registry = RootRegistry::default();
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"fsevents"}"#).unwrap();
        let watched = registry.watch_path(&root).unwrap();
        watched.prepare_for_use().unwrap();
        assert_eq!(watched.backend_name().as_deref(), Some("fsevents"));

        let before = root.join("CaseProbe");
        let after = root.join("caseprobe");
        fs::write(&before, b"before").unwrap();
        fs::rename(&before, &after).unwrap();
        for index in 0..128 {
            fs::write(root.join(format!("churn-{index}")), b"change").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reported = false;
        while Instant::now() < deadline {
            watched.sync_from_backend();
            reported = watched.take_activity().triggers_dirty;
            if reported {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            reported,
            "FSEvents did not report native filesystem activity for {variable}"
        );
        assert!(after.exists());
        assert_eq!(before.exists(), !expected_case_sensitive);

        // Ordinary changes above come from the host FSEvents stream. A dropped
        // stream cannot be induced reliably on a hosted runner, so translate a
        // rescan event and feed that outcome through the same attached root's
        // normal watcher application path.
        let recrawl = WatcherKind::Fsevents.translate(&root, rescan_event());
        assert_eq!(recrawl, dropped_stream_outcome());
        watched.apply_watcher_outcome(recrawl);
        assert!(watched.view().is_fresh_instance());
        assert_eq!(
            watched.view().recrawl_info().unwrap().reason,
            DROPPED_STREAM_REASON
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn prepare_for_use_attaches_fsevents_backend_before_marking_ready() {
    use watchman::root::RootRegistry;

    let root_dir = common::tempdir();
    fs::write(root_dir.path().join("file.txt"), b"hello\n").unwrap();
    fs::write(
        root_dir.path().join(".watchmanconfig"),
        r#"{"watcher":"fsevents"}"#,
    )
    .unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(root_dir.path()).unwrap();
    assert_eq!(root.watcher(), "fsevents");
    assert!(!root.has_backend());

    root.prepare_for_use().unwrap();

    assert!(root.has_backend());
    assert_eq!(root.backend_name().as_deref(), Some("fsevents"));
    assert_eq!(root.view().snapshot_files().len(), 2);
}

#[test]
fn modify_of_an_existing_path_maps_to_modify() {
    let temp_dir = common::tempdir();
    let temp_root = temp_dir.path();
    let modified_path = temp_root.join("new.txt");
    fs::write(&modified_path, b"hello\n").unwrap();
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![modified_path.clone()],
        attrs: notify::event::EventAttributes::default(),
    };

    assert_eq!(
        WatcherKind::Fsevents.translate(temp_root, modify),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: modified_path,
            kind: FileChangeKind::Modify,
        }])
    );
}

#[test]
fn create_or_modify_for_missing_path_maps_to_delete() {
    let root_dir = common::tempdir();
    let root = root_dir.path();
    let path = root.join("removed.txt");
    for kind in [
        EventKind::Create(CreateKind::File),
        EventKind::Modify(ModifyKind::Any),
    ] {
        let event = Event {
            kind,
            paths: vec![path.clone()],
            attrs: notify::event::EventAttributes::default(),
        };

        assert_eq!(
            WatcherKind::Fsevents.translate(root, event),
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: path.clone(),
                kind: FileChangeKind::Delete,
            }]),
            "{kind:?}"
        );
    }
}

#[test]
fn unpaired_fsevents_rename_sides_classify_by_current_existence() {
    let root_dir = common::tempdir();
    let root = root_dir.path();
    let destination = root.join("to.txt");
    fs::write(&destination, b"moved").unwrap();
    let source = root.join("from.txt");

    let to_event = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        paths: vec![destination.clone()],
        attrs: notify::event::EventAttributes::default(),
    };
    assert_eq!(
        WatcherKind::Fsevents.translate(root, to_event),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: destination,
            kind: FileChangeKind::Create,
        }])
    );

    let from_event = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        paths: vec![source.clone()],
        attrs: notify::event::EventAttributes::default(),
    };
    assert_eq!(
        WatcherKind::Fsevents.translate(root, from_event),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: source,
            kind: FileChangeKind::Delete,
        }])
    );
}

#[cfg(target_os = "macos")]
const DROPPED_STREAM_REASON: &str = "FSEvents dropped stream";

#[cfg(target_os = "macos")]
fn rescan_event() -> Event {
    let mut attrs = notify::event::EventAttributes::new();
    attrs.set_flag(notify::event::Flag::Rescan);
    Event {
        kind: EventKind::Other,
        paths: vec![],
        attrs,
    }
}

#[cfg(target_os = "macos")]
fn dropped_stream_outcome() -> WatcherOutcome {
    WatcherOutcome::DesyncedRecrawl {
        reason: DROPPED_STREAM_REASON.to_string(),
    }
}
