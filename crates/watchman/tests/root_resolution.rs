/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

mod common;

use serde_json::json;
use watchman::config::reload_global_config;
use watchman::fs_detect::detect_filesystem_type;
use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
use watchman::watcher::WatcherOutcome;

#[test]
fn root_resolution_reuses_canonical_watch_identity() {
    with_env_locked(|| {
        let root = temp_path("reuse-root");
        fs::create_dir_all(&root).unwrap();

        let mut registry = RootRegistry::default();
        let first = registry.watch_path(&root).unwrap();
        let second = registry.watch_path(&root).unwrap();

        assert_eq!(first.canonical_path(), second.canonical_path());
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn root_resolution_watch_project_returns_relative_path() {
    with_env_locked(|| {
        let root = temp_path("project-root");
        let child = root.join("a/b/c");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution = registry.watch_project_path(&child).unwrap();

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, Some(PathBuf::from("a/b/c")));
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn root_resolution_direct_project_root_has_no_relative_path() {
    with_env_locked(|| {
        let root = temp_path("project-root-direct");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution = registry.watch_project_path(&root).unwrap();

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, None);
    });
}

#[test]
fn protocol_watch_list_dedupes_mixed_watch_and_watch_project_calls() {
    with_env_locked(|| {
        let root = temp_path("protocol-mixed-root");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = ProtocolState::default();
        let watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/watchman.sock");
        let watch_project = state.handle_request(
            &[json!("watch-project"), json!(child)],
            "/tmp/watchman.sock",
        );
        let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/watchman.sock");

        let watch_root = watch[0].get("watch").and_then(|v| v.as_str()).unwrap();
        let watch_project_root = watch_project[0]
            .get("watch")
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(watch_root, watch_project_root);
        assert_eq!(
            watch_project[0]
                .get("relative_path")
                .and_then(|v| v.as_str()),
            Some("nested/dir")
        );

        let roots = watch_list[0]
            .get("roots")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].as_str(), Some(watch_root));
    });
}

#[test]
fn protocol_watch_project_on_root_omits_relative_path() {
    with_env_locked(|| {
        let root = temp_path("protocol-direct-root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = ProtocolState::default();
        let response =
            state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/watchman.sock");

        assert_eq!(response.len(), 1);
        let payload = &response[0];
        assert!(payload.get("watch").and_then(|v| v.as_str()).is_some());
        assert!(payload.get("relative_path").is_none());
    });
}

#[test]
fn canceled_root_can_be_rewatched_via_watch_project() {
    with_env_locked(|| {
        let root = temp_path("canceled-project-root");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let first = registry.watch_path_with_watcher(&root, "fsevents").unwrap();
        first.apply_watcher_outcome(WatcherOutcome::CancelRoot);

        let resolution = registry.watch_project_path(&child).unwrap();

        assert!(!resolution.root.is_canceled());
        assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn watch_path_rejects_illegal_filesystem_types_from_global_config() {
    with_env_locked(|| {
        let root = temp_path("illegal-fstype");
        fs::create_dir_all(&root).unwrap();

        let fstype = detect_filesystem_type(&root).unwrap();
        let config = temp_path("illegal-fstype-config.json");
        fs::write(
            &config,
            format!(
                "{{\n  \"illegal_fstypes\": [\"{}\"],\n  \"illegal_fstypes_advice\": \"use a local disk\"\n}}\n",
                fstype
            ),
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains("use a local disk"),
            "error should include configured advice text: {err}"
        );
    });
}

#[test]
fn watch_path_rejects_missing_enforced_root_markers() {
    with_env_locked(|| {
        let root = temp_path("restrict-root");
        fs::create_dir_all(&root).unwrap();

        let config = temp_path("restrict-config.json");
        fs::write(
            &config,
            "{\n  \"enforce_root_files\": true,\n  \"root_files\": [\".watchmanconfig\", \".hg\"]\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains(config.to_string_lossy().as_ref()),
            "error should mention global config path: {err}"
        );
        assert!(
            err.to_string().contains(".watchmanconfig") && err.to_string().contains(".hg"),
            "error should include expected marker files: {err}"
        );
    });
}

#[test]
fn watch_path_honors_legacy_root_restrict_files_fallback() {
    with_env_locked(|| {
        let root = temp_path("legacy-root-restrict");
        fs::create_dir_all(&root).unwrap();

        let config = temp_path("legacy-restrict-config.json");
        fs::write(
            &config,
            "{\n  \"enforce_root_files\": true,\n  \"root_restrict_files\": [\".watchmanconfig\", \".git\"]\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains(".git"),
            "legacy root_restrict_files should be part of validation output: {err}"
        );
    });
}

#[test]
fn watch_project_uses_configured_root_files_search_list() {
    with_env_locked(|| {
        let root = temp_path("configured-root-files-project");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();

        let config = temp_path("configured-root-files-project.json");
        fs::write(&config, "{\n  \"root_files\": [\".git\"]\n}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution =
            with_watchman_config(&config, || registry.watch_project_path(&child).unwrap());

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
    });
}

#[test]
fn watch_path_prefers_local_legacy_gc_keys_over_global_modern_keys() {
    with_env_locked(|| {
        let root = temp_path("local-legacy-gc");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(".watchmanconfig"),
            "{\n  \"gc_age\": 10,\n  \"gc_interval\": 20\n}\n",
        )
        .unwrap();

        let config = temp_path("local-legacy-gc.json");
        fs::write(
            &config,
            "{\n  \"gc_age_seconds\": 43200,\n  \"gc_interval_seconds\": 86400\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let watched = with_watchman_config(&config, || registry.watch_path(&root).unwrap());

        assert_eq!(watched.gc_age_seconds().unwrap(), 10);
        assert_eq!(watched.gc_interval_seconds().unwrap(), 20);
    });
}

fn temp_path(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "watchman-server-root-resolution-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&base);
    base
}

fn with_watchman_config<T>(path: &PathBuf, f: impl FnOnce() -> T) -> T {
    let previous = std::env::var_os("WATCHMAN_CONFIG_FILE");
    std::env::set_var("WATCHMAN_CONFIG_FILE", path);
    reload_global_config().unwrap();
    let output = f();
    if let Some(value) = previous {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    let _ = reload_global_config();
    output
}

fn with_env_locked<T>(f: impl FnOnce() -> T) -> T {
    let _guard = common::env_lock().lock().unwrap();
    f()
}
