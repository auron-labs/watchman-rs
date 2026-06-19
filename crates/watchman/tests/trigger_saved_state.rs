/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use serde_json::Value;
use serde_json::json;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use watchman::delegate::CppDelegate;
use watchman::protocol::ProtocolState;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

#[test]
fn trigger_registration_listing_and_deletion_follow_existing_command_names() {
    let root = temp_root("trigger-contract");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({"name":"build","command":["echo","ok"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["triggerid"], "build");
    assert_eq!(registered[0]["disposition"], "created");

    let listed = state.handle_request(&[json!("trigger-list"), json!(root.clone())], "/tmp/sock");
    assert_eq!(listed[0]["triggers"][0]["name"], "build");

    let deleted = state.handle_request(
        &[json!("trigger-del"), json!(root), json!("build")],
        "/tmp/sock",
    );
    assert_eq!(deleted[0]["deleted"], true);
}

#[test]
fn legacy_trigger_syntax_is_normalized_to_the_expected_definition_shape() {
    let root = temp_root("legacy-trigger-contract");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!("build"),
            json!("*.rs"),
            json!("--"),
            json!("echo"),
            json!("ok"),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["triggerid"], "build");
    assert_eq!(registered[0]["disposition"], "created");

    let listed = state.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(listed[0]["triggers"][0]["name"], "build");
    assert_eq!(listed[0]["triggers"][0]["append_files"], true);
    assert_eq!(
        listed[0]["triggers"][0]["stdin"],
        json!(["name", "exists", "new", "size", "mode"])
    );
    assert_eq!(
        listed[0]["triggers"][0]["expression"],
        json!(["anyof", ["match", "*.rs", "wholename"]])
    );
    assert_eq!(listed[0]["triggers"][0]["command"], json!(["echo", "ok"]));
}

#[test]
fn restored_trigger_definitions_remain_visible_after_restart() {
    let root = temp_root("trigger-restore");
    let statefile = temp_root("trigger-state").join("state.json");
    let tracked_file = root.join("tracked.txt");
    std::fs::write(&tracked_file, b"hello\n").unwrap();

    let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({"name":"persisted","command":["echo","ok"]}),
        ],
        "/tmp/sock",
    );

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(warnings.is_empty());
    let watch_list = restored.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(
        watch_list[0]["roots"],
        json!([std::fs::canonicalize(&root).unwrap()])
    );

    let listed = restored.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(listed[0]["triggers"][0]["name"], "persisted");

    let queried = restored.handle_request(
        &[
            json!("query"),
            json!(std::fs::canonicalize(tracked_file.parent().unwrap()).unwrap()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(queried[0]["files"], json!(["tracked.txt"]));
}

#[test]
fn restored_trigger_executes_for_new_changes_after_restart() {
    let root = temp_root("trigger-exec-restored");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    let statefile = temp_root("trigger-exec-restored-state").join("state.json");

    let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-restored",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(warnings.is_empty());

    let changed = root.join("after-restart.txt");
    std::fs::write(&changed, b"hello\n").unwrap();
    assert!(restored.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut restored).is_empty());

    assert_trigger_output_contains(&output, "after-restart.txt");
}

#[test]
fn watch_deletion_clears_triggers_for_rewatched_roots() {
    let root = temp_root("trigger-watch-del");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({"name":"build","command":["echo","ok"]}),
        ],
        "/tmp/sock",
    );

    let _ = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let listed = state.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(listed[0]["triggers"], json!([]));
}

#[test]
fn trigger_executes_for_existing_matching_files_immediately_after_registration() {
    let root = temp_root("trigger-existing-files");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), b"fn main() {}\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"existing-rs",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "rs"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");

    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(&output, "src/lib.rs");
    assert_trigger_output_contains(&output, "WATCHMAN_SINCE_IS_SET=");
    assert_trigger_output_lacks(&output, "WATCHMAN_SINCE_IS_SET=true");
}

#[test]
fn replacing_trigger_re_evaluates_the_whole_tree() {
    let root = temp_root("trigger-replace-whole-tree");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), b"fn main() {}\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let created = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"replace-me",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(created[0]["disposition"], "created");
    assert!(poll_until_settled(&mut state).is_empty());
    assert!(!output.exists());

    let replaced = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"replace-me",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "rs"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(replaced[0]["disposition"], "replaced");

    assert!(poll_until_settled(&mut state).is_empty());
    assert_trigger_output_contains(&output, "src/lib.rs");
}

#[test]
fn trigger_executes_for_matching_changes_without_cpp_delegate() {
    let root = temp_root("trigger-exec-live");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-live",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "rs"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");

    let changed = root.join("src/lib.rs");
    std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
    std::fs::write(&changed, b"fn main() {}\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(&output, "src/lib.rs");
    assert_trigger_output_contains(&output, "WATCHMAN_FILES_OVERFLOW=");
}

