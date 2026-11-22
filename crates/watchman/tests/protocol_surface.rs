/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;
use std::collections::BTreeSet;
#[cfg(unix)]
use std::fs;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::symlink;

pub mod common;

use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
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
fn public_debug_status_helper_keeps_legacy_entrypoint() {
    let roots = RootRegistry::default();
    let session = ClientSession::default();
    let status = watchman::debug_cmds::debug_status(&roots, &session);

    assert_eq!(status["roots"], json!([]));
    assert_eq!(status["connections"], json!(0));
    assert_eq!(status["current_global_lock_hold_ms"], json!(0.0));
}

/// A positive sync timeout must leave the platform watcher enough time to
/// observe the cookie. FSEvents is not guaranteed to report within the
/// minimum sync interval, so the witness uses a time budget that is large
/// enough to absorb watcher scheduling without weakening the observation.
const CLOCK_SYNC_TIMEOUT_MS: u64 = 2_000;

#[test]
fn shutdown_server_sets_stop_state() {
    let _guard = protocol_surface_test_lock();
    signals::reset_stop_state_for_test();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("shutdown-server")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["shutdown-server"], true);
    assert!(signals::should_stop());
    signals::reset_stop_state_for_test();
}

#[test]
fn list_capabilities_includes_shutdown_server() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let caps = responses[0]["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|value| value == "cmd-shutdown-server"));

    let version = state.handle_request(
        &[
            json!("version"),
            json!({
                "required": ["cmd-shutdown-server"]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(version[0]["capabilities"]["cmd-shutdown-server"], true);
}

#[test]
fn json_get_sockname_surface() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-sockname")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["sockname"], "/tmp/sock");
    assert!(responses[0].get("unix_domain").is_none());
}

#[test]
fn unknown_command_surface() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("unknown-command")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("unknown command unknown-command"));
}

#[test]
fn empty_request_surface_matches_upstream_invalid_command_shape() {
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-unwatched-root-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-subscribe-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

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
    let _guard = protocol_surface_test_lock();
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
    assert_eq!(responses[0]["version"], "4.9.0");
    assert!(responses[0].get("buildinfo").is_none());
    assert_eq!(responses[0]["capabilities"]["cmd-get-pid"], true);
    assert_eq!(
        responses[0]["capabilities"]["cmd-unknown-capability"],
        false
    );
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("client required capabilities ["));
}

