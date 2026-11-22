/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::symlink;

mod common;

use common::{CLOCK_SYNC_TIMEOUT_MS, process_state, temp_root, wait_until};
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::signals;

fn string_set(value: &serde_json::Value) -> BTreeSet<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn debug_status_of_an_idle_daemon_reports_no_roots_or_connections() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let status = state.handle_request(&[json!("debug-status")], "/tmp/sock");

    assert_eq!(status[0]["roots"], json!([]));
    assert_eq!(status[0]["connections"], json!(0));
    assert_eq!(status[0]["current_global_lock_hold_ms"], json!(0.0));
}

#[test]
fn shutdown_server_sets_stop_state() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("shutdown-server")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["shutdown-server"], true);
    assert!(signals::should_stop());
}

#[test]
fn json_get_sockname_surface() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-sockname")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["sockname"], "/tmp/sock");
    assert!(responses[0].get("unix_domain").is_none());
}

#[test]
fn unknown_command_surface() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("unknown-command")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("unknown command unknown-command"));
}

#[test]
fn empty_request_surface_matches_upstream_invalid_command_shape() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
    );
}

#[test]
fn non_string_command_surface_matches_upstream_invalid_command_shape() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!({"not":"a command"})], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command: expected element 0 to be the command name"
    );
}
#[test]
fn unwatched_root_errors_match_upstream_root_resolve_shape() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": ["name"]})],
        "/tmp/sock",
    );

    let err = responses[0]["error"].as_str().unwrap();
    assert_eq!(
        err,
        format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {}: failed to resolve root: directory {} is not watched",
            root.display(),
            root.display()
        )
    );
}

#[test]
fn subscribe_initial_and_unilateral_surface() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state
        .handle_request_for_session(&mut session, &[json!("watch"), json!(root)], "/tmp/sock")
        .envelopes();
    let responses = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["subscribe"], "my_sub");
    assert_eq!(responses[1]["subscription"], "my_sub");
    assert_eq!(responses[1]["unilateral"], true);

    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(duplicate.len(), 2);
    assert_eq!(
        duplicate[0]["warning"],
        "subscription name 'my_sub' is not unique"
    );
}

#[test]
fn version_with_capability_negotiation_surface() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": ["cmd-get-pid"],
                "required": ["cmd-unknown-capability"]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(responses.len(), 1);
    // Legacy consumers such as Django gate Watchman support on >= 4.9.
    let version = responses[0]["version"].as_str().unwrap();
    let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap());
    assert!(
        (parts.next().unwrap(), parts.next().unwrap()) >= (4, 9),
        "unexpected protocol version {version}"
    );
    assert!(responses[0].get("buildinfo").is_none());
    assert_eq!(responses[0]["capabilities"]["cmd-get-pid"], true);
    assert_eq!(
        responses[0]["capabilities"]["cmd-unknown-capability"],
        false
    );
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("client required capabilities ["));
}

/// Capabilities the daemon advertises on this OS according to the
/// compatibility profile.
fn advertised_capabilities() -> BTreeSet<String> {
    let profile: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/compatibility-profile.json")).unwrap();
    let protocol = &profile["protocol"];
    let mut advertised = string_set(&protocol["advertised_capabilities"]);
    advertised.extend(
        protocol["platform_native_watcher_capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|watcher| watcher["os"] == std::env::consts::OS)
            .map(|watcher| watcher["capability"].as_str().unwrap().to_owned()),
    );
    advertised
}

#[test]
fn listed_capabilities_match_the_compatibility_profile() {
    let _state = process_state();
    let profile: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/compatibility-profile.json")).unwrap();

    let mut state = ProtocolState::default();
    let listed = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(
        string_set(&listed[0]["capabilities"]),
        advertised_capabilities()
    );

    for omitted in string_set(&profile["protocol"]["omitted_optional_capabilities"]) {
        let negotiated = state.handle_request(
            &[json!("version"), json!({"optional": [omitted]})],
            "/tmp/sock",
        );
        assert_eq!(negotiated[0]["capabilities"][omitted], false);
    }
}

#[test]
fn every_advertised_capability_has_an_executable_witness() {
    let _state = process_state();
    let (_dir, root) = temp_root();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("sub/capability.txt"), b"present").unwrap();

    let advertised = advertised_capabilities();

    let mut state = ProtocolState::default();
    let capability_names: Vec<_> = advertised.iter().cloned().collect();
    let negotiated = state.handle_request(
        &[json!("version"), json!({"optional": capability_names})],
        "/tmp/sock",
    );
    for capability in &advertised {
        assert_eq!(negotiated[0]["capabilities"][capability], true);
    }

    let watch = state.handle_request(&[json!("watch-project"), json!(&root)], "/tmp/sock");
    assert_eq!(watch[0]["watcher"], common::PLATFORM_WATCHER);
    let mut witnessed = BTreeSet::from([common::PLATFORM_WATCHER_CAPABILITY.to_owned()]);

    witness_query_capabilities(&mut state, &root, &mut witnessed);
    witness_commands(&mut state, &root, &mut witnessed);

    let bser = serde_bser::serialize_with_options(
        Vec::new(),
        json!(["version"]),
        serde_bser::SerializerOptions::v2(3),
    )
    .unwrap();
    assert!(bser.starts_with(b"\0\x02"));
    witnessed.insert("bser-v2".to_owned());

    assert_eq!(
        witnessed, advertised,
        "every advertised capability needs a witness"
    );
}

