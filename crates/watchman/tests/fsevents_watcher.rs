/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::fs;
use std::path::PathBuf;

use notify::event::{ModifyKind, RenameMode};
use notify::{Event, EventKind};

use watchman::root::RootRegistry;
use watchman::view::QueryableView;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};
use watchman::watcher_fsevents::translate_fsevents_notify_event;

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires the CI-created APFS case-sensitive and case-insensitive roots"]
fn native_fsevents_observes_case_rename_churn_and_recrawl() {
    use std::time::{Duration, Instant};
    use watchman::fs_detect::detect_case_sensitivity;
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
        let watched = registry.watch_path_with_watcher(&root, "fsevents").unwrap();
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
        let mut outcomes = Vec::new();
        while Instant::now() < deadline {
            outcomes.extend(watched.sync_from_backend().unwrap());
            if !outcomes.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, WatcherOutcome::ApplyEvents(changes) if !changes.is_empty())),
            "FSEvents did not report native filesystem activity for {variable}"
        );
        assert!(after.exists());
        assert_eq!(before.exists(), !expected_case_sensitive);

        // Ordinary changes above come from the host FSEvents stream. A dropped
        // stream cannot be induced reliably on a hosted runner, so translate a
        // rescan event and feed that outcome through the same attached root's
        // normal watcher application path.
        let recrawl = translate_fsevents_notify_event(&root, rescan_event()).unwrap();
        assert_eq!(recrawl, dropped_stream_outcome());
        watched.apply_watcher_outcome(recrawl);
        assert!(watched.is_fresh_instance());
        assert_eq!(
            watched.view().recrawl_info().unwrap().reason,
            DROPPED_STREAM_REASON
        );
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn fsevents_recrawl_marks_fresh_instance_and_keeps_recrawl_metadata() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(root_dir.path(), "fsevents")
        .unwrap();

    root.view().advance_tick();
    assert!(!root.is_fresh_instance());

    root.apply_watcher_outcome(WatcherOutcome::DesyncedRecrawl {
        reason: DROPPED_STREAM_REASON.to_string(),
    });

    assert!(root.is_fresh_instance());
    assert_eq!(
        root.view().recrawl_info().unwrap().reason,
        DROPPED_STREAM_REASON
    );
}

#[test]
fn file_event_outcome_flows_through_shared_apply_events_path() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();
    let root_path = root_dir.path();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(root_path, "fsevents")
        .unwrap();

    // Root paths are canonicalized at watch time (\\?\ + long names on
    // Windows), so a real watcher reports paths under the canonical root.
    let canonical_root = std::fs::canonicalize(root_path).unwrap();
    let created = canonical_root.join("created.txt");
    root.apply_watcher_outcome(WatcherOutcome::ApplyEvents(vec![FileChange {
        path: created.clone(),
        kind: FileChangeKind::Create,
    }]));

    assert!(!root.is_canceled());
    assert!(!root.is_fresh_instance());
    assert!(root.view().recrawl_info().is_none());
    assert_eq!(root.view().pending_changes().len(), 1);
    assert_eq!(root.view().snapshot_files().len(), 1);
    assert_eq!(
        root.view().snapshot_files()[0].path,
        PathBuf::from("created.txt")
    );
}

#[test]
fn watched_root_reports_fsevents_identity_when_requested() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(root_dir.path(), "fsevents")
        .unwrap();
    assert_eq!(root.watcher(), "fsevents");
}

#[test]
fn prepare_for_use_attaches_fsevents_backend_before_marking_ready() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();
    fs::write(root_dir.path().join("file.txt"), b"hello\n").unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(root_dir.path(), "fsevents")
        .unwrap();

    assert!(!root.has_backend());

    #[cfg(target_os = "macos")]
    {
        root.prepare_for_use().unwrap();

        assert!(root.has_backend());
        assert_eq!(root.backend_name().as_deref(), Some("fsevents"));
        assert_eq!(root.view().snapshot_files().len(), 1);
    }

    #[cfg(not(target_os = "macos"))]
    {
        let err = root.prepare_for_use().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(
            err.to_string(),
            "unsupported watcher backend on this platform: fsevents"
        );
        assert!(!root.has_backend());
    }
}

#[test]
fn modify_of_an_existing_path_maps_to_modify() {
    let temp_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();
    let temp_root = temp_dir.path();
    let modified_path = temp_root.join("new.txt");
    fs::write(&modified_path, b"hello\n").unwrap();
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![modified_path.clone()],
        attrs: notify::event::EventAttributes::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(temp_root, modify).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: modified_path,
            kind: FileChangeKind::Modify,
        }])
    );
}

#[test]
fn generic_modify_for_missing_path_maps_to_delete() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();
    let root = root_dir.path();
    let path = root.join("removed.txt");
    let event = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![path.clone()],
        attrs: notify::event::EventAttributes::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(root, event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path,
            kind: FileChangeKind::Delete,
        }])
    );
}

#[test]
fn unpaired_fsevents_rename_sides_classify_by_current_existence() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();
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
        translate_fsevents_notify_event(root, to_event).unwrap(),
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
        translate_fsevents_notify_event(root, from_event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: source,
            kind: FileChangeKind::Delete,
        }])
    );
}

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
