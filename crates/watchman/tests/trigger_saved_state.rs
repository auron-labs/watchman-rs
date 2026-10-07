/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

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

pub mod byte_paths;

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
    let command = record_command(&root, &output);
    let statefile = temp_root("trigger-exec-restored-state").join("state.json");

    let mut state = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-restored",
                "command": command,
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
    let command = record_command(&root, &output);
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
                "command": command,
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
    let command = record_command(&root, &output);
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
                "command": command.clone(),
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
                "command": command,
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
    let command = record_command(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-live",
                "command": command,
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
    let command = record_command(&root, &output);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"contract-env",
                "command": command,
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

    // CreateProcess normalizes the `\\?\` prefix away from the child's
    // working directory, so `cwd` is reported without it on Windows.
    #[cfg(windows)]
    let expected_cwd = root
        .join("sub1/sub2")
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    #[cfg(not(windows))]
    let expected_cwd = root.join("sub1/sub2").to_string_lossy().into_owned();
    assert_trigger_output_contains(&output, &format!("cwd={expected_cwd}"));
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
    let command = record_command(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"max-files",
                "command": command,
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

// Trigger input is delivered to the child process as raw bytes: `NAME_PER_LINE`
// stdin and `append_files` arguments must keep distinct non-UTF-8 names exact
// instead of collapsing them through U+FFFD.
#[cfg(unix)]
#[test]
fn trigger_delivers_exact_invalid_utf8_path_bytes_to_the_child() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let root = temp_root("trigger-byte-paths");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    let script_dir = temp_root("trigger-byte-paths-script");
    let (script, stdin_out, args_out) = write_capture_script(&script_dir);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    std::fs::write(root.join("back\\slash"), b"bs").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name": "byte-paths",
                "command": [script.to_string_lossy().to_string()],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");
    assert!(poll_until_settled(&mut state).is_empty());

    let expected = vec![
        b"back\\slash".to_vec(),
        b"bad\xfe".to_vec(),
        b"bad\xff".to_vec(),
    ];
    let mut stdin_names = wait_for_path_lines(&stdin_out, expected.len());
    stdin_names.sort();
    assert_eq!(
        stdin_names, expected,
        "NAME_PER_LINE stdin must carry the exact path bytes"
    );
    let stdin_bytes = std::fs::read(&stdin_out).unwrap();
    assert!(
        !stdin_bytes
            .windows(3)
            .any(|window| window == b"\xef\xbf\xbd"),
        "trigger stdin must not contain a U+FFFD alias"
    );

    let mut arg_names = wait_for_path_lines(&args_out, expected.len());
    arg_names.sort();
    assert_eq!(
        arg_names, expected,
        "append_files arguments must carry the exact path bytes"
    );
}

// Structured trigger stdin is JSON text; non-UTF-8 names must be carried by the
// explicit `$bytes` tag rather than a lossy replacement character.
#[cfg(unix)]
#[test]
fn trigger_structured_stdin_preserves_invalid_utf8_names() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let root = temp_root("trigger-structured-byte-paths");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    let script_dir = temp_root("trigger-structured-byte-paths-script");
    let (script, payload_out, _args_out) = write_capture_script(&script_dir);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    std::fs::write(root.join("back\\slash"), b"bs").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name": "structured-byte-paths",
                "command": [script.to_string_lossy().to_string()],
                "stdin": ["name"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");
    assert!(poll_until_settled(&mut state).is_empty());

    let payload = wait_for_nonempty(&payload_out);
    assert!(
        !payload.windows(3).any(|window| window == b"\xef\xbf\xbd"),
        "structured stdin must not contain a U+FFFD alias: {}",
        String::from_utf8_lossy(&payload)
    );
    let value: Value = serde_json::from_slice(&payload).unwrap();
    let mut names: Vec<Vec<u8>> = value
        .as_array()
        .expect("structured stdin should be an array")
        .iter()
        .map(|name| {
            name.as_str()
                .map(|text| text.as_bytes().to_vec())
                .or_else(|| watchman::protocol_value::as_byte_string(name))
                .expect("structured stdin name")
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            b"back\\slash".to_vec(),
            b"bad\xfe".to_vec(),
            b"bad\xff".to_vec(),
        ]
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
fn trigger_spawn_failure_keeps_matching_work_pending_for_retry() {
    let root = temp_root("trigger-spawn-retry");
    let output = root.join("trigger-output.txt");
    let script = if cfg!(unix) {
        root.join("created-after-failure.sh")
    } else {
        // A PE binary must occupy this path once it exists; an `.exe` name
        // keeps the intent clear, though spawn checks the image header.
        root.join("created-after-failure.exe")
    };
    let changed = root.join("new.txt");
    std::fs::write(&changed, b"x\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"retry-spawn",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(registered[0]["disposition"], "created");

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));

    #[cfg(unix)]
    {
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                output.display()
            ),
        )
        .unwrap();
        make_executable(&script);
    }
    #[cfg(not(unix))]
    {
        // Copying the helper binary under the previously-missing path keeps
        // the "spawn fails until the program exists" contract.
        std::fs::copy(env!("CARGO_BIN_EXE_wtrig_helper"), &script).unwrap();
    }

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("retry.txt"),
            kind: FileChangeKind::Modify,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());
    assert_trigger_output_contains(&output, "new.txt");
}