fn witness_commands(
    state: &mut ProtocolState,
    root: &std::path::Path,
    witnessed: &mut BTreeSet<String>,
) {
    let successful = [
        (
            "cmd-clock",
            vec![
                json!("clock"),
                json!(root),
                json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
            ],
        ),
        ("cmd-find", vec![json!("find"), json!(root)]),
        ("cmd-get-config", vec![json!("get-config"), json!(root)]),
        ("cmd-get-pid", vec![json!("get-pid")]),
        ("cmd-get-sockname", vec![json!("get-sockname")]),
        ("cmd-list-capabilities", vec![json!("list-capabilities")]),
        (
            "cmd-query",
            vec![json!("query"), json!(root), json!({"fields": ["name"]})],
        ),
        (
            "cmd-trigger",
            vec![
                json!("trigger"),
                json!(root),
                json!({"name":"witness","command":["echo","ok"]}),
            ],
        ),
        ("cmd-trigger-list", vec![json!("trigger-list"), json!(root)]),
        (
            "cmd-trigger-del",
            vec![json!("trigger-del"), json!(root), json!("witness")],
        ),
        ("cmd-version", vec![json!("version")]),
        ("cmd-watch-list", vec![json!("watch-list")]),
        ("cmd-watch-del-all", vec![json!("watch-del-all")]),
    ];
    for (capability, request) in successful {
        let response = state.handle_request(&request, "/tmp/sock");
        assert!(
            response[0].get("error").is_none(),
            "{capability}: {response:?}"
        );
        witnessed.insert(capability.to_owned());
    }

    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert!(watch[0].get("error").is_none());
    witnessed.insert("cmd-watch-project".to_owned());
    let deleted = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);
    witnessed.insert("cmd-watch-del".to_owned());

    let shutdown = state.handle_request(&[json!("shutdown-server")], "/tmp/sock");
    assert_eq!(shutdown[0]["shutdown-server"], true);
    witnessed.insert("cmd-shutdown-server".to_owned());
}

fn witness_query_capabilities(
    state: &mut ProtocolState,
    root: &std::path::Path,
    witnessed: &mut BTreeSet<String>,
) {
    let fields = [
        "cclock",
        "content.sha1hex",
        "atime",
        "atime_f",
        "atime_ms",
        "atime_ns",
        "atime_us",
        "ctime",
        "ctime_f",
        "ctime_ms",
        "ctime_ns",
        "ctime_us",
        "dev",
        "exists",
        "gid",
        "ino",
        "mode",
        "mtime",
        "mtime_f",
        "mtime_ms",
        "mtime_ns",
        "mtime_us",
        "name",
        "new",
        "nlink",
        "oclock",
        "size",
        "symlink_target",
        "type",
        "uid",
    ];
    successful_query(state, root, json!({"fields": fields}));
    witnessed.extend(fields.map(|field| format!("field-{field}")));

    let expressions = [
        ("term-allof", json!(["allof", "true", "exists"])),
        ("term-anyof", json!(["anyof", "true", "false"])),
        (
            "term-dirname",
            json!(["dirname", "sub", ["depth", "ge", 0]]),
        ),
        ("term-empty", json!(["empty"])),
        ("term-exists", json!(["exists"])),
        ("term-false", json!("false")),
        (
            "term-idirname",
            json!(["idirname", "SUB", ["depth", "ge", 0]]),
        ),
        ("term-imatch", json!(["imatch", "*.TXT", "wholename"])),
        ("term-iname", json!(["iname", "CAPABILITY.TXT"])),
        (
            "term-ipcre",
            json!(["ipcre", "CAPABILITY\\.TXT$", "wholename"]),
        ),
        ("term-match", json!(["match", "*.txt", "wholename"])),
        ("term-name", json!(["name", "capability.txt"])),
        ("term-not", json!(["not", "false"])),
        (
            "term-pcre",
            json!(["pcre", "capability\\.txt$", "wholename"]),
        ),
        ("term-since", json!(["since", "c:0:0"])),
        ("term-size", json!(["size", "ge", 0])),
        ("term-suffix", json!(["suffix", "txt"])),
        ("term-true", json!("true")),
        ("term-type", json!(["type", "f"])),
    ];
    for (capability, expression) in expressions {
        successful_query(
            state,
            root,
            json!({"fields": ["name"], "expression": expression}),
        );
        witnessed.insert(capability.to_owned());
    }

    successful_query(state, root, json!({"fields": ["name"], "glob": ["*.txt"]}));
    witnessed.insert("glob_generator".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "relative_root": "sub"}),
    );
    witnessed.insert("relative_root".to_owned());
    successful_query(state, root, json!({"fields": ["name"], "suffix": ["txt"]}));
    witnessed.insert("suffix-set".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "dedup_results": true}),
    );
    witnessed.insert("dedup_results".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "expression": ["match", "**/*.txt", "wholename"]}),
    );
    witnessed.extend(["wildmatch".to_owned(), "wildmatch-multislash".to_owned()]);

    let clock = state.handle_request(
        &[
            json!("clock"),
            json!(root),
            json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
        ],
        "/tmp/sock",
    );
    assert!(clock[0]["clock"].as_str().is_some(), "{clock:?}");
    witnessed.insert("clock-sync-timeout".to_owned());
}

