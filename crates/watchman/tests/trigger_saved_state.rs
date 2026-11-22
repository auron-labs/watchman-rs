/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use serde_json::Value;
use serde_json::json;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use watchman::delegate::CppDelegate;
use watchman::protocol::ProtocolState;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

mod common;

#[cfg(unix)]
use common::rendered_path;
use common::{EnvVarGuard, init_git_repo, process_state, temp_root, wait_until};
#[cfg(unix)]
use common::{write_executable, write_trigger_script};

/// A state that watches `root`.
fn watching(root: &Path) -> ProtocolState {
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    state
}

fn register_trigger(state: &mut ProtocolState, root: &Path, definition: Value) -> Value {
    state.handle_request(&[json!("trigger"), json!(root), definition], "/tmp/sock")[0].clone()
}

/// Definition of a trigger that runs `command` with every changed file
/// appended as an argument and listed on stdin.
fn recording_trigger(name: &str, command: &[String]) -> Value {
    json!({
        "name": name,
        "command": command,
        "append_files": true,
        "stdin": "NAME_PER_LINE",
    })
}

/// Like [`recording_trigger`], restricted to files matching `expression`.
fn recording_trigger_matching(name: &str, command: &[String], expression: Value) -> Value {
    let mut definition = recording_trigger(name, command);
    definition["expression"] = expression;
    definition
}

/// Applies watcher events that the filesystem has already undergone.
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
    assert!(state.apply_watcher_outcome_for_test(root, WatcherOutcome::ApplyEvents(changes)));
}

/// Polls trigger work, failing on poll errors, until the file at `path`
/// satisfies `ready`; returns its contents.
fn wait_for_contents(
    state: &mut ProtocolState,
    path: &Path,
    what: &str,
    mut ready: impl FnMut(&[u8]) -> bool,
) -> Vec<u8> {
    let mut contents = Vec::new();
    wait_until(&format!("{what} in {}", path.display()), || {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "trigger poll errors: {errors:?}");
        contents = std::fs::read(path).unwrap_or_default();
        ready(&contents)
    });
    contents
}

/// Polls trigger work until the recorded output contains `needle`.
fn wait_for_output(state: &mut ProtocolState, path: &Path, needle: &str) -> String {
    let contents = wait_for_contents(state, path, &format!("{needle:?}"), |bytes| {
        String::from_utf8_lossy(bytes).contains(needle)
    });
    String::from_utf8_lossy(&contents).into_owned()
}

/// Number of times a `record_command` script ran.
fn run_count(output: &str) -> usize {
    output.matches("args=").count()
}

#[test]
fn trigger_registration_listing_and_deletion_follow_existing_command_names() {
    let (_dir, root) = temp_root();
    let mut state = watching(&root);

    let registered = register_trigger(
        &mut state,
        &root,
        json!({"name":"build","command":["echo","ok"]}),
    );
    assert_eq!(registered["triggerid"], "build");
    assert_eq!(registered["disposition"], "created");

    let listed = state.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(listed[0]["triggers"][0]["name"], "build");

    let deleted = state.handle_request(
        &[json!("trigger-del"), json!(root), json!("build")],
        "/tmp/sock",
    );
    assert_eq!(deleted[0]["deleted"], true);
}

