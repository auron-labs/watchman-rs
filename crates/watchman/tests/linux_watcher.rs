/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use watchman::root::RootRegistry;
use watchman::view::QueryableView;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};
use watchman::watcher_fsevents::translate_fsevents_notify_event;
use watchman::watcher_linux::translate_notify_event;

type Translate = fn(&Path, Event) -> std::io::Result<WatcherOutcome>;

/// The inotify and FSEvents translators share `watcher::translate_event`; each
/// case lists the outcome both must produce for the same notify event.
fn shared_translations() -> Vec<(&'static str, Event, WatcherOutcome)> {
    let apply = |changes: Vec<(&str, FileChangeKind)>| {
        WatcherOutcome::ApplyEvents(
            changes
                .into_iter()
                .map(|(path, kind)| FileChange {
                    path: PathBuf::from(path),
                    kind,
                })
                .collect(),
        )
    };
    let event = |kind, paths: &[&str]| Event {
        kind,
        paths: paths.iter().map(PathBuf::from).collect(),
        attrs: notify::event::EventAttributes::default(),
    };
    vec![
        (
            "create",
            event(EventKind::Create(CreateKind::File), &["/tmp/root/file.txt"]),
            apply(vec![("/tmp/root/file.txt", FileChangeKind::Create)]),
        ),
        (
            "delete",
            event(EventKind::Remove(RemoveKind::File), &["/tmp/root/file.txt"]),
            apply(vec![("/tmp/root/file.txt", FileChangeKind::Delete)]),
        ),
        (
            "paired rename",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/tmp/root/from.txt", "/tmp/root/to.txt"],
            ),
            apply(vec![
                ("/tmp/root/from.txt", FileChangeKind::Delete),
                ("/tmp/root/to.txt", FileChangeKind::Create),
            ]),
        ),
        (
            "rename source only",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
                &["/tmp/root/from-only.txt"],
            ),
            apply(vec![("/tmp/root/from-only.txt", FileChangeKind::Delete)]),
        ),
        (
            "rename destination only",
            event(
                EventKind::Modify(ModifyKind::Name(RenameMode::To)),
                &["/tmp/root/to-only.txt"],
            ),
            apply(vec![("/tmp/root/to-only.txt", FileChangeKind::Create)]),
        ),
        (
            "path escaping the root",
            event(
                EventKind::Create(CreateKind::File),
                &["/tmp/root/../evil.txt"],
            ),
            apply(vec![]),
        ),
    ]
}

#[test]
fn both_backends_translate_shared_events_identically() {
    let translators: [(&str, Translate); 2] = [
        ("inotify", translate_notify_event),
        ("fsevents", translate_fsevents_notify_event),
    ];
    for (backend, translate) in translators {
        for (case, event, expected) in shared_translations() {
            assert_eq!(
                translate(Path::new("/tmp/root"), event).unwrap(),
                expected,
                "{backend}: {case}"
            );
        }
    }
}

#[test]
fn queue_overflow_maps_to_a_desynced_recrawl_naming_the_backend_signal() {
    let mut attrs = notify::event::EventAttributes::new();
    attrs.set_flag(notify::event::Flag::Rescan);
    let overflow = || Event {
        kind: EventKind::Other,
        paths: vec![],
        attrs: attrs.clone(),
    };
    let recrawl = |reason: &str| WatcherOutcome::DesyncedRecrawl {
        reason: reason.to_string(),
    };

    assert_eq!(
        translate_notify_event(Path::new("/tmp/root"), overflow()).unwrap(),
        recrawl("IN_Q_OVERFLOW")
    );
    assert_eq!(
        translate_fsevents_notify_event(Path::new("/tmp/root"), overflow()).unwrap(),
        recrawl("FSEvents dropped stream")
    );
}

#[test]
fn inotify_content_modification_maps_to_modify() {
    let modify = Event {
        kind: EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
        paths: vec![PathBuf::from("/tmp/root/file.txt")],
        attrs: notify::event::EventAttributes::default(),
    };

    assert_eq!(
        translate_notify_event(Path::new("/tmp/root"), modify).unwrap(),
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: PathBuf::from("/tmp/root/file.txt"),
            kind: FileChangeKind::Modify,
        }])
    );
}

#[test]
fn recrawl_outcome_marks_fresh_instance_and_keeps_recrawl_metadata() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(root_dir.path()).unwrap();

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
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(root_dir.path()).unwrap();

    assert!(!root.is_canceled());
    root.apply_watcher_outcome(WatcherOutcome::CancelRoot);
    assert!(root.is_canceled());
}

#[cfg(target_os = "linux")]
#[test]
fn watched_root_reports_inotify_watcher_identity() {
    let root_dir = tempfile::Builder::new().prefix("wm-").tempdir().unwrap();

    let mut registry = RootRegistry::default();
    let root = registry.watch_path(root_dir.path()).unwrap();

    assert_eq!(root.watcher(), "inotify");
}