fn successful_query(state: &mut ProtocolState, root: &std::path::Path, query: serde_json::Value) {
    let response = state.handle_request(&[json!("query"), json!(root), query], "/tmp/sock");
    assert!(response[0].get("error").is_none(), "{response:?}");
}

#[test]
fn version_required_capability_error_matches_upstream_spacing() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "required": ["cmd-unknown-capability-a", "cmd-unknown-capability-b"]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(
        responses[0]["error"],
        "client required capabilities [cmd-unknown-capability-a, cmd-unknown-capability-b] not supported by this server"
    );
}
#[test]
fn version_without_capability_queries_omit_capabilities_and_buildinfo() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("version")], "/tmp/sock");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["version"], watchman::PROTOCOL_VERSION);
    assert!(responses[0].get("buildinfo").is_none());
    assert!(responses[0].get("capabilities").is_none());
}

#[test]
fn global_log_level_matches_upstream_surface() {
    let _state = process_state();
    watchman::logging::reset_for_test();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("global-log-level"), json!("off")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["log_level"], "off");
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Off
    );
}

#[test]
fn find_wraps_query_engine_for_default_and_pattern_queries() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("foo.c"), b"int main() {}\n").unwrap();
    std::fs::write(root.join("bar.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let find_all = state.handle_request(&[json!("find"), json!(root)], "/tmp/sock");
    let all_files = find_all[0]["files"].as_array().unwrap();
    assert!(all_files.iter().any(|entry| entry["name"] == "foo.c"));
    assert!(all_files.iter().any(|entry| entry["name"] == "bar.txt"));
    assert!(find_all[0]["clock"].as_str().is_some());

    let find_pcre = state.handle_request(
        &[json!("find"), json!(root), json!("-p"), json!(".*\\.txt$")],
        "/tmp/sock",
    );
    let pcre_files = find_pcre[0]["files"].as_array().unwrap();
    assert_eq!(pcre_files.len(), 1);
    assert_eq!(pcre_files[0]["name"], "bar.txt");
}

#[test]
fn get_config_returns_only_local_watchmanconfig_or_empty_object() {
    let _state = process_state();
    let (_empty_root_dir, empty_root) = temp_root();
    std::fs::write(empty_root.join(".watchmanconfig"), b"{}\n").unwrap();

    let (_configured_root_dir, configured_root) = temp_root();
    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let empty_watch =
        state.handle_request(&[json!("watch-project"), json!(empty_root)], "/tmp/sock");
    assert_eq!(
        empty_watch[0]["watch"],
        empty_root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    state.handle_request(
        &[json!("watch-project"), json!(configured_root)],
        "/tmp/sock",
    );

    let empty = state.handle_request(&[json!("get-config"), json!(empty_root)], "/tmp/sock");
    assert_eq!(empty[0]["config"], json!({}));

    let local = state.handle_request(&[json!("get-config"), json!(configured_root)], "/tmp/sock");
    assert_eq!(
        local[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );

    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"updated","ignore_dirs":["gen"]}"#,
    )
    .unwrap();
    let stale = state.handle_request(&[json!("get-config"), json!(configured_root)], "/tmp/sock");
    assert_eq!(
        stale[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );
}

#[test]
fn log_commands_validate_and_write_to_the_configured_logfile() {
    let _state = process_state();
    watchman::logging::reset_for_test();
    let (_dir, log_dir) = temp_root();
    let log_path = log_dir.join("watchman.log");
    watchman::logging::initialize(Some(&log_path), watchman::logging::LogLevel::Err, false)
        .unwrap();

    let mut state = ProtocolState::default();

    let wrong_arity = state.handle_request(&[json!("log-level")], "/tmp/sock");
    assert!(
        wrong_arity[0]["error"]
            .as_str()
            .unwrap()
            .contains("wrong number of arguments")
    );

    let invalid_level = state.handle_request(&[json!("log-level"), json!("invalid")], "/tmp/sock");
    assert!(
        invalid_level[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid log level")
    );

    let set_level = state.handle_request(&[json!("log-level"), json!("debug")], "/tmp/sock");
    assert_eq!(set_level[0]["log_level"], "debug");
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Debug
    );

    let get_log = state.handle_request(&[json!("get-log")], "/tmp/sock");
    assert_eq!(get_log[0]["log"], json!(log_path.display().to_string()));

    let logged = state.handle_request(
        &[json!("log"), json!("debug"), json!("log surface test line")],
        "/tmp/sock",
    );
    assert_eq!(logged[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("log surface test line"));

    let off = state.handle_request(&[json!("log-level"), json!("off")], "/tmp/sock");
    assert_eq!(off[0]["log_level"], "off");
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Off
    );

    let logged_while_off = state.handle_request(
        &[json!("log"), json!("debug"), json!("suppressed line")],
        "/tmp/sock",
    );
    assert_eq!(logged_while_off[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(!contents.contains("suppressed line"));
}

#[test]
fn global_log_level_errors_use_global_command_name() {
    let _state = process_state();
    watchman::logging::reset_for_test();

    let mut state = ProtocolState::default();

    let wrong_arity = state.handle_request(&[json!("global-log-level")], "/tmp/sock");
    assert_eq!(
        wrong_arity[0]["error"],
        json!("wrong number of arguments to 'global-log-level'")
    );

    let invalid_level =
        state.handle_request(&[json!("global-log-level"), json!("invalid")], "/tmp/sock");
    assert_eq!(
        invalid_level[0]["error"],
        json!("invalid log level for 'global-log-level'")
    );
}

#[test]
fn verbose_flag_implies_debug_level_when_no_logfile_is_set() {
    let _state = process_state();
    watchman::logging::reset_for_test();
    watchman::logging::initialize(None, watchman::logging::LogLevel::Err, true).unwrap();

    assert!(watchman::logging::is_verbose());
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Debug
    );

    watchman::logging::reset_for_test();
}

#[test]
fn verbose_flag_keeps_explicit_log_level_when_logfile_is_set() {
    let _state = process_state();
    watchman::logging::reset_for_test();
    let (_dir, log_dir) = temp_root();
    let log_path = log_dir.join("watchman.log");
    watchman::logging::initialize(Some(&log_path), watchman::logging::LogLevel::Err, true).unwrap();

    assert!(watchman::logging::is_verbose());
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Err
    );

    watchman::logging::write_log(watchman::logging::LogLevel::Err, "verbose-with-logfile").unwrap();

    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("verbose-with-logfile"));

    watchman::logging::reset_for_test();
}

#[test]
fn poll_runtime_activity_runs_age_out_on_configured_cadence() {
    let _state = process_state();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
    )
    .unwrap();
    let deleted = root.join("deleted.txt");
    std::fs::write(&deleted, b"gone soon").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let root_resolution = state
        .roots_for_test()
        .resolve_existing(&root)
        .unwrap()
        .unwrap();
    let view = root_resolution.root.view();

    view.set_named_cursor("stale", 0);

    std::fs::remove_file(&deleted).unwrap();
    state.apply_watcher_outcome_for_test(
        &root,
        watchman::watcher::WatcherOutcome::ApplyEvents(vec![watchman::watcher::FileChange {
            path: deleted,
            kind: watchman::watcher::FileChangeKind::Delete,
        }]),
    );

    assert!(
        view.snapshot_files()
            .iter()
            .any(|record| record.path == std::path::Path::new("deleted.txt") && !record.exists)
    );
    assert_eq!(view.named_cursor("stale"), Some(0));

    poll_until(&mut state, "the delete record to age out", |_| {
        !view
            .snapshot_files()
            .iter()
            .any(|record| record.path == std::path::Path::new("deleted.txt"))
    });
    assert_eq!(view.named_cursor("stale"), None);
}

