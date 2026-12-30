/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::path::Path;

use serde_json::{Value, json};
use watchman::protocol::ProtocolState;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

mod common;

#[cfg(unix)]
use common::rendered_path;
use common::{git, git_output, init_git_repo, temp_root};

fn watching(root: &Path) -> ProtocolState {
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root)]);
    state
}

fn query(state: &mut ProtocolState, root: &Path, query: Value) -> Value {
    state.handle_request(&[json!("query"), json!(root), query])[0].clone()
}

fn commit_all(root: &Path, message: &str) {
    git(root, &["add", "."]);
    git(root, &["commit", "-m", message]);
}

fn commit_file(root: &Path, name: &str, contents: &str, message: &str) {
    std::fs::write(root.join(name), contents).unwrap();
    commit_all(root, message);
}

const NO_SAVED_STATE_ERROR: &str = "No suitable saved state found";

fn since_mergebase_with_main() -> Value {
    json!({"scm": {"mergebase-with": "main"}})
}

/// A repository on `feature` whose only difference from `main` is `changed.txt`.
fn feature_branch_with_changed_file(root: &Path) {
    init_git_repo(root);
    git(root, &["checkout", "-b", "feature"]);
    commit_file(root, "changed.txt", "changed\n", "changed");
}

fn saved_state_since(storage: &Path, project: &str) -> Value {
    json!({"scm": {"mergebase-with": "main", "saved-state": {
        "storage": "local",
        "config": {"project": project, "local-storage-path": storage},
    }}})
}

/// A repository whose `main` commit has a saved state in `storage/demo`, plus
/// `state.txt` and `after.txt` committed on `feature`. Returns the saved
/// state's commit id.
fn repo_with_saved_state_on_main(root: &Path, storage: &Path) -> String {
    init_git_repo(root);
    let state_commit = git_output(root, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(storage.join("demo")).unwrap();
    std::fs::write(storage.join("demo").join(&state_commit), b"saved\n").unwrap();
    git(root, &["checkout", "-b", "feature"]);
    commit_file(root, "state.txt", "state\n", "state");
    commit_file(root, "after.txt", "after\n", "after");
    state_commit
}

#[test]
fn git_scm_query_returns_changed_files_and_scm_clock() {
    let (_dir, root) = temp_root();
    feature_branch_with_changed_file(&root);

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    );

    assert_eq!(response["files"], json!(["changed.txt"]));
    assert_eq!(response["clock"]["scm"]["mergebase-with"], "main");
    assert!(response["clock"]["scm"]["mergebase"].as_str().is_some());
}

#[test]
fn git_scm_query_includes_working_copy_changes() {
    let (_dir, root) = temp_root();
    init_git_repo(&root);
    git(&root, &["checkout", "-b", "feature"]);
    std::fs::write(root.join("base.txt"), b"working\n").unwrap();

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    );

    assert_eq!(response["files"], json!(["base.txt"]));
}

#[test]
fn git_scm_query_does_not_expand_directories_for_always_include_directories() {
    let (_dir, root) = temp_root();
    init_git_repo(&root);
    git(&root, &["checkout", "-b", "feature"]);
    std::fs::create_dir_all(root.join("adir")).unwrap();
    commit_file(&root, "adir/file", "changed\n", "add nested file");

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({
            "expression": [
                "anyof",
                ["match", "adir", "basename"],
                ["dirname", "adir"],
            ],
            "fields": ["name", "type"],
            "since": since_mergebase_with_main(),
            "always_include_directories": true,
        }),
    );

    assert_eq!(
        response["files"],
        json!([{"name": "adir/file", "type": "f"}])
    );
}

