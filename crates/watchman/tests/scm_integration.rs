/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::process::Command;

use serde_json::json;
use watchman::protocol::ProtocolState;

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

    assert_eq!(response[0]["files"], json!([]));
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
    Command::new(program).arg("--version").output().is_ok()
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
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_output(cwd: &std::path::Path, program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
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