#[test]
fn legacy_trigger_syntax_is_normalized_to_the_expected_definition_shape() {
    let (_dir, root) = temp_root();
    let mut state = watching(&root);

    let registered = state.handle_request(
        &[
            json!("trigger"),
            json!(root),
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
    let trigger = &listed[0]["triggers"][0];
    assert_eq!(trigger["name"], "build");
    assert_eq!(trigger["append_files"], true);
    assert_eq!(
        trigger["stdin"],
        json!(["name", "exists", "new", "size", "mode"])
    );
    assert_eq!(
        trigger["expression"],
        json!(["anyof", ["match", "*.rs", "wholename"]])
    );
    assert_eq!(trigger["command"], json!(["echo", "ok"]));
}

#[test]
fn restored_trigger_executes_for_new_changes_after_restart() {
    let (_dir, root) = temp_root();
    let (_state_dir, state_dir) = temp_root();
    let output = root.join("trigger-output.txt");
    let statefile = state_dir.join("state.json");

    let mut initial = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = initial.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    register_trigger(
        &mut initial,
        &root,
        recording_trigger_matching(
            "record-restored",
            &record_command(&root, &output),
            json!(["suffix", "txt"]),
        ),
    );

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert_eq!(warnings, [] as [std::string::String; 0]);

    let changed = root.join("after-restart.txt");
    std::fs::write(&changed, b"hello\n").unwrap();
    apply(&mut restored, &root, [(&changed, FileChangeKind::Create)]);

    wait_for_output(&mut restored, &output, "after-restart.txt");
}

#[test]
fn watch_deletion_clears_triggers_for_rewatched_roots() {
    let (_dir, root) = temp_root();
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({"name":"build","command":["echo","ok"]}),
    );

    let _ = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    let _ = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");

    let listed = state.handle_request(&[json!("trigger-list"), json!(root)], "/tmp/sock");
    assert_eq!(listed[0]["triggers"], json!([]));
}

#[test]
fn trigger_executes_for_existing_matching_files_immediately_after_registration() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), b"fn main() {}\n").unwrap();
    let mut state = watching(&root);

    let registered = register_trigger(
        &mut state,
        &root,
        recording_trigger_matching(
            "existing-rs",
            &record_command(&root, &output),
            json!(["suffix", "rs"]),
        ),
    );
    assert_eq!(registered["disposition"], "created");

    let contents = wait_for_output(&mut state, &output, "src/lib.rs");
    assert!(contents.contains("WATCHMAN_SINCE_IS_SET=\n"), "{contents}");
}

#[test]
fn replacing_trigger_re_evaluates_the_whole_tree() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    let command = record_command(&root, &output);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), b"fn main() {}\n").unwrap();
    let mut state = watching(&root);

    let created = register_trigger(
        &mut state,
        &root,
        recording_trigger_matching("replace-me", &command, json!(["suffix", "txt"])),
    );
    assert_eq!(created["disposition"], "created");

    let replaced = register_trigger(
        &mut state,
        &root,
        recording_trigger_matching("replace-me", &command, json!(["suffix", "rs"])),
    );
    assert_eq!(replaced["disposition"], "replaced");

    let contents = wait_for_output(&mut state, &output, "src/lib.rs");
    assert_eq!(
        run_count(&contents),
        1,
        "only the replacement should have run: {contents}"
    );
}

#[test]
fn trigger_executes_for_matching_changes_without_cpp_delegate() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    let mut state = watching(&root);

    let registered = register_trigger(
        &mut state,
        &root,
        recording_trigger_matching(
            "record-live",
            &record_command(&root, &output),
            json!(["suffix", "rs"]),
        ),
    );
    assert_eq!(registered["disposition"], "created");

    let changed = root.join("src/lib.rs");
    std::fs::create_dir_all(changed.parent().unwrap()).unwrap();
    std::fs::write(&changed, b"fn main() {}\n").unwrap();
    apply(&mut state, &root, [(&changed, FileChangeKind::Create)]);

    let contents = wait_for_output(&mut state, &output, "src/lib.rs");
    assert!(
        contents.contains("WATCHMAN_FILES_OVERFLOW=\n"),
        "{contents}"
    );
}

#[test]
fn trigger_sets_contract_env_and_relative_root_chdir() {
    let _state = process_state();
    let _sock = EnvVarGuard::set("WATCHMAN_SOCK", "/tmp/sock");

    let (_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("sub1/sub2")).unwrap();
    let output = root.join("trigger-output.txt");
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"contract-env",
            "command": record_command(&root, &output),
            "expression": ["suffix", "txt"],
            "relative_root": "sub1",
            "chdir": "sub2",
            "stdin": "/dev/null",
        }),
    );

    let changed = root.join("sub1/new.txt");
    std::fs::write(&changed, b"hello\n").unwrap();
    apply(&mut state, &root, [(&changed, FileChangeKind::Create)]);

    let contents = wait_for_output(&mut state, &output, "WATCHMAN_FILES_OVERFLOW=");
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
    for expected in [
        format!("cwd={expected_cwd}"),
        format!("WATCHMAN_ROOT={}", root.display()),
        "WATCHMAN_SOCK=/tmp/sock".to_string(),
        "WATCHMAN_TRIGGER=contract-env".to_string(),
        format!("WATCHMAN_RELATIVE_ROOT={}", root.join("sub1").display()),
    ] {
        assert!(
            contents.contains(&expected),
            "missing {expected}: {contents}"
        );
    }
}

