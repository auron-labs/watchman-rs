/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::SystemTime;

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
    translate_fsevents_notify_event_cached(root_path, event, &mut DirectoryCaseCache::default())
}

/// Directory listings used to recover the on-disk case of event paths. A
/// listing is reused only while its directory's mtime is unchanged, so a
/// batch of events in one large directory costs one `read_dir` instead of
/// one per event.
#[derive(Debug, Default)]
pub(crate) struct DirectoryCaseCache {
    dirs: HashMap<PathBuf, CachedDirectory>,
}

#[derive(Debug)]
struct CachedDirectory {
    modified: Option<SystemTime>,
    names: HashMap<String, OsString>,
}

impl DirectoryCaseCache {
    fn actual_name(&mut self, dir: &Path, wanted: &str) -> Option<OsString> {
        let modified = dir.symlink_metadata().ok()?.modified().ok();
        let stale = self
            .dirs
            .get(dir)
            .is_none_or(|cached| cached.modified.is_none() || cached.modified != modified);
        if stale {
            let mut names = HashMap::new();
            for entry in dir.read_dir().ok()? {
                let name = entry.ok()?.file_name();
                names
                    .entry(name.to_string_lossy().to_ascii_lowercase())
                    .or_insert(name);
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

pub(crate) fn translate_fsevents_notify_event_cached(
    root_path: &Path,
    event: Event,
    case_cache: &mut DirectoryCaseCache,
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
                    let path = current_filesystem_path(root_path, path, case_cache);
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
                    let to = current_filesystem_path(root_path, to, case_cache);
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
                    let to = current_filesystem_path(root_path, to, case_cache);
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
                            case_cache,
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
                        case_cache,
                    );
                }
            }
        }
        EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    push_nearest_existing_ancestor(root_path, &path, &mut changes, case_cache);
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
    case_cache: &mut DirectoryCaseCache,
) {
    let exists = path_exists_for_fsevents(&path);
    let path = if exists {
        current_filesystem_path(root_path, path, case_cache)
    } else {
        path
    };
    if !exists {
        push_nearest_existing_ancestor(root_path, &path, changes, case_cache);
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
    let mut ancestor = path.parent();
    while let Some(candidate) = ancestor {
        if candidate == root_path {
            return;
        }
        if candidate.symlink_metadata().is_ok() {
            changes.push(FileChange {
                path: current_filesystem_path(root_path, candidate.to_path_buf(), case_cache),
                kind: FileChangeKind::Modify,
            });
            return;
        }
        ancestor = candidate.parent();
    }
}

fn actual_case_path(
    root_path: &Path,
    path: &Path,
    case_cache: &mut DirectoryCaseCache,
) -> Option<PathBuf> {
    let relative = normalize_if_under_root(root_path, path.to_path_buf())?
        .strip_prefix(root_path)
        .ok()?
        .to_path_buf();
    let mut actual = root_path.to_path_buf();
    for component in relative.components() {
        let Component::Normal(wanted) = component else {
            return None;
        };
        let matched = case_cache.actual_name(&actual, &wanted.to_string_lossy())?;
        actual.push(matched);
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
