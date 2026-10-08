use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest,
    queue_event,
};
use crate::protocol::ProtocolError;

/// Recursive native-notification backend. The watcher callback never touches
/// protocol state: it only sends normalized events to the process task.
pub struct NotifyBackend {
    events: Receiver<TaggedBackendEvent>,
    event_tx: Sender<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    failed: Arc<Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>>,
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
            failed: Arc::new(Mutex::new(HashMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
            watches: HashMap::new(),
            next: 1,
        })
    }

    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        let failure = {
            let mut failed = self.failed.lock().expect("failed slot");
            let watch = failed.keys().next().copied();
            watch.and_then(|watch| failed.remove(&watch))
        };
        if failure.is_some() {
            return failure;
        }
        if self.overflowed.swap(false, Ordering::AcqRel) {
            tracing::warn!("native notification channel overflowed; scheduling full rescan");
            return Some(self.rescan());
        }
        let event = self.events.recv().await?;
        if !matches!(event.event, BackendEvent::Failed)
            && self.overflowed.swap(false, Ordering::AcqRel)
        {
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
        let failed = Arc::clone(&self.failed);
        let rescan_root = path.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            for event in normalize(result, &rescan_root) {
                if !queue_event(&tx, &overflowed, &failed, &generation, Some(tag), event) {
                    return;
                }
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

/// Explicit overflow remains recoverable. A callback error cannot guarantee
/// continued coverage, so it is fatal rather than an attempted rescan.
/// Rescans carry the watched path so the monitor scopes them to the owning
/// replica instead of rescanning every replica on one watch's signal.
fn normalize(result: notify::Result<Event>, rescan_root: &Path) -> Vec<BackendEvent> {
    match result {
        Ok(event) if event.need_rescan() || event.paths.is_empty() => {
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        }
        Ok(event) => event.paths.into_iter().map(BackendEvent::Changed).collect(),
        Err(_) => vec![BackendEvent::Failed],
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
    fn terminal_watcher_failure_is_not_a_recoverable_rescan() {
        let rescan_root = Path::new("/watched");
        for error in [
            notify::Error::watch_not_found(),
            notify::Error::new(notify::ErrorKind::MaxFilesWatch),
            notify::Error::generic("runtime error"),
            notify::Error::path_not_found(),
            notify::Error::io(std::io::Error::other("read")),
        ] {
            assert_eq!(
                normalize(Err(error), rescan_root),
                vec![BackendEvent::Failed]
            );
        }
        assert_eq!(
            normalize(Ok(Event::default()), rescan_root),
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        );
    }

    #[tokio::test]
    async fn terminal_failures_keep_each_watch_tag_when_the_callback_channel_is_full() {
        let mut backend = NotifyBackend::with_capacity(1).expect("create backend");
        for (watch, event) in [
            (None, BackendEvent::Changed("queued".into())),
            (Some(BackendWatch(1)), BackendEvent::Failed),
            (Some(BackendWatch(2)), BackendEvent::Failed),
        ] {
            assert!(queue_event(
                &backend.event_tx,
                &backend.overflowed,
                &backend.failed,
                &backend.generation,
                watch,
                event,
            ));
        }
        let first = backend.next_event().await.expect("first failure");
        let second = backend.next_event().await.expect("second failure");
        assert_eq!(first.event, BackendEvent::Failed);
        assert_eq!(second.event, BackendEvent::Failed);
        let watches = std::collections::HashSet::from([first.watch, second.watch]);
        assert_eq!(
            watches,
            std::collections::HashSet::from([Some(BackendWatch(1)), Some(BackendWatch(2)),])
        );
    }

    #[tokio::test]
    async fn queued_terminal_failure_survives_overflow_while_waiting_for_an_event() {
        let mut backend = NotifyBackend::with_capacity(1).expect("create backend");
        let tx = backend.event_tx.clone();
        let overflowed = Arc::clone(&backend.overflowed);
        tokio::spawn(async move {
            // Let next_event begin waiting before producing the failure.
            tokio::task::yield_now().await;
            tx.try_send(TaggedBackendEvent {
                watch: Some(BackendWatch(1)),
                generation: 1,
                event: BackendEvent::Failed,
            })
            .expect("queue failure");
            overflowed.store(true, Ordering::Release);
        });
        let event = backend.next_event().await.expect("terminal failure");
        assert_eq!(event.event, BackendEvent::Failed);
        assert_eq!(event.watch, Some(BackendWatch(1)));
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