#[test]
fn trigger_max_files_stdin_applies_to_structured_payload_and_sets_overflow() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"max-files",
            "command": record_command(&root, &output),
            "expression": ["suffix", "txt"],
            "stdin": ["name"],
            "max_files_stdin": 2,
        }),
    );

    let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
    let paths: Vec<PathBuf> = names.iter().map(|name| root.join(name)).collect();
    for path in &paths {
        std::fs::write(path, b"x\n").unwrap();
    }
    apply(
        &mut state,
        &root,
        paths.iter().map(|path| (path, FileChangeKind::Create)),
    );

    // The child records its environment before it drains stdin, so wait for the
    // complete JSON payload line rather than racing the child's stdin copy.
    let mut payload = None;
    wait_for_contents(&mut state, &output, "the stdin payload", |bytes| {
        payload = String::from_utf8_lossy(bytes)
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with('['))
            .and_then(|line| serde_json::from_str::<Value>(line).ok());
        payload.is_some()
    });
    let contents = std::fs::read_to_string(&output).unwrap();
    assert!(
        contents.contains("WATCHMAN_FILES_OVERFLOW=true"),
        "{contents}"
    );
    let len = payload.unwrap().as_array().unwrap().len();
    assert!(
        len > 0 && len <= 2,
        "stdin payload length out of range: {len}"
    );
}

// Trigger input is delivered to the child process as raw bytes: `NAME_PER_LINE`
// stdin and `append_files` arguments keep distinct non-UTF-8 names exact, and
// structured JSON stdin carries them with the explicit `$bytes` tag, instead of
// collapsing them through U+FFFD.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn trigger_delivers_exact_invalid_utf8_path_bytes_to_the_child() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (_dir, root) = temp_root();
    let (_raw_dir, raw_dir) = temp_root();
    let (_structured_dir, structured_dir) = temp_root();
    let (raw_script, stdin_out, args_out) = write_capture_script(&raw_dir);
    let (structured_script, payload_out, _) = write_capture_script(&structured_dir);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    std::fs::write(root.join("back\\slash"), b"bs").unwrap();

    let mut state = watching(&root);
    let registered = register_trigger(
        &mut state,
        &root,
        recording_trigger("byte-paths", &[raw_script.to_string_lossy().into_owned()]),
    );
    assert_eq!(registered["disposition"], "created");
    let registered = register_trigger(
        &mut state,
        &root,
        json!({
            "name": "structured-byte-paths",
            "command": [structured_script.to_string_lossy()],
            "stdin": ["name"],
        }),
    );
    assert_eq!(registered["disposition"], "created");

    let expected = vec![
        b"back\\slash".to_vec(),
        b"bad\xfe".to_vec(),
        b"bad\xff".to_vec(),
    ];
    let lines_of = |bytes: &[u8]| -> Vec<Vec<u8>> {
        let mut lines: Vec<Vec<u8>> = bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(<[u8]>::to_vec)
            .collect();
        lines.sort();
        lines
    };
    let stdin_bytes = wait_for_contents(&mut state, &stdin_out, "three stdin names", |bytes| {
        lines_of(bytes).len() == expected.len()
    });
    assert_eq!(
        lines_of(&stdin_bytes),
        expected,
        "NAME_PER_LINE stdin must carry the exact path bytes"
    );
    assert!(
        !stdin_bytes
            .windows(3)
            .any(|window| window == b"\xef\xbf\xbd"),
        "trigger stdin must not contain a U+FFFD alias"
    );
    let arg_bytes = wait_for_contents(&mut state, &args_out, "three arguments", |bytes| {
        lines_of(bytes).len() == expected.len()
    });
    assert_eq!(
        lines_of(&arg_bytes),
        expected,
        "append_files arguments must carry the exact path bytes"
    );

    let payload = wait_for_contents(
        &mut state,
        &payload_out,
        "the structured payload",
        |bytes| !bytes.is_empty(),
    );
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
        .map(|name| rendered_path(name).expect("structured stdin name"))
        .collect();
    names.sort();
    assert_eq!(names, expected);
}

