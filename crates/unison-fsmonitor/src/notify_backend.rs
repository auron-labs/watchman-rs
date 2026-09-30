use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use notify::{ErrorKind, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::sync::Mutex;
use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::backend::{Backend, BackendEvent, BackendLimits, BackendWatch, WatchRequest};
use crate::protocol::ProtocolError;

/// Recursive native-notification backend. The watcher callback never touches
/// protocol state: it only sends normalized events to the process task.
pub struct NotifyBackend {
    events: Receiver<BackendEvent>,
    event_tx: Sender<BackendEvent>,
    overflowed: Arc<AtomicBool>,
    /// A terminal failure that could not enter the bounded event channel;
    /// the rescan flag must never swallow a watcher death.
    failed: Arc<Mutex<Option<BackendEvent>>>,
    watches: HashMap<u64, RecommendedWatcher>,
    next: u64,
}

impl NotifyBackend {
    pub fn new() -> Result<Self, ProtocolError> {
        Self::with_capacity(BackendLimits::default().callback_channel_capacity)
    }

    pub fn with_capacity(capacity: usize) -> Result<Self, ProtocolError> {
        let (tx, events) = mpsc::channel(capacity.max(1));
        Ok(Self {
            events,
            event_tx: tx,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(Mutex::new(None)),
            watches: HashMap::new(),
            next: 1,
        })
    }

    pub async fn next_event(&mut self) -> Option<BackendEvent> {
        if let Some(event) = self.failed.lock().expect("failed slot").take() {
            return Some(event);
        }
        if self.overflowed.swap(false, Ordering::AcqRel) {
            tracing::warn!("native notification channel overflowed; scheduling full rescan");
            return Some(BackendEvent::RescanRequired(PathBuf::new()));
        }
        let event = self.events.recv().await?;
        if self.overflowed.swap(false, Ordering::AcqRel) {
            // A full bounded channel means one or more native events were
            // dropped. The remaining queued event wakes us, but cannot make
            // the loss precise, so report a conservative global rescan.
            tracing::warn!("native notification channel overflowed; scheduling full rescan");
            Some(BackendEvent::RescanRequired(PathBuf::new()))
        } else {
            Some(event)
        }
    }
}

impl Backend for NotifyBackend {
    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let path = existing_ancestor(&request.path).ok_or(ProtocolError::InvalidPath)?;
        let tx = self.event_tx.clone();
        let overflowed = Arc::clone(&self.overflowed);
        let failed = Arc::clone(&self.failed);
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            for normalized in normalize(result) {
                match tx.try_send(normalized) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(event))
                        if matches!(event, BackendEvent::Failed) =>
                    {
                        // A terminal loss stays terminal even when the queue
                        // is full: a rescan flag must not hide watcher death.
                        *failed.lock().expect("failed slot") = Some(event);
                        return;
                    }
                    Err(mpsc::error::TrySendError::Full(_))
                    | Err(mpsc::error::TrySendError::Closed(_)) => {
                        // A dropped overflow/error notification is still
                        // uncertain; ensure the process emits a whole-replica
                        // rescan once it drains the queue rather than
                        // silently losing that signal.
                        overflowed.store(true, Ordering::Release);
                        return;
                    }
                }
            }
        })
        .map_err(|_| ProtocolError::Backend)?;
        let mut watcher = watcher;
        watcher
            .watch(&path, RecursiveMode::Recursive)
            .map_err(|_| ProtocolError::Backend)?;
        let id = self.next;
        self.next = self.next.saturating_add(1);
        self.watches.insert(id, watcher);
        tracing::debug!(watch = %path.display(), "added native recursive watch");

        Ok(BackendWatch(id))
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.watches.remove(&watch.0);
        tracing::debug!(watch = watch.0, "removed native recursive watch");
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.watches.clear();
        Ok(())
    }
}

