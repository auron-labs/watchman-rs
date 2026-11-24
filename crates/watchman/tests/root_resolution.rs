/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

mod common;

use serde_json::json;
use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
use watchman::root::fs_detect::detect_watchman_filesystem_type;
use watchman::watcher::WatcherOutcome;

#[test]
fn watch_and_watch_project_resolve_to_one_root() {
    let _lock = common::env_lock();
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let child = root.join("nested/dir");
    fs::create_dir_all(&child).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch"), json!(root)]);
    let watch_project = state.handle_request(&[json!("watch-project"), json!(child)]);
    let project_root = state.handle_request(&[json!("watch-project"), json!(root)]);
    let watch_list = state.handle_request(&[json!("watch-list")]);

    let watch_root = watch[0]["watch"].as_str().unwrap();
    assert_eq!(watch_project[0]["watch"].as_str(), Some(watch_root));
    assert_eq!(watch_project[0]["relative_path"], "nested/dir");
    assert_eq!(project_root[0]["watch"].as_str(), Some(watch_root));
    assert!(project_root[0].get("relative_path").is_none());
    assert_eq!(watch_list[0]["roots"], json!([watch_root]));
}

#[test]
fn canceled_root_can_be_rewatched_via_watch_project() {
    let _lock = common::env_lock();
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let child = root.join("nested/dir");
    fs::create_dir_all(&child).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut registry = RootRegistry::default();
    let first = registry.watch_path(&root).unwrap();
    first.apply_watcher_outcome(WatcherOutcome::CancelRoot);

    let resolution = registry.watch_project_path(&child).unwrap();

    assert!(!resolution.root.is_canceled());
    assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
    assert_eq!(
        registry.list_roots(),
        vec![fs::canonicalize(&root).unwrap()]
    );
}

#[test]
fn configured_watcher_selects_the_root_watcher() {
    let _lock = common::env_lock();
    for case in watcher_selection_cases() {
        for command in ["watch", "watch-project"] {
            let dir = common::tempdir();
            let root = common::subdir(&dir, "root");
            let child = root.join("nested/dir");
            fs::create_dir_all(&child).unwrap();
            write_json(&root.join(".watchmanconfig"), &case.config);
            let target = if command == "watch" { &root } else { &child };

            let mut state = ProtocolState::default();
            let response = state.handle_request(&[json!(command), json!(target)]);
            let payload = &response[0];
            let label = format!("{command} with {} watcher config", case.name);

            let Some(expected) = case.expected_watcher else {
                let error = payload["error"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{label}: expected an error, got {payload}"));
                assert!(
                    error.contains(&case.expected_error),
                    "{label}: expected `{}` in `{error}`",
                    case.expected_error
                );
                continue;
            };
            assert!(payload.get("error").is_none(), "{label}: {payload}");
            assert_eq!(payload["watcher"].as_str(), Some(expected), "{label}");

            let watch_root = payload["watch"].as_str().unwrap();
            let root_status =
                state.handle_request(&[json!("debug-root-status"), json!(watch_root)]);
            assert_eq!(
                root_status[0]["root_status"]["watcher"].as_str(),
                Some(expected),
                "{label}"
            );
            let watcher_info =
                state.handle_request(&[json!("debug-watcher-info"), json!(watch_root)]);
            assert_eq!(
                watcher_info[0]["watcher-debug-info"]["watcher"].as_str(),
                Some(expected),
                "{label}"
            );
        }
    }
}

#[test]
fn watch_path_rejects_illegal_filesystem_types_from_global_config() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");

    // Linux reports every filesystem as "unknown"; elsewhere the label is the
    // platform's own, so detection supplies it.
    let fstype = if cfg!(target_os = "linux") {
        "unknown".to_string()
    } else {
        detect_watchman_filesystem_type(&root).unwrap()
    };
    let config = dir.path().join("illegal-fstype-config.json");
    write_json(
        &config,
        &json!({
            "illegal_fstypes": [fstype],
            "illegal_fstypes_advice": "use a local disk",
        }),
    );

    let mut registry = RootRegistry::default();
    let err = common::with_global_config(Some(&config), None, || {
        registry.watch_path(&root).unwrap_err()
    });
    assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    assert!(
        err.to_string().contains("use a local disk"),
        "error should include configured advice text: {err}"
    );
}