#[cfg(unix)]
#[test]
fn trigger_command_failure_is_non_fatal_for_watched_root() {
    let (_dir, root) = temp_root();
    let ran = root.join("ran.txt");
    let script = root.join("fail-trigger.sh");
    write_executable(
        &script,
        format!("#!/bin/sh\necho ran >> '{}'\nexit 7\n", ran.display()),
    );

    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"failing-trigger",
            "command":[script.to_string_lossy()],
            "expression": ["suffix", "txt"],
            "stdin": "/dev/null",
        }),
    );

    let changed = root.join("new.txt");
    std::fs::write(&changed, b"x\n").unwrap();
    apply(&mut state, &root, [(&changed, FileChangeKind::Create)]);
    wait_for_output(&mut state, &ran, "ran");

    let queried = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": ["name"]})],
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
    let (_dir, root) = temp_root();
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

    let mut state = watching(&root);
    let registered = register_trigger(
        &mut state,
        &root,
        json!({
            "name":"retry-spawn",
            "command":[script.to_string_lossy()],
            "append_files": true,
            "expression": ["suffix", "txt"],
        }),
    );
    assert_eq!(registered["disposition"], "created");

    apply(&mut state, &root, [(&changed, FileChangeKind::Create)]);

    #[cfg(unix)]
    write_executable(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            output.display()
        ),
    );
    #[cfg(not(unix))]
    {
        // Copying the helper binary under the previously-missing path keeps
        // the "spawn fails until the program exists" contract.
        std::fs::copy(env!("CARGO_BIN_EXE_wtrig_helper"), &script).unwrap();
    }

    let retry = root.join("retry.txt");
    apply(&mut state, &root, [(&retry, FileChangeKind::Modify)]);
    wait_for_output(&mut state, &output, "new.txt");
}

#[cfg(unix)]
#[test]
fn trigger_argument_overflow_keeps_work_for_a_smaller_retry() {
    let (_dir, root) = temp_root();
    let (_gone_dir, gone) = temp_root();
    let output = root.join("trigger-output.txt");
    let script = root.join("record-arguments.sh");
    write_executable(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
            output.display()
        ),
    );

    // Keep every path comfortably under Darwin's PATH_MAX (1024 bytes) while
    // producing an argument vector whose total size exceeds ARG_MAX on both
    // macOS (1 MiB) and Linux (2 MiB), so the child cannot be spawned.
    let batch = root.join("batch");
    let mut argument_directory = batch.clone();
    for _ in 0..3 {
        argument_directory.push("d".repeat(200));
    }
    std::fs::create_dir_all(&argument_directory).unwrap();
    for index in 0..3_000 {
        let file = argument_directory.join(format!("{index:04}-{}.txt", "x".repeat(200)));
        std::fs::write(file, b"x").unwrap();
    }
    for index in 0..10 {
        std::fs::write(root.join(format!("keep-{index}.txt")), b"x").unwrap();
    }

    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"argument-overflow",
            "command":[script.to_string_lossy()],
            "append_files": true,
            "expression": ["suffix", "txt"],
        }),
    );

    apply(&mut state, &root, [(&batch, FileChangeKind::Modify)]);
    for _ in 0..3 {
        let _ = state.poll_runtime_activity();
    }
    assert!(
        !output.exists(),
        "the oversized argument vector must not run"
    );

    // The batch leaves the watched tree via a single rename to a sibling that
    // is outside the watch root. Deleting thousands of files in place would
    // emit a per-file FSEvents storm, which is irrelevant to this retry
    // contract and dominates the test runtime.
    std::fs::rename(&batch, gone.join("batch")).unwrap();
    apply(&mut state, &root, [(&batch, FileChangeKind::Delete)]);
    wait_for_output(&mut state, &output, "keep-0.txt");
}

