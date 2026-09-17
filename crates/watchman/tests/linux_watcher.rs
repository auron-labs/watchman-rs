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
use watchman::watcher::{FileChange, FileChangeKind, LinuxWatcherEvent, WatcherOutcome};
use watchman::watcher_linux::translate_notify_event;

#[test]
fn queue_overflow_maps_to_desynced_recrawl() {
    let outcome = watchman::watcher::classify_linux_event(
        Path::new("/tmp/root"),
        LinuxWatcherEvent::QueueOverflow,
    );

    assert_eq!(
        outcome,
        WatcherOutcome::DesyncedRecrawl {
            reason: "IN_Q_OVERFLOW".to_string()
        }
    );
}

#[test]
fn root_invalidation_maps_to_cancel_root() {
    let outcome = watchman::watcher::classify_linux_event(
        Path::new("/tmp/root"),
        LinuxWatcherEvent::RootInvalidated {
            path: PathBuf::from("/tmp/root"),
        },
    );

    assert_eq!(outcome, WatcherOutcome::CancelRoot);
}

#[test]
fn normal_file_events_map_to_apply_events() {
    let root = Path::new("/tmp/root");
    let create = Event {
        kind: EventKind::Create(CreateKind::File),
        paths: vec![PathBuf::from("/tmp/root/file.txt")],
        attrs: Default::default(),
    };
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
        paths: vec![PathBuf::from("/tmp/root/file.txt")],
        attrs: Default::default(),
    };
    let delete = Event {
        kind: EventKind::Remove(RemoveKind::File),
        paths: vec![PathBuf::from("/tmp/root/file.txt")],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_notify_event(root, create).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/file.txt"),
            kind: FileChangeKind::Create,
        }])
    );
    assert_eq!(
        translate_notify_event(root, modify).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/file.txt"),
            kind: FileChangeKind::Modify,
        }])
    );
    assert_eq!(
        translate_notify_event(root, delete).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/file.txt"),
            kind: FileChangeKind::Delete,
        }])
    );
}

#[test]
fn rename_cases_map_to_deterministic_create_delete() {
    let root = Path::new("/tmp/root");
    let both = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
        paths: vec![
            PathBuf::from("/tmp/root/from.txt"),
            PathBuf::from("/tmp/root/to.txt"),
        ],
        attrs: Default::default(),
    };
    assert_eq!(
        translate_notify_event(root, both).unwrap(),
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

    let from_only = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::From)),
        paths: vec![PathBuf::from("/tmp/root/from-only.txt")],
        attrs: Default::default(),
    };
    let to_only = Event {
        kind: EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        paths: vec![PathBuf::from("/tmp/root/to-only.txt")],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_notify_event(root, from_only).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/from-only.txt"),
            kind: FileChangeKind::Delete,
        }])
    );
    assert_eq!(
        translate_notify_event(root, to_only).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/to-only.txt"),
            kind: FileChangeKind::Create,
        }])
    );
}

#[test]
fn root_escaping_paths_are_dropped() {
    let root = Path::new("/tmp/root");
    let escaping_create = Event {
        kind: EventKind::Create(CreateKind::File),
        paths: vec![PathBuf::from("/tmp/root/../evil.txt")],
        attrs: Default::default(),
    };

    assert_eq!(
        translate_notify_event(root, escaping_create).unwrap(),
        WatcherOutcome::ApplyEvents(vec![])
    );
}

#[test]
fn recrawl_outcome_marks_fresh_instance_and_keeps_recrawl_metadata() {
    let root_path = temp_path("recrawl");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(&root_path).unwrap();

    root.view().advance_tick();
    assert!(!root.is_fresh_instance());

    root.apply_watcher_outcome(WatcherOutcome::DesyncedRecrawl {
        reason: "IN_Q_OVERFLOW".to_string(),
    });

    assert!(root.is_fresh_instance());
    let recrawl = root.view().recrawl_info().unwrap();
    assert_eq!(recrawl.reason, "IN_Q_OVERFLOW");
}

#[test]
fn cancel_root_outcome_flows_through_root_lifecycle_state() {
    let root_path = temp_path("cancel");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(&root_path).unwrap();

    assert!(!root.is_canceled());
    root.apply_watcher_outcome(WatcherOutcome::CancelRoot);
    assert!(root.is_canceled());
}

#[cfg(target_os = "linux")]
#[test]
fn watched_root_reports_inotify_watcher_identity() {
    let root_path = temp_path("identity");
    fs::create_dir_all(&root_path).unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(&root_path).unwrap();

    assert_eq!(root.watcher(), "inotify");
}

fn temp_path(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "watchman-server-linux-watcher-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&base);
    base
}
