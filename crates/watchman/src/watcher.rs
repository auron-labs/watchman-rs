/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{
    Config, Error as NotifyError, Event as NotifyEvent, EventKind, RecommendedWatcher,
    RecursiveMode, Watcher,
};

use crate::watcher_fsevents::{DirectoryCaseCache, translate_fsevents_notify_event_cached};
use crate::watcher_linux::translate_notify_event;

pub const INOTIFY: &str = "inotify";
pub const FSEVENTS: &str = "fsevents";
pub const EDEN: &str = "eden";
const SUPPORTED_WATCHERS: &[&str] = &[INOTIFY, FSEVENTS];
const KNOWN_UNIMPLEMENTED_WATCHERS: &[&str] = &[EDEN, "kqueue", "win32"];

/// Recrawl reasons for failures of the notify channel itself, as opposed to a
/// backend reporting that it dropped events.
const NOTIFY_ERROR_REASON_PREFIX: &str = "notify error:";
const NOTIFY_DISCONNECTED_REASON: &str = "notify channel disconnected";

pub(crate) fn is_notify_failure_reason(reason: &str) -> bool {
    reason.starts_with(NOTIFY_ERROR_REASON_PREFIX) || reason == NOTIFY_DISCONNECTED_REASON
}

/// Every watcher name a configuration may select, supported or not.
pub fn known_watcher_names() -> impl Iterator<Item = &'static str> {
    SUPPORTED_WATCHERS
        .iter()
        .chain(KNOWN_UNIMPLEMENTED_WATCHERS)
        .copied()
}

/// The backend `auto` resolves to on this platform.
pub fn default_watcher() -> &'static str {
    if cfg!(target_os = "macos") {
        FSEVENTS
    } else {
        INOTIFY
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatcherNameStatus {
    Supported,
    PlatformIncompatible,
    KnownButUnimplemented,
    Unknown,
}

pub fn classify_watcher_name(watcher: &str) -> WatcherNameStatus {
    if watcher == default_watcher() {
        WatcherNameStatus::Supported
    } else if SUPPORTED_WATCHERS.contains(&watcher) {
        WatcherNameStatus::PlatformIncompatible
    } else if KNOWN_UNIMPLEMENTED_WATCHERS.contains(&watcher) {
        WatcherNameStatus::KnownButUnimplemented
    } else {
        WatcherNameStatus::Unknown
    }
}

pub fn validate_supported_watcher(watcher: &str) -> io::Result<()> {
    match classify_watcher_name(watcher) {
        WatcherNameStatus::Supported => Ok(()),
        WatcherNameStatus::PlatformIncompatible => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported watcher backend on this platform: {watcher}"),
        )),
        WatcherNameStatus::KnownButUnimplemented => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported watcher backend: {watcher}"),
        )),
        WatcherNameStatus::Unknown => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown watcher backend: {watcher}"),
        )),
    }
}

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

#[derive(Clone, Debug)]
pub(crate) struct WatcherEventSender {
    sender: Sender<Result<NotifyEvent, NotifyError>>,
    pending_events: Option<Arc<AtomicUsize>>,
}

impl WatcherEventSender {
    pub(crate) fn new(
        sender: Sender<Result<NotifyEvent, NotifyError>>,
        pending_events: Option<Arc<AtomicUsize>>,
    ) -> Self {
        Self {
            sender,
            pending_events,
        }
    }

    pub(crate) fn send(
        &self,
        event: Result<NotifyEvent, NotifyError>,
    ) -> Result<(), mpsc::SendError<Result<NotifyEvent, NotifyError>>> {
        if let Some(pending_events) = &self.pending_events {
            pending_events.fetch_add(1, Ordering::Release);
        }
        match self.sender.send(event) {
            Ok(()) => Ok(()),
            Err(err) => {
                if let Some(pending_events) = &self.pending_events {
                    decrement_pending_events(pending_events);
                }
                Err(err)
            }
        }
    }
}

type EventTranslator =
    fn(&Path, NotifyEvent, &mut DirectoryCaseCache) -> io::Result<WatcherOutcome>;

#[derive(Debug)]
pub struct WatcherBackendRuntime {
    name: &'static str,
    translate: EventTranslator,
    /// Dropping the watcher unregisters the OS watch.
    _watcher: RecommendedWatcher,
    receiver: Receiver<Result<NotifyEvent, NotifyError>>,
}

impl WatcherBackendRuntime {
    /// `name` is [`INOTIFY`] or [`FSEVENTS`]; it selects the event translation.
    pub fn new(
        name: &'static str,
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        let translate: EventTranslator = if name == FSEVENTS {
            |root_path, event, case_cache| {
                Ok(translate_fsevents_notify_event_cached(
                    root_path, event, case_cache,
                ))
            }
        } else {
            |root_path, event, _| translate_notify_event(root_path, event)
        };
        Self {
            name,
            translate,
            _watcher: watcher,
            receiver,
        }
    }

