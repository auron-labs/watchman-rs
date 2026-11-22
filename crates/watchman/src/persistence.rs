/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    fn prevent_persisting(&mut self, warning: String) {
        self.warnings.push(warning);
        self.can_persist = false;
    }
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

/// Replaces `path` so readers see either the old or the new contents, never a
/// partial write. The temporary file lives beside `path` so the final rename
/// stays on one filesystem; it is removed if any step fails.
pub(crate) fn write_file_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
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
            report.prevent_persisting(format!(
                "failed to prepare restored watch root {}: {}",
                restored.canonical_path().display(),
                err
            ));
            continue;
        }

        for trigger in root.triggers {
            if let Err(err) = triggers.register(restored.canonical_path(), trigger) {
                report.prevent_persisting(format!(
                    "failed to restore trigger for {}: {}",
                    restored.canonical_path().display(),
                    err
                ));
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_contents_and_leaves_no_temporary_file() {
        let dir = crate::test_support::tempdir();
        let target = dir.path().join("state.json");

        write_file_atomically(&target, b"first").unwrap();
        write_file_atomically(&target, b"second").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"second");
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![target]);
    }

    #[test]
    fn atomic_write_fails_without_creating_a_missing_directory() {
        let dir = crate::test_support::tempdir();
        let target = dir.path().join("missing").join("state.json");

        let err = write_file_atomically(&target, b"data").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