#[cfg(unix)]
#[test]
fn trigger_argument_overflow_keeps_work_for_a_smaller_retry() {
    let root = temp_root("trigger-argument-overflow");
    let output = root.join("trigger-output.txt");
    let script = root.join("record-arguments.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            output.display()
        ),
    )
    .unwrap();
    make_executable(&script);

    // Keep every path comfortably under Darwin's PATH_MAX (1024 bytes) while
    // producing an argument vector whose total size exceeds ARG_MAX on both
    // macOS (1 MiB) and Linux (2 MiB), so the child cannot be spawned.
    let batch = root.join("batch");
    let mut argument_directory = batch.clone();
    for _ in 0..3 {
        argument_directory.push("d".repeat(200));
    }
    std::fs::create_dir_all(&argument_directory).unwrap();
    let files = (0..3_000)
        .map(|index| argument_directory.join(format!("{index:04}-{}.txt", "x".repeat(200))))
        .collect::<Vec<_>>();
    for file in &files {
        std::fs::write(file, b"x").unwrap();
    }
    for index in 0..10 {
        std::fs::write(root.join(format!("keep-{index}.txt")), b"x").unwrap();
    }

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"argument-overflow",
                "command":[script.to_string_lossy().to_string()],
                "append_files": true,
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: batch.clone(),
            kind: FileChangeKind::Modify,
        }]),
    ));
    assert!(
        !output.exists(),
        "the oversized argument vector must not run"
    );

    // The batch leaves the watched tree via a single rename to a sibling that
    // is outside the watch root. Deleting thousands of files in place would
    // emit a per-file FSEvents storm, which is irrelevant to this retry
    // contract and dominates the test runtime.
    let removed_batch = std::env::temp_dir().join(format!(
        "wtrig-{}-argument-overflow-gone",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&removed_batch);
    std::fs::rename(&batch, &removed_batch).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: batch,
            kind: FileChangeKind::Delete,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());
    assert_trigger_output_contains(&output, "keep-0.txt");
    let _ = std::fs::remove_dir_all(&removed_batch);
}