/// The administrator-facing refusal text is part of upstream's behaviour, so
/// it is pinned verbatim.
#[test]
fn watch_path_rejects_missing_enforced_root_markers() {
    let cases = [
        json!({"enforce_root_files": true, "root_files": [".watchmanconfig", ".hg"]}),
        // `root_restrict_files` is the legacy spelling of `root_files`.
        json!({"enforce_root_files": true, "root_restrict_files": [".watchmanconfig", ".git"]}),
    ];
    for global in cases {
        let dir = common::tempdir();
        let root = common::subdir(&dir, "root");
        let config = dir.path().join("restrict-config.json");
        write_json(&config, &global);

        let mut registry = RootRegistry::default();
        let err = common::with_global_config(Some(&config), None, || {
            registry.watch_path(&root).unwrap_err()
        });
        assert_eq!(err.kind(), ErrorKind::PermissionDenied, "{global}");
        assert_eq!(
            err.to_string(),
            "Your watchman administrator has configured watchman to prevent watching this path.  None of the files listed in global config root_files are present and enforce_root_files is set to true",
            "{global}"
        );
    }
}

#[test]
fn watch_project_uses_configured_root_files_search_list() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let child = root.join("nested/dir");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();

    let config = dir.path().join("configured-root-files-project.json");
    write_json(&config, &json!({"root_files": [".git"]}));

    let mut registry = RootRegistry::default();
    let resolution = common::with_global_config(Some(&config), None, || {
        registry.watch_project_path(&child).unwrap()
    });

    assert_eq!(
        resolution.root.canonical_path(),
        fs::canonicalize(&root).unwrap()
    );
    assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
}

#[test]
fn watch_path_prefers_local_legacy_gc_keys_over_global_modern_keys() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    write_json(
        &root.join(".watchmanconfig"),
        &json!({"gc_age": 10, "gc_interval": 20}),
    );

    let config = dir.path().join("local-legacy-gc.json");
    write_json(
        &config,
        &json!({"gc_age_seconds": 43200, "gc_interval_seconds": 86400}),
    );

    let mut registry = RootRegistry::default();
    let watched =
        common::with_global_config(Some(&config), None, || registry.watch_path(&root).unwrap());

    assert_eq!(watched.gc_age_seconds().unwrap(), 10);
    assert_eq!(watched.gc_interval_seconds().unwrap(), 20);
}

struct WatcherSelectionCase {
    name: &'static str,
    config: serde_json::Value,
    expected_watcher: Option<&'static str>,
    expected_error: String,
}

const PLATFORM_INCOMPATIBLE_WATCHER: &str = if cfg!(target_os = "macos") {
    "inotify"
} else {
    "fsevents"
};

fn watcher_selection_cases() -> Vec<WatcherSelectionCase> {
    let accepted = |name, config| WatcherSelectionCase {
        name,
        config,
        expected_watcher: Some(common::PLATFORM_WATCHER),
        expected_error: String::new(),
    };
    let rejected = |name, watcher: &str, error: String| WatcherSelectionCase {
        name,
        config: json!({"watcher": watcher}),
        expected_watcher: None,
        expected_error: error,
    };
    vec![
        accepted("absent", json!({})),
        accepted("auto", json!({"watcher": "auto"})),
        accepted("supported", json!({"watcher": common::PLATFORM_WATCHER})),
        rejected(
            "platform-incompatible",
            PLATFORM_INCOMPATIBLE_WATCHER,
            format!(
                "unsupported watcher backend `{PLATFORM_INCOMPATIBLE_WATCHER}` on this platform"
            ),
        ),
        rejected(
            "unsupported",
            "kqueue",
            "unsupported watcher backend `kqueue`".to_string(),
        ),
    ]
}

fn write_json(path: &Path, value: &serde_json::Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}
