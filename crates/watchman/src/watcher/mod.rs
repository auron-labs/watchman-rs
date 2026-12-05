/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{
    Config, Error as NotifyError, ErrorKind as NotifyErrorKind, Event as NotifyEvent, EventKind,
    RecommendedWatcher, RecursiveMode, Watcher,
};
use walkdir::WalkDir;

use crate::file_metadata::PlatformMetadataExt;
use crate::root_relative::{rebase_under_root, relative_to_root};
use crate::view::IgnoreRules;
use fsevents::DirectoryCaseCache;

mod fsevents;
mod inotify;

pub const EDEN: &str = "eden";
const KNOWN_UNIMPLEMENTED_WATCHERS: &[&str] = &[EDEN, "kqueue", "win32"];

/// Recrawl reasons for failures of the notify channel itself, as opposed to a
/// backend reporting that it dropped events.
const NOTIFY_ERROR_REASON_PREFIX: &str = "notify error:";
const NOTIFY_DISCONNECTED_REASON: &str = "notify channel disconnected";

pub(crate) fn is_notify_failure_reason(reason: &str) -> bool {
    reason.starts_with(NOTIFY_ERROR_REASON_PREFIX) || reason == NOTIFY_DISCONNECTED_REASON
}

/// The watcher backends this daemon implements. Both are driven by `notify`,
/// which supplies the platform's native watcher; the kind selects how its
/// events are translated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatcherKind {
    Inotify,
    Fsevents,
}

impl WatcherKind {
    const ALL: [Self; 2] = [Self::Inotify, Self::Fsevents];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Inotify => "inotify",
            Self::Fsevents => "fsevents",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// The backend `auto` resolves to on this platform.
    pub const fn platform_default() -> Self {
        if cfg!(target_os = "macos") {
            Self::Fsevents
        } else {
            Self::Inotify
        }
    }

    /// Translates one notify event the way this backend reports it.
    pub fn translate(self, root_path: &Path, event: NotifyEvent) -> WatcherOutcome {
        self.translate_cached(root_path, event, &mut DirectoryCaseCache::default())
    }

    fn translate_cached(
        self,
        root_path: &Path,
        event: NotifyEvent,
        case_cache: &mut DirectoryCaseCache,
    ) -> WatcherOutcome {
        match self {
            Self::Inotify => inotify::translate(root_path, event),
            Self::Fsevents => fsevents::translate(root_path, event, case_cache),
        }
    }
}

/// Every watcher name a configuration may select, supported or not.
pub fn known_watcher_names() -> impl Iterator<Item = &'static str> {
    WatcherKind::ALL
        .into_iter()
        .map(WatcherKind::name)
        .chain(KNOWN_UNIMPLEMENTED_WATCHERS.iter().copied())
}

pub fn default_watcher() -> &'static str {
    WatcherKind::platform_default().name()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatcherNameStatus {
    Supported,
    PlatformIncompatible,
    KnownButUnimplemented,
    Unknown,
}

pub fn classify_watcher_name(watcher: &str) -> WatcherNameStatus {
    match WatcherKind::from_name(watcher) {
        Some(kind) if kind == WatcherKind::platform_default() => WatcherNameStatus::Supported,
        Some(_) => WatcherNameStatus::PlatformIncompatible,
        None if KNOWN_UNIMPLEMENTED_WATCHERS.contains(&watcher) => {
            WatcherNameStatus::KnownButUnimplemented
        }
        None => WatcherNameStatus::Unknown,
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
    pending_events: Arc<AtomicUsize>,
}

impl WatcherEventSender {
    pub(crate) fn new(
        sender: Sender<Result<NotifyEvent, NotifyError>>,
        pending_events: Arc<AtomicUsize>,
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
        self.pending_events.fetch_add(1, Ordering::Release);
        match self.sender.send(event) {
            Ok(()) => Ok(()),
            Err(err) => {
                decrement_pending_events(&self.pending_events);
                Err(err)
            }
        }
    }
}

/// The device and inode of the root directory when the watch was attached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RootIdentity {
    dev: u64,
    ino: u64,
}

