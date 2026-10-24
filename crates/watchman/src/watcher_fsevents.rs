/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::watcher::{
    FileChange, FileChangeKind, WatcherBackendRuntime, WatcherEventSender, WatcherOutcome,
};

pub fn start_fsevents_backend(root_path: &Path) -> io::Result<WatcherBackendRuntime> {
    start_fsevents_backend_with_pending_events(root_path, None)
}

pub(crate) fn start_fsevents_backend_with_pending_events(
    root_path: &Path,
    pending_events: Option<Arc<AtomicUsize>>,
) -> io::Result<WatcherBackendRuntime> {
    let (tx, rx) = mpsc::channel();
    let sender = WatcherEventSender::new(tx, pending_events);
    let mut watcher = RecommendedWatcher::new(
        move |result| {
            let _ = sender.send(result);
        },
        Config::default(),
    )
    .map_err(|err| io::Error::other(format!("failed to create fsevents watcher: {err}")))?;

    watcher
        .watch(root_path, RecursiveMode::Recursive)
        .map_err(|err| io::Error::other(format!("failed to watch root with fsevents: {err}")))?;

    Ok(WatcherBackendRuntime::new_fsevents(watcher, rx))
}

pub fn translate_fsevents_notify_event(
    root_path: &Path,
    event: Event,
) -> io::Result<WatcherOutcome> {
    if event.need_rescan() {
        return Ok(WatcherOutcome::DesyncedRecrawl {
            reason: "FSEvents dropped stream".to_string(),
        });
    }

    let mut changes = Vec::new();
    match event.kind {
        EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    let path = current_filesystem_path(root_path, path);
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Create,
                    });
                }
            }
        }
        EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::Both => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
                if let Some(to) = event
                    .paths
                    .get(1)
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    let to = current_filesystem_path(root_path, to);
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            RenameMode::From => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
            RenameMode::To => {
                if let Some(to) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    let to = current_filesystem_path(root_path, to);
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            // FSEvents cannot associate the two sides of a rename, so notify
            // reports each path as `Name(Any)`. Classify a side by its current
            // state: the destination now exists (create) while the source does
            // not (delete). Dropping these would lose the new name entirely.
            RenameMode::Any => {
                for path in event.paths {
                    if let Some(path) = normalize_if_under_root(root_path, path) {
                        push_existence_classified(
                            root_path,
                            path,
                            FileChangeKind::Create,
                            &mut changes,
                        );
                    }
                }
            }
            _ => {}
        },
        EventKind::Modify(_) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    push_existence_classified(
                        root_path,
                        path,
                        FileChangeKind::Modify,
                        &mut changes,
                    );
                }
            }
        }
        EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    push_nearest_existing_ancestor(root_path, &path, &mut changes);
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
        }
        _ => {}
    }

    Ok(WatcherOutcome::ApplyEvents(changes))
}

fn path_exists_for_fsevents(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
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
    let exists = path_exists_for_fsevents(&path);
    let path = if exists {
        current_filesystem_path(root_path, path)
    } else {
        path
    };
    if !exists {
        push_nearest_existing_ancestor(root_path, &path, changes);
    }
    changes.push(FileChange {
        path,
        kind: if exists {
            existing_kind
        } else {
            FileChangeKind::Delete
        },
    });
}

fn current_filesystem_path(root_path: &Path, path: PathBuf) -> PathBuf {
    actual_case_path(root_path, &path).unwrap_or(path)
}

fn push_nearest_existing_ancestor(root_path: &Path, path: &Path, changes: &mut Vec<FileChange>) {
    let mut ancestor = path.parent();
    while let Some(candidate) = ancestor {
        if candidate == root_path {
            return;
        }
        if candidate.symlink_metadata().is_ok() {
            changes.push(FileChange {
                path: current_filesystem_path(root_path, candidate.to_path_buf()),
                kind: FileChangeKind::Modify,
            });
            return;
        }
        ancestor = candidate.parent();
    }
}

fn actual_case_path(root_path: &Path, path: &Path) -> Option<PathBuf> {
    let relative = normalize_if_under_root(root_path, path.to_path_buf())?
        .strip_prefix(root_path)
        .ok()?
        .to_path_buf();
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

fn normalize_if_under_root(root_path: &Path, path: PathBuf) -> Option<PathBuf> {
    let normalized_root = normalize_path(preferred_macos_path_alias(root_path))?;
    let normalized_path = normalize_path(preferred_macos_path_alias(&path))?;
    let relative = normalized_path.strip_prefix(&normalized_root).ok()?;
    Some(root_path.join(relative))
}

fn normalize_path(path: PathBuf) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    Some(normalized)
}

#[cfg(target_os = "macos")]
fn preferred_macos_path_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

#[cfg(not(target_os = "macos"))]
fn preferred_macos_path_alias(path: &Path) -> PathBuf {
    path.to_path_buf()
}
