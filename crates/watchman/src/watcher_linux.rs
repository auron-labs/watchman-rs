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
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};

use crate::watcher::{
    FileChange, FileChangeKind, WatcherBackendRuntime, WatcherEventSender, WatcherOutcome,
};

pub fn start_linux_backend(root_path: &Path) -> io::Result<WatcherBackendRuntime> {
    start_linux_backend_with_pending_events(root_path, None)
}

pub(crate) fn start_linux_backend_with_pending_events(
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
    .map_err(|err| io::Error::other(format!("failed to create inotify watcher: {err}")))?;

    watcher
        .watch(root_path, RecursiveMode::Recursive)
        .map_err(|err| io::Error::other(format!("failed to watch root with inotify: {err}")))?;

    Ok(WatcherBackendRuntime::new_inotify(watcher, rx))
}

pub fn translate_notify_event(
    root_path: &Path,
    event: notify::Event,
) -> io::Result<WatcherOutcome> {
    if event.need_rescan() {
        return Ok(WatcherOutcome::DesyncedRecrawl {
            reason: "IN_Q_OVERFLOW".to_string(),
        });
    }

    let mut changes = Vec::new();
    match event.kind {
        notify::EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Create,
                    });
                }
            }
        }
        notify::EventKind::Modify(ModifyKind::Name(mode)) => match mode {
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
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            _ => {}
        },
        notify::EventKind::Modify(_) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Modify,
                    });
                }
            }
        }
        notify::EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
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

fn normalize_if_under_root(root_path: &Path, path: PathBuf) -> Option<PathBuf> {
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
    normalized.starts_with(root_path).then_some(normalized)
}