#[test]
fn trigger_sets_contract_env_and_relative_root_chdir() {
    let previous_sock = std::env::var("WATCHMAN_SOCK").ok();
    unsafe {
        std::env::set_var("WATCHMAN_SOCK", "/tmp/sock");
    }

    let root = temp_root("trigger-contract-env");
    std::fs::create_dir_all(root.join("sub1/sub2")).unwrap();
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"contract-env",
                "command":[script.to_string_lossy().to_string()],
                "expression": ["suffix", "txt"],
                "relative_root": "sub1",
                "chdir": "sub2",
                "stdin": "/dev/null",
            }),
        ],
        "/tmp/sock",
    );

    let changed = root.join("sub1/new.txt");
    std::fs::write(&changed, b"hello\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(
        &output,
        &format!("cwd={}", root.join("sub1/sub2").display()),
    );
    assert_trigger_output_contains(&output, &format!("WATCHMAN_ROOT={}", root.display()));
    assert_trigger_output_contains(&output, "WATCHMAN_SOCK=/tmp/sock");
    assert_trigger_output_contains(&output, "WATCHMAN_TRIGGER=contract-env");
    assert_trigger_output_contains(
        &output,
        &format!("WATCHMAN_RELATIVE_ROOT={}", root.join("sub1").display()),
    );
    assert_trigger_output_contains(&output, "WATCHMAN_FILES_OVERFLOW=");

    unsafe {
        if let Some(sock) = previous_sock {
            std::env::set_var("WATCHMAN_SOCK", sock);
        } else {
            std::env::remove_var("WATCHMAN_SOCK");
        }
    }
}

#[test]
fn trigger_max_files_stdin_applies_to_structured_payload_and_sets_overflow() {
    let root = temp_root("trigger-max-files-stdin");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"max-files",
                "command":[script.to_string_lossy().to_string()],
                "expression": ["suffix", "txt"],
                "stdin": ["name"],
                "max_files_stdin": 2,
            }),
        ],
        "/tmp/sock",
    );

    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(root.join(name), b"x\n").unwrap();
    }
    let changes = ["a.txt", "b.txt", "c.txt", "d.txt"]
        .into_iter()
        .map(|name| FileChange {
            path: root.join(name),
            kind: FileChangeKind::Create,
        })
        .collect();
    assert!(state.apply_watcher_outcome_for_test(&root, WatcherOutcome::ApplyEvents(changes),));
    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(&output, "WATCHMAN_FILES_OVERFLOW=true");
    let payload = extract_last_json_line(&output);
    let len = payload.as_array().unwrap().len();
    assert!(
        len > 0 && len <= 2,
        "stdin payload length out of range: {len}"
    );
}

#[test]
fn trigger_command_failure_is_non_fatal_for_watched_root() {
    let root = temp_root("trigger-failure-non-fatal");
    let script = root.join("fail-trigger.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 7\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"failing-trigger",
                "command":[script.to_string_lossy().to_string()],
                "expression": ["suffix", "txt"],
                "stdin": "/dev/null",
            }),
        ],
        "/tmp/sock",
    );

    let changed = root.join("new.txt");
    std::fs::write(&changed, b"x\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));

    assert!(poll_until_settled(&mut state).is_empty());
    let queried = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        queried[0]["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|f| f == "new.txt"))
    );
}

#[test]
fn non_matching_changes_advance_since_without_spawning_command() {
    let root = temp_root("trigger-non-matching");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-rs-only",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "rs"],
            }),
        ],
        "/tmp/sock",
    );

    let changed = root.join("src/not-rust.txt");
    std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
    std::fs::write(&changed, b"hello\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());

    assert!(!output.exists());

    let matching = root.join("src/lib.rs");
    std::fs::write(&matching, b"fn main() {}\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: matching,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());
    assert_trigger_output_contains(&output, "src/lib.rs");
}

#[test]
fn multiple_watcher_outcomes_batch_into_single_trigger_execution_pass() {
    let root = temp_root("trigger-batched");
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-all",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
            }),
        ],
        "/tmp/sock",
    );

    let one = root.join("src/one.rs");
    let two = root.join("src/two.rs");

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: one,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: two,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(&output, "src/one.rs");
    assert_trigger_output_contains(&output, "src/two.rs");
}