fn outside_dot_git() -> Value {
    json!(["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]])
}

#[test]
fn git_scm_query_uses_prior_fat_clock_for_incremental_followups_when_mergebase_is_unchanged() {
    let (_dir, root) = temp_root();
    feature_branch_with_changed_file(&root);

    let mut state = watching(&root);
    let initial = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    );
    let clock = initial["clock"].clone();

    std::fs::write(root.join("working.txt"), b"working\n").unwrap();
    assert!(state.apply_watcher_outcome(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("working.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let followup = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "expression": outside_dot_git(), "since": clock}),
    );

    assert_eq!(followup["files"], json!(["working.txt"]));
    assert_eq!(
        followup["clock"]["scm"]["mergebase-with"],
        initial["clock"]["scm"]["mergebase-with"]
    );
    assert_eq!(
        followup["clock"]["scm"]["mergebase"],
        initial["clock"]["scm"]["mergebase"]
    );
}

#[test]
fn git_scm_query_resets_to_new_mergebase_diff_when_fat_clock_mergebase_changes() {
    let (_dir, root) = temp_root();
    init_git_repo(&root);

    git(&root, &["checkout", "-b", "feature1"]);
    std::fs::create_dir_all(root.join("a/b/c")).unwrap();
    commit_file(&root, "a/b/c/f1", "f1\n", "feature1");

    git(&root, &["checkout", "main"]);
    commit_file(&root, "m1", "m1\n", "main-progress");
    git(&root, &["checkout", "-b", "feature2"]);
    commit_file(&root, "m2", "m2\n", "feature2");

    let mut state = watching(&root);
    let initial = query(
        &mut state,
        &root,
        json!({
            "expression": outside_dot_git(),
            "fields": ["name"],
            "since": since_mergebase_with_main(),
        }),
    );
    let clock = initial["clock"].clone();

    git(&root, &["checkout", "-f", "feature1"]);
    let change = |path: &str, kind| FileChange {
        path: root.join(path),
        kind,
    };
    assert!(state.apply_watcher_outcome(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            change("m2", FileChangeKind::Delete),
            change("a", FileChangeKind::Create),
            change("a/b", FileChangeKind::Create),
            change("a/b/c", FileChangeKind::Create),
            change("a/b/c/f1", FileChangeKind::Create),
        ]),
    ));

    let followup = query(
        &mut state,
        &root,
        json!({"expression": outside_dot_git(), "fields": ["name"], "since": clock}),
    );

    assert_ne!(
        followup["clock"]["scm"]["mergebase"],
        initial["clock"]["scm"]["mergebase"]
    );
    assert_eq!(followup["files"], json!(["a/b/c/f1"]));
}

#[test]
fn git_scm_query_preserves_paths_with_surrounding_spaces() {
    let (_dir, root) = temp_root();
    init_git_repo(&root);
    git(&root, &["checkout", "-b", "feature"]);
    // Windows strips trailing spaces from file names.
    let name = if cfg!(windows) {
        " spaced.txt"
    } else {
        " spaced.txt "
    };
    commit_file(&root, name, "changed\n", "changed");

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    );

    assert_eq!(response["files"], json!([name]));
}

// SCM command output is NUL-separated raw path bytes. Distinct non-UTF-8 names
// must survive decoding and rendering, and a literal Unix backslash must stay a
// filename character rather than a directory separator.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn git_scm_query_preserves_distinct_invalid_utf8_names_and_backslashes() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (_dir, root) = temp_root();
    init_git_repo(&root);
    git(&root, &["checkout", "-b", "feature"]);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff\n").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe\n").unwrap();
    std::fs::write(root.join("back\\slash"), b"bs\n").unwrap();
    commit_all(&root, "byte paths");

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    );
    assert!(
        response.get("error").is_none(),
        "scm query failed: {response}"
    );
    let mut names: Vec<Vec<u8>> = response["files"]
        .as_array()
        .expect("scm query should return files")
        .iter()
        .map(|value| rendered_path(value).expect("rendered scm path"))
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
    let (_dir, root) = temp_root();
    init_git_repo(&root);
    commit_file(&root, "deleted.txt", "base\n", "add deleted");
    git(&root, &["checkout", "-b", "feature"]);
    std::fs::remove_file(root.join("deleted.txt")).unwrap();
    commit_all(&root, "delete");

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "path": ["unmatched"],
            "since": since_mergebase_with_main(),
        }),
    );

    assert_eq!(response["files"], json!(["deleted.txt"]));
}

#[test]
fn local_saved_state_hit_returns_metadata_and_filters_from_state_commit() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    let state_commit = repo_with_saved_state_on_main(&root, &storage);

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({"fields": ["name"], "since": saved_state_since(&storage, "demo")}),
    );

    assert_eq!(response["files"], json!(["after.txt", "state.txt"]));
    assert_eq!(response["saved-state-info"]["commit-id"], state_commit);
    assert_eq!(
        response["clock"]["scm"]["saved-state"]["commit-id"],
        state_commit
    );
}

#[test]
fn missing_saved_state_falls_back_to_normal_query_results() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    std::fs::create_dir_all(storage.join("demo")).unwrap();
    feature_branch_with_changed_file(&root);

    let mut state = watching(&root);
    let response = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "expression": ["name", "base.txt", "wholename"],
            "since": saved_state_since(&storage, "demo"),
        }),
    );

    assert_eq!(response["files"], json!(["base.txt"]));
    assert_eq!(response["saved-state-info"]["error"], NO_SAVED_STATE_ERROR);
    assert_eq!(response["clock"]["scm"]["saved-state"]["storage"], "local");
}