#[cfg(unix)]
#[test]
fn trigger_stdin_backpressure_does_not_block_other_requests() {
    let (_dir, root) = temp_root();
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

    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"backpressure",
            "command": command,
            "stdin": "NAME_PER_LINE",
            "expression": ["suffix", "txt"],
        }),
    );

    let changed = root.join("changed.txt");
    std::fs::write(&changed, b"changed").unwrap();
    apply(&mut state, &root, [(&changed, FileChangeKind::Create)]);
    // The marker is the readiness signal that the child is running and has
    // stopped reading stdin (it sleeps without draining the pipe).
    wait_for_output(&mut state, &runs, "fail\n");
    let response = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert!(response[0]["pid"].is_number());
    assert!(
        !std::fs::read_to_string(&runs).unwrap().contains("exited"),
        "a child that stops reading stdin must not block another request"
    );

    // Once the failed child has exited, the retained work must not respawn on
    // its own.
    wait_for_output(&mut state, &runs, "fail exited\n");
    for _ in 0..5 {
        assert_eq!(
            state.poll_runtime_activity(),
            [] as [std::string::String; 0]
        );
    }
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap(),
        "fail\nfail exited\n",
        "stdin delivery failure must retain work without immediately respawning"
    );

    std::fs::write(&mode, "success\n").unwrap();
    let later = root.join("later.txt");
    std::fs::write(&later, b"later").unwrap();
    apply(&mut state, &root, [(&later, FileChangeKind::Create)]);
    let payload = wait_for_contents(&mut state, &output, "the retried payload", |bytes| {
        String::from_utf8_lossy(bytes).contains("later.txt")
    });
    assert!(
        payload
            .windows(initial_name.len())
            .any(|window| window == initial_name.as_bytes()),
        "retry after a later watcher outcome must retain the pre-failure work"
    );
    assert_eq!(
        std::fs::read_to_string(&runs).unwrap(),
        "fail\nfail exited\nsuccess\n"
    );
}

#[test]
fn non_matching_changes_advance_since_without_spawning_command() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        recording_trigger_matching(
            "record-rs-only",
            &record_command(&root, &output),
            json!(["suffix", "rs"]),
        ),
    );

    let ignored = root.join("src/not-rust.txt");
    std::fs::create_dir_all(ignored.parent().unwrap()).unwrap();
    std::fs::write(&ignored, b"hello\n").unwrap();
    apply(&mut state, &root, [(&ignored, FileChangeKind::Create)]);
    let matching = root.join("src/LIB.RS");
    std::fs::write(&matching, b"fn main() {}\n").unwrap();
    apply(&mut state, &root, [(&matching, FileChangeKind::Create)]);

    let contents = wait_for_output(&mut state, &output, "src/LIB.RS");
    assert_eq!(
        run_count(&contents),
        1,
        "the non-matching change must not have run the command: {contents}"
    );
    assert!(!contents.contains("not-rust.txt"), "{contents}");
}

#[test]
fn directory_move_event_selects_matching_descendants_for_trigger_queries() {
    let (_dir, root) = temp_root();
    let (_source_dir, source_root) = temp_root();
    let output = root.join("trigger-output.txt");
    let source = source_root.join("moved-in");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    std::fs::write(source.join("nested/lib.rs"), b"pub fn moved() {}\n").unwrap();

    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        json!({
            "name":"record-rs",
            "command": record_command(&root, &output),
            "append_files": true,
            "expression": ["suffix", "rs"],
        }),
    );

    let moved = root.join("moved");
    std::fs::rename(source, &moved).unwrap();
    apply(&mut state, &root, [(&moved, FileChangeKind::Create)]);

    wait_for_output(&mut state, &output, "moved/nested/lib.rs");
}

#[test]
fn multiple_watcher_outcomes_batch_into_single_trigger_execution_pass() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.txt");
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        recording_trigger("record-all", &record_command(&root, &output)),
    );

    let one = root.join("src/one.rs");
    let two = root.join("src/two.rs");
    apply(&mut state, &root, [(&one, FileChangeKind::Create)]);
    apply(&mut state, &root, [(&two, FileChangeKind::Create)]);

    let contents = wait_for_output(&mut state, &output, "src/two.rs");
    assert_eq!(
        run_count(&contents),
        1,
        "both outcomes should run in one pass: {contents}"
    );
    assert!(contents.contains("src/one.rs"), "{contents}");
}

