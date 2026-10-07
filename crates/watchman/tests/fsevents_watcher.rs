/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};

use watchman::root::RootRegistry;
use watchman::view::QueryableView;
use watchman::watcher::{
    FileChange, FileChangeKind, FseventsEvent, WatcherOutcome, classify_fsevents_event,
};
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
        // stream cannot be induced reliably on a hosted runner, so inject its
        // documented classification and feed that production outcome through
        // the same attached root's normal watcher application path.
        let recrawl = classify_fsevents_event(&root, FseventsEvent::Dropped);
        assert_eq!(
            recrawl,
            WatcherOutcome::DesyncedRecrawl {
                reason: "UserDropped".to_string()
            }
        );
        watched.apply_watcher_outcome(recrawl);
        assert!(watched.is_fresh_instance());
        assert_eq!(watched.view().recrawl_info().unwrap().reason, "UserDropped");
        let _ = fs::remove_dir_all(root);
    }
}

#[test]
fn dropped_fsevents_map_to_desynced_recrawl() {
    let outcome = classify_fsevents_event(Path::new("/tmp/root"), FseventsEvent::Dropped);
    assert_eq!(
        outcome,
        WatcherOutcome::DesyncedRecrawl {
            reason: "UserDropped".to_string()
        }
    );
}

#[test]
fn root_change_fsevents_map_to_cancel_root() {
    let outcome = classify_fsevents_event(Path::new("/tmp/root"), FseventsEvent::RootChanged);
    assert_eq!(outcome, WatcherOutcome::CancelRoot);
}

#[test]
fn root_invalidated_fsevents_do_not_cancel_root() {
    let outcome = classify_fsevents_event(Path::new("/tmp/root"), FseventsEvent::RootInvalidated);
    assert_eq!(outcome, WatcherOutcome::ApplyEvents(vec![]));
}

#[test]
fn wrapped_fsevents_do_not_force_immediate_recrawl() {
    let outcome = classify_fsevents_event(Path::new("/tmp/root"), FseventsEvent::EventIdsWrapped);
    assert_eq!(outcome, WatcherOutcome::ApplyEvents(vec![]));
}

#[test]
fn normal_fsevents_file_events_remain_apply_events() {
    let change = FileChange {
        path: PathBuf::from("/tmp/root/file.txt"),
        kind: FileChangeKind::Modify,
    };
    let outcome = classify_fsevents_event(
        Path::new("/tmp/root"),
        FseventsEvent::FileEvent(change.clone()),
    );
    assert_eq!(outcome, WatcherOutcome::ApplyEvents(vec![change]));
}

#[test]
fn fsevents_recrawl_marks_fresh_instance_and_keeps_recrawl_metadata() {
    let root_path = temp_path("recrawl");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(&root_path, "fsevents")
        .unwrap();

    root.view().advance_tick();
    assert!(!root.is_fresh_instance());

    root.apply_watcher_outcome(WatcherOutcome::DesyncedRecrawl {
        reason: "UserDropped".to_string(),
    });

    assert!(root.is_fresh_instance());
    assert_eq!(root.view().recrawl_info().unwrap().reason, "UserDropped");
}

