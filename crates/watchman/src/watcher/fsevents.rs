/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use notify::Event;

use super::{FileChange, FileChangeKind, PathRole, WatcherOutcome, translate_event};
use crate::root_relative::relative_to_root;

/// Directory listings used to recover the on-disk case of event paths, reused
/// while the directory's mtime is unchanged.
#[derive(Debug, Default)]
pub(super) struct DirectoryCaseCache {
    dirs: HashMap<PathBuf, CachedDirectory>,
}

#[derive(Debug)]
struct CachedDirectory {
    modified: Option<SystemTime>,
    names: HashMap<OsString, OsString>,
}

impl DirectoryCaseCache {
    fn actual_name(&mut self, dir: &Path, wanted: &OsStr) -> Option<OsString> {
        let modified = dir.symlink_metadata().ok()?.modified().ok();
        let stale = self
            .dirs
            .get(dir)
            .is_none_or(|cached| cached.modified.is_none() || cached.modified != modified);
        if stale {
            let mut names = HashMap::new();
            for entry in dir.read_dir().ok()?.flatten() {
                let name = entry.file_name();
                names.entry(name.to_ascii_lowercase()).or_insert(name);
            }
            self.dirs
                .insert(dir.to_path_buf(), CachedDirectory { modified, names });
        }
        self.dirs
            .get(dir)?
            .names
            .get(&wanted.to_ascii_lowercase())
            .cloned()
    }
}

pub(super) fn translate(
    root_path: &Path,
    event: Event,
    case_cache: &mut DirectoryCaseCache,
) -> WatcherOutcome {
    translate_event(
        root_path,
        event,
        "FSEvents dropped stream",
        |role, path, changes| match role {
            PathRole::RenamedTo => changes.push(FileChange {
                path: current_filesystem_path(root_path, path, case_cache),
                kind: FileChangeKind::Create,
            }),
            PathRole::RenamedFrom => changes.push(FileChange {
                path,
                kind: FileChangeKind::Delete,
            }),
            // FSEvents cannot associate the two sides of a rename, so notify
            // reports each path as `Name(Any)`. Classify a side by its current
            // state: the destination now exists (create) while the source does
            // not (delete). Dropping these would lose the new name entirely.
            // A create can also arrive after its file is already gone.
            PathRole::Created | PathRole::RenamedUnknown => {
                push_existence_classified(
                    root_path,
                    path,
                    FileChangeKind::Create,
                    changes,
                    case_cache,
                );
            }
            PathRole::Modified => {
                push_existence_classified(
                    root_path,
                    path,
                    FileChangeKind::Modify,
                    changes,
                    case_cache,
                );
            }
            PathRole::Removed => {
                push_nearest_existing_ancestor(root_path, &path, changes, case_cache);
                changes.push(FileChange {
                    path,
                    kind: FileChangeKind::Delete,
                });
            }
        },
    )
}

/// An existing path becomes `existing_kind`; a missing one becomes a delete
/// and marks its nearest existing ancestor as modified.
fn push_existence_classified(
    root_path: &Path,
    path: PathBuf,
    existing_kind: FileChangeKind,
    changes: &mut Vec<FileChange>,
    case_cache: &mut DirectoryCaseCache,
) {
    let exists = path.symlink_metadata().is_ok();
    if exists {
        changes.push(FileChange {
            path: current_filesystem_path(root_path, path, case_cache),
            kind: existing_kind,
        });
    } else {
        push_nearest_existing_ancestor(root_path, &path, changes, case_cache);
        changes.push(FileChange {
            path,
            kind: FileChangeKind::Delete,
        });
    }
}

fn current_filesystem_path(
    root_path: &Path,
    path: PathBuf,
    case_cache: &mut DirectoryCaseCache,
) -> PathBuf {
    actual_case_path(root_path, &path, case_cache).unwrap_or(path)
}

fn push_nearest_existing_ancestor(
    root_path: &Path,
    path: &Path,
    changes: &mut Vec<FileChange>,
    case_cache: &mut DirectoryCaseCache,
) {
    let nearest_existing = path
        .ancestors()
        .skip(1)
        .take_while(|candidate| *candidate != root_path)
        .find(|candidate| candidate.symlink_metadata().is_ok());
    if let Some(ancestor) = nearest_existing {
        changes.push(FileChange {
            path: current_filesystem_path(root_path, ancestor.to_path_buf(), case_cache),
            kind: FileChangeKind::Modify,
        });
    }
}

fn actual_case_path(
    root_path: &Path,
    path: &Path,
    case_cache: &mut DirectoryCaseCache,
) -> Option<PathBuf> {
    let relative = relative_to_root(root_path, path)?;
    let mut actual = root_path.to_path_buf();
    for component in relative.components() {
        let Component::Normal(wanted) = component else {
            return None;
        };
        let matched = case_cache.actual_name(&actual, wanted)?;
        actual.push(matched);
    }
    Some(actual)
}