#[test]
fn running_trigger_completes_before_accumulated_matching_work_runs() {
    let (_dir, root) = temp_root();
    let output = root.join("trigger-output.log");
    let mut state = watching(&root);
    register_trigger(
        &mut state,
        &root,
        recording_trigger_matching(
            "overlap",
            &sleepy_command(&root, &output),
            json!(["suffix", "txt"]),
        ),
    );

    let first = root.join("src/one.txt");
    std::fs::create_dir_all(first.parent().unwrap()).unwrap();
    std::fs::write(&first, b"one\n").unwrap();
    apply(&mut state, &root, [(&first, FileChangeKind::Create)]);
    wait_for_output(&mut state, &output, "start args=src/one.txt");

    let second = root.join("src/two.txt");
    std::fs::write(&second, b"two\n").unwrap();
    apply(&mut state, &root, [(&second, FileChangeKind::Create)]);

    let contents = wait_for_output(&mut state, &output, "end args=src/two.txt");
    let position = |needle: &str| {
        contents
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing from {contents}"))
    };
    assert!(
        position("end args=src/one.txt") < position("start args=src/two.txt"),
        "the second run must start only after the first finished: {contents}"
    );
}

/// Local saved-state storage for requests that must miss.
fn saved_state_query(cache_dir: &Path, storage: &str, project: &str) -> Value {
    json!({
        "fields": ["name"],
        "since": {
            "scm": {
                "mergebase-with": "main",
                "saved-state": {
                    "storage": storage,
                    "config": {"project": project, "local-storage-path": cache_dir}
                }
            }
        }
    })
}

#[test]
fn subscription_reports_saved_state_miss_in_ack_and_initial_result() {
    let (_dir, root) = temp_root();
    let (_cache_dir, cache_dir) = temp_root();
    init_git_repo(&root);
    let mut state = watching(&root);

    let subscribed = state.handle_request(
        &[
            json!("subscribe"),
            json!(root),
            json!("saved_state_sub"),
            saved_state_query(&cache_dir, "local", "demo"),
        ],
        "/tmp/sock",
    );
    assert_eq!(subscribed.len(), 2);
    for envelope in &subscribed {
        assert_eq!(
            envelope["saved-state-info"]["error"],
            "No suitable saved state found"
        );
    }
}

#[test]
fn saved_state_requests_preserve_existing_validation_errors() {
    let (_dir, root) = temp_root();
    let (_cache_dir, cache_dir) = temp_root();
    init_git_repo(&root);
    let mut state = watching(&root);
    let error = |state: &mut ProtocolState, query: Value| {
        state.handle_request(&[json!("query"), json!(root), query], "/tmp/sock")[0]["error"].clone()
    };

    assert_eq!(
        error(&mut state, saved_state_query(&cache_dir, "foo", "demo")),
        "invalid storage type 'foo'"
    );

    let mut missing_path = saved_state_query(&cache_dir, "local", "demo");
    missing_path["since"]["scm"]["saved-state"]["config"]
        .as_object_mut()
        .unwrap()
        .remove("local-storage-path");
    assert_eq!(
        error(&mut state, missing_path),
        "'local-storage-path' must be present in saved state config"
    );

    let mut fail_if_missing = saved_state_query(&cache_dir, "local", "demo");
    fail_if_missing["fail_if_no_saved_state"] = json!(true);
    assert_eq!(
        error(&mut state, fail_if_missing),
        "watchman::QueryExecError: query failed: The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error"
    );

    assert_eq!(
        error(
            &mut state,
            saved_state_query(&cache_dir, "local", "../outside")
        ),
        "'project' must be a relative path"
    );
}

