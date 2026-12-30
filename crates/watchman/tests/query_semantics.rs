/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use serde_json::{Value, json};
use std::path::Path;
use watchman::protocol::ProtocolState;
use watchman::subscription::SessionHandle;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

mod common;

#[cfg(unix)]
use common::rendered_path;
use common::{CLOCK_SYNC_TIMEOUT_MS, temp_root};

/// `sha1sum` of the file contents the hashing tests write.
#[cfg(unix)]
const SHA1_ONE: &str = "c7059bb19433cc3cabaa6236c83d56668a843dd2";
#[cfg(unix)]
const SHA1_UPDATED_CONTENTS: &str = "44c786af24390071baae1a6d42350287f754817d";

fn watching(root: &Path) -> ProtocolState {
    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root)]);
    state
}

fn query(state: &mut ProtocolState, root: &Path, query: Value) -> Value {
    state
        .handle_request(&[json!("query"), json!(root), query])
        .swap_remove(0)
}

/// A clock taken after a real sync: FSEvents can deliver events for files
/// written just before the watch began, which would otherwise land after it.
fn clock(state: &mut ProtocolState, root: &Path) -> String {
    let response = state.handle_request(&[
        json!("clock"),
        json!(root),
        json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
    ]);
    response[0]["clock"].as_str().unwrap().to_string()
}

fn apply<P: AsRef<Path>>(
    state: &mut ProtocolState,
    root: &Path,
    changes: impl IntoIterator<Item = (P, FileChangeKind)>,
) {
    let changes = changes
        .into_iter()
        .map(|(path, kind)| FileChange {
            path: path.as_ref().to_path_buf(),
            kind,
        })
        .collect();
    assert!(state.apply_watcher_outcome(root, WatcherOutcome::ApplyEvents(changes)));
}

/// Names of the file entries in a `files` result array, with directory
/// entries dropped. On Windows NTFS a content write to a child file bumps the
/// parent directory's mtime, so a `since` result can contain directory
/// entries a Unix run would never produce; the tests only assert the files.
fn file_names(files: &Value, root: &Path) -> Vec<String> {
    files
        .as_array()
        .expect("files must be an array")
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .filter(|name| !root.join(name).is_dir())
        .collect()
}

#[test]
fn query_without_since_returns_initial_file_index() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    let response = query(&mut state, &root, json!({"fields": ["name"]}));

    assert_eq!(response["is_fresh_instance"], true);
    assert_eq!(response["files"], json!(["tracked.txt"]));
    assert!(response["clock"].as_str().unwrap().starts_with("c:"));
}

#[test]
fn clock_sync_timeout_semantics_match_cpp_contract() {
    let (_root_dir, root) = temp_root();
    let mut state = watching(&root);
    let mut clock_with = |options: Option<Value>| {
        let mut request = vec![json!("clock"), json!(root)];
        request.extend(options);
        state.handle_request(&request).swap_remove(0)
    };

    let bad = clock_with(Some(json!({"sync_timeout": "bad"})));
    assert!(bad["error"].as_str().unwrap().contains("sync_timeout"));

    let unsynced = clock_with(None)["clock"].clone();
    assert_eq!(clock_with(None)["clock"], unsynced);
    assert_eq!(
        clock_with(Some(json!({"sync_timeout": 0})))["clock"],
        unsynced
    );

    let synced_options = json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS});
    let synced = clock_with(Some(synced_options.clone()))["clock"].clone();
    assert_ne!(synced, unsynced);
    assert_ne!(clock_with(Some(synced_options))["clock"], synced);
}

#[test]
fn query_response_omits_internal_cookie_debug_payload() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    for options in [json!({}), json!({"sync_timeout": 0})] {
        let mut request = json!({"fields": ["name"]});
        request
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        let response = query(&mut state, &root, request);
        assert_eq!(response["files"], json!(["tracked.txt"]), "{response}");
        assert!(response.get("debug").is_none(), "{response}");
    }
}

#[test]
fn exists_term_excludes_deleted_files() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("kept.txt"), b"before").unwrap();
    std::fs::write(root.join("gone.txt"), b"before").unwrap();
    let mut state = watching(&root);
    let since = clock(&mut state, &root);

    std::fs::write(root.join("kept.txt"), b"after").unwrap();
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("kept.txt"), FileChangeKind::Modify),
            (root.join("gone.txt"), FileChangeKind::Delete),
        ],
    );

    let everything = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since}),
    );
    assert_eq!(everything["files"], json!(["gone.txt", "kept.txt"]));
    let existing = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since, "expression": "exists"}),
    );
    assert_eq!(existing["files"], json!(["kept.txt"]));
}

#[test]
fn query_wildmatch_multislash_only_applies_to_match_term() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("foo/bar")).unwrap();
    std::fs::write(root.join("foo/bar/baz.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    let match_response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["match", "foo////bar//baz.txt", "wholename"]
        }),
    );
    assert_eq!(match_response["files"], json!(["foo/bar/baz.txt"]));

    let glob_response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "glob": ["foo////bar//baz.txt"]
        }),
    );
    assert_eq!(glob_response["files"], json!([]));
}

#[test]
fn query_since_tick_returns_changed_files_and_requested_metadata() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = watching(&root);

    let clock = clock(&mut state, &root);

    apply(
        &mut state,
        &root,
        [(root.join("after.txt"), FileChangeKind::Create)],
    );

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "exists", "cclock", "oclock"],
            "since": clock,
            "sync_timeout": 0
        }),
    );

    assert_eq!(response["is_fresh_instance"], false);
    let files = response["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], json!("after.txt"));
    assert_eq!(files[0]["exists"], json!(true));
    assert!(files[0]["cclock"].as_str().unwrap().starts_with("c:"));
    assert!(files[0]["oclock"].as_str().unwrap().starts_with("c:"));
}

#[test]
fn creating_a_file_reports_its_parent_directory_as_changed() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/existing.txt"), b"existing").unwrap();
    let mut state = watching(&root);
    let since = clock(&mut state, &root);

    std::fs::write(root.join("a/new.txt"), b"new").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("a/new.txt"), FileChangeKind::Create)],
    );

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since}),
    );
    assert_eq!(response["files"], json!(["a", "a/new.txt"]));
}