#[test]
fn saved_state_query_omit_changed_files_returns_empty_files_on_hit_and_miss() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    let state_commit = repo_with_saved_state_on_main(&root, &storage);

    let mut state = watching(&root);
    let hit = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "omit_changed_files": true,
            "since": saved_state_since(&storage, "demo"),
        }),
    );
    assert_eq!(hit["files"], json!([]));
    assert_eq!(hit["saved-state-info"]["commit-id"], state_commit);
    assert_eq!(
        hit["clock"]["scm"]["saved-state"]["commit-id"],
        state_commit
    );

    let miss = query(
        &mut state,
        &root,
        json!({
            "fields": ["name"],
            "omit_changed_files": true,
            "since": saved_state_since(&storage, "missing"),
        }),
    );
    assert_eq!(miss["files"], json!([]));
    assert!(miss["saved-state-info"]["error"].is_string(), "{miss}");
}

#[test]
fn local_saved_state_honors_project_metadata_and_max_commits_limit() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    let metadata = "linux-x86_64";
    init_git_repo(&root);
    let mergebase_commit = git_output(&root, &["rev-parse", "HEAD"]);
    git(&root, &["checkout", "-b", "feature"]);
    commit_file(&root, "state.txt", "state\n", "state");
    commit_file(&root, "after.txt", "after\n", "after");

    std::fs::create_dir_all(storage.join("demo")).unwrap();
    std::fs::write(
        storage
            .join("demo")
            .join(format!("{mergebase_commit}_{metadata}")),
        b"mergebase-saved\n",
    )
    .unwrap();

    let mut state = watching(&root);
    let with_max_commits = |max_commits: u64| {
        json!({
            "fields": ["name"],
            "since": {"scm": {"mergebase-with": "main", "saved-state": {
                "storage": "local",
                "config": {
                    "project": "demo",
                    "local-storage-path": storage,
                    "project-metadata": metadata,
                    "max-commits": max_commits,
                },
            }}}
        })
    };

    let limited = query(&mut state, &root, with_max_commits(1));
    assert_eq!(limited["files"], json!(["after.txt", "state.txt"]));
    assert_eq!(limited["saved-state-info"]["commit-id"], mergebase_commit);

    let invalid_limit = query(&mut state, &root, with_max_commits(0));
    assert_eq!(
        invalid_limit["error"],
        "'max-commits' must be a positive integer"
    );
}

#[test]
fn scm_subscribe_initial_unilateral_includes_changed_files() {
    let (_dir, root) = temp_root();
    feature_branch_with_changed_file(&root);

    let mut state = watching(&root);
    let response = state.handle_request(&[
        json!("subscribe"),
        json!(root),
        json!("scm-sub"),
        json!({"fields": ["name"], "since": since_mergebase_with_main()}),
    ]);

    assert_eq!(response[0]["subscribe"], "scm-sub");
    assert_eq!(response[1]["files"], json!(["changed.txt"]));
}

#[test]
fn subscription_reports_saved_state_miss_in_ack_and_initial_result() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    init_git_repo(&root);
    let mut state = watching(&root);

    let subscribed = state.handle_request(&[
        json!("subscribe"),
        json!(root),
        json!("saved_state_sub"),
        json!({"fields": ["name"], "since": saved_state_since(&storage, "demo")}),
    ]);

    assert_eq!(subscribed.len(), 2);
    for envelope in &subscribed {
        assert_eq!(
            envelope["saved-state-info"]["error"], NO_SAVED_STATE_ERROR,
            "{envelope}"
        );
    }
}

/// These messages are upstream Watchman's wording for invalid saved-state
/// requests, so they are pinned verbatim.
#[test]
fn invalid_saved_state_requests_are_rejected_with_upstream_errors() {
    let (_dir, root) = temp_root();
    let (_storage_dir, storage) = temp_root();
    init_git_repo(&root);
    let mut state = watching(&root);

    let valid_request =
        || json!({"fields": ["name"], "since": saved_state_since(&storage, "demo")});
    let broken = |change: &dyn Fn(&mut Value)| {
        let mut request = valid_request();
        change(&mut request);
        request
    };
    let cases = [
        (
            "unknown storage type",
            broken(&|request| request["since"]["scm"]["saved-state"]["storage"] = json!("foo")),
            "invalid storage type 'foo'",
        ),
        (
            "missing local-storage-path",
            broken(&|request| {
                request["since"]["scm"]["saved-state"]["config"]
                    .as_object_mut()
                    .unwrap()
                    .remove("local-storage-path");
            }),
            "'local-storage-path' must be present in saved state config",
        ),
        (
            "fail_if_no_saved_state on a miss",
            broken(&|request| request["fail_if_no_saved_state"] = json!(true)),
            "watchman::QueryExecError: query failed: The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error",
        ),
        (
            "project outside the storage directory",
            broken(&|request| {
                request["since"]["scm"]["saved-state"]["config"]["project"] = json!("../outside");
            }),
            "'project' must be a relative path",
        ),
    ];
    for (name, request, expected) in cases {
        let response = query(&mut state, &root, request);
        assert_eq!(response["error"], expected, "{name}");
    }
}