#[cfg(unix)]
#[test]
fn trigger_stdin_backpressure_does_not_block_other_requests() {
    let root = temp_root("trigger-stdin-backpressure");
    let mode = root.join("mode");
    let runs = root.join("runs.txt");
    let output = root.join("stdin.txt");
    std::fs::write(&mode, "fail\n").unwrap();
    let command = stdin_mode_command(&root, &mode, &runs, &output);
    // Exceed Linux's maximum pipe capacity so `write_all` would block until
    // the sleeping child exits if it ran on the daemon request thread.
    let initial_name = format!("{:03}-{}.txt", 0, "x".repeat(190));
    for index in 0..6000 {
        std::fs::write(
            root.join(format!("{:03}-{}.txt", index, "x".repeat(190))),
            b"x",
        )
        .unwrap();
    }

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"backpressure",
                "command": command,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
        "/tmp/sock",
    );

    let changed = root.join("changed.txt");
    std::fs::write(&changed, b"changed").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    // The marker is the readiness signal that the child is running and has
    // stopped reading stdin (it sleeps without draining the pipe). Measure the
    // next request from there so the assertion isolates request-thread
    // blocking from trigger startup latency.
    assert_trigger_output_contains_while_polling(&mut state, &runs, "fail");
    let started = std::time::Instant::now();
    let response = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert!(response[0]["pid"].is_number());
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "a child that stops reading stdin must not block another request"
    );

    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(state.poll_runtime_activity().is_empty());
    for _ in 0..5 {
        assert!(state.poll_runtime_activity().is_empty());
    }
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap(),
        "fail\n",
        "stdin delivery failure must retain work without immediately respawning"
    );

    std::fs::write(&mode, "success\n").unwrap();
    let later = root.join("later.txt");
    std::fs::write(&later, b"later").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: later,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert_trigger_output_contains_while_polling(&mut state, &output, "later.txt");
    let payload = std::fs::read(&output).unwrap();
    assert!(
        payload
            .windows(initial_name.len())
            .any(|window| window == initial_name.as_bytes()),
        "retry after a later watcher outcome must retain the pre-failure work"
    );
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "fail\nsuccess\n");
}

#[test]
fn non_matching_changes_advance_since_without_spawning_command() {
    let root = temp_root("trigger-non-matching");
    let output = root.join("trigger-output.txt");
    let command = record_command(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-rs-only",
                "command": command,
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

    let matching = root.join("src/LIB.RS");
    std::fs::write(&matching, b"fn main() {}\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: matching,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());
    assert_trigger_output_contains(&output, "src/LIB.RS");
}

#[test]
fn directory_move_event_selects_matching_descendants_for_trigger_queries() {
    let root = temp_root("trigger-directory-event");
    let output = root.join("trigger-output.txt");
    let command = record_command(&root, &output);
    let source = temp_root("trigger-directory-source");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    std::fs::write(source.join("nested/lib.rs"), b"pub fn moved() {}\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-rs",
                "command": command,
                "append_files": true,
                "expression": ["suffix", "rs"],
            }),
        ],
        "/tmp/sock",
    );

    let moved = root.join("moved");
    std::fs::rename(source, &moved).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: moved,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_until_settled(&mut state).is_empty());

    assert_trigger_output_contains(&output, "moved/nested/lib.rs");
}