#[test]
fn creating_a_directory_reports_its_existing_descendants() {
    let (_root_dir, root) = temp_root();
    let mut state = watching(&root);
    let since = clock(&mut state, &root);

    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    std::fs::write(root.join("a/b/c/f1"), b"f1").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("a"), FileChangeKind::Create)],
    );

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since}),
    );
    assert_eq!(response["files"], json!(["a", "a/b", "a/b/c", "a/b/c/f1"]));
}

#[test]
fn watcher_events_outside_the_root_are_ignored() {
    let (_root_dir, root) = temp_root();
    let mut state = watching(&root);
    let since = clock(&mut state, &root);

    apply(
        &mut state,
        &root,
        [(root.join("../evil.txt"), FileChangeKind::Create)],
    );

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since}),
    );
    assert_eq!(response["files"], json!([]));
}

#[test]
fn query_deleted_files_retain_metadata_for_downstream_consumers() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("one.test.js"), b"initial").unwrap();
    std::fs::write(root.join("cold.test.js"), b"initial crawl only").unwrap();
    let mut state = watching(&root);

    // Cover both initial crawl metadata and metadata refreshed by notifications.
    std::fs::write(root.join("one.test.js"), b"modified contents").unwrap();
    std::fs::write(root.join("two.test.js"), b"created").unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("one.test.js"), FileChangeKind::Modify),
            (root.join("two.test.js"), FileChangeKind::Create),
        ],
    );
    let fields = json!([
        "name", "exists", "type", "mode", "mtime", "mtime_ms", "size"
    ]);
    let before = query(
        &mut state,
        &root,
        json!({"fields": fields, "sync_timeout": 0}),
    );
    std::fs::rename(root.join("one.test.js"), root.join("renamed.test.js")).unwrap();
    std::fs::remove_file(root.join("two.test.js")).unwrap();
    std::fs::remove_file(root.join("cold.test.js")).unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("one.test.js"), FileChangeKind::Delete),
            (root.join("renamed.test.js"), FileChangeKind::Create),
            (root.join("two.test.js"), FileChangeKind::Delete),
            (root.join("cold.test.js"), FileChangeKind::Delete),
        ],
    );
    for expression in [
        json!("true"),
        json!(["allof", ["type", "f"], ["suffix", ["js"]]]),
    ] {
        let after = query(
            &mut state,
            &root,
            json!({
                "fields": fields, "since": before["clock"],
                "expression": expression, "sync_timeout": 0,
            }),
        );
        assert_eq!(after["is_fresh_instance"], false);
        let files = after["files"].as_array().unwrap();
        assert_eq!(files.len(), 4, "{after:?}");
        for original in before["files"].as_array().unwrap() {
            let mut expected = original.clone();
            expected["exists"] = json!(false);
            assert!(
                files.contains(&expected),
                "missing deletion {expected}: {files:?}"
            );
        }
    }
}

#[test]
fn query_since_timestamp_is_inclusive_and_not_fresh() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();
    let mut state = watching(&root);

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed();

    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("tracked.txt"), FileChangeKind::Modify)],
    );

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "new"],
            "since": timestamp,
        }),
    );

    assert_eq!(response["is_fresh_instance"], json!(false));
    assert_eq!(
        response["files"],
        json!([{"name": "tracked.txt", "new": false}])
    );
}

/// Recrawls a watched root after a clock was taken, then returns the `since`
/// result for that clock.
fn since_result_after_recrawl(root: &Path) -> Value {
    std::fs::write(root.join("111"), b"one\n").unwrap();
    let mut state = watching(root);
    let initial = query(&mut state, root, json!({"fields": ["name"]}));

    std::fs::remove_file(root.join("111")).unwrap();
    state.handle_request(&[json!("debug-recrawl"), json!(root)]);
    std::fs::write(root.join("222"), b"two\n").unwrap();
    apply(
        &mut state,
        root,
        [
            (root.join("111"), FileChangeKind::Delete),
            (root.join("222"), FileChangeKind::Create),
        ],
    );

    query(
        &mut state,
        root,
        json!({"since": initial["clock"], "fields": ["name"]}),
    )
}

#[test]
fn query_since_after_debug_recrawl_surfaces_warning_unless_suppressed() {
    let (_root_dir, root) = temp_root();
    let response = since_result_after_recrawl(&root);
    assert_eq!(response["is_fresh_instance"], json!(true));
    assert_eq!(response["files"], json!(["222"]));
    assert!(
        response["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("Recrawled this watch"),
        "{response}"
    );

    let (_suppressed_dir, suppressed) = temp_root();
    std::fs::write(
        suppressed.join(".watchmanconfig"),
        br#"{"suppress_recrawl_warnings": true}"#,
    )
    .unwrap();
    let response = since_result_after_recrawl(&suppressed);
    assert_eq!(response["is_fresh_instance"], json!(true));
    assert_eq!(response["files"], json!([".watchmanconfig", "222"]));
    assert!(response.get("warning").is_none(), "{response}");
}

#[test]
fn stale_clocks_rebuild_an_empty_fresh_tree_after_recrawl() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    let initial = query(&mut state, &root, json!({"fields": ["name"]}));
    let clock = initial["clock"].as_str().unwrap().to_string();
    let prefix = clock.rsplit_once(':').unwrap().0;

    std::fs::remove_file(root.join("tracked.txt")).unwrap();
    let _ = state.handle_request(&[json!("debug-recrawl"), json!(root.clone())]);

    for saved_tick in [0, 1, 99] {
        let response = query(
            &mut state,
            &root,
            json!({
                "fields": ["name"],
                "since": format!("{prefix}:{saved_tick}"),
                "empty_on_fresh_instance": true,
            }),
        );
        assert_eq!(response["is_fresh_instance"], json!(true));
        assert_eq!(response["files"], json!([]));
    }
}