#[test]
fn daemon_session_subscriptions_prevent_idle_reap() {
    let _state = process_state();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let watch = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(watch.envelopes().len(), 1);

    let subscribe = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(subscribe.envelopes().len(), 2);
    state.sync_daemon_session_subscriptions(1, &session);

    assert_retained_past_idle_reap(&mut state, &root);

    state.clear_daemon_session_subscriptions(1);
    poll_until(
        &mut state,
        "the root to be reaped after session cleanup",
        |state| !is_watched(state, &root),
    );
}

#[test]
fn watch_del_purges_daemon_subscription_tracking_for_rewatched_root() {
    let _state = process_state();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root)],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    state.reconcile_daemon_session_subscriptions(1, &mut session);

    let _ = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    let _ = state.handle_request_for_session(&mut session, &[json!("version")], "/tmp/sock");
    state.reconcile_daemon_session_subscriptions(1, &mut session);
    let _ = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");

    poll_until(
        &mut state,
        "the re-watched root to be reaped once watch-del purged stale subscriptions",
        |state| !is_watched(state, &root),
    );
}

#[cfg(unix)]
#[test]
fn sighup_reload_applies_global_idle_reap_age_but_keeps_local_override() {
    let _state = process_state();
    let (_dir, base) = temp_root();
    let reloaded = base.join("reloaded-root");
    let overridden = base.join("overridden-root");
    for root in [&reloaded, &overridden] {
        std::fs::create_dir(root).unwrap();
    }
    std::fs::write(reloaded.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(
        overridden.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let config = base.join("global.json");
    std::fs::write(&config, b"{\"idle_reap_age_seconds\": 60}\n").unwrap();
    let _config = common::GlobalConfig::load(&config);

    let mut state = ProtocolState::default();
    for root in [&reloaded, &overridden] {
        let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
        assert_eq!(watch.len(), 1);
    }

    std::fs::write(&config, b"{\"idle_reap_age_seconds\": 1}\n").unwrap();
    signals::handle_signal_for_test(libc::SIGHUP);
    assert!(signals::should_reload());
    assert!(!signals::should_stop());

    poll_until(
        &mut state,
        "the root without an override to be reaped under the reloaded age",
        |state| !is_watched(state, &reloaded),
    );
    assert!(!signals::should_reload());
    assert!(
        is_watched(&state, &overridden),
        "root-local idle_reap_age_seconds should override the reloaded global config"
    );
}

#[test]
fn get_pid_returns_numeric_pid() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert!(responses[0]["pid"].as_u64().is_some());
}

#[test]
fn clock_and_watch_delete_follow_shared_state_model() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(
        watch[0]["watch"],
        json!(std::fs::canonicalize(&root).unwrap())
    );

    let clock = state.handle_request(
        &[json!("clock"), json!(root), json!({"sync_timeout": 0})],
        "/tmp/sock",
    );
    assert!(clock[0]["clock"].as_str().unwrap().starts_with("c:"));

    let deleted = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));
}

