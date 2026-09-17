/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::process::Command;

use serde_json::json;
use watchman::protocol::ProtocolState;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

pub mod byte_paths;

#[test]
fn git_scm_query_returns_changed_files_and_scm_clock() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-query");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "changed"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["changed.txt"]));
    assert_eq!(response[0]["clock"]["scm"]["mergebase-with"], "main");
    assert!(response[0]["clock"]["scm"]["mergebase"].as_str().is_some());
}

#[test]
fn git_scm_query_includes_working_copy_changes() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-working-copy");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("base.txt"), b"working\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["base.txt"]));
}

#[test]
fn git_scm_query_does_not_expand_directories_for_always_include_directories() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-query-always-include-directories");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::create_dir_all(root.join("adir")).unwrap();
    std::fs::write(root.join("adir/file"), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "add nested file"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": [
                    "anyof",
                    ["match", "adir", "basename"],
                    ["dirname", "adir"],
                ],
                "fields": ["name", "type"],
                "since": {"scm": {"mergebase-with": "main"}},
                "always_include_directories": true,
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(
        response[0]["files"],
        json!([{"name": "adir/file", "type": "f"}])
    );
}

#[test]
fn git_scm_query_uses_prior_fat_clock_for_incremental_followups_when_mergebase_is_unchanged() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-fat-clock-followup");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "changed"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );
    let clock = initial[0]["clock"].clone();

    std::fs::write(root.join("working.txt"), b"working\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("working.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let followup = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": clock,
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(followup[0]["files"], json!(["working.txt"]));
    assert_eq!(
        followup[0]["clock"]["scm"]["mergebase-with"],
        initial[0]["clock"]["scm"]["mergebase-with"]
    );
    assert_eq!(
        followup[0]["clock"]["scm"]["mergebase"],
        initial[0]["clock"]["scm"]["mergebase"]
    );
}

#[test]
fn git_scm_query_resets_to_new_mergebase_diff_when_fat_clock_mergebase_changes() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-fat-clock-mergebase-change");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);

    run(&root, "git", &["checkout", "-b", "feature1"]);
    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    std::fs::write(root.join("a/b/c/f1"), b"f1\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "feature1"]);

    run(&root, "git", &["checkout", "main"]);
    std::fs::write(root.join("m1"), b"m1\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "main-progress"]);
    run(&root, "git", &["checkout", "-b", "feature2"]);
    std::fs::write(root.join("m2"), b"m2\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "feature2"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "fields": ["name"],
                "since": {"scm": {"mergebase-with": "main"}},
            }),
        ],
        "/tmp/sock",
    );
    let clock = initial[0]["clock"].clone();

    run(&root, "git", &["checkout", "-f", "feature1"]);
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("m2"),
                kind: FileChangeKind::Delete,
            },
            FileChange {
                path: root.join("a"),
                kind: FileChangeKind::Create,
            },
            FileChange {
                path: root.join("a/b"),
                kind: FileChangeKind::Create,
            },
            FileChange {
                path: root.join("a/b/c"),
                kind: FileChangeKind::Create,
            },
            FileChange {
                path: root.join("a/b/c/f1"),
                kind: FileChangeKind::Create,
            },
        ]),
    ));

    let followup = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "fields": ["name"],
                "since": clock,
            }),
        ],
        "/tmp/sock",
    );

    assert_ne!(
        followup[0]["clock"]["scm"]["mergebase"],
        initial[0]["clock"]["scm"]["mergebase"]
    );
    assert_eq!(followup[0]["files"], json!(["a/b/c/f1"]));
}

#[test]
fn git_scm_query_preserves_paths_with_surrounding_spaces() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-space-paths");
    init_git_repo(&root);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join(" spaced.txt "), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "changed"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!([" spaced.txt "]));
}

// SCM command output is NUL-separated raw path bytes. Distinct non-UTF-8 names
// must survive decoding and rendering, and a literal Unix backslash must stay a
// filename character rather than a directory separator.
#[cfg(unix)]
#[test]
fn git_scm_query_preserves_distinct_invalid_utf8_names_and_backslashes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-byte-paths");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    init_git_repo(&root);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff\n").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe\n").unwrap();
    std::fs::write(root.join("back\\slash"), b"bs\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "byte paths"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );
    assert!(
        response[0].get("error").is_none(),
        "scm query failed: {}",
        response[0]
    );
    let mut names: Vec<Vec<u8>> = response[0]["files"]
        .as_array()
        .expect("scm query should return files")
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(|text| text.as_bytes().to_vec())
                .or_else(|| watchman::protocol_value::as_byte_string(value))
                .expect("rendered scm path")
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            b"back\\slash".to_vec(),
            b"bad\xfe".to_vec(),
            b"bad\xff".to_vec(),
        ],
        "scm changed-file decoding must not alias invalid names or rewrite backslashes"
    );
}

#[test]
fn git_scm_query_applies_generators_to_deleted_files() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-deleted-generator");
    init_git_repo(&root);
    std::fs::write(root.join("deleted.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "add deleted"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::remove_file(root.join("deleted.txt")).unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "delete"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "path": ["unmatched"],
                "since": {"scm": {"mergebase-with": "main"}},
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["deleted.txt"]));
}

