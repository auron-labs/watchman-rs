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

use crate::atomic_file::write_file_atomically;
use crate::root::RootRegistry;
use crate::trigger::TriggerRegistry;

const CURRENT_STATE_VERSION: &str = "0.1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreReport {
    pub warnings: Vec<String>,
    pub can_persist: bool,
}

impl Default for RestoreReport {
    fn default() -> Self {
        Self {
            warnings: Vec::new(),
            can_persist: true,
        }
    }
}

impl RestoreReport {
    /// Records a skipped trigger, which does not stop later saves.
    fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    fn prevent_persisting(&mut self, warning: String) {
        self.warnings.push(warning);
        self.can_persist = false;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct PersistedState {
    version: String,
    watched: Vec<PersistedRoot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
struct PersistedRoot {
    path: PathBuf,
    #[serde(default)]
    triggers: Vec<Value>,
}

fn snapshot(roots: &RootRegistry, triggers: &TriggerRegistry) -> PersistedState {
    let watched = roots
        .list_roots()
        .into_iter()
        // JSON statefiles can only represent Unicode paths. Keep byte-path
        // watches active, but omit them from the restart snapshot.
        .filter(|path| path.to_str().is_some())
        .map(|path| PersistedRoot {
            triggers: triggers.list(&path),
            path,
        })
        .collect();
    PersistedState {
        version: CURRENT_STATE_VERSION.to_string(),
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
    write_file_atomically(statefile, &data)
}

pub fn restore_statefile(
    statefile: &Path,
    roots: &mut RootRegistry,
    triggers: &mut TriggerRegistry,
) -> io::Result<RestoreReport> {
    let mut report = RestoreReport::default();
    let data = match fs::read(statefile) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(err) => {
            report.prevent_persisting(format!(
                "failed to read statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };
    let doc: PersistedState = match serde_json::from_slice(&data) {
        Ok(doc) => doc,
        Err(err) => {
            report.prevent_persisting(format!(
                "failed to parse statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };

    if doc.version != CURRENT_STATE_VERSION {
        report.prevent_persisting(format!(
            "unsupported statefile version '{}' in {} (expected '{}')",
            doc.version,
            statefile.display(),
            CURRENT_STATE_VERSION,
        ));
        return Ok(report);
    }

    for root in doc.watched {
        let restored = match roots.watch_path(&root.path) {
            Ok(root_ref) => root_ref,
            Err(err) => {
                report.prevent_persisting(format!(
                    "failed to restore watched root {}: {}",
                    root.path.display(),
                    err
                ));
                continue;
            }
        };
        if let Err(err) = restored.prepare_for_use() {
            roots.set_aside(&restored);
            report.prevent_persisting(format!(
                "failed to prepare restored watch root {}: {}",
                restored.canonical_path().display(),
                err
            ));
            continue;
        }

        for trigger in root.triggers {
            let name = trigger
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Err(err) = triggers.register(restored.canonical_path(), trigger) {
                report.warn(format!(
                    "failed to restore trigger {} for {}: {}",
                    name.as_deref().unwrap_or("<unnamed>"),
                    restored.canonical_path().display(),
                    err
                ));
            }
        }
    }

    Ok(report)
}