#[test]
fn multiple_watcher_outcomes_batch_into_single_trigger_execution_pass() {
    let root = temp_root("trigger-batched");
    let output = root.join("trigger-output.txt");
    let command = record_command(&root, &output);
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"record-all",
                "command": command,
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
fn running_trigger_completes_before_accumulated_matching_work_runs() {
    let root = temp_root("trigger-overlap-replace");
    let output = root.join("trigger-output.log");
    let command = sleepy_command(&root, &output);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name":"overlap",
                "command": command,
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

    assert_trigger_output_contains_while_polling(&mut state, &output, "end args=src/one.txt");
    assert_trigger_output_contains_while_polling(&mut state, &output, "end args=src/two.txt");
    let contents = std::fs::read_to_string(&output).unwrap();
    assert!(contents.contains("start args=src/one.txt"));
    assert!(contents.contains("start args=src/two.txt"));
    assert!(contents.contains("end args=src/one.txt"));
    assert!(contents.contains("end args=src/two.txt"));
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
    // Saved-state config validation requires an absolute path on every host.
    let cache_dir = std::env::temp_dir().join("wtrig-cache");

    let query = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "local",
                    "config": {"project": "demo", "local-storage-path": cache_dir}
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
    // Saved-state config validation requires an absolute path on every host.
    let cache_dir = std::env::temp_dir().join("wtrig-cache");

    let invalid_storage = json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": "foo",
                    "config": {"project": "demo", "local-storage-path": &cache_dir}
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
                    "config": {"project": "demo", "local-storage-path": &cache_dir}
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
                    "config": {"project": "../outside", "local-storage-path": &cache_dir}
                }
            }
        }
    });
    let failed = state.handle_request(
        &[json!("query"), json!(root), escaping_project],
        "/tmp/sock",
    );
    assert_eq!(failed[0]["error"], "'project' must be a relative path");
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
    // A compact prefix keeps the delegate socket fixtures under Darwin's
    // SUN_LEN even when the host TMPDIR is long.
    let root = std::env::temp_dir().join(format!("wtrig-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // The daemon canonicalizes watched roots, so fixtures compare against the
    // canonical path on platforms where the temp dir is a symlink.
    std::fs::canonicalize(&root).unwrap()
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

/// A spawnable trigger `command` array recording like `record-trigger.sh`.
/// On Unix the generated script runs directly; hosts without a POSIX shell
/// register the `wtrig-helper` binary, which replays the same contract.
fn record_command(root: &std::path::Path, output: &std::path::Path) -> Vec<String> {
    #[cfg(unix)]
    {
        vec![
            write_trigger_script(root, output)
                .to_string_lossy()
                .into_owned(),
        ]
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        vec![
            env!("CARGO_BIN_EXE_wtrig_helper").to_string(),
            "--record".to_string(),
            output.to_string_lossy().into_owned(),
        ]
    }
}

/// `stdin-trigger.sh` writer: the mode file drives the fail-then-succeed
/// stdin delivery exercised by the unix-gated backpressure test.
#[cfg(unix)]
fn stdin_mode_command(
    root: &std::path::Path,
    mode: &std::path::Path,
    runs: &std::path::Path,
    output: &std::path::Path,
) -> Vec<String> {
    let script = root.join("stdin-trigger.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nmode=$(cat '{}')\nprintf '%s\\n' \"$mode\" >> '{}'\nif [ \"$mode\" = fail ]; then sleep 1; else cat > '{}'; fi\n",
            mode.display(),
            runs.display(),
            output.display(),
        ),
    )
    .unwrap();
    make_executable(&script);
    vec![script.to_string_lossy().into_owned()]
}

/// `sleepy-trigger.sh` equivalent for the overlap-replace test.
fn sleepy_command(root: &std::path::Path, output: &std::path::Path) -> Vec<String> {
    #[cfg(unix)]
    {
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
        make_executable(&script);
        vec![script.to_string_lossy().into_owned()]
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        vec![
            env!("CARGO_BIN_EXE_wtrig_helper").to_string(),
            "--sleep-record".to_string(),
            output.to_string_lossy().into_owned(),
        ]
    }
}

#[cfg(unix)]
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

// Writes a helper script that records its raw stdin and each argument as
// newline-terminated bytes so tests can compare exact path bytes.
#[cfg(unix)]
fn write_capture_script(
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let script = dir.join("capture.sh");
    let stdin_out = dir.join("stdin.bin");
    let args_out = dir.join("args.bin");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat > '{}'\n: > '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n",
            stdin_out.display(),
            args_out.display(),
            args_out.display(),
        ),
    )
    .unwrap();
    make_executable(&script);
    (script, stdin_out, args_out)
}

#[cfg(unix)]
fn make_executable(script: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = std::fs::metadata(script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(script, perms).unwrap();
}

#[cfg(unix)]
fn wait_for_path_lines(path: &std::path::Path, expected: usize) -> Vec<Vec<u8>> {
    for _ in 0..300 {
        if let Ok(bytes) = std::fs::read(path) {
            let lines: Vec<Vec<u8>> = bytes
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .map(<[u8]>::to_vec)
                .collect();
            if lines.len() == expected {
                return lines;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("expected {expected} byte lines in {}", path.display());
}

#[cfg(unix)]
fn wait_for_nonempty(path: &std::path::Path) -> Vec<u8> {
    for _ in 0..300 {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return bytes;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no bytes written to {}", path.display());
}

fn extract_last_json_line(path: &std::path::Path) -> Value {
    // The child records its environment before it drains stdin, so the payload
    // can arrive after the trigger is observed as settled. Poll the file for a
    // complete JSON line instead of racing the child's stdin copy.
    for _ in 0..300 {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if let Some(line) = contents
                .lines()
                .rev()
                .find(|line| line.trim_start().starts_with('['))
            {
                if let Ok(payload) = serde_json::from_str(line) {
                    return payload;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no JSON payload line found in {}", path.display());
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
