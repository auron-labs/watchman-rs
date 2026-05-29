/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;

use notify::{Error as NotifyError, Event as NotifyEvent, RecommendedWatcher};

use crate::watcher_fsevents::start_fsevents_backend;
use crate::watcher_fsevents::translate_fsevents_notify_event;
use crate::watcher_linux::start_linux_backend;
use crate::watcher_linux::translate_notify_event;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChangeKind {
    Create,
    Delete,
    Modify,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: FileChangeKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatcherOutcome {
    ApplyEvents(Vec<FileChange>),
    DesyncedRecrawl { reason: String },
    CancelRoot,
}

#[derive(Debug)]
pub enum WatcherBackendRuntime {
    Inotify {
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    },
    Fsevents {
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    },
}

impl WatcherBackendRuntime {
    pub fn new_inotify(
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        Self::Inotify { watcher, receiver }
    }

    pub fn new_fsevents(
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        Self::Fsevents { watcher, receiver }
    }

    pub fn watcher_name(&self) -> &'static str {
        match self {
            Self::Inotify { .. } => "inotify",
            Self::Fsevents { .. } => "fsevents",
        }
    }

    pub fn is_retained(&self) -> bool {
        match self {
            Self::Inotify { watcher, receiver } | Self::Fsevents { watcher, receiver } => {
                let _ = watcher;
                let _ = receiver;
                true
            }
        }
    }

    pub fn drain_outcomes(&self, root_path: &Path) -> io::Result<Vec<WatcherOutcome>> {
        let mut outcomes = Vec::new();
        let receiver = match self {
            Self::Inotify { receiver, .. } | Self::Fsevents { receiver, .. } => receiver,
        };

        loop {
            match receiver.try_recv() {
                Ok(Ok(event)) => match self {
                    Self::Inotify { .. } => {
                        outcomes.push(translate_notify_event(root_path, event)?)
                    }
                    Self::Fsevents { .. } => {
                        outcomes.push(translate_fsevents_notify_event(root_path, event)?)
                    }
                },
                Ok(Err(err)) => {
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: format!("notify error: {err}"),
                    });
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: "notify channel disconnected".to_string(),
                    });
                    break;
                }
            }
        }
        Ok(outcomes)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinuxWatcherEvent {
    QueueOverflow,
    RootInvalidated { path: PathBuf },
    FileEvent(FileChange),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FseventsEvent {
    Dropped,
    UserDropped,
    KernelDropped,
    EventIdsWrapped,
    RootChanged,
    RootInvalidated,
    FileEvent(FileChange),
}

pub fn attach_watcher_backend(
    watcher: &str,
    root_path: &Path,
) -> io::Result<WatcherBackendRuntime> {
    match watcher {
        "inotify" => start_linux_backend(root_path),
        "fsevents" => start_fsevents_backend(root_path),
        other => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported watcher backend for host dispatch: {other}"),
        )),
    }
}

pub fn classify_linux_event(root_path: &Path, event: LinuxWatcherEvent) -> WatcherOutcome {
    match event {
        LinuxWatcherEvent::QueueOverflow => WatcherOutcome::DesyncedRecrawl {
            reason: "IN_Q_OVERFLOW".to_string(),
        },
        LinuxWatcherEvent::RootInvalidated { path } => {
            if path == root_path {
                WatcherOutcome::CancelRoot
            } else {
                WatcherOutcome::ApplyEvents(vec![])
            }
        }
        LinuxWatcherEvent::FileEvent(change) => WatcherOutcome::ApplyEvents(vec![change]),
    }
}

pub fn classify_fsevents_event(_root_path: &Path, event: FseventsEvent) -> WatcherOutcome {
    match event {
        FseventsEvent::Dropped | FseventsEvent::UserDropped => WatcherOutcome::DesyncedRecrawl {
            reason: "UserDropped".to_string(),
        },
        FseventsEvent::KernelDropped => WatcherOutcome::DesyncedRecrawl {
            reason: "KernelDropped".to_string(),
        },
        FseventsEvent::EventIdsWrapped => WatcherOutcome::ApplyEvents(vec![]),
        FseventsEvent::RootChanged => WatcherOutcome::CancelRoot,
        FseventsEvent::RootInvalidated => WatcherOutcome::ApplyEvents(vec![]),
        FseventsEvent::FileEvent(change) => WatcherOutcome::ApplyEvents(vec![change]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_contracts_dispatches_supported_backends_to_runtime_handles() {
        let root = std::env::temp_dir().join("watchman-backend-contracts-dispatch");
        std::fs::create_dir_all(&root).unwrap();

        let backend = attach_watcher_backend("inotify", &root).unwrap();
        assert_eq!(backend.watcher_name(), "inotify");
        assert!(backend.is_retained());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backend_contracts_rejects_unsupported_backends_with_unsupported_error() {
        let root = std::env::temp_dir();
        let err = attach_watcher_backend("kqueue", &root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