#[test]
fn query_since_named_cursor_persists_and_advances() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = watching(&root);
    let named = json!({"fields": ["name", "new"], "since": "n:test"});

    let first = query(&mut state, &root, named.clone());
    assert_eq!(first["is_fresh_instance"], true);
    assert_eq!(first["files"], json!([{"name": "before.txt", "new": true}]));

    apply(
        &mut state,
        &root,
        [(root.join("after.txt"), FileChangeKind::Create)],
    );

    let second = query(&mut state, &root, named.clone());
    assert_eq!(second["is_fresh_instance"], false);
    assert_eq!(second["files"], json!([{"name": "after.txt", "new": true}]));

    let third = query(&mut state, &root, named);
    assert_eq!(third["is_fresh_instance"], false);
    assert_eq!(third["files"], json!([]));
}

#[test]
fn named_cursors_are_shared_across_client_sessions() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let first_session = SessionHandle::new();
    let second_session = SessionHandle::new();
    for session in [&first_session, &second_session] {
        let _ = state.handle_request_for_session(session, &[json!("watch"), json!(root.clone())]);
    }

    let first = state.handle_request_for_session(
        &first_session,
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "since": "n:shared"}),
        ],
    );
    assert_eq!(first[0]["is_fresh_instance"], json!(true));

    std::fs::write(root.join("after.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("after.txt"), FileChangeKind::Create)],
    );

    let second = state.handle_request_for_session(
        &second_session,
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "since": "n:shared"}),
        ],
    );
    assert_eq!(second[0]["is_fresh_instance"], json!(false));
    assert_eq!(second[0]["files"], json!(["after.txt"]));

    let third = state.handle_request_for_session(
        &first_session,
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": "n:shared"}),
        ],
    );
    assert_eq!(third[0]["is_fresh_instance"], json!(false));
    assert_eq!(third[0]["files"], json!([]));
}

#[test]
fn watch_removal_and_readd_makes_previous_clock_fresh() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = watching(&root);

    let initial = query(&mut state, &root, json!({"fields": ["name"]}));
    let old_clock = initial["clock"].as_str().unwrap().to_string();

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())]);
    assert_eq!(deleted[0]["watch-del"], json!(true));
    std::fs::remove_file(root.join("before.txt")).unwrap();
    std::fs::write(root.join("after.txt"), b"after").unwrap();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())]);

    let recovered = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": old_clock}),
    );
    assert_eq!(recovered["is_fresh_instance"], json!(true));
    assert_eq!(recovered["files"], json!(["after.txt"]));
}

#[test]
fn age_out_prunes_deleted_records_and_stale_cursors_and_preserves_suffix_queries() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/file.txt"), b"tracked").unwrap();
    std::fs::write(root.join("b.txt"), b"tracked").unwrap();

    let mut state = watching(&root);

    let initial = query(&mut state, &root, json!({"fields": ["name", "exists"]}));
    assert_eq!(initial["is_fresh_instance"], json!(true));
    let clock = initial["clock"].as_str().unwrap().to_string();
    query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": "n:stale"}),
    );

    std::fs::remove_file(root.join("a/file.txt")).unwrap();
    std::fs::remove_dir(root.join("a")).unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("a/file.txt"), FileChangeKind::Delete),
            (root.join("a"), FileChangeKind::Delete),
        ],
    );

    let since_clock = json!({"fields": ["name", "exists"], "since": clock});
    let before_prune = query(&mut state, &root, since_clock.clone());
    assert_eq!(before_prune["is_fresh_instance"], json!(false));

    let ageout = state.handle_request(&[json!("debug-ageout"), json!(root), json!(0)]);
    assert_eq!(ageout[0]["ageout"], json!(true));

    let after_prune = query(&mut state, &root, since_clock);
    assert_eq!(after_prune["is_fresh_instance"], json!(true));
    assert_eq!(
        after_prune["files"],
        json!([{"name": "b.txt", "exists": true}])
    );
    let cursors = state.handle_request(&[json!("debug-show-cursors"), json!(root)]);
    assert!(
        cursors[0]["cursors"].get("n:stale").is_none(),
        "{}",
        cursors[0]
    );

    std::fs::write(root.join("c.txt"), b"tracked").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("c.txt"), FileChangeKind::Create)],
    );

    let suffix_after_prune = query(
        &mut state,
        &root,
        json!({"expression": ["suffix", "txt"], "fields": ["name"]}),
    );
    assert_eq!(suffix_after_prune["files"], json!(["b.txt", "c.txt"]));
}

#[test]
fn stale_generation_since_returns_full_snapshot() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": "c:999:999:999:0"}),
    );

    assert_eq!(response["is_fresh_instance"], true);
    assert_eq!(response["files"], json!(["tracked.txt"]));
}

#[test]
fn watch_project_requires_returned_watch_root_for_follow_up_query() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("root.txt"), b"root").unwrap();
    std::fs::write(root.join("nested/child.txt"), b"child").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch-project"), json!(root.join("nested"))]);
    assert_eq!(watched[0]["watch"], json!(root.clone()));
    assert_eq!(watched[0]["relative_path"], json!("nested"));

    let nested_query = state.handle_request(&[
        json!("query"),
        json!(root.join("nested")),
        json!({"fields": ["name"]}),
    ]);
    assert!(
        nested_query[0]["error"]
            .as_str()
            .unwrap()
            .contains("unable to resolve root")
    );

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "relative_root": "nested"}),
    );

    assert_eq!(response["files"], json!(["child.txt"]));
}

/// macOS volumes differ in case sensitivity, so the CI APFS mounts exercised
/// by `fsevents_watcher.rs` cover them instead.
#[cfg(not(target_os = "macos"))]
#[test]
fn query_default_case_sensitivity_follows_the_platform_filesystem() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("Hello"), b"hello").unwrap();
    std::fs::write(root.join("hello.c"), b"hello.c").unwrap();
    let mut state = watching(&root);

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "glob": ["Hello*"]}),
    );

    let expected = if cfg!(windows) {
        json!(["Hello", "hello.c"])
    } else {
        json!(["Hello"])
    };
    assert_eq!(response["files"], expected);
}

