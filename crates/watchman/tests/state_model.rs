/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use watchman::view::{InMemoryView, QueryableView};
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

mod common;

#[test]
fn wait_until_ready_blocks_until_the_view_is_marked_ready() {
    let view = Arc::new(InMemoryView::new_pending(
        PathBuf::from("/tmp/test"),
        "test",
        1,
    ));
    let marked_ready = Arc::new(AtomicBool::new(false));
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    let waiter = {
        let view = Arc::clone(&view);
        let marked_ready = Arc::clone(&marked_ready);
        std::thread::spawn(move || {
            waiting_tx.send(()).unwrap();
            view.wait_until_ready();
            done_tx.send(marked_ready.load(Ordering::SeqCst)).unwrap();
        })
    };

    waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    marked_ready.store(true, Ordering::SeqCst);
    view.mark_ready();

    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "wait_until_ready returned before the view was marked ready"
    );
    waiter.join().unwrap();
}

#[test]
fn state_model_clock_is_monotonic_and_tracks_fresh_instance() {
    let view = InMemoryView::new_pending(PathBuf::from("/tmp/test"), "test", 1);
    assert!(view.current_clock_string().starts_with("c:"));
    assert!(view.current_clock_string().ends_with(":0"));
    assert!(view.is_fresh_instance());

    assert_eq!(view.advance_tick(), 1);
    assert_eq!(view.current_tick(), 1);
    assert!(view.current_clock_string().ends_with(":1"));
    assert!(!view.is_fresh_instance());
}

#[test]
fn state_model_recrawl_metadata_is_visible_through_view_contract() {
    let view = InMemoryView::new_pending(PathBuf::from("/tmp/test"), "test", 1);
    view.advance_tick();
    view.mark_recrawl("recrawl-test");

    let recrawl = view.recrawl_info().unwrap();
    assert_eq!(recrawl.reason, "recrawl-test");
    assert_eq!(recrawl.at_tick, 1);
    assert!(view.current_clock_string().ends_with(":0"));
    assert!(view.is_fresh_instance());
}

#[test]
fn recrawl_invalidates_clock_identity_cursors_and_age_out_boundary() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();

    let view = InMemoryView::new_pending(root, "test", 1);
    view.mark_ready();
    view.advance_tick();
    let old_clock_prefix = view
        .current_clock_string()
        .rsplit_once(':')
        .unwrap()
        .0
        .to_string();
    view.set_named_cursor("n:stale", 1);
    view.perform_age_out(0);

    view.mark_recrawl("new-history");

    let new_clock = view.current_clock_string();
    let new_clock_prefix = new_clock.rsplit_once(':').unwrap().0;
    assert_ne!(old_clock_prefix, new_clock_prefix);
    assert!(view.named_cursor("n:stale").is_none());
    for saved_tick in [0, 1, 99] {
        assert!(view.query_is_fresh_instance(Some(&format!("{old_clock_prefix}:{saved_tick}"))));
    }

    view.advance_tick();
    assert!(!view.query_is_fresh_instance(Some(&format!("{new_clock_prefix}:0"))));
}

#[test]
fn state_model_tracks_pending_changes_and_file_records() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    std::fs::write(root.join("hello.txt"), b"hello").unwrap();

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();

    let initial_files = view.snapshot_files();
    assert!(
        initial_files
            .iter()
            .any(|file| file.path == Path::new("hello.txt"))
    );
    assert!(view.is_settled());

    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("hello.txt"),
        kind: FileChangeKind::Modify,
    }]));

    assert_eq!(view.current_tick(), 1);
    assert!(!view.is_settled());
    assert_eq!(view.pending_changes().len(), 1);

    let changed = view
        .snapshot_files()
        .into_iter()
        .find(|file| file.path == Path::new("hello.txt"))
        .unwrap();
    assert!(changed.exists);
    assert_eq!(changed.observed_tick, 1);

    assert_eq!(view.drain_pending_changes().len(), 1);
    assert!(view.is_settled());
}

#[test]
fn state_model_touches_parent_directory_on_child_create() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/existing.txt"), b"existing").unwrap();

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();

    let initial_parent = view
        .snapshot_files()
        .into_iter()
        .find(|file| file.path == Path::new("a"))
        .unwrap();
    assert_eq!(initial_parent.observed_tick, 0);

    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("a/new.txt"),
        kind: FileChangeKind::Create,
    }]));

    let parent = view
        .snapshot_files()
        .into_iter()
        .find(|file| file.path == Path::new("a"))
        .unwrap();
    assert!(parent.exists);
    assert_eq!(parent.observed_tick, 1);

    let pending = view.pending_changes();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].path, root.join("a/new.txt"));
}