#[test]
fn advertised_command_query_and_watcher_capabilities_execute() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-advertised-capabilities-execute");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("capability.txt"), b"present").unwrap();

    let mut state = ProtocolState::default();
    let capabilities = [
        "cmd-get-pid",
        "cmd-query",
        "term-name",
        "field-name",
        expected_watcher_capability(),
    ];
    let negotiation = state.handle_request(
        &[json!("version"), json!({"optional": capabilities})],
        "/tmp/sock",
    );
    for capability in capabilities {
        assert_eq!(negotiation[0]["capabilities"][capability], true);
    }

    let pid = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert!(pid[0]["pid"].as_u64().is_some());

    let watch = state.handle_request(&[json!("watch-project"), json!(&root)], "/tmp/sock");
    assert_eq!(watch[0]["watcher"], expected_watcher_name());

    let query = state.handle_request(
        &[
            json!("query"),
            json!(&root),
            json!({"fields": ["name"], "expression": ["name", "capability.txt"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(query[0]["files"], json!(["capability.txt"]));
}

#[test]
fn unavailable_backends_and_debug_capabilities_are_not_advertised() {
    let _guard = protocol_surface_test_lock();
    let unavailable = [
        "watcher-eden",
        "watcher-kqueue",
        "watcher-kqueue+fsevents",
        "watcher-win32",
        "cmd-debug-fsevents-inject-drop",
        "cmd-debug-kqueue-and-fsevents-recrawl",
    ];
    let mut state = ProtocolState::default();
    let listed = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let capabilities = listed[0]["capabilities"].as_array().unwrap();
    for capability in unavailable {
        assert!(!capabilities.iter().any(|value| value == capability));
    }

    let negotiated = state.handle_request(
        &[json!("version"), json!({"optional": unavailable})],
        "/tmp/sock",
    );
    for capability in unavailable {
        assert_eq!(negotiated[0]["capabilities"][capability], false);
    }

    let required = state.handle_request(
        &[json!("version"), json!({"required": ["watcher-eden"]})],
        "/tmp/sock",
    );
    assert_eq!(required[0]["capabilities"]["watcher-eden"], false);
    assert_eq!(
        required[0]["error"],
        "client required capabilities [watcher-eden] not supported by this server"
    );
}

#[test]
fn listed_capabilities_match_the_compatibility_profile() {
    let _guard = protocol_surface_test_lock();
    let profile: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/compatibility-profile.json")).unwrap();
    let protocol = &profile["protocol"];
    let mut expected = string_set(&protocol["advertised_capabilities"]);
    expected.extend(
        protocol["platform_native_watcher_capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|watcher| watcher["os"] == std::env::consts::OS)
            .map(|watcher| watcher["capability"].as_str().unwrap().to_owned()),
    );

    let mut state = ProtocolState::default();
    let listed = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(string_set(&listed[0]["capabilities"]), expected);

    for omitted in string_set(&protocol["omitted_optional_capabilities"]) {
        let negotiated = state.handle_request(
            &[json!("version"), json!({"optional": [omitted]})],
            "/tmp/sock",
        );
        assert_eq!(negotiated[0]["capabilities"][omitted], false);
    }
}

#[test]
fn every_advertised_capability_has_an_executable_witness() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-capability-witnesses");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("sub/capability.txt"), b"present").unwrap();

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
    assert_eq!(watch[0]["watcher"], expected_watcher_name());
    let mut witnessed = BTreeSet::from([expected_watcher_capability().to_owned()]);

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
    signals::reset_stop_state_for_test();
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
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("version")], "/tmp/sock");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["version"], watchman::PROTOCOL_VERSION);
    assert!(responses[0].get("buildinfo").is_none());
    assert!(responses[0].get("capabilities").is_none());
}

#[test]
fn list_capabilities_phase2_slice() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let caps = responses[0]["capabilities"].as_array().unwrap();
    let expected = vec![
        "bser-v2",
        "clock-sync-timeout",
        "cmd-clock",
        "cmd-find",
        "cmd-get-config",
        "cmd-get-pid",
        "cmd-get-sockname",
        "cmd-list-capabilities",
        "cmd-shutdown-server",
        "cmd-query",
        "cmd-trigger",
        "cmd-trigger-del",
        "cmd-trigger-list",
        "cmd-version",
        "cmd-watch-del",
        "cmd-watch-del-all",
        "cmd-watch-list",
        "cmd-watch-project",
        "dedup_results",
        "field-name",
        "field-size",
        "glob_generator",
        "relative_root",
        "suffix-set",
        "term-match",
        "term-pcre",
        "term-suffix",
        expected_watcher_capability(),
    ];
    for cap in expected {
        assert!(caps.iter().any(|v| v == cap));
    }
}

#[test]
fn global_log_level_matches_upstream_surface() {
    let _guard = protocol_surface_test_lock();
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
fn list_capabilities_reports_supported_query_features() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = responses[0]["capabilities"].as_array().unwrap();

    for capability in [
        "clock-sync-timeout",
        "dedup_results",
        "wildmatch",
        "glob_generator",
        "relative_root",
        "suffix-set",
    ] {
        assert!(caps.iter().any(|value| value == capability));
    }
}

#[test]
fn version_reports_term_field_and_watcher_capabilities() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    "term-match",
                    "term-pcre",
                    "term-exists",
                    "field-name",
                    "field-size",
                    "field-atime",
                    expected_watcher_capability()
                ]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(responses.len(), 1);
    for capability in [
        "term-match",
        "term-pcre",
        "term-exists",
        "field-name",
        "field-size",
        "field-atime",
        expected_watcher_capability(),
    ] {
        assert_eq!(responses[0]["capabilities"][capability], true);
    }
}

#[test]
fn find_wraps_query_engine_for_default_and_pattern_queries() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-find-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    let empty_root = unique_temp_root("watchman-get-config-empty");
    let _ = std::fs::remove_dir_all(&empty_root);
    std::fs::create_dir_all(&empty_root).unwrap();
    std::fs::write(empty_root.join(".watchmanconfig"), b"{}\n").unwrap();

    let configured_root = unique_temp_root("watchman-get-config-local");
    let _ = std::fs::remove_dir_all(&configured_root);
    std::fs::create_dir_all(&configured_root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let log_path = unique_temp_root("watchman-log-surface");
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
        &[json!("log"), json!("debug"), json!("phase10 test line")],
        "/tmp/sock",
    );
    assert_eq!(logged[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("phase10 test line"));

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
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let log_path = unique_temp_root("watchman-verbose-logfile");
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
    let _ = std::fs::remove_file(&log_path);
}