#[test]
fn query_generator_parity_validation_and_dedup_behaviors() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("includes/second")).unwrap();
    std::fs::write(root.join("foo.C"), b"c").unwrap();
    std::fs::write(root.join("includes/a.h"), b"a").unwrap();
    std::fs::write(root.join("includes/second/bar.h"), b"bar").unwrap();

    let mut state = watching(&root);

    let suffix_string = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "suffix": "c"}),
    );
    assert_eq!(suffix_string["files"], json!(["foo.C"]));

    let suffix_glob_conflict = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "suffix": ["c"], "glob": ["**/*.h"]}),
    );
    assert!(
        suffix_glob_conflict["error"]
            .as_str()
            .unwrap()
            .contains("'suffix' cannot be used together with the 'glob' generator")
    );

    let path_depth_unlimited = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": [{"path": "includes/second/bar.h", "depth": -1}],
        }),
    );
    assert_eq!(
        path_depth_unlimited["files"],
        json!(["includes/second/bar.h"])
    );

    let dedup_overlap = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
        }),
    );
    assert_eq!(
        dedup_overlap["files"],
        json!(["includes/a.h", "includes/second/bar.h"])
    );

    let path_duplicates = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": ["includes", {"path": "includes/a.h", "depth": 0}],
        }),
    );
    assert_eq!(
        path_duplicates["files"],
        json!([
            "includes/a.h",
            "includes/second",
            "includes/second/bar.h",
            "includes/a.h"
        ])
    );

    let dedup_path_duplicates = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": ["includes", {"path": "includes/a.h", "depth": 0}],
            "dedup_results": true,
        }),
    );
    assert_eq!(
        dedup_path_duplicates["files"],
        json!(["includes/a.h", "includes/second", "includes/second/bar.h"])
    );

    let empty_glob = query(&mut state, &root, json!({"fields": ["name"], "glob": []}));
    assert_eq!(empty_glob["files"], json!([]));

    let empty_path = query(&mut state, &root, json!({"fields": ["name"], "path": []}));
    assert_eq!(empty_path["files"], json!([]));

    let empty_suffix = query(&mut state, &root, json!({"fields": ["name"], "suffix": []}));
    assert_eq!(empty_suffix["files"], json!([]));

    let absolute_glob = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "glob": ["//fbandroid/*.cpp"]}),
    );
    assert!(
        absolute_glob["error"]
            .as_str()
            .unwrap()
            .contains("is an absolute path")
    );

    let bad_glob_noescape = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "glob": ["**/*.h"], "glob_noescape": 1}),
    );
    assert!(
        bad_glob_noescape["error"]
            .as_str()
            .unwrap()
            .contains("glob_noescape must be a boolean")
    );
}

#[test]
fn query_generator_parity_respects_relative_root_noescape_and_case_flags() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("includes/second")).unwrap();
    std::fs::create_dir_all(root.join("Hello")).unwrap();
    std::fs::write(root.join("includes/second/bar.h"), b"bar").unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    std::fs::write(root.join("hello.c"), b"x").unwrap();
    #[cfg(unix)]
    {
        // Windows forbids a literal '*' in filenames, so the noescape fixture
        // and its assertions are unix-only.
        std::fs::write(root.join("escape*star.h"), b"x").unwrap();
    }

    let mut state = watching(&root);

    let normalized_relative_root = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "glob": ["**/*.h"],
            "relative_root": "includes\\second",
        }),
    );
    assert_eq!(normalized_relative_root["files"], json!(["bar.h"]));

    #[cfg(unix)]
    {
        let noescape_disabled = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": false}),
        );
        assert_eq!(noescape_disabled["files"], json!(["escape*star.h"]));

        let noescape_enabled = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": true}),
        );
        assert_eq!(noescape_enabled["files"], json!([]));
    }

    let case_sensitive_true = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
    );
    assert_eq!(case_sensitive_true["files"], json!(["Hello", "HelloFile"]));

    let case_sensitive_false = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
    );
    assert_eq!(
        case_sensitive_false["files"],
        json!(["Hello", "HelloFile", "hello.c"])
    );
}

#[test]
fn query_since_unions_with_path_generator_and_only_dedups_when_requested() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("scoped")).unwrap();
    std::fs::write(root.join("scoped/keep.txt"), b"keep").unwrap();
    std::fs::write(root.join("scoped/overlap.txt"), b"before").unwrap();

    let mut state = watching(&root);

    let clock = clock(&mut state, &root);

    std::fs::write(root.join("changed-outside.txt"), b"changed").unwrap();
    std::fs::write(root.join("scoped/overlap.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("changed-outside.txt"), FileChangeKind::Create),
            (root.join("scoped/overlap.txt"), FileChangeKind::Modify),
        ],
    );

    let union = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "since": clock.clone(),
            "sync_timeout": 0,
            "path": [
                {"path": "scoped/keep.txt", "depth": 0},
                {"path": "scoped/overlap.txt", "depth": 0},
            ],
        }),
    );
    assert_eq!(
        file_names(&union["files"], &root),
        [
            "changed-outside.txt",
            "scoped/overlap.txt",
            "scoped/keep.txt",
            "scoped/overlap.txt"
        ]
    );

    let deduped = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "since": clock,
            "sync_timeout": 0,
            "path": [
                {"path": "scoped/keep.txt", "depth": 0},
                {"path": "scoped/overlap.txt", "depth": 0},
            ],
            "dedup_results": true,
        }),
    );
    assert_eq!(
        file_names(&deduped["files"], &root),
        [
            "changed-outside.txt",
            "scoped/overlap.txt",
            "scoped/keep.txt"
        ]
    );
}

#[test]
fn query_since_unions_with_glob_generator_and_dedups_overlap() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/static.rs"), b"static").unwrap();
    std::fs::write(root.join("src/changed.rs"), b"before").unwrap();

    let mut state = watching(&root);

    let clock = clock(&mut state, &root);

    std::fs::write(root.join("src/changed.rs"), b"after").unwrap();
    std::fs::write(root.join("changed-outside.txt"), b"changed").unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("src/changed.rs"), FileChangeKind::Modify),
            (root.join("changed-outside.txt"), FileChangeKind::Create),
        ],
    );

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "since": clock,
            "sync_timeout": 0,
            "glob": ["**/*.rs"],
        }),
    );
    assert_eq!(
        file_names(&response["files"], &root),
        ["changed-outside.txt", "src/changed.rs", "src/static.rs"]
    );
}