#[test]
fn watch_project_query_clock_and_watch_list_reflect_live_watcher_mutations() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);
    assert_eq!(
        watch[0]["watcher"].as_str().unwrap(),
        common::PLATFORM_WATCHER
    );

    let created = root.join("live-created.txt");
    std::fs::write(&created, b"first").unwrap();

    wait_until("the created file to be queryable", || {
        let queried = state.handle_request(
            &[
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "expression": ["name", "live-created.txt"]}),
            ],
            "/tmp/sock",
        );
        queried[0]
            .get("files")
            .and_then(|files| files.as_array())
            .is_some_and(|files| {
                files.iter().any(|entry| {
                    if let Some(name) = entry.as_str() {
                        return name == "live-created.txt";
                    }
                    entry
                        .get("name")
                        .and_then(|name| name.as_str())
                        .is_some_and(|name| name == "live-created.txt")
                })
            })
    });

    let clock = state.handle_request(
        &[json!("clock"), json!(root), json!({"sync_timeout": 0})],
        "/tmp/sock",
    );
    assert!(clock[0]["clock"].as_str().unwrap().starts_with("c:"));

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    let roots = watch_list[0]["roots"].as_array().unwrap();
    let canonical = json!(std::fs::canonicalize(&root).unwrap());
    assert!(roots.iter().any(|entry| entry == &canonical));

    std::fs::remove_file(created).unwrap();
}