#[test]
fn overlapping_trigger_runs_replace_the_inflight_process_with_latest_match() {
    let root = temp_root("trigger-overlap-replace");
    let output = root.join("trigger-output.log");
    let script = root.join("sleepy-trigger.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'start args=%s\\n' \"$*\" >> \"{}\"\nsleep 1\nprintf 'end args=%s\\n' \"$*\" >> \"{}\"\n",
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"overlap",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );

    let first = root.join("src/one.txt");
    std::fs::create_dir_all(first.parent().unwrap()).unwrap();
    std::fs::write(&first, b"one\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: first,
            kind: FileChangeKind::Create,
        }]),
    ));

    assert_trigger_output_contains_while_polling(&mut state, &output, "start args=src/one.txt");

    let second = root.join("src/two.txt");
    std::fs::write(&second, b"two\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: second,
            kind: FileChangeKind::Create,
        }]),
    ));

    assert_trigger_output_contains_while_polling(&mut state, &output, "end args=src/two.txt");
    let contents = std::fs::read_to_string(&output).unwrap();
    assert!(contents.contains("start args=src/one.txt"));
    assert!(contents.contains("start args=src/two.txt"));
    assert!(contents.contains("end args=src/two.txt"));
    assert!(!contents.contains("end args=src/one.txt"));
}

#[test]
fn query_and_subscription_return_saved_state_compatible_shapes() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("saved-state");
    init_git_repo(&root);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let query = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": "/tmp/cache"}
                }
            }
        }
    });
    let queried = state.handle_request(
        &[json!("query"), json!(root.clone()), query.clone()],
        "/tmp/sock",
    );
    assert_eq!(
        queried[0]["saved-state-info"]["error"],
        "No suitable saved state found"
    );
    assert_eq!(
        queried[0]["clock"]["scm"]["saved-state"]["storage"],
        "local"
    );

    let subscribed = state.handle_request(
        &[
            json!("subscribe"),
            json!(root),
            json!("saved_state_sub"),
            query,
        ],
        "/tmp/sock",
    );
    assert_eq!(subscribed.len(), 2);
    assert_eq!(
        subscribed[0]["saved-state-info"]["error"],
        "No suitable saved state found"
    );
    assert_eq!(
        subscribed[1]["saved-state-info"]["error"],
        "No suitable saved state found"
    );
}

#[test]
fn saved_state_requests_preserve_existing_validation_errors() {
    if !tool_available("git") {
        return;
    }
    let root = temp_root("saved-state-errors");
    init_git_repo(&root);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let invalid_storage = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "foo",
                    "config": {"project": "demo", "local-storage-path": "/tmp/cache"}
                }
            }
        }
    });
    let invalid = state.handle_request(
        &[json!("query"), json!(root.clone()), invalid_storage],
        "/tmp/sock",
    );
    assert_eq!(invalid[0]["error"], "invalid storage type 'foo'");

    let missing_path = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo"}
                }
            }
        }
    });
    let missing = state.handle_request(
        &[json!("query"), json!(root.clone()), missing_path],
        "/tmp/sock",
    );
    assert_eq!(
        missing[0]["error"],
        "'local-storage-path' must be present in saved state config"
    );

    let fail_if_missing = json!({
        "fields": ["name"],
        "fail_if_no_saved_state": true,
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": "/tmp/cache"}
                }
            }
        }
    });
    let failed = state.handle_request(&[json!("query"), json!(root), fail_if_missing], "/tmp/sock");
    assert_eq!(
        failed[0]["error"],
        "watchman::QueryExecError: query failed: The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error"
    );

    let escaping_project = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "local",
                    "config": {"project": "../outside", "local-storage-path": "/tmp/cache"}
                }
            }
        }
    });
    let failed = state.handle_request(
        &[json!("query"), json!(root), escaping_project],
        "/tmp/sock",
    );
    assert_eq!(
        failed[0]["error"],
        "'project' must be a relative path"
    );
}

#[cfg(unix)]
#[test]
fn configured_delegate_replays_restored_watches_and_triggers() {
    let root = temp_root("delegate-restore-root");
    let state_root = temp_root("delegate-restore-state");
    let statefile = state_root.join("state.json");
    let socket_root = temp_root("delegate-restore-socket");
    let socket_path = socket_root.join("sock");

    let mut initial = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = initial.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let trigger = json!({"name":"persisted","command":["echo","ok"]});
    let _ = initial.handle_request(
        &[json!("trigger"), json!(root.clone()), trigger.clone()],
        "/tmp/sock",
    );

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(warnings.is_empty());

    let delegate = CppDelegate::for_rust_daemon(&socket_path, None, None, None);
    let requests = capture_delegate_requests(socket_path.with_file_name("sock.cpp"), 3);
    restored.configure_cpp_delegate(delegate).unwrap();
    let requests = requests.join().unwrap();

    assert_eq!(requests[0], vec![json!("watch-del-all")]);
    assert_eq!(requests[1], vec![json!("watch-project"), json!(root)]);
    assert_eq!(requests[2], vec![json!("trigger"), json!(root), trigger]);
}