/// The error texts are upstream Watchman's own wording, which clients match
/// on, so they are pinned verbatim. The `name` cases set `case_sensitive`
/// because a case-insensitive root reports the term as `iname`.
#[test]
fn query_rejects_invalid_payloads_with_parse_errors() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    let cases = [
        (json!({"fields": "name"}), "failed to parse query"),
        (json!({"fields": "name"}), "fields"),
        (
            json!({"fields": ["name", "unknown_field"]}),
            "failed to parse query: unknown field name",
        ),
        (
            json!({"fields": ["name"], "since": false}),
            "failed to parse query: invalid value for 'since'",
        ),
        (
            json!({"fields": ["name"], "request_id": 7}),
            "'request_id' must be a string",
        ),
        (
            json!({"fields": ["name"], "glob": ["*/*.h"], "relative_root": "bogus"}),
            "glob_generator could not resolve bogus, check your relative_root parameter!",
        ),
        (
            json!({"fields": ["name"], "expression": ["allof", "dont-implement-this-term"]}),
            "failed to parse query: unknown expression term 'dont-implement-this-term'",
        ),
        (
            json!({"fields": ["name"], "expression": "name", "case_sensitive": true}),
            "failed to parse query: Expected array for 'name' term",
        ),
        (
            json!({"fields": ["name"], "expression": ["name", "one", "two", "three"], "case_sensitive": true}),
            "failed to parse query: Invalid number of arguments for 'name' term",
        ),
        (
            json!({"fields": ["name"], "expression": ["name", 2], "case_sensitive": true}),
            "failed to parse query: Argument 2 to 'name' must be either a string or an array of string",
        ),
        (
            json!({"fields": ["name"], "expression": ["name", "tracked.txt", "oops"], "case_sensitive": true}),
            "failed to parse query: Invalid scope 'oops' for name expression",
        ),
        (
            json!({"fields": ["name"], "expression": ["name", "one", 2], "case_sensitive": true}),
            "Argument 3 to 'name' must be a string",
        ),
        (
            json!({"fields": ["name"], "sync_timeout": -1}),
            "failed to parse query: sync_timeout must be an integer value >= 0",
        ),
        (
            json!({"fields": ["name"], "lock_timeout": -1}),
            "failed to parse query: lock_timeout must be an integer value >= 0",
        ),
        (
            json!({"fields": ["name"], "always_include_directories": 1}),
            "failed to parse query: always_include_directories must be a boolean",
        ),
    ];
    for (request, expected) in cases {
        let response = query(&mut state, &root, request.clone());
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains(expected)),
            "{request}: expected an error containing {expected:?}, got {response}"
        );
    }

    for request in [
        vec![
            json!("subscribe"),
            json!(root),
            json!("bad-sync"),
            json!({"fields": ["name"], "sync_timeout": "x"}),
        ],
        vec![
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": "x"}),
        ],
    ] {
        let response = state.handle_request(&request);
        assert!(
            response[0]["error"]
                .as_str()
                .unwrap()
                .contains("sync_timeout must be an integer value >= 0"),
            "{request:?}: {response:?}"
        );
    }
}

#[test]
fn query_supports_match_pcre_dirname_and_casefolded_name_terms() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"main").unwrap();
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();
    std::fs::write(root.join("other/readme.md"), b"readme").unwrap();

    let mut state = watching(&root);

    let matched = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["match", "*.rs", "basename", {"includedotfiles": true, "noescape": false}],
        }),
    );
    assert_eq!(matched["files"], json!(["src/main.rs"]));

    let pcre = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["ipcre", "helper\\.txt$", "basename"],
        }),
    );
    assert_eq!(pcre["files"], json!(["src/inner/helper.TXT"]));

    let dirname = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["dirname", "src", ["depth", "ge", 1]],
        }),
    );
    assert_eq!(dirname["files"], json!(["src/inner/helper.TXT"]));

    let iname = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": ["iname", "helper.txt"]}),
    );
    assert_eq!(iname["files"], json!(["src/inner/helper.TXT"]));

    let imatch = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["imatch", "*.txt", "basename"],
        }),
    );
    assert_eq!(imatch["files"], json!(["src/inner/helper.TXT"]));

    let idirname = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["idirname", "SRC", ["depth", "ge", 1]],
        }),
    );
    assert_eq!(idirname["files"], json!(["src/inner/helper.TXT"]));

    let suffix_set = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["suffix", ["rs", "txt"]],
        }),
    );
    assert_eq!(
        suffix_set["files"],
        json!(["src/inner/helper.TXT", "src/main.rs"])
    );

    let name_array = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["name", ["src/main.rs", "other/readme.md"], "wholename"],
        }),
    );
    assert_eq!(
        name_array["files"],
        json!(["other/readme.md", "src/main.rs"])
    );
}

#[test]
fn query_expression_case_sensitivity_and_match_flags_follow_upstream_contract() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::write(root.join(".hidden.RS"), b"hidden").unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    #[cfg(unix)]
    {
        // Windows forbids a literal '*' in filenames; unix-only fixture.
        std::fs::write(root.join("escape*star.h"), b"x").unwrap();
    }
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();

    let mut state = watching(&root);

    let match_case_insensitive = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "case_sensitive": false,
            "expression": ["match", "hello*", "basename"],
        }),
    );
    assert_eq!(match_case_insensitive["files"], json!(["HelloFile"]));

    let match_dotfiles = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "case_sensitive": false,
            "expression": ["match", "*.rs", "basename", {"includedotfiles": true}],
        }),
    );
    assert_eq!(match_dotfiles["files"], json!([".hidden.RS"]));

    #[cfg(unix)]
    {
        let match_noescape = query(
            &mut state,
            &root,
            json!({
                "fields": ["name"],
                "expression": ["match", "escape\\*star.h", "basename", {"noescape": false}],
            }),
        );
        assert_eq!(match_noescape["files"], json!(["escape*star.h"]));
    }

    let name_case_insensitive = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "case_sensitive": false,
            "expression": ["name", "SRC/INNER/HELPER.TXT", "wholename"],
        }),
    );
    assert_eq!(
        name_case_insensitive["files"],
        json!(["src/inner/helper.TXT"])
    );

    let pcre_case_insensitive = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "case_sensitive": false,
            "expression": ["pcre", "helper\\.txt$", "basename"],
        }),
    );
    assert_eq!(
        pcre_case_insensitive["files"],
        json!(["src/inner/helper.TXT"])
    );

    let dirname_case_insensitive = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "case_sensitive": false,
            "expression": ["dirname", "SRC", ["depth", "ge", 1]],
        }),
    );
    assert_eq!(
        dirname_case_insensitive["files"],
        json!(["src/inner/helper.TXT"])
    );
}

