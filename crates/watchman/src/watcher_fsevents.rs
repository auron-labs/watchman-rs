/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Component, Path, PathBuf};

use notify::Event;

use crate::watcher::{
    FileChange, FileChangeKind, PathRole, WatcherOutcome, rebase_under_root, translate_event,
};

pub fn translate_fsevents_notify_event(
    root_path: &Path,
    event: Event,
) -> io::Result<WatcherOutcome> {
    Ok(translate_event(
        root_path,
        event,
        "FSEvents dropped stream",
        |role, path, changes| match role {
            PathRole::Created | PathRole::RenamedTo => changes.push(FileChange {
                path: current_filesystem_path(root_path, path),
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
            PathRole::RenamedUnknown => {
                push_existence_classified(root_path, path, FileChangeKind::Create, changes);
            }
            PathRole::Modified => {
                push_existence_classified(root_path, path, FileChangeKind::Modify, changes);
            }
            PathRole::Removed => {
                push_nearest_existing_ancestor(root_path, &path, changes);
                changes.push(FileChange {
                    path,
                    kind: FileChangeKind::Delete,
                });
            }
        },
    ))
}

/// Classify a path whose precise event kind FSEvents could not determine. An
/// existing path becomes `existing_kind`; a missing one becomes a delete and
/// conservatively marks its nearest existing ancestor as modified.
fn push_existence_classified(
    root_path: &Path,
    path: PathBuf,
    existing_kind: FileChangeKind,
    changes: &mut Vec<FileChange>,
) {
    let exists = path.symlink_metadata().is_ok();
    if exists {
        changes.push(FileChange {
            path: current_filesystem_path(root_path, path),
            kind: existing_kind,
        });
    } else {
        push_nearest_existing_ancestor(root_path, &path, changes);
        changes.push(FileChange {
            path,
            kind: FileChangeKind::Delete,
        });
    }
}

fn current_filesystem_path(root_path: &Path, path: PathBuf) -> PathBuf {
    actual_case_path(root_path, &path).unwrap_or(path)
}

fn push_nearest_existing_ancestor(root_path: &Path, path: &Path, changes: &mut Vec<FileChange>) {
    let nearest_existing = path
        .ancestors()
        .skip(1)
        .take_while(|candidate| *candidate != root_path)
        .find(|candidate| candidate.symlink_metadata().is_ok());
    if let Some(ancestor) = nearest_existing {
        changes.push(FileChange {
            path: current_filesystem_path(root_path, ancestor.to_path_buf()),
            kind: FileChangeKind::Modify,
        });
    }
}

fn actual_case_path(root_path: &Path, path: &Path) -> Option<PathBuf> {
    let rebased = rebase_under_root(root_path, path)?;
    let relative = rebased.strip_prefix(root_path).ok()?;
    let mut actual = root_path.to_path_buf();
    for component in relative.components() {
        let Component::Normal(wanted) = component else {
            return None;
        };
        let wanted_text = wanted.to_string_lossy();
        let mut matched = None;
        for entry in actual.read_dir().ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if name.to_string_lossy().eq_ignore_ascii_case(&wanted_text) {
                matched = Some(name);
                break;
            }
        }
        actual.push(matched?);
    }
    Some(actual)
}
