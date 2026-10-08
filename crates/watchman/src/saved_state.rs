/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::{Component, Path};

use serde_json::{Value, json};

pub struct SavedStateLookup {
    pub clock_saved_state: Value,
    pub info: Value,
    pub commit_id: Option<String>,
}

pub fn lookup_local_saved_state(
    watched_root: &Path,
    saved_state: &serde_json::Map<String, Value>,
    mergebase: &str,
) -> Result<SavedStateLookup, String> {
    let storage = saved_state
        .get("storage")
        .and_then(Value::as_str)
        .unwrap_or("local");
    if storage != "local" {
        return Err(format!("invalid storage type '{}'", storage));
    }

    let config = saved_state
        .get("config")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let config_object = config
        .as_object()
        .ok_or_else(|| "saved state config must be an object".to_string())?;
    let local_storage_path = config_object
        .get("local-storage-path")
        .ok_or_else(|| "'local-storage-path' must be present in saved state config".to_string())?;
    let local_storage_path = crate::protocol_value::path_from_value(local_storage_path)
        .ok_or_else(|| "'local-storage-path' must be a string".to_string())?;
    if !local_storage_path.is_absolute() {
        return Err("'local-storage-path' must be an absolute path".to_string());
    }
    let project = config_object
        .get("project")
        .ok_or_else(|| "'project' must be present in saved state config".to_string())?
        .as_str()
        .ok_or_else(|| "'project' must be a string".to_string())?;
    if !is_safe_relative_path(Path::new(project)) {
        return Err("'project' must be a relative path".to_string());
    }
    let project_metadata = config_object
        .get("project-metadata")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| "'project-metadata' must be a string".to_string())
        })
        .transpose()?;
    let max_commits = config_object
        .get("max-commits")
        .map(|value| {
            let commits = value
                .as_i64()
                .ok_or_else(|| "'max-commits' must be an integer".to_string())?;
            if commits <= 0 {
                return Err("'max-commits' must be a positive integer".to_string());
            }
            Ok(commits as usize)
        })
        .transpose()?
        .unwrap_or(10);

    let commits = crate::scm::commits_prior_to_and_including(watched_root, mergebase, max_commits)?;
    for commit in commits {
        let filename = match project_metadata {
            Some(metadata) => format!("{commit}_{metadata}"),
            None => commit.clone(),
        };
        let path = local_storage_path.join(project).join(filename);
        if path.exists() {
            return Ok(SavedStateLookup {
                clock_saved_state: json!({
                    "storage": storage,
                    "config": config,
                    "commit-id": commit,
                }),
                info: json!({"local-path": path, "commit-id": commit}),
                commit_id: Some(commit),
            });
        }
    }

    Ok(SavedStateLookup {
        clock_saved_state: json!({"storage": storage, "config": config}),
        info: json!({"error": "No suitable saved state found"}),
        commit_id: None,
    })
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved_state_config(config: Value) -> serde_json::Map<String, Value> {
        serde_json::from_value(json!({
            "storage": "local",
            "config": config,
        }))
        .unwrap()
    }

    // A path that is absolute on every platform — `is_absolute` checks must
    // see a real host-absolute path, not a unix-style "/tmp/..." literal.
    fn absolute_temp_dir() -> String {
        std::env::temp_dir().to_string_lossy().into_owned()
    }

    #[test]
    fn lookup_local_saved_state_rejects_non_object_config() {
        let err = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!("bad")),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected config error"),
            Err(err) => err,
        };
        assert_eq!(err, "saved state config must be an object");
    }

    #[test]
    fn lookup_local_saved_state_rejects_non_string_or_relative_path_fields() {
        let non_string_path = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": 42,
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected path type error"),
            Err(err) => err,
        };
        assert_eq!(non_string_path, "'local-storage-path' must be a string");

        let relative_path = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": "relative/cache",
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected absolute-path error"),
            Err(err) => err,
        };
        assert_eq!(
            relative_path,
            "'local-storage-path' must be an absolute path"
        );

        let non_string_project = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": 7,
                "local-storage-path": absolute_temp_dir(),
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected project type error"),
            Err(err) => err,
        };
        assert_eq!(non_string_project, "'project' must be a string");
    }

    #[test]
    fn lookup_local_saved_state_rejects_invalid_optional_fields() {
        let bad_metadata = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": absolute_temp_dir(),
                "project-metadata": 7,
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected metadata type error"),
            Err(err) => err,
        };
        assert_eq!(bad_metadata, "'project-metadata' must be a string");

        let type_error = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": absolute_temp_dir(),
                "max-commits": "ten",
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected max-commits type error"),
            Err(err) => err,
        };
        assert_eq!(type_error, "'max-commits' must be an integer");

        for invalid in [json!(0), json!(-1)] {
            let err = match lookup_local_saved_state(
                Path::new("/tmp"),
                &saved_state_config(json!({
                    "project": "demo",
                    "local-storage-path": absolute_temp_dir(),
                    "max-commits": invalid,
                })),
                "deadbeef",
            ) {
                Ok(_) => panic!("expected max-commits error"),
                Err(err) => err,
            };
            assert_eq!(err, "'max-commits' must be a positive integer");
        }
    }
}