#[test]
fn query_match_wholename_excludes_hidden_path_components_by_default() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("foo")).unwrap();
    std::fs::write(root.join("foo/.bar.c"), b"hidden").unwrap();
    std::fs::write(root.join("foo/baz.c"), b"visible").unwrap();

    let mut state = watching(&root);

    let default_match = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["match", "foo/*.c", "wholename"],
        }),
    );
    assert_eq!(default_match["files"], json!(["foo/baz.c"]));

    let dotfiles_enabled = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["match", "foo/*.c", "wholename", {"includedotfiles": true}],
        }),
    );
    assert_eq!(
        dotfiles_enabled["files"],
        json!(["foo/.bar.c", "foo/baz.c"])
    );
}

#[test]
fn query_supports_boolean_expression_combinators() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    std::fs::write(root.join("hello.c"), b"x").unwrap();
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();

    let mut state = watching(&root);

    let path = json!([
        {"path": "HelloFile", "depth": 0},
        {"path": "hello.c", "depth": 0},
        {"path": "src/inner/helper.TXT", "depth": 0},
    ]);

    let allof_anyof_not = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": path.clone(),
            "expression": [
                "allof",
                ["type", "f"],
                [
                    "anyof",
                    ["name", "HelloFile"],
                    ["imatch", "*.txt", "basename"]
                ],
                ["not", ["name", "hello.c"]]
            ],
        }),
    );
    assert_eq!(
        allof_anyof_not["files"],
        json!(["HelloFile", "src/inner/helper.TXT"])
    );

    let true_expression = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": path.clone(),
            "expression": "true",
        }),
    );
    assert_eq!(
        true_expression["files"],
        json!(["HelloFile", "hello.c", "src/inner/helper.TXT"])
    );

    let false_expression = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": path,
            "expression": "false",
        }),
    );
    assert_eq!(false_expression["files"], json!([]));
}

#[test]
fn query_supports_type_size_and_empty_terms() {
    let (_root_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("empty-dir")).unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("zero.txt"), b"").unwrap();
    std::fs::write(root.join("nested/nonempty.txt"), b"nonempty").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("zero.txt"), root.join("zero-link")).unwrap();

    let mut state = watching(&root);

    let empty = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": "empty"}),
    );
    assert_eq!(empty["files"], json!(["empty-dir", "zero.txt"]));

    let size = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": ["size", "eq", 0]}),
    );
    assert_eq!(size["files"], json!(["zero.txt"]));

    let file_type_file = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": ["type", "f"]}),
    );
    assert_eq!(
        file_type_file["files"],
        json!(["nested/nonempty.txt", "zero.txt"])
    );

    let file_type_dir = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": ["type", "d"]}),
    );
    assert_eq!(file_type_dir["files"], json!(["empty-dir", "nested"]));

    #[cfg(unix)]
    {
        let file_type_link = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "expression": ["type", "l"]}),
        );
        assert_eq!(file_type_link["files"], json!(["zero-link"]));
    }
}

#[test]
fn query_since_numeric_timestamp_is_inclusive() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();
    let mut state = watching(&root);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed();

    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("tracked.txt"), FileChangeKind::Modify)],
    );

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["since", now, "oclock"],
        }),
    );
    assert_eq!(response["files"], json!(["tracked.txt"]));
}

#[test]
fn query_supports_stat_backed_since_expression_fields() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = watching(&root);

    for field in ["mtime", "ctime"] {
        let matching = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "expression": ["since", 0, field]}),
        );
        assert_eq!(matching["files"], json!(["tracked.txt"]));

        let non_matching = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "expression": ["since", i64::MAX, field]}),
        );
        assert_eq!(non_matching["files"], json!([]));

        let invalid = query(
            &mut state,
            &root,
            json!({"fields": ["name"], "expression": ["since", "c:1:1", field]}),
        );
        let message = invalid["error"].as_str().unwrap();
        assert!(message.contains("failed to parse query:"));
        assert!(message.contains("requires a timestamp value"));
    }
}

#[cfg(unix)]
#[test]
fn query_defaults_fields_and_renders_scalar_stat_fields() {
    use std::os::unix::fs::MetadataExt;

    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked-data").unwrap();
    let metadata = std::fs::symlink_metadata(root.join("tracked.txt")).unwrap();
    let mut state = watching(&root);

    let default_fields = query(&mut state, &root, json!({}));
    let default_file = default_fields["files"][0].as_object().unwrap();
    assert_eq!(default_fields["files"].as_array().unwrap().len(), 1);
    for key in ["name", "exists", "new", "size", "mode"] {
        assert!(
            default_file.contains_key(key),
            "missing default field: {key}"
        );
    }

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name", "uid", "gid", "ino", "dev", "nlink", "type", "mtime", "ctime"]}),
    );
    assert_eq!(
        response["files"],
        json!([{
            "name": "tracked.txt",
            "uid": metadata.uid(),
            "gid": metadata.gid(),
            "ino": metadata.ino(),
            "dev": metadata.dev(),
            "nlink": metadata.nlink(),
            "type": "f",
            "mtime": metadata.mtime(),
            "ctime": metadata.ctime(),
        }])
    );
}