#[cfg(unix)]
#[test]
fn trigger_registration_resyncs_cpp_delegate_with_current_definitions() {
    let root = temp_root("delegate-live-root");
    let socket_root = temp_root("delegate-live-socket");
    let socket_path = socket_root.join("sock");

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let delegate = CppDelegate::for_rust_daemon(&socket_path, None, None, None);
    let requests = capture_delegate_requests(socket_path.with_file_name("sock.cpp"), 5);
    state.configure_cpp_delegate(delegate).unwrap();

    let trigger = json!({"name":"live","command":["echo","ok"]});
    let registered = state.handle_request(
        &[json!("trigger"), json!(root.clone()), trigger.clone()],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");

    let requests = requests.join().unwrap();
    assert_eq!(requests[0], vec![json!("watch-del-all")]);
    assert_eq!(
        requests[1],
        vec![json!("watch-project"), json!(root.clone())]
    );
    assert_eq!(requests[2], vec![json!("watch-del-all")]);
    assert_eq!(
        requests[3],
        vec![json!("watch-project"), json!(root.clone())]
    );
    assert_eq!(requests[4], vec![json!("trigger"), json!(root), trigger]);
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "watchman-server-trigger-saved-state-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn tool_available(program: &str) -> bool {
    std::process::Command::new(program)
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
    let output = std::process::Command::new(program)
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

fn write_trigger_script(root: &std::path::Path, output: &std::path::Path) -> std::path::PathBuf {
    let script = root.join("record-trigger.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'cwd=%s\\n' \"$PWD\" >> \"{}\"\nprintf 'WATCHMAN_ROOT=%s\\n' \"${{WATCHMAN_ROOT}}\" >> \"{}\"\nprintf 'WATCHMAN_SOCK=%s\\n' \"${{WATCHMAN_SOCK}}\" >> \"{}\"\nprintf 'WATCHMAN_TRIGGER=%s\\n' \"${{WATCHMAN_TRIGGER}}\" >> \"{}\"\nprintf 'WATCHMAN_RELATIVE_ROOT=%s\\n' \"${{WATCHMAN_RELATIVE_ROOT}}\" >> \"{}\"\nprintf 'WATCHMAN_FILES_OVERFLOW=%s\\n' \"${{WATCHMAN_FILES_OVERFLOW}}\" >> \"{}\"\nprintf 'WATCHMAN_CLOCK=%s\\n' \"${{WATCHMAN_CLOCK}}\" >> \"{}\"\nprintf 'WATCHMAN_SINCE=%s\\n' \"${{WATCHMAN_SINCE}}\" >> \"{}\"\nprintf 'WATCHMAN_SINCE_IS_SET=%s\\n' \"${{WATCHMAN_SINCE+true}}\" >> \"{}\"\nprintf 'args=%s\\n' \"$*\" >> \"{}\"\ncat >> \"{}\"\n",
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn extract_last_json_line(path: &std::path::Path) -> Value {
    let contents = std::fs::read_to_string(path).unwrap();
    let line = contents
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('['))
        .unwrap_or_else(|| panic!("no JSON payload line found in {}", path.display()));
    serde_json::from_str(line).unwrap()
}

fn assert_trigger_output_contains(path: &std::path::Path, needle: &str) {
    for _ in 0..100 {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if contents.contains(needle) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    panic!("trigger output {} did not contain {needle}", path.display());
}

fn assert_trigger_output_contains_while_polling(
    state: &mut ProtocolState,
    path: &std::path::Path,
    needle: &str,
) {
    for _ in 0..400 {
        let _ = state.poll_runtime_activity();
        if let Ok(contents) = std::fs::read_to_string(path) {
            if contents.contains(needle) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    panic!("trigger output {} did not contain {needle}", path.display());
}

fn assert_trigger_output_lacks(path: &std::path::Path, needle: &str) {
    for _ in 0..100 {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if !contents.contains(needle) {
                return;
            }
        } else {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    panic!(
        "trigger output {} unexpectedly contained {needle}",
        path.display()
    );
}

fn poll_until_settled(state: &mut ProtocolState) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        last = state.poll_runtime_activity();
    }
    last
}

#[cfg(unix)]
fn capture_delegate_requests(
    socket_path: std::path::PathBuf,
    expected_connections: usize,
) -> thread::JoinHandle<Vec<Vec<Value>>> {
    let _ = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path).unwrap();
    thread::spawn(move || {
        let mut requests = Vec::new();
        while requests.len() < expected_connections {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut byte = [0; 1];
                let read = stream.read(&mut byte).unwrap();
                if read == 0 || byte[0] == b'\n' {
                    break;
                }
                request.push(byte[0]);
            }
            if request.is_empty() {
                continue;
            }
            requests.push(serde_json::from_slice(&request).unwrap());
            stream.write_all(b"{\"version\":\"<version>\"}\n").unwrap();
        }
        requests
    })
}