#[test]
fn watcher_identity_is_consistent_across_watch_and_debug_surfaces() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    let configured_watcher = common::PLATFORM_WATCHER;
    std::fs::write(
        root.join(".watchmanconfig"),
        format!("{{\n  \"watcher\": \"{configured_watcher}\"\n}}\n"),
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())], "/tmp/sock");
    assert_eq!(watch.len(), 1);
    assert_eq!(watch[0]["watcher"], json!(configured_watcher));

    let root_status = state.handle_request(
        &[json!("debug-root-status"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(
        root_status[0]["root_status"]["watcher"],
        watch[0]["watcher"]
    );

    let watcher_info =
        state.handle_request(&[json!("debug-watcher-info"), json!(root)], "/tmp/sock");
    assert_eq!(
        watcher_info[0]["watcher-debug-info"]["watcher"],
        watch[0]["watcher"]
    );
}

#[test]
fn unimplemented_configured_watcher_is_not_advertised() {
    let _state = process_state();
    let (_config_dir, config_dir) = temp_root();
    let config = config_dir.join("global.json");
    std::fs::write(
        &config,
        format!(
            "{{\n  \"watcher\": \"{}\"\n}}\n",
            configured_extra_watcher_name()
        ),
    )
    .unwrap();
    let _config = common::GlobalConfig::load(&config);

    let mut state = ProtocolState::default();
    let before = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    common::PLATFORM_WATCHER_CAPABILITY,
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        before[0]["capabilities"][common::PLATFORM_WATCHER_CAPABILITY],
        true
    );
    assert_eq!(
        before[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );

    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())], "/tmp/sock");
    let error = watch[0]["error"].as_str().unwrap();
    assert!(error.contains(&format!(
        "unsupported watcher backend `{}`",
        configured_extra_watcher_name()
    )));

    let listed = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = listed[0]["capabilities"].as_array().unwrap();
    assert!(
        caps.iter()
            .any(|value| value == common::PLATFORM_WATCHER_CAPABILITY)
    );
    assert!(
        !caps
            .iter()
            .any(|value| value == configured_extra_watcher_capability())
    );

    let after = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    common::PLATFORM_WATCHER_CAPABILITY,
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        after[0]["capabilities"][common::PLATFORM_WATCHER_CAPABILITY],
        true
    );
    assert_eq!(
        after[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );
}

fn configured_extra_watcher_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "kqueue"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "eden"
    }
}

fn configured_extra_watcher_capability() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "watcher-kqueue"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "watcher-eden"
    }
}

#[test]
fn poll_runtime_activity_reaps_idle_roots_without_triggers_or_subscribers() {
    let _state = process_state();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    poll_until(&mut state, "the idle root to be reaped", |state| {
        !is_watched(state, &root)
    });
    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));
}

#[test]
fn poison_state_blocks_non_lifecycle_requests_with_stable_message() {
    let _state = process_state();
    watchman::poison::set_poison_state(
        "test-path",
        std::time::SystemTime::UNIX_EPOCH,
        "open",
        &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    );

    let mut state = ProtocolState::default();
    let watch_one =
        state.handle_request(&[json!("watch"), json!(std::env::temp_dir())], "/tmp/sock");
    let watch_two =
        state.handle_request(&[json!("watch"), json!(std::env::temp_dir())], "/tmp/sock");

    let err_one = watch_one[0]["error"].as_str().unwrap();
    let err_two = watch_two[0]["error"].as_str().unwrap();
    assert_eq!(err_one, err_two);
    assert!(err_one.contains("All requests will continue to fail"));

    let pid = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert!(pid[0]["pid"].as_u64().is_some());

    watchman::poison::clear_poison_state_for_test();
}

#[test]
fn debug_poison_returns_message_string_not_boolean() {
    let _state = process_state();
    watchman::poison::clear_poison_state_for_test();

    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[json!("debug-poison"), json!("/tmp/test-root")],
        "/tmp/sock",
    );
    assert_eq!(responses.len(), 1);
    let response = &responses[0];

    // Should have a "poison" field with the actual message string (not a boolean).
    let poison = response["poison"]
        .as_str()
        .expect("poison should be a string");
    assert!(poison.contains("A non-recoverable condition has triggered"));
    assert!(poison.contains("/tmp/test-root"));
    assert!(poison.contains("All requests will continue to fail"));

    // Should NOT have a "poisoned" boolean field.
    assert!(
        response.get("poisoned").is_none(),
        "response should not include 'poisoned' field, got: {response}"
    );

    watchman::poison::clear_poison_state_for_test();
}