    pub fn watcher_name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn drain_outcomes(
        &self,
        root_path: &Path,
        pending_events: &AtomicUsize,
    ) -> io::Result<Vec<WatcherOutcome>> {
        let mut outcomes = Vec::new();
        let mut case_cache = DirectoryCaseCache::default();

        loop {
            match self.receiver.try_recv() {
                Ok(Ok(event)) => {
                    decrement_pending_events(pending_events);
                    outcomes.push((self.translate)(root_path, event, &mut case_cache)?);
                }
                Ok(Err(err)) => {
                    decrement_pending_events(pending_events);
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: format!("{NOTIFY_ERROR_REASON_PREFIX} {err}"),
                    });
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    pending_events.store(0, Ordering::Release);
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: NOTIFY_DISCONNECTED_REASON.to_string(),
                    });
                    break;
                }
            }
        }
        Ok(outcomes)
    }
}

fn decrement_pending_events(pending_events: &AtomicUsize) {
    // The closure always returns `Some`, so the update cannot fail.
    let _ = pending_events.try_update(Ordering::AcqRel, Ordering::Acquire, |pending| {
        Some(pending.saturating_sub(1))
    });
}

pub(crate) fn attach_watcher_backend(
    watcher: &str,
    root_path: &Path,
    pending_events: Option<Arc<AtomicUsize>>,
) -> io::Result<WatcherBackendRuntime> {
    validate_supported_watcher(watcher)?;

    let (tx, rx) = mpsc::channel();
    let sender = WatcherEventSender::new(tx, pending_events);
    let mut notify_watcher = RecommendedWatcher::new(
        move |result| {
            let _ = sender.send(result);
        },
        Config::default(),
    )
    .map_err(|err| io::Error::other(format!("failed to create {watcher} watcher: {err}")))?;
    notify_watcher
        .watch(root_path, RecursiveMode::Recursive)
        .map_err(|err| io::Error::other(format!("failed to watch root with {watcher}: {err}")))?;

    // Validation above admits only the platform's default backend.
    Ok(WatcherBackendRuntime::new(
        default_watcher(),
        notify_watcher,
        rx,
    ))
}

/// What a path in a notify event did, before a backend decides how to report it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PathRole {
    Created,
    Modified,
    Removed,
    RenamedFrom,
    RenamedTo,
    /// A rename side whose direction the backend could not report.
    RenamedUnknown,
}

/// Translates a notify event into the changes `emit` reports for each path
/// under `root_path`. Paths outside the root are dropped, event kinds the
/// daemon does not track (access, metadata-only, other) produce no changes,
/// and a rescan request becomes a recrawl with `rescan_reason`.
pub(crate) fn translate_event(
    root_path: &Path,
    event: NotifyEvent,
    rescan_reason: &str,
    mut emit: impl FnMut(PathRole, PathBuf, &mut Vec<FileChange>),
) -> WatcherOutcome {
    if event.need_rescan() {
        return WatcherOutcome::DesyncedRecrawl {
            reason: rescan_reason.to_string(),
        };
    }

    let NotifyEvent { kind, paths, .. } = event;
    let tag = |role, paths: Vec<PathBuf>| -> Vec<(PathRole, PathBuf)> {
        paths.into_iter().map(|path| (role, path)).collect()
    };
    let tagged = match kind {
        EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder) => {
            tag(PathRole::Created, paths)
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            [PathRole::RenamedFrom, PathRole::RenamedTo]
                .into_iter()
                .zip(paths)
                .collect()
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            tag(PathRole::RenamedFrom, paths.into_iter().take(1).collect())
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            tag(PathRole::RenamedTo, paths.into_iter().take(1).collect())
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::Any)) => {
            tag(PathRole::RenamedUnknown, paths)
        }
        EventKind::Modify(ModifyKind::Name(_)) => Vec::new(),
        EventKind::Modify(_) => tag(PathRole::Modified, paths),
        EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            tag(PathRole::Removed, paths)
        }
        _ => Vec::new(),
    };

    let mut changes = Vec::new();
    for (role, path) in tagged {
        if let Some(path) = rebase_under_root(root_path, &path) {
            emit(role, path, &mut changes);
        }
    }
    WatcherOutcome::ApplyEvents(changes)
}