#[cfg(unix)]
#[test]
fn configured_delegate_replays_restored_watches_and_triggers() {
    let (_dir, root) = temp_root();
    let (_state_dir, state_dir) = temp_root();
    let statefile = state_dir.join("state.json");
    let socket_path = state_dir.join("sock");

    let mut initial = ProtocolState::with_statefile(Some(statefile.clone()));
    let _ = initial.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    let trigger = json!({"name":"persisted","command":["echo","ok"]});
    register_trigger(&mut initial, &root, trigger.clone());

    let (mut restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert_eq!(warnings, [] as [std::string::String; 0]);

    let delegate = CppDelegate::for_rust_daemon(&socket_path, None, None, None);
    let requests = capture_delegate_requests(&socket_path.with_file_name("sock.cpp"), 3);
    restored.configure_cpp_delegate(delegate).unwrap();
    let requests = requests.join().unwrap();

    assert_eq!(requests[0], vec![json!("watch-del-all")]);
    assert_eq!(requests[1], vec![json!("watch-project"), json!(root)]);
    assert_eq!(requests[2], vec![json!("trigger"), json!(root), trigger]);
}

#[cfg(unix)]
#[test]
fn trigger_registration_resyncs_cpp_delegate_with_current_definitions() {
    let (_dir, root) = temp_root();
    let (_socket_dir, socket_dir) = temp_root();
    let socket_path = socket_dir.join("sock");
    let mut state = watching(&root);

    let delegate = CppDelegate::for_rust_daemon(&socket_path, None, None, None);
    let requests = capture_delegate_requests(&socket_path.with_file_name("sock.cpp"), 5);
    state.configure_cpp_delegate(delegate).unwrap();

    let trigger = json!({"name":"live","command":["echo","ok"]});
    let registered = register_trigger(&mut state, &root, trigger.clone());
    assert_eq!(registered["disposition"], "created");

    let requests = requests.join().unwrap();
    assert_eq!(requests[0], vec![json!("watch-del-all")]);
    assert_eq!(requests[1], vec![json!("watch-project"), json!(root)]);
    assert_eq!(requests[2], vec![json!("watch-del-all")]);
    assert_eq!(requests[3], vec![json!("watch-project"), json!(root)]);
    assert_eq!(requests[4], vec![json!("trigger"), json!(root), trigger]);
}

/// A spawnable trigger `command` array recording like `record-trigger.sh`.
/// On Unix the generated script runs directly; hosts without a POSIX shell
/// register the `wtrig-helper` binary, which replays the same contract.
fn record_command(root: &Path, output: &Path) -> Vec<String> {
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

/// A trigger whose behaviour follows the `mode` file: in `fail` mode it stops
/// reading stdin and exits a second later, otherwise it copies stdin to
/// `output`. `runs` logs each start and each failed exit.
#[cfg(unix)]
fn stdin_mode_command(root: &Path, mode: &Path, runs: &Path, output: &Path) -> Vec<String> {
    let script = root.join("stdin-trigger.sh");
    write_executable(
        &script,
        format!(
            "#!/bin/sh\nmode=$(cat '{mode}')\nprintf '%s\\n' \"$mode\" >> '{runs}'\nif [ \"$mode\" = fail ]; then sleep 1; printf 'fail exited\\n' >> '{runs}'; else cat > '{output}'; fi\n",
            mode = mode.display(),
            runs = runs.display(),
            output = output.display(),
        ),
    );
    vec![script.to_string_lossy().into_owned()]
}

/// `sleepy-trigger.sh` equivalent for the overlap-replace test.
fn sleepy_command(root: &Path, output: &Path) -> Vec<String> {
    #[cfg(unix)]
    {
        let script = root.join("sleepy-trigger.sh");
        let out = output.display();
        write_executable(
            &script,
            format!(
                "#!/bin/sh\nprintf 'start args=%s\\n' \"$*\" >> \"{out}\"\nsleep 1\nprintf 'end args=%s\\n' \"$*\" >> \"{out}\"\n"
            ),
        );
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

// Writes a helper script that records its raw stdin and each argument as
// newline-terminated bytes so tests can compare exact path bytes.
#[cfg(unix)]
fn write_capture_script(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let script = dir.join("capture.sh");
    let stdin_out = dir.join("stdin.bin");
    let args_out = dir.join("args.bin");
    write_executable(
        &script,
        format!(
            "#!/bin/sh\ncat > '{}'\n: > '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n",
            stdin_out.display(),
            args_out.display(),
            args_out.display(),
        ),
    );
    (script, stdin_out, args_out)
}

#[cfg(unix)]
fn capture_delegate_requests(
    socket_path: &Path,
    expected_connections: usize,
) -> thread::JoinHandle<Vec<Vec<Value>>> {
    let listener = UnixListener::bind(socket_path).unwrap();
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
