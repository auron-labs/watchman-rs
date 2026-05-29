/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::root::RootRegistry;
use crate::trigger::TriggerRegistry;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestoreReport {
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PersistedState {
    pub version: String,
    pub watched: Vec<PersistedRoot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PersistedRoot {
    pub path: PathBuf,
    #[serde(default)]
    pub triggers: Vec<Value>,
}

pub fn snapshot(roots: &RootRegistry, triggers: &TriggerRegistry) -> PersistedState {
    let watched = roots
        .list_roots()
        .into_iter()
        .map(|path| PersistedRoot {
            triggers: triggers.list(&path),
            path,
        })
        .collect();
    PersistedState {
        version: "0.1".to_string(),
        watched,
    }
}

pub fn save_statefile(
    statefile: &Path,
    roots: &RootRegistry,
    triggers: &TriggerRegistry,
) -> io::Result<()> {
    let doc = snapshot(roots, triggers);
    let data = serde_json::to_vec_pretty(&doc)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = statefile.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = temporary_path(statefile);
    fs::write(&tmp, data)?;
    fs::rename(&tmp, statefile)?;
    Ok(())
}

pub fn restore_statefile(
    statefile: &Path,
    roots: &mut RootRegistry,
    triggers: &mut TriggerRegistry,
) -> io::Result<RestoreReport> {
    let mut report = RestoreReport::default();
    if !statefile.exists() {
        return Ok(report);
    }

    let data = match fs::read(statefile) {
        Ok(data) => data,
        Err(err) => {
            report.warnings.push(format!(
                "failed to read statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };
    let doc: Value = match serde_json::from_slice(&data) {
        Ok(doc) => doc,
        Err(err) => {
            report.warnings.push(format!(
                "failed to parse statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };

    let Some(watched) = doc.get("watched") else {
        return Ok(report);
    };
    let Some(watched) = watched.as_array() else {
        report.warnings.push(format!(
            "failed to parse statefile {}: 'watched' must be an array",
            statefile.display()
        ));
        return Ok(report);
    };

    for (index, entry) in watched.iter().enumerate() {
        let root: PersistedRoot = match serde_json::from_value(entry.clone()) {
            Ok(root) => root,
            Err(err) => {
                report.warnings.push(format!(
                    "failed to restore watched root entry {} from {}: {}",
                    index,
                    statefile.display(),
                    err
                ));
                continue;
            }
        };
        let restored = match roots.watch_path(&root.path) {
            Ok(root_ref) => root_ref,
            Err(err) => {
                report.warnings.push(format!(
                    "failed to restore watched root {}: {}",
                    root.path.display(),
                    err
                ));
                continue;
            }
        };
        if let Err(err) = restored.prepare_for_use() {
            report.warnings.push(format!(
                "failed to prepare restored watch root {}: {}",
                restored.canonical_path().display(),
                err
            ));
            continue;
        }

        for trigger in root.triggers {
            if let Err(err) = triggers.register(
                restored.canonical_path(),
                trigger,
                restored.current_clock_string(),
            ) {
                report.warnings.push(format!(
                    "failed to restore trigger for {}: {}",
                    restored.canonical_path().display(),
                    err
                ));
            }
        }
    }

    Ok(report)
}

fn temporary_path(statefile: &Path) -> PathBuf {
    let file_name = statefile
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    statefile.with_file_name(format!("{}.tmp", file_name))
}