#[test]
fn local_saved_state_hit_returns_metadata_and_filters_from_state_commit() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-saved-state");
    let storage = temp_root("git-saved-state-storage");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    let state_commit = run_output(&root, "git", &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(storage.join("demo")).unwrap();
    std::fs::write(storage.join("demo").join(&state_commit), b"saved\n").unwrap();
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("state.txt"), b"state\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "state"]);
    std::fs::write(root.join("after.txt"), b"after\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "after"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": storage},
                }}}
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["after.txt", "state.txt"]));
    assert_eq!(response[0]["saved-state-info"]["commit-id"], state_commit);
    assert_eq!(
        response[0]["clock"]["scm"]["saved-state"]["commit-id"],
        state_commit
    );
}

#[test]
fn missing_saved_state_falls_back_to_normal_query_results() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-saved-state-miss");
    let storage = temp_root("git-saved-state-miss-storage");
    std::fs::create_dir_all(storage.join("demo")).unwrap();
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "changed"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["name", "base.txt", "wholename"],
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": storage},
                }}}
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["base.txt"]));
    assert_eq!(
        response[0]["saved-state-info"]["error"],
        "No suitable saved state found"
    );
}

#[test]
fn saved_state_query_omit_changed_files_returns_empty_files_on_hit_and_miss() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-saved-state-omit-changed-files");
    let storage = temp_root("git-saved-state-omit-changed-files-storage");
    std::fs::create_dir_all(storage.join("demo")).unwrap();
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    let state_commit = run_output(&root, "git", &["rev-parse", "HEAD"]);
    std::fs::write(storage.join("demo").join(&state_commit), b"saved\n").unwrap();
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("state.txt"), b"state\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "state"]);
    std::fs::write(root.join("after.txt"), b"after\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "after"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let hit = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "omit_changed_files": true,
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": storage},
                }}}
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(hit[0]["files"], json!([]));
    assert_eq!(hit[0]["saved-state-info"]["commit-id"], state_commit);
    assert_eq!(
        hit[0]["clock"]["scm"]["saved-state"]["commit-id"],
        state_commit
    );

    let miss = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "omit_changed_files": true,
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {"project": "missing", "local-storage-path": storage},
                }}}
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(miss[0]["files"], json!([]));
    assert_eq!(
        miss[0]["saved-state-info"]["error"],
        "No suitable saved state found"
    );
}

#[test]
fn local_saved_state_honors_project_metadata_and_max_commits_limit() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-saved-state-metadata");
    let storage = temp_root("git-saved-state-metadata-storage");
    let metadata = "linux-x86_64";
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    let mergebase_commit = run_output(&root, "git", &["rev-parse", "HEAD"]);

    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("state.txt"), b"state\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "state"]);

    std::fs::write(root.join("after.txt"), b"after\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "after"]);

    std::fs::create_dir_all(storage.join("demo")).unwrap();
    std::fs::write(
        storage
            .join("demo")
            .join(format!("{mergebase_commit}_{metadata}")),
        b"mergebase-saved\n",
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let limited = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {
                        "project": "demo",
                        "local-storage-path": storage,
                        "project-metadata": metadata,
                        "max-commits": 1,
                    },
                }}}
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(limited[0]["files"], json!(["after.txt", "state.txt"]));
    assert_eq!(
        limited[0]["saved-state-info"]["commit-id"],
        mergebase_commit
    );

    let missing_due_to_limit = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["name", "base.txt", "wholename"],
                "since": {"scm": {"mergebase-with": "main", "saved-state": {
                    "storage": "local",
                    "config": {
                        "project": "demo",
                        "local-storage-path": storage,
                        "project-metadata": metadata,
                        "max-commits": 0,
                    },
                }}}
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        missing_due_to_limit[0]["error"],
        "'max-commits' must be a positive integer"
    );
}

#[test]
fn scm_subscribe_initial_unilateral_includes_changed_files() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("git-scm-subscribe");
    run(&root, "git", &["init", "-b", "main"]);
    run(
        &root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(&root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "base"]);
    run(&root, "git", &["checkout", "-b", "feature"]);
    std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
    run(&root, "git", &["add", "."]);
    run(&root, "git", &["commit", "-m", "changed"]);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("subscribe"),
            json!(root),
            json!("scm-sub"),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["subscribe"], "scm-sub");
    assert_eq!(response[1]["files"], json!(["changed.txt"]));
}

fn tool_available(program: &str) -> bool {
    scm_command(program, std::env::temp_dir().as_path())
        .arg("--version")
        .output()
        .is_ok()
}

fn init_git_repo(root: &std::path::Path) {
    run(root, "git", &["init", "-b", "main"]);
    run(
        root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(root, "git", &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    run(root, "git", &["add", "."]);
    run(root, "git", &["commit", "-m", "base"]);
}

fn run(cwd: &std::path::Path, program: &str, args: &[&str]) {
    let output = scm_command(program, cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_output(cwd: &std::path::Path, program: &str, args: &[&str]) -> String {
    let output = scm_command(program, cwd).args(args).output().unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn scm_command(program: &str, cwd: &std::path::Path) -> Command {
    let mut command = if program == "git" {
        Command::new("/usr/bin/git")
    } else {
        Command::new(program)
    };
    command.current_dir(cwd);
    if program == "git" {
        command.env_clear();
        command.env("PATH", "/usr/bin:/bin");
        command.env("HOME", cwd);
        command.env("XDG_CONFIG_HOME", cwd.join(".config"));
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_PAGER", "cat");
    }
    command
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "watchman-server-scm-integration-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}