#[test]
fn non_owner_cannot_mutate_watch_state_or_shutdown() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let (_alt_root_dir, alt_root) = temp_root();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();

    let initial_watch = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(initial_watch[0].get("watch").is_some());

    let drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert_eq!(drop_privs[0]["owner"], false);

    let rewatch_existing = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(rewatch_existing[0].get("watch").is_some());

    let watch_new_root = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(alt_root)],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        watch_new_root[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let watch_del = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch-del"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        watch_del[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let trigger = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("trigger"),
                json!(root.clone()),
                json!({
                    "name": "non-owner-trigger",
                    "command": ["/bin/true"],
                }),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        trigger[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let shutdown = state
        .handle_request_for_session(&mut session, &[json!("shutdown-server")], "/tmp/sock")
        .envelopes();
    assert!(
        shutdown[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}

#[test]
fn socket_requests_require_absolute_root_paths() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let relative_watch = state.handle_request(&[json!("watch"), json!(".")], "/tmp/sock");
    assert!(
        relative_watch[0]["error"]
            .as_str()
            .unwrap()
            .contains("absolute")
    );

    let absolute_watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    assert!(absolute_watch[0].get("watch").is_some());
}

#[test]
fn watch_del_errors_when_root_is_not_watched() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(watched[0].get("watch").is_some());

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let missing = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert!(
        missing[0]["error"]
            .as_str()
            .unwrap()
            .contains("is not watched")
    );
}

#[test]
fn type_query_reports_upstream_compatible_validation_errors() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(watched[0].get("watch").is_some());

    let invalid_type = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"expression": ["type", "x"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        invalid_type[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid type string 'x'")
    );

    let missing_arg = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"expression": ["type"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        missing_arg[0]["error"]
            .as_str()
            .unwrap()
            .contains("\"type\" term requires a type string parameter")
    );

    let non_string = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"expression": ["type", 123]}),
        ],
        "/tmp/sock",
    );
    assert!(
        non_string[0]["error"]
            .as_str()
            .unwrap()
            .contains("First parameter to \"type\" term must be a type string")
    );
}

#[test]
fn invalid_query_sync_timeout_uses_query_parse_error_prefix() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    let watch_root = watch[0]["watch"].clone();

    let response = state.handle_request(
        &[
            json!("query"),
            watch_root,
            json!({"fields": ["name"], "sync_timeout": -1}),
        ],
        "/tmp/sock",
    );
    assert!(
        response[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("watchman::QueryParseError: failed to parse query:")
    );
}

#[test]
fn root_inaccessible_and_warning_surfaces_are_reported_via_status() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let warning = state.handle_request(
        &[
            json!("debug-root-status"),
            json!(root),
            json!({"simulate_warning": "permission denied"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(warning.len(), 1);
    assert_eq!(warning[0]["warning"], "permission denied");

    let inaccessible = state.handle_request(
        &[
            json!("debug-root-status"),
            json!(root),
            json!({"simulate_failure": "root inaccessible"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(inaccessible[0]["failure_reason"], "root inaccessible");
}

#[test]
fn debug_commands_report_and_mutate_root_state() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("file.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");

    let status = state.handle_request(&[json!("debug-status")], "/tmp/sock");
    assert_eq!(status.len(), 1);
    assert_eq!(status[0]["roots"].as_array().unwrap().len(), 1);
    assert_eq!(status[0]["clients"].as_array().unwrap().len(), 1);

    let recrawl = state.handle_request(&[json!("debug-recrawl"), json!(root)], "/tmp/sock");
    assert_eq!(recrawl[0]["recrawl"], true);
    let root_status = state.handle_request(&[json!("debug-root-status"), json!(root)], "/tmp/sock");
    assert_eq!(root_status[0]["recrawl_info"]["reason"], "debug-recrawl");
    assert_eq!(root_status[0]["root_status"]["path"], json!(root));

    let ageout = state.handle_request(&[json!("debug-ageout"), json!(root), json!(0)], "/tmp/sock");
    assert_eq!(ageout[0]["ageout"], true);

    let cursors = state.handle_request(&[json!("debug-show-cursors"), json!(root)], "/tmp/sock");
    assert_eq!(cursors[0]["cursors"], json!({}));

    let watcher = state.handle_request(&[json!("debug-watcher-info"), json!(root)], "/tmp/sock");
    assert_eq!(watcher[0]["watcher-debug-info"]["root"], json!(root));
    let clear = state.handle_request(
        &[json!("debug-watcher-info-clear"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(clear[0]["version"], watchman::PROTOCOL_VERSION);

    let parallel = state.handle_request(
        &[json!("debug-set-parallel-crawl"), json!(root), json!(false)],
        "/tmp/sock",
    );
    assert_eq!(parallel[0]["enable_parallel_crawl"], false);
}

/// Upstream defaults for the two per-root caches reported by the debug
/// commands: `(command, default max items)`.
#[cfg(unix)]
const DEBUG_CACHES: [(&str, u64); 2] = [
    ("debug-contenthash", 131_072),
    ("debug-symlink-target-cache", 32768),
];

/// A root with one hashed file and one symlink, watched by `state`.
#[cfg(unix)]
fn watch_cache_fixture(state: &mut ProtocolState, config: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let (dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), config).unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();
    state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    (dir, root)
}

/// Runs one query that fills the content-hash cache and one that fills the
/// symlink-target cache.
#[cfg(unix)]
fn query_hash_and_symlink_target(state: &mut ProtocolState, root: &Path) {
    for (name, field) in [
        ("hashed.txt", "content.sha1hex"),
        ("link", "symlink_target"),
    ] {
        let response = state.handle_request(
            &[
                json!("query"),
                json!(root),
                json!({
                    "expression": ["name", name],
                    "fields": ["name", field],
                    "sync_timeout": 0,
                }),
            ],
            "/tmp/sock",
        );
        assert!(response[0].get("error").is_none(), "{response:?}");
    }
}

/// Asserts every `expected` field of each debug cache command's stats.
#[cfg(unix)]
fn assert_cache_stats(state: &mut ProtocolState, root: &Path, expected: &serde_json::Value) {
    for (command, default_max_items) in DEBUG_CACHES {
        let stats = state.handle_request(&[json!(command), json!(root)], "/tmp/sock");
        let mut expected = expected.clone();
        if expected["maxItems"] == json!("default") {
            expected["maxItems"] = json!(default_max_items);
        }
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(stats[0][key], *value, "{command} {key}: {}", stats[0]);
        }
    }
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_report_root_scoped_stats_after_queries() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(&mut state, b"{}\n");

    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 0, "cacheMiss": 0, "size": 0, "items": 0,
            "maxItems": "default", "negativeCacheItems": null,
        }),
    );

    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 0, "cacheMiss": 1, "cacheEvict": 0, "size": 1, "items": 1,
            "hits": 0, "misses": 1, "evictions": 0, "negativeCacheItems": null,
        }),
    );

    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 1, "cacheMiss": 1, "size": 1,
            "hits": 1, "misses": 1, "negativeCacheItems": null,
        }),
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_respect_zero_item_cache_config() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(
        &mut state,
        br#"{"content_hash_max_items":0,"symlink_target_max_items":0}"#,
    );

    query_hash_and_symlink_target(&mut state, &root);
    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({"cacheHit": 0, "cacheMiss": 2, "size": 0, "items": 0, "maxItems": 0}),
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_reset_after_watch_del_and_rewatch() {
    let _state = process_state();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(&mut state, b"{}\n");

    query_hash_and_symlink_target(&mut state, &root);
    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(&mut state, &root, &json!({"cacheHit": 1, "size": 1}));

    let deleted = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let rewatches = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    assert_eq!(rewatches[0]["watch"], json!(root));

    assert_cache_stats(
        &mut state,
        &root,
        &json!({"cacheHit": 0, "cacheMiss": 0, "size": 0, "items": 0}),
    );
}