#[test]
fn query_singleton_fields_render_scalar_values_and_other_selections_objects() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked-data").unwrap();

    let mut state = watching(&root);

    // `content.sha1hex` reads the file, which can advance atime on relatime
    // filesystems; keep it out of the reference query and check it separately.
    let reference_fields: Vec<&str> = vec![
        "name",
        "exists",
        "new",
        "size",
        "mode",
        "uid",
        "gid",
        "mtime",
        "mtime_ms",
        "mtime_us",
        "mtime_ns",
        "mtime_f",
        "ctime",
        "ctime_ms",
        "ctime_us",
        "ctime_ns",
        "ctime_f",
        "atime",
        "atime_ms",
        "atime_us",
        "atime_ns",
        "atime_f",
        "ino",
        "dev",
        "nlink",
        "type",
        "cclock",
        "oclock",
        "symlink_target",
    ];

    let reference = query(
        &mut state,
        &root,
        json!({"fields": reference_fields.clone()}),
    );
    let reference_file = reference["files"][0]
        .as_object()
        .expect("multi-field query should render objects")
        .clone();
    assert_eq!(reference_file.len(), reference_fields.len());

    let mut singleton_fields = reference_fields.clone();
    singleton_fields.push("content.sha1hex");
    for field in singleton_fields {
        let response = query(&mut state, &root, json!({"fields": [field]}));
        let files = response["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "field {field} should match one file");
        assert!(
            !files[0].is_object() && !files[0].is_array(),
            "singleton field {field} should render a scalar, got {}",
            files[0]
        );

        if field == "content.sha1hex" {
            let hash = files[0].as_str().unwrap();
            assert_eq!(hash.len(), 40, "content.sha1hex should be 40 hex digits");
            assert!(hash.chars().all(|ch| ch.is_ascii_hexdigit()));
        } else {
            assert_eq!(
                files[0], reference_file[field],
                "singleton field {field} should match the multi-field value"
            );
        }
    }

    let empty_response = query(&mut state, &root, json!({"fields": []}));
    assert_eq!(empty_response["files"], json!([{}]));

    let multi_response = query(&mut state, &root, json!({"fields": ["name", "size"]}));
    let multi_file = multi_response["files"][0]
        .as_object()
        .expect("multiple fields should render objects");
    assert_eq!(multi_file.len(), 2);
    assert!(multi_file.contains_key("name"));
    assert!(multi_file.contains_key("size"));
}

#[cfg(unix)]
#[test]
fn query_size_field_reports_stat_sizes_for_links_and_directories() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("target.txt"), b"tracked").unwrap();
    symlink("target.txt", root.join("link.txt")).unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    let nested_size = std::fs::metadata(root.join("nested")).unwrap().len();
    let mut state = watching(&root);

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "size", "type"],
            "expression": ["anyof", ["type", "l"], ["type", "d"]],
        }),
    );

    assert_eq!(
        response["files"],
        json!([
            {"name": "link.txt", "size": "target.txt".len(), "type": "l"},
            {"name": "nested", "size": nested_size, "type": "d"},
        ])
    );
}

#[cfg(unix)]
#[test]
fn query_renders_symlink_target_for_links_and_null_for_non_links() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("target.txt"), b"target").unwrap();
    symlink("target.txt", root.join("target-link")).unwrap();

    let mut state = watching(&root);

    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "symlink_target"],
        }),
    );

    let files = response["files"].as_array().unwrap();
    let target = files
        .iter()
        .find(|entry| entry["name"] == json!("target-link"))
        .unwrap();
    let non_link = files
        .iter()
        .find(|entry| entry["name"] == json!("target.txt"))
        .unwrap();

    assert_eq!(target["symlink_target"], json!("target.txt"));
    assert_eq!(non_link["symlink_target"], Value::Null);
}

#[cfg(unix)]
#[test]
fn query_renders_sha1hex_with_null_for_directories_and_error_for_unreadable_files() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("hashed.txt"), b"watchman").unwrap();
    std::fs::create_dir_all(root.join("dir-only")).unwrap();

    let mut state = watching(&root);

    let directory_response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "content.sha1hex"],
            "expression": ["name", "dir-only"],
        }),
    );
    let directory_file = &directory_response["files"].as_array().unwrap()[0];
    assert_eq!(directory_file["content.sha1hex"], Value::Null);

    let denied = root.join("permission-denied.txt");
    std::fs::write(&denied, b"forbidden").unwrap();
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(
        std::fs::File::open(&denied).is_err(),
        "a mode-0 file must be unreadable; this test cannot run as a privileged user"
    );
    apply(&mut state, &root, [(denied, FileChangeKind::Create)]);

    let error_response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name", "content.sha1hex"],
            "expression": ["name", "permission-denied.txt"],
        }),
    );

    let error_file = &error_response["files"].as_array().unwrap()[0];
    let hash_error = error_file["content.sha1hex"].as_object().unwrap();
    assert!(hash_error.contains_key("error"));
    assert_ne!(hash_error["error"].as_str().unwrap(), "");
}

#[cfg(unix)]
#[test]
fn query_content_sha1hex_invalidates_after_cached_modify_and_remove() {
    let (_root_dir, root) = temp_root();
    let file = root.join("hashed.txt");
    std::fs::write(&file, b"one\n").unwrap();
    let mut state = watching(&root);
    let hash_request = |since: Option<&str>| {
        let mut request = json!({
            "expression": ["name", "hashed.txt"],
            "fields": ["name", "content.sha1hex"],
        });
        if let Some(since) = since {
            request["since"] = json!(since);
        }
        request
    };

    let first = query(&mut state, &root, hash_request(None));
    assert_eq!(first["files"][0]["content.sha1hex"], json!(SHA1_ONE));

    std::fs::write(&file, b"updated contents\n").unwrap();
    apply(&mut state, &root, [(file.clone(), FileChangeKind::Modify)]);

    let modified = query(&mut state, &root, hash_request(None));
    assert_eq!(
        modified["files"][0]["content.sha1hex"],
        json!(SHA1_UPDATED_CONTENTS)
    );

    let before_delete_clock = clock(&mut state, &root);
    std::fs::remove_file(&file).unwrap();
    apply(&mut state, &root, [(file, FileChangeKind::Delete)]);

    let deleted = query(&mut state, &root, hash_request(Some(&before_delete_clock)));
    assert_eq!(deleted["files"][0]["content.sha1hex"], Value::Null);
}