impl RootIdentity {
    fn for_path(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}

#[derive(Debug)]
pub struct WatcherBackendRuntime {
    kind: WatcherKind,
    root_identity: Option<RootIdentity>,
    ignore_rules: IgnoreRules,
    /// Dropping the watcher unregisters the OS watch.
    watcher: RecommendedWatcher,
    receiver: Receiver<Result<NotifyEvent, NotifyError>>,
}

impl WatcherBackendRuntime {
    pub(crate) fn new(
        kind: WatcherKind,
        root_path: &Path,
        ignore_rules: IgnoreRules,
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        Self {
            kind,
            root_identity: RootIdentity::for_path(root_path),
            ignore_rules,
            watcher,
            receiver,
        }
    }

    pub fn watcher_name(&self) -> &'static str {
        self.kind.name()
    }

    /// Whether the root directory was deleted and recreated while watched.
    /// FSEvents keeps reporting for the old directory without saying so.
    pub(crate) fn root_replaced(&self, root_path: &Path) -> bool {
        self.kind == WatcherKind::Fsevents
            && self
                .root_identity
                .is_some_and(|identity| RootIdentity::for_path(root_path) != Some(identity))
    }

    /// Whether a completed sync has to re-read the disk: FSEvents coalesces
    /// events, so the stream alone does not describe every change.
    pub(crate) fn reconciles_after_sync(&self) -> bool {
        self.kind == WatcherKind::Fsevents
    }

    pub(crate) fn drain_outcomes(
        &mut self,
        root_path: &Path,
        pending_events: &AtomicUsize,
    ) -> Vec<WatcherOutcome> {
        let mut outcomes = Vec::new();
        let mut case_cache = DirectoryCaseCache::default();

        loop {
            match self.receiver.try_recv() {
                Ok(Ok(event)) => {
                    decrement_pending_events(pending_events);
                    let mut failure = None;
                    if self.kind == WatcherKind::Inotify {
                        if is_subdirectory_self_move(root_path, &event) {
                            continue;
                        }
                        // Watched before the view reads the new directory, so
                        // nothing created in between is missed.
                        if let Some(dir) = new_directory(&event) {
                            failure =
                                watch_tree(&mut self.watcher, root_path, dir, &self.ignore_rules)
                                    .err();
                        }
                    }
                    outcomes.push(
                        self.kind
                            .translate_cached(root_path, event, &mut case_cache),
                    );
                    if let Some(err) = failure {
                        outcomes.push(WatcherOutcome::DesyncedRecrawl {
                            reason: format!("{NOTIFY_ERROR_REASON_PREFIX} {err}"),
                        });
                    }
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
        outcomes
    }
}

fn decrement_pending_events(pending_events: &AtomicUsize) {
    pending_events.update(Ordering::AcqRel, Ordering::Acquire, |pending| {
        pending.saturating_sub(1)
    });
}

/// A directory under the root reporting its own move. Its parent reports the
/// same move, and the path here is the one it had when it was first watched.
fn is_subdirectory_self_move(root_path: &Path, event: &NotifyEvent) -> bool {
    matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::From))
    ) && event.tracker().is_none()
        && event.paths.first().is_some_and(|path| path != root_path)
}

/// The directory `event` says appeared, which inotify does not yet watch.
fn new_directory(event: &NotifyEvent) -> Option<&Path> {
    if !matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Name(RenameMode::To))
    ) {
        return None;
    }
    let path = event.paths.first()?;
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
        .then_some(path)
}