#[test]
fn debug_commands_report_session_subscription_state() {
    let _state = process_state();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    state
        .handle_request_for_session(&mut session, &[json!("watch"), json!(root)], "/tmp/sock")
        .envelopes();
    state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    let subscriptions = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-subscriptions"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(subscriptions[0]["subscriptions"][0]["name"], "sub");
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], false);

    let paused = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("debug-set-subscriptions-paused"),
                json!({"sub": true}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(
        paused[0]["paused"]["sub"],
        json!({"old": false, "new": true})
    );

    let subscriptions = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-subscriptions"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], true);

    state
        .handle_request_for_session(
            &mut session,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        )
        .envelopes();
    let states = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-asserted-states"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(states[0]["states"], json!(["busy"]));

    let left = state
        .handle_request_for_session(
            &mut session,
            &[json!("state-leave"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(left[0]["state-leave"], json!("busy"));

    let drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert_eq!(drop_privs[0]["owner"], false);

    let second_drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert!(
        second_drop_privs[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}

/// How long a root may sit idle before the `idle_reap_age_seconds: 1` fixtures
/// make it eligible for reaping.
const IDLE_REAP_AGE: Duration = Duration::from_secs(1);

fn is_watched(state: &ProtocolState, root: &Path) -> bool {
    state
        .roots_for_test()
        .resolve_existing(root)
        .unwrap()
        .is_some()
}

/// Polls runtime activity, failing on any poll error, until `done` holds.
fn poll_until(state: &mut ProtocolState, what: &str, mut done: impl FnMut(&ProtocolState) -> bool) {
    wait_until(what, || {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "poll errors: {errors:?}");
        done(state)
    });
}

/// Keeps polling past the idle-reap age and asserts the root is never reaped.
fn assert_retained_past_idle_reap(state: &mut ProtocolState, root: &Path) {
    let deadline = Instant::now() + IDLE_REAP_AGE + Duration::from_millis(500);
    while Instant::now() < deadline {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "poll errors: {errors:?}");
        assert!(
            is_watched(state, root),
            "root should remain watched while it has a subscriber"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
