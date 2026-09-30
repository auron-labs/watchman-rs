use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest,
};
use crate::protocol::ProtocolError;

/// Recursive native-notification backend. The watcher callback never touches
/// protocol state: it only sends normalized events to the process task.
pub struct NotifyBackend {
    events: Receiver<TaggedBackendEvent>,
    event_tx: Sender<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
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
            generation: Arc::new(AtomicU64::new(1)),
            watches: HashMap::new(),
            next: 1,
        })
    }

    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        if self.overflowed.swap(false, Ordering::AcqRel) {
            tracing::warn!("native notification channel overflowed; scheduling full rescan");
            return Some(self.rescan());
        }
        let event = self.events.recv().await?;
        if self.overflowed.swap(false, Ordering::AcqRel) {
            // A full bounded channel means one or more native events were
            // dropped. The remaining queued event wakes us, but cannot make
            // the loss precise, so report a conservative global rescan.
            tracing::warn!("native notification channel overflowed; scheduling full rescan");
            Some(self.rescan())
        } else {
            Some(event)
        }
    }

    fn rescan(&self) -> TaggedBackendEvent {
        TaggedBackendEvent {
            watch: None,
            generation: self.generation.fetch_add(1, Ordering::AcqRel),
            event: BackendEvent::RescanRequired(PathBuf::new()),
        }
    }
}

impl Backend for NotifyBackend {
    fn event_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let path = existing_ancestor(&request.path).ok_or(ProtocolError::InvalidPath)?;
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let tag = BackendWatch(id);
        let tx = self.event_tx.clone();
        let overflowed = Arc::clone(&self.overflowed);
        let generation = Arc::clone(&self.generation);
        let tag_event = move |event| TaggedBackendEvent {
            watch: Some(tag),
            generation: generation.fetch_add(1, Ordering::AcqRel),
            event,
        };
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let normalized = match result {
                Ok(event) if event.need_rescan() || event.paths.is_empty() => {
                    BackendEvent::RescanRequired(PathBuf::new())
                }
                Ok(event) => {
                    // A notification can carry both sides of a rename. Emit
                    // each path so the common pending coalescer can retain a
                    // safe ancestor if needed.
                    for path in event.paths {
                        if tx.try_send(tag_event(BackendEvent::Changed(path))).is_err() {
                            overflowed.store(true, Ordering::Release);
                            return;
                        }
                    }
                    return;
                }
                // Notify does not always distinguish an event-source error
                // from an overflow. Both are uncertain, and a whole-replica
                // rescan preserves the helper's no-false-negative contract.
                Err(_) => BackendEvent::RescanRequired(PathBuf::new()),
            };
            if tx.try_send(tag_event(normalized)).is_err() {
                // A dropped overflow/error notification is still uncertain;
                // ensure the process emits a whole-replica rescan once it
                // drains the queue rather than silently losing that signal.
                overflowed.store(true, Ordering::Release);
            }
        })
        .map_err(|_| ProtocolError::Backend)?;
        let mut watcher = watcher;
        watcher
            .watch(&path, RecursiveMode::Recursive)
            .map_err(|_| ProtocolError::Backend)?;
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
                .try_send(TaggedBackendEvent {
                    watch: None,
                    generation: backend.generation.fetch_add(1, Ordering::AcqRel),
                    event: BackendEvent::Changed(PathBuf::from("changed")),
                })
                .expect("fill bounded channel");
        }
        backend.overflowed.store(true, Ordering::Release);

        assert_eq!(
            backend.next_event().await.map(|tagged| tagged.event),
            Some(BackendEvent::RescanRequired(PathBuf::new()))
        );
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