#[cfg(unix)]
#[test]
fn query_symlink_target_invalidates_after_cached_retarget() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("target-a.txt"), b"a").unwrap();
    std::fs::write(root.join("longer-target-b.txt"), b"b").unwrap();
    let link = root.join("target-link");
    symlink("target-a.txt", &link).unwrap();
    let mut state = watching(&root);
    let request = json!({
        "expression": ["name", "target-link"],
        "fields": ["name", "symlink_target"],
    });

    let first = query(&mut state, &root, request.clone());
    assert_eq!(first["files"][0]["symlink_target"], json!("target-a.txt"));

    std::fs::remove_file(&link).unwrap();
    symlink("longer-target-b.txt", &link).unwrap();
    apply(&mut state, &root, [(link, FileChangeKind::Modify)]);

    let retargeted = query(&mut state, &root, request);
    assert_eq!(
        retargeted["files"][0]["symlink_target"],
        json!("longer-target-b.txt")
    );
}

#[test]
fn since_command_returns_default_object_fields_for_null_clock() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let metadata = std::fs::metadata(root.join("tracked.txt")).unwrap();
    let mut state = watching(&root);

    let response = state.handle_request(&[json!("since"), json!(root), json!("c:0:0:0:0")]);

    assert_eq!(response[0]["is_fresh_instance"], json!(true));
    assert!(response[0].get("debug").is_none());
    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    assert_eq!(file["name"], json!("tracked.txt"));
    assert_eq!(file["exists"], json!(true));
    assert_eq!(file["new"], json!(true));
    assert_eq!(file["size"], json!(metadata.len()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(file["mode"], json!(metadata.mode()));
    }
    #[cfg(not(unix))]
    assert!(file["mode"].is_u64(), "{file:?}");
    for key in [
        "uid", "gid", "ino", "dev", "nlink", "cclock", "oclock", "ctime", "mtime",
    ] {
        assert!(
            file.get(key).is_some(),
            "expected default since field {key} to be present"
        );
    }
}

#[test]
fn since_command_filters_with_optional_patterns_argument() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("changed.rs"), b"before").unwrap();
    std::fs::write(root.join("changed.txt"), b"before").unwrap();
    let mut state = watching(&root);

    let clock = state.handle_request(&[json!("clock"), json!(root.clone())])[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::write(root.join("changed.rs"), b"after").unwrap();
    std::fs::write(root.join("changed.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [
            (root.join("changed.rs"), FileChangeKind::Modify),
            (root.join("changed.txt"), FileChangeKind::Modify),
        ],
    );

    let response =
        state.handle_request(&[json!("since"), json!(root), json!(clock), json!("*.rs")]);

    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    assert_eq!(file["name"], json!("changed.rs"));
    assert_eq!(file["exists"], json!(true));
    assert_eq!(file["new"], json!(false));
}

#[cfg(unix)]
fn query_names(state: &mut ProtocolState, root: &Path) -> Vec<Value> {
    let response = query(state, root, json!({"fields": ["name"]}));
    response["files"].as_array().unwrap().clone()
}

#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn query_renders_distinct_invalid_utf8_names_and_symlink_targets_without_aliasing() {
    use std::os::unix::ffi::OsStrExt;
    type Rendered = (Vec<u8>, Option<Vec<u8>>);

    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    symlink(OsStr::from_bytes(b"target\xff"), root.join("link_ff")).unwrap();
    symlink(OsStr::from_bytes(b"target\xfe"), root.join("link_fe")).unwrap();

    let mut state = watching(&root);

    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name", "symlink_target"]}),
    );
    let mut entries: Vec<Rendered> = response["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            (
                rendered_path(&file["name"]).expect("rendered name"),
                rendered_path(&file["symlink_target"]),
            )
        })
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![
            (b"bad\xfe".to_vec(), None),
            (b"bad\xff".to_vec(), None),
            (b"link_fe".to_vec(), Some(b"target\xfe".to_vec())),
            (b"link_ff".to_vec(), Some(b"target\xff".to_vec())),
        ],
        "distinct invalid-UTF-8 names and targets must not alias after rendering"
    );
}

#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn query_name_matching_does_not_alias_invalid_utf8_through_replacement_char() {
    use std::os::unix::ffi::OsStrExt;

    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    std::fs::write(root.join("bad.txt"), b"plain").unwrap();

    let mut state = watching(&root);

    let replacement = "bad\u{FFFD}";
    for expression in [
        json!(["name", replacement]),
        json!(["iname", replacement]),
        json!(["pcre", replacement]),
    ] {
        let response = query(&mut state, &root, json!({"expression": expression}));
        assert_eq!(
            response["files"].as_array().unwrap().len(),
            0,
            "U+FFFD pattern must not match invalid-UTF-8 names via lossy conversion"
        );
    }
}

// On Unix a backslash is an ordinary filename byte, not a directory separator:
// matching and rendering must treat `dir\file` and `dir/file` as distinct.
#[cfg(unix)]
#[test]
fn unix_backslash_is_a_filename_character_for_matching_and_output() {
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join("dir\\file"), b"backslash").unwrap();
    std::fs::write(root.join("dir-file"), b"dash").unwrap();

    let mut state = watching(&root);

    for (pattern, scope, expected) in [
        ("dir\\file", "wholename", 1),
        ("dir/file", "wholename", 0),
        ("dir\\file", "basename", 1),
        ("dir/file", "basename", 0),
    ] {
        let response = query(
            &mut state,
            &root,
            json!({"expression": ["name", pattern, scope]}),
        );
        assert_eq!(
            response["files"].as_array().unwrap().len(),
            expected,
            "name {pattern:?} ({scope}) should match {expected} file(s)"
        );
    }

    let names: Vec<Vec<u8>> = query_names(&mut state, &root)
        .iter()
        .map(|value| rendered_path(value).expect("rendered name"))
        .collect();
    assert!(
        names.contains(&b"dir\\file".to_vec()),
        "rendered name must keep the literal backslash, got {names:?}"
    );
    assert!(
        !names.contains(&b"dir/file".to_vec()),
        "no filename should be rewritten to a forward slash"
    );
}