/// Lexically normalizes `path` and returns it re-rooted at `root_path`, or
/// `None` when it is not under the root. On macOS, FSEvents spells paths under
/// `/var` as `/private/var`, so both sides are compared in that form.
pub(crate) fn rebase_under_root(root_path: &Path, path: &Path) -> Option<PathBuf> {
    let root = normalize_lexically(&prefer_private_var(root_path))?;
    let relative = normalize_lexically(&prefer_private_var(path))?
        .strip_prefix(&root)
        .ok()?
        .to_path_buf();
    Some(root_path.join(relative))
}

/// Resolves `.` and `..` without touching the filesystem; `None` if `..`
/// climbs above the start of the path.
fn normalize_lexically(path: &Path) -> Option<PathBuf> {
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

pub(crate) fn prefer_private_var(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        if let Ok(rest) = path.strip_prefix("/var") {
            return Path::new("/private/var").join(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_backend_events_decrement_on_consumption_and_errors() {
        let (tx, rx) = mpsc::channel();
        let pending_events = Arc::new(AtomicUsize::new(0));
        let watcher = RecommendedWatcher::new(
            |_: Result<NotifyEvent, NotifyError>| {},
            notify::Config::default(),
        )
        .unwrap();
        let runtime = WatcherBackendRuntime::new(INOTIFY, watcher, rx);
        let sender = WatcherEventSender::new(tx, Some(Arc::clone(&pending_events)));

        sender
            .send(Ok(NotifyEvent {
                kind: notify::EventKind::Any,
                paths: Vec::new(),
                attrs: notify::event::EventAttributes::default(),
            }))
            .unwrap();
        assert_eq!(pending_events.load(Ordering::Acquire), 1);
        assert_eq!(
            runtime
                .drain_outcomes(Path::new("/tmp"), &pending_events)
                .unwrap(),
            [WatcherOutcome::ApplyEvents(Vec::new())]
        );
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        sender
            .send(Err(NotifyError::generic("injected watcher error")))
            .unwrap();
        assert_eq!(pending_events.load(Ordering::Acquire), 1);
        let outcomes = runtime
            .drain_outcomes(Path::new("/tmp"), &pending_events)
            .unwrap();
        assert!(matches!(
            &outcomes[..],
            [WatcherOutcome::DesyncedRecrawl { reason }] if reason.contains("injected watcher error")
        ));
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        drop(sender);
        assert!(matches!(
            runtime
                .drain_outcomes(Path::new("/tmp"), &pending_events)
                .unwrap()
                .as_slice(),
            [WatcherOutcome::DesyncedRecrawl { reason }]
                if reason == "notify channel disconnected"
        ));
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        let (failed_tx, failed_rx) = mpsc::channel();
        let failed_pending_events = Arc::new(AtomicUsize::new(0));
        let failed_sender =
            WatcherEventSender::new(failed_tx, Some(Arc::clone(&failed_pending_events)));
        drop(failed_rx);
        assert!(
            failed_sender
                .send(Err(NotifyError::generic("receiver closed")))
                .is_err()
        );
        assert_eq!(failed_pending_events.load(Ordering::Acquire), 0);
    }

    #[test]
    fn backend_contracts_dispatches_supported_backends_to_runtime_handles() {
        let root = crate::test_support::tempdir();

        let backend = attach_watcher_backend(default_watcher(), root.path(), None).unwrap();
        assert_eq!(backend.watcher_name(), default_watcher());
    }

    #[test]
    fn backend_contracts_rejects_unsupported_backends_with_unsupported_error() {
        let root = crate::test_support::tempdir();
        let err = attach_watcher_backend("kqueue", root.path(), None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(err.to_string(), "unsupported watcher backend: kqueue");
    }

    #[test]
    fn backend_contracts_rejects_platform_incompatible_backends_with_clear_error() {
        let root = crate::test_support::tempdir();
        let err =
            attach_watcher_backend(platform_incompatible_watcher(), root.path(), None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(
            err.to_string(),
            format!(
                "unsupported watcher backend on this platform: {}",
                platform_incompatible_watcher()
            )
        );
    }

    #[test]
    fn rebase_under_root_resolves_dot_segments_and_rejects_escapes() {
        let root = Path::new("/tmp/root");
        assert_eq!(
            rebase_under_root(root, Path::new("/tmp/root/./a/../b.txt")),
            Some(PathBuf::from("/tmp/root/b.txt"))
        );
        assert_eq!(rebase_under_root(root, Path::new("/tmp/root/../x")), None);
        assert_eq!(rebase_under_root(root, Path::new("/tmp/rootless/x")), None);
        assert_eq!(
            rebase_under_root(root, Path::new("/../../tmp/root/x")),
            None
        );
    }

    fn platform_incompatible_watcher() -> &'static str {
        SUPPORTED_WATCHERS
            .iter()
            .copied()
            .find(|watcher| *watcher != default_watcher())
            .expect("a supported watcher other than the platform default exists")
    }
}