#[test]
fn state_model_materializes_descendants_when_directory_is_created() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    std::fs::write(root.join("a/b/c/f1"), b"f1").unwrap();

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();

    view.mark_recrawl("clear");
    std::fs::remove_dir_all(root.join("a")).unwrap();
    view.mark_recrawl("empty");

    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    std::fs::write(root.join("a/b/c/f1"), b"f1").unwrap();
    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("a"),
        kind: FileChangeKind::Create,
    }]));

    let files = view.snapshot_files();
    assert!(files.iter().any(|file| file.path == Path::new("a")));
    assert!(files.iter().any(|file| file.path == Path::new("a/b")));
    assert!(files.iter().any(|file| file.path == Path::new("a/b/c")));
    assert!(files.iter().any(|file| file.path == Path::new("a/b/c/f1")));
}

#[test]
fn recrawl_rebuilds_snapshot_from_disk() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    std::fs::write(root.join("before.txt"), b"before").unwrap();

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();
    assert!(
        view.snapshot_files()
            .iter()
            .any(|file| file.path == Path::new("before.txt"))
    );

    std::fs::remove_file(root.join("before.txt")).unwrap();
    std::fs::write(root.join("after.txt"), b"after").unwrap();
    view.mark_recrawl("recrawl-test");

    let files = view.snapshot_files();
    assert!(files.iter().any(|file| file.path == Path::new("after.txt")));
    assert!(
        !files
            .iter()
            .any(|file| file.path == Path::new("before.txt"))
    );
    assert!(view.current_clock_string().ends_with(":0"));
}

#[test]
fn escaped_parent_dir_paths_are_ignored_by_view_state() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();

    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("../evil.txt"),
        kind: FileChangeKind::Create,
    }]));

    assert!(
        !view
            .snapshot_files()
            .iter()
            .any(|file| file.path == Path::new("../evil.txt"))
    );
    assert!(!view.pending_changes().iter().any(|change| {
        change
            .path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    }));
}

#[test]
fn consider_age_out_does_nothing_inside_the_gc_interval() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();
    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("deleted.txt"),
        kind: FileChangeKind::Delete,
    }]));
    let has_deleted_record = || {
        view.snapshot_files()
            .iter()
            .any(|entry| entry.path == Path::new("deleted.txt"))
    };
    assert!(has_deleted_record());

    // Both a long interval and a disabled one (`0`) skip the pass.
    view.consider_age_out(0, 3600);
    view.consider_age_out(0, 0);
    assert!(has_deleted_record());

    // The record is old enough for an unthrottled pass to drop it.
    view.perform_age_out(0);
    assert!(!has_deleted_record());
}

#[test]
fn perform_age_out_prunes_deleted_records_and_stale_named_cursors() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");

    let view = InMemoryView::new_pending(root.clone(), "test", 1);
    view.mark_ready();

    view.apply_watcher_outcome(&WatcherOutcome::ApplyEvents(vec![FileChange {
        path: root.join("deleted.txt"),
        kind: FileChangeKind::Delete,
    }]));
    let deletion_tick = view.current_tick();

    view.set_named_cursor("stale", deletion_tick.saturating_sub(1));
    view.set_named_cursor("fresh", deletion_tick);

    view.perform_age_out(0);

    assert!(
        !view
            .snapshot_files()
            .iter()
            .any(|entry| entry.path == Path::new("deleted.txt"))
    );
    assert!(view.named_cursor("stale").is_none());
    assert_eq!(view.named_cursor("fresh"), Some(deletion_tick));
}

#[test]
fn recrawl_metadata_preserves_warning_text() {
    let view = InMemoryView::new_pending(PathBuf::from("/tmp/test"), "test", 1);
    view.mark_recrawl_with_warning("recrawl-test", Some("watch root warning".to_string()));

    let recrawl = view.recrawl_info().unwrap();
    assert_eq!(recrawl.reason, "recrawl-test");
    assert_eq!(recrawl.warning.as_deref(), Some("watch root warning"));
}