#[test]
fn file_event_outcome_flows_through_shared_apply_events_path() {
    let root_path = temp_path("apply-events");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(&root_path, "fsevents")
        .unwrap();

    // Root paths are canonicalized at watch time (\\?\ + long names on
    // Windows), so a real watcher reports paths under the canonical root.
    let canonical_root = std::fs::canonicalize(&root_path).unwrap();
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
fn only_root_changed_cancels_root() {
    let root_path = temp_path("cancel");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(&root_path, "fsevents")
        .unwrap();

    root.apply_watcher_outcome(classify_fsevents_event(
        root_path.as_path(),
        FseventsEvent::RootInvalidated,
    ));
    assert!(!root.is_canceled());

    root.apply_watcher_outcome(classify_fsevents_event(
        root_path.as_path(),
        FseventsEvent::RootChanged,
    ));
    assert!(root.is_canceled());
}

#[test]
fn watched_root_reports_fsevents_identity_when_requested() {
    let root_path = temp_path("identity");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(&root_path, "fsevents")
        .unwrap();
    assert_eq!(root.watcher(), "fsevents");
}

#[test]
fn prepare_for_use_attaches_fsevents_backend_before_marking_ready() {
    let root_path = temp_path("prepare");
    fs::create_dir_all(&root_path).unwrap();
    fs::write(root_path.join("file.txt"), b"hello\n").unwrap();

    let mut registry = RootRegistry::default();
    let root = registry
        .watch_path_with_watcher(&root_path, "fsevents")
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
fn notify_create_modify_delete_translate_into_file_changes() {
    let root = Path::new("/tmp/root");
    let temp_root = temp_path("notify-create-modify-delete");
    fs::create_dir_all(&temp_root).unwrap();
    let modified_path = temp_root.join("new.txt");
    fs::write(&modified_path, b"hello\n").unwrap();
    let create = Event {
        kind: EventKind::Create(CreateKind::File),
        paths: vec![PathBuf::from("/tmp/root/new.txt")],
        attrs: Default::default(),
    };
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![modified_path.clone()],
        attrs: Default::default(),
    };
    let delete = Event {
        kind: EventKind::Remove(RemoveKind::File),
        paths: vec![PathBuf::from("/tmp/root/new.txt")],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(root, create).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/new.txt"),
            kind: FileChangeKind::Create,
        }])
    );
    assert_eq!(
        translate_fsevents_notify_event(&temp_root, modify).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: modified_path,
            kind: FileChangeKind::Modify,
        }])
    );
    assert_eq!(
        translate_fsevents_notify_event(root, delete).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/new.txt"),
            kind: FileChangeKind::Delete,
        }])
    );

    let _ = fs::remove_dir_all(temp_root);
}

#[test]
fn generic_modify_for_missing_path_maps_to_delete() {
    let root = temp_path("generic-modify-missing");
    fs::create_dir_all(&root).unwrap();
    let path = root.join("removed.txt");
    let event = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![path.clone()],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(&root, event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path,
            kind: FileChangeKind::Delete,
        }])
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn notify_rename_and_rescan_map_to_expected_outcomes() {
    let root = Path::new("/tmp/root");
    let rename = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
        paths: vec![
            PathBuf::from("/tmp/root/from.txt"),
            PathBuf::from("/tmp/root/to.txt"),
        ],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(root, rename).unwrap(),
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: PathBuf::from("/tmp/root/from.txt"),
                kind: FileChangeKind::Delete,
            },
            FileChange {
                path: PathBuf::from("/tmp/root/to.txt"),
                kind: FileChangeKind::Create,
            },
        ])
    );

    let mut attrs = notify::event::EventAttributes::new();
    attrs.set_flag(notify::event::Flag::Rescan);
    let rescan = Event {
        kind: EventKind::Other,
        paths: vec![],
        attrs,
    };

    assert_eq!(
        translate_fsevents_notify_event(root, rescan).unwrap(),
        WatcherOutcome::DesyncedRecrawl {
            reason: "FSEvents dropped stream".to_string(),
        }
    );
}

#[test]
fn unpaired_fsevents_rename_sides_classify_by_current_existence() {
    let root = temp_path("unpaired-rename");
    fs::create_dir_all(&root).unwrap();
    let destination = root.join("to.txt");
    fs::write(&destination, b"moved").unwrap();
    let source = root.join("from.txt");

    let to_event = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        paths: vec![destination.clone()],
        attrs: Default::default(),
    };
    assert_eq!(
        translate_fsevents_notify_event(&root, to_event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: destination,
            kind: FileChangeKind::Create,
        }])
    );

    let from_event = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        paths: vec![source.clone()],
        attrs: Default::default(),
    };
    assert_eq!(
        translate_fsevents_notify_event(&root, from_event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: source,
            kind: FileChangeKind::Delete,
        }])
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn root_escaping_paths_are_filtered_from_notify_translation() {
    let root = Path::new("/tmp/root");
    let event = Event {
        kind: EventKind::Modify(ModifyKind::Any),
        paths: vec![PathBuf::from("/tmp/root/../evil.txt")],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_fsevents_notify_event(root, event).unwrap(),
        WatcherOutcome::ApplyEvents(vec![])
    );
}

fn temp_path(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "watchman-server-fsevents-watcher-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&base);
    base
}