#[test]
fn poll_runtime_activity_runs_age_out_on_configured_cadence() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-age-out-surface-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
    )
    .unwrap();

    // The registered root is canonicalized (\\?\ + long names on Windows),
    // so watcher events arrive under the canonical path.
    let canonical_root = std::fs::canonicalize(&root).unwrap();
    let deleted = canonical_root.join("deleted.txt");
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

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");

    assert!(
        !view
            .snapshot_files()
            .iter()
            .any(|record| record.path == std::path::Path::new("deleted.txt"))
    );
    assert_eq!(view.named_cursor("stale"), None);
}

#[test]
fn daemon_session_subscriptions_prevent_idle_reap() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-daemon-subscriptions-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");

    let root_resolution = state
        .roots_for_test()
        .resolve_existing(&root)
        .unwrap()
        .expect("root should remain watched while subscribed");
    assert!(!root_resolution.root.is_canceled());

    state.clear_daemon_session_subscriptions(1);
    std::thread::sleep(Duration::from_secs(1));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after cleanup: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_none(),
        "root should be reaped after daemon session cleanup"
    );
}

#[test]
fn watch_del_purges_daemon_subscription_tracking_for_rewatched_root() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-watch-del-cleanup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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

    std::thread::sleep(Duration::from_secs(2));
    assert!(
        poll_until_root_reaped(&mut state, &root),
        "re-watched root should be reaped once watch-del purges stale daemon subscriptions"
    );
}