/// Adds an inotify watch to `dir` and every directory under it that the view
/// tracks. `notify`'s recursive mode is not used: it fails the whole watch on
/// the first directory it cannot read, watches ignored directories and follows
/// symlinks.
///
/// A directory that cannot be read, or vanishes mid-walk, is skipped unless it
/// is the root. One that becomes readable later stays unwatched until the root
/// is watched again.
fn watch_tree(
    watcher: &mut RecommendedWatcher,
    root_path: &Path,
    dir: &Path,
    ignore_rules: &IgnoreRules,
) -> notify::Result<()> {
    let skippable = |kind| matches!(kind, ErrorKind::PermissionDenied | ErrorKind::NotFound);
    let walk = WalkDir::new(dir).into_iter().filter_entry(|entry| {
        entry.file_type().is_dir()
            && relative_to_root(root_path, entry.path())
                .is_none_or(|path| ignore_rules.watches_dir(&path))
    });
    for entry in walk {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err)
                if err.path() != Some(root_path)
                    && err.io_error().is_some_and(|io| skippable(io.kind())) =>
            {
                continue;
            }
            Err(err) => return Err(NotifyError::io(err.into())),
        };
        match watcher.watch(entry.path(), RecursiveMode::NonRecursive) {
            Ok(()) => {}
            Err(err)
                if entry.path() != root_path
                    && match &err.kind {
                        NotifyErrorKind::PathNotFound => true,
                        NotifyErrorKind::Io(io) => skippable(io.kind()),
                        _ => false,
                    } => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Starts watching `root_path` with the platform's native watcher. The caller
/// has validated that `kind` is the platform's backend.
pub(crate) fn attach_watcher_backend(
    kind: WatcherKind,
    root_path: &Path,
    ignore_rules: &IgnoreRules,
    pending_events: Arc<AtomicUsize>,
) -> io::Result<WatcherBackendRuntime> {
    let name = kind.name();
    let (tx, rx) = mpsc::channel();
    let sender = WatcherEventSender::new(tx, pending_events);
    let mut notify_watcher = RecommendedWatcher::new(
        move |result| {
            let _ = sender.send(result);
        },
        Config::default(),
    )
    .map_err(|err| io::Error::other(format!("failed to create {name} watcher: {err}")))?;
    match kind {
        WatcherKind::Inotify => watch_tree(&mut notify_watcher, root_path, root_path, ignore_rules),
        WatcherKind::Fsevents => notify_watcher.watch(root_path, RecursiveMode::Recursive),
    }
    .map_err(|err| io::Error::other(format!("failed to watch root with {name}: {err}")))?;

    Ok(WatcherBackendRuntime::new(
        kind,
        root_path,
        ignore_rules.clone(),
        notify_watcher,
        rx,
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PathRole {
    Created,
    Modified,
    Removed,
    RenamedFrom,
    RenamedTo,
    RenamedUnknown,
}

/// Event kinds the daemon does not track (access, metadata-only, other)
/// produce no changes; a rescan request becomes a recrawl with `rescan_reason`.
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
        let mut runtime = WatcherBackendRuntime::new(
            WatcherKind::Inotify,
            Path::new("/tmp"),
            IgnoreRules::default(),
            watcher,
            rx,
        );
        let sender = WatcherEventSender::new(tx, Arc::clone(&pending_events));

        sender
            .send(Ok(NotifyEvent {
                kind: notify::EventKind::Any,
                paths: Vec::new(),
                attrs: notify::event::EventAttributes::default(),
            }))
            .unwrap();
        assert_eq!(pending_events.load(Ordering::Acquire), 1);
        assert_eq!(
            runtime.drain_outcomes(Path::new("/tmp"), &pending_events),
            [WatcherOutcome::ApplyEvents(Vec::new())]
        );
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        sender
            .send(Err(NotifyError::generic("injected watcher error")))
            .unwrap();
        assert_eq!(pending_events.load(Ordering::Acquire), 1);
        let outcomes = runtime.drain_outcomes(Path::new("/tmp"), &pending_events);
        assert!(matches!(
            &outcomes[..],
            [WatcherOutcome::DesyncedRecrawl { reason }] if reason.contains("injected watcher error")
        ));
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        drop(sender);
        assert!(matches!(
            runtime
                .drain_outcomes(Path::new("/tmp"), &pending_events)
                .as_slice(),
            [WatcherOutcome::DesyncedRecrawl { reason }]
                if reason == "notify channel disconnected"
        ));
        assert_eq!(pending_events.load(Ordering::Acquire), 0);

        let (failed_tx, failed_rx) = mpsc::channel();
        let failed_pending_events = Arc::new(AtomicUsize::new(0));
        let failed_sender = WatcherEventSender::new(failed_tx, Arc::clone(&failed_pending_events));
        drop(failed_rx);
        assert!(
            failed_sender
                .send(Err(NotifyError::generic("receiver closed")))
                .is_err()
        );
        assert_eq!(failed_pending_events.load(Ordering::Acquire), 0);
    }
}