/// Normalize one native notification into backend events. Recoverable
/// uncertainty — an explicit rescan flag, a pathless event, or an
/// event-source error that may still be transient — becomes a whole-replica
/// rescan. A runtime watcher failure is terminal and fatal: the platform
/// can no longer deliver this watch's events, so continuing would silently
/// miss changes and the helper must exit rather than hot-switch.
fn normalize(result: notify::Result<Event>) -> Vec<BackendEvent> {
    match result {
        Ok(event) if event.need_rescan() || event.paths.is_empty() => {
            vec![BackendEvent::RescanRequired(PathBuf::new())]
        }
        Ok(event) => {
            // A notification can carry both sides of a rename. Emit each
            // path so the common pending coalescer can retain a safe
            // ancestor if needed.
            event.paths.into_iter().map(BackendEvent::Changed).collect()
        }
        Err(error) => match error.kind {
            // The watch is irrecoverably dead (or impossible to service):
            // no further events will arrive for it, so no rescan can
            // restore coverage.
            ErrorKind::WatchNotFound | ErrorKind::MaxFilesWatch | ErrorKind::InvalidConfig(_) => {
                vec![BackendEvent::Failed]
            }
            // Other event-source errors are uncertain but may still be
            // transient; a whole-replica rescan preserves the
            // no-false-negative contract without killing the helper.
            ErrorKind::Generic(_) | ErrorKind::Io(_) | ErrorKind::PathNotFound => {
                vec![BackendEvent::RescanRequired(PathBuf::new())]
            }
        },
    }
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut candidate = path;
    loop {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        candidate = candidate.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_callback_channel_becomes_a_conservative_rescan() {
        let mut backend = NotifyBackend::new().expect("create backend");
        for _ in 0..256 {
            backend
                .event_tx
                .try_send(BackendEvent::Changed(PathBuf::from("changed")))
                .expect("fill bounded channel");
        }
        backend.overflowed.store(true, Ordering::Release);

        assert_eq!(
            backend.next_event().await,
            Some(BackendEvent::RescanRequired(PathBuf::new()))
        );
    }

    #[test]
    fn terminal_watcher_failure_is_not_a_recoverable_rescan() {
        // Irrecoverable watch loss is fatal — the platform cannot deliver
        // this watch's events again, so no rescan can restore coverage.
        for error in [
            notify::Error::watch_not_found(),
            notify::Error::new(ErrorKind::MaxFilesWatch),
        ] {
            assert_eq!(
                normalize(Err(error)),
                vec![BackendEvent::Failed],
                "terminal native failure must stay fatal, not rescan"
            );
        }
        // Uncertain event-source errors stay recoverable: a rescan still
        // preserves the no-false-negative contract.
        for error in [
            notify::Error::generic("transient"),
            notify::Error::path_not_found(),
            notify::Error::io(std::io::Error::other("read")),
        ] {
            assert_eq!(
                normalize(Err(error)),
                vec![BackendEvent::RescanRequired(PathBuf::new())]
            );
        }
    }

    #[tokio::test]
    async fn a_terminal_failure_survives_a_full_callback_channel() {
        let mut backend = NotifyBackend::with_capacity(1).expect("create backend");
        backend
            .event_tx
            .try_send(BackendEvent::Changed(PathBuf::from("queued")))
            .expect("fill bounded channel");
        // Simulate the callback's full-channel path for a terminal event.
        *backend.failed.lock().expect("failed slot") = Some(BackendEvent::Failed);

        assert_eq!(backend.next_event().await, Some(BackendEvent::Failed));
    }

    #[test]
    fn existing_ancestor_handles_files_and_missing_descendants() {
        let root = std::env::temp_dir().join(format!(
            "unison-fsmonitor-existing-ancestor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create root");
        let file = root.join("file");
        std::fs::write(&file, b"file").expect("create file");

        assert_eq!(existing_ancestor(&file), Some(file));
        assert_eq!(
            existing_ancestor(&root.join("missing/child")),
            Some(root.clone())
        );
        std::fs::remove_dir_all(root).expect("remove root");
    }
}