#[cfg(unix)]
#[test]
fn poll_runtime_activity_reloads_global_config_after_sighup() {
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();

    let root = unique_temp_root("watchman-sighup-reload-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let config = unique_temp_root("watchman-sighup-reload-config");
    fs::write(&config, b"{\"idle_reap_age_seconds\": 60}\n").unwrap();

    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    std::env::remove_var("HOME");
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors before reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_some(),
        "root should remain watched before reload"
    );

    fs::write(&config, b"{\"idle_reap_age_seconds\": 1}\n").unwrap();
    signals::handle_signal_for_test(libc::SIGHUP);
    assert!(signals::should_reload());
    assert!(!signals::should_stop());

    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");
    assert!(!signals::should_reload());

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_none(),
        "root should be reaped after reloading idle_reap_age_seconds"
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    if let Some(value) = previous_home {
        std::env::set_var("HOME", value);
    } else {
        std::env::remove_var("HOME");
    }
    let _ = watchman::config::reload_global_config();
    signals::reset_reload_state_for_test();
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn poll_runtime_activity_preserves_local_idle_reap_override_after_sighup() {
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();

    let root = unique_temp_root("watchman-sighup-local-override-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let config = unique_temp_root("watchman-sighup-local-override-config");
    fs::write(&config, b"{\"idle_reap_age_seconds\":60}\n").unwrap();

    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    std::env::remove_var("HOME");
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    fs::write(&config, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    signals::handle_signal_for_test(libc::SIGHUP);

    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_some(),
        "root-local idle_reap_age_seconds should override reloaded global config"
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    if let Some(value) = previous_home {
        std::env::set_var("HOME", value);
    } else {
        std::env::remove_var("HOME");
    }
    let _ = watchman::config::reload_global_config();
    signals::reset_reload_state_for_test();
    signals::reset_stop_state_for_test();
}

#[test]
fn get_pid_returns_numeric_pid() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert!(responses[0]["pid"].as_u64().is_some());
}

#[test]
fn clock_and_watch_delete_follow_shared_state_model() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-live-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);
    assert_eq!(
        watch[0]["watcher"].as_str().unwrap(),
        expected_watcher_name()
    );

    let created = root.join("live-created.txt");
    std::fs::write(&created, b"first").unwrap();

    wait_until(40, || {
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-watcher-identity");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let configured_watcher = expected_watcher_name();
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
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    let config = unique_temp_root("watchman-protocol-capability-platform-driven");
    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    std::fs::write(
        &config,
        format!(
            "{{\n  \"watcher\": \"{}\"\n}}\n",
            configured_extra_watcher_name()
        ),
    )
    .unwrap();
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let before = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    expected_watcher_capability(),
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        before[0]["capabilities"][expected_watcher_capability()],
        true
    );
    assert_eq!(
        before[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );

    let root = unique_temp_root("watchman-protocol-capability-platform-driven-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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
            .any(|value| value == expected_watcher_capability())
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
                    expected_watcher_capability(),
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        after[0]["capabilities"][expected_watcher_capability()],
        true
    );
    assert_eq!(
        after[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    let _ = watchman::config::reload_global_config();
}

fn wait_until(mut retries: usize, mut predicate: impl FnMut() -> bool) {
    while retries > 0 {
        if predicate() {
            return;
        }
        retries -= 1;
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("condition was not met before timeout");
}

fn unique_temp_root(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "{}-{}-{}",
        prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn expected_watcher_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

fn expected_watcher_capability() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "watcher-fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "watcher-inotify"
    }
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

fn protocol_surface_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

#[test]
fn poll_runtime_activity_reaps_idle_roots_without_triggers_or_subscribers() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-reap-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    std::thread::sleep(Duration::from_secs(2));
    assert!(poll_until_root_reaped(&mut state, &root));

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));
}

/// Polls until the idle root is reaped. Native watchers such as FSEvents can
/// deliver events for setup writes made just before the watch started; applying
/// them counts as root activity, so the first poll may find the root busy.
fn poll_until_root_reaped(state: &mut ProtocolState, root: &std::path::Path) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "poll errors: {errors:?}");
        if state
            .roots_for_test()
            .resolve_existing(root)
            .unwrap()
            .is_none()
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[test]
fn poison_state_blocks_non_lifecycle_requests_with_stable_message() {
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-non-owner");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let alt_root = unique_temp_root("protocol-surface-non-owner-alt");
    std::fs::create_dir_all(&alt_root).unwrap();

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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-absolute-root");
    std::fs::create_dir_all(&root).unwrap();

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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-watch-del-unwatched");
    std::fs::create_dir_all(&root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-type-errors");
    std::fs::create_dir_all(&root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-query-parse");
    std::fs::create_dir_all(&root).unwrap();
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
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-root-status-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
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
fn phase11_debug_commands_report_and_mutate_root_state() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("file.txt"), b"hello\n").unwrap();
    // The daemon canonicalizes watched roots, so compare against the canonical
    // fixture path on platforms where the temp dir is a symlink.
    let root = std::fs::canonicalize(&root).unwrap();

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

    let contenthash = state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash[0]["cacheHit"], 0);
    assert_eq!(contenthash[0]["cacheMiss"], 0);
    assert_eq!(contenthash[0]["size"], 0);
    assert_eq!(contenthash[0]["items"], 0);
    assert_eq!(contenthash[0]["maxItems"], 131072);
    assert_eq!(
        contenthash[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_target_cache = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_target_cache[0]["cacheHit"], 0);
    assert_eq!(symlink_target_cache[0]["cacheMiss"], 0);
    assert_eq!(symlink_target_cache[0]["size"], 0);
    assert_eq!(symlink_target_cache[0]["items"], 0);
    assert_eq!(symlink_target_cache[0]["maxItems"], 32768);
    assert_eq!(
        symlink_target_cache[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let parallel = state.handle_request(
        &[json!("debug-set-parallel-crawl"), json!(root), json!(false)],
        "/tmp/sock",
    );
    assert_eq!(parallel[0]["enable_parallel_crawl"], false);
}

#[cfg(unix)]
#[test]
fn debug_contenthash_reports_root_scoped_cache_stats_after_queries() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-stats");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");

    let contenthash_before =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_before[0]["cacheHit"], 0);
    assert_eq!(contenthash_before[0]["cacheMiss"], 0);
    assert_eq!(contenthash_before[0]["size"], 0);
    assert_eq!(contenthash_before[0]["maxItems"], 131072);
    assert_eq!(
        contenthash_before[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_before = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_before[0]["cacheHit"], 0);
    assert_eq!(symlink_before[0]["cacheMiss"], 0);
    assert_eq!(symlink_before[0]["size"], 0);
    assert_eq!(symlink_before[0]["maxItems"], 32768);
    assert_eq!(
        symlink_before[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "hashed.txt"],
                "fields": ["name", "content.sha1hex"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );
    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "link"],
                "fields": ["name", "symlink_target"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );

    let contenthash_after_first =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_after_first[0]["cacheHit"], 0);
    assert_eq!(contenthash_after_first[0]["cacheMiss"], 1);
    assert_eq!(contenthash_after_first[0]["cacheEvict"], 0);
    assert_eq!(contenthash_after_first[0]["size"], 1);
    assert_eq!(contenthash_after_first[0]["items"], 1);
    assert_eq!(contenthash_after_first[0]["hits"], 0);
    assert_eq!(contenthash_after_first[0]["misses"], 1);
    assert_eq!(contenthash_after_first[0]["evictions"], 0);
    assert_eq!(
        contenthash_after_first[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_after_first = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after_first[0]["cacheHit"], 0);
    assert_eq!(symlink_after_first[0]["cacheMiss"], 1);
    assert_eq!(symlink_after_first[0]["cacheEvict"], 0);
    assert_eq!(symlink_after_first[0]["size"], 1);
    assert_eq!(symlink_after_first[0]["items"], 1);
    assert_eq!(symlink_after_first[0]["hits"], 0);
    assert_eq!(symlink_after_first[0]["misses"], 1);
    assert_eq!(symlink_after_first[0]["evictions"], 0);
    assert_eq!(
        symlink_after_first[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "hashed.txt"],
                "fields": ["name", "content.sha1hex"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );
    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "link"],
                "fields": ["name", "symlink_target"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );

    let contenthash_after_second =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_after_second[0]["cacheHit"], 1);
    assert_eq!(contenthash_after_second[0]["cacheMiss"], 1);
    assert_eq!(contenthash_after_second[0]["size"], 1);
    assert_eq!(contenthash_after_second[0]["hits"], 1);
    assert_eq!(contenthash_after_second[0]["misses"], 1);
    assert_eq!(
        contenthash_after_second[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_after_second = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after_second[0]["cacheHit"], 1);
    assert_eq!(symlink_after_second[0]["cacheMiss"], 1);
    assert_eq!(symlink_after_second[0]["size"], 1);
    assert_eq!(symlink_after_second[0]["hits"], 1);
    assert_eq!(symlink_after_second[0]["misses"], 1);
    assert_eq!(
        symlink_after_second[0]["negativeCacheItems"],
        serde_json::Value::Null
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_respect_zero_item_cache_config() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-disabled");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"content_hash_max_items":0,"symlink_target_max_items":0}"#,
    )
    .unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for _ in 0..2 {
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "hashed.txt"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
            "/tmp/sock",
        );
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "link"],
                    "fields": ["name", "symlink_target"],
                }),
            ],
            "/tmp/sock",
        );
    }

    let contenthash = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash[0]["cacheHit"], 0);
    assert_eq!(contenthash[0]["cacheMiss"], 2);
    assert_eq!(contenthash[0]["size"], 0);
    assert_eq!(contenthash[0]["items"], 0);
    assert_eq!(contenthash[0]["maxItems"], 0);

    let symlink_stats = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_stats[0]["cacheHit"], 0);
    assert_eq!(symlink_stats[0]["cacheMiss"], 2);
    assert_eq!(symlink_stats[0]["size"], 0);
    assert_eq!(symlink_stats[0]["items"], 0);
    assert_eq!(symlink_stats[0]["maxItems"], 0);
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_reset_after_watch_del_and_rewatch() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-reset");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();
    // The daemon canonicalizes watched roots, so compare against the canonical
    // fixture path on platforms where the temp dir is a symlink.
    let root = std::fs::canonicalize(&root).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for _ in 0..2 {
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "hashed.txt"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
            "/tmp/sock",
        );
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "link"],
                    "fields": ["name", "symlink_target"],
                }),
            ],
            "/tmp/sock",
        );
    }

    let contenthash_before = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash_before[0]["cacheHit"], 1);
    assert_eq!(contenthash_before[0]["size"], 1);

    let symlink_before = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(symlink_before[0]["cacheHit"], 1);
    assert_eq!(symlink_before[0]["size"], 1);

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let rewatches = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert_eq!(rewatches[0]["watch"], json!(root));

    let contenthash_after = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash_after[0]["cacheHit"], 0);
    assert_eq!(contenthash_after[0]["cacheMiss"], 0);
    assert_eq!(contenthash_after[0]["size"], 0);
    assert_eq!(contenthash_after[0]["items"], 0);

    let symlink_after = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after[0]["cacheHit"], 0);
    assert_eq!(symlink_after[0]["cacheMiss"], 0);
    assert_eq!(symlink_after[0]["size"], 0);
    assert_eq!(symlink_after[0]["items"], 0);
}

#[test]
fn phase11_debug_commands_report_session_subscription_state() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-session");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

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
