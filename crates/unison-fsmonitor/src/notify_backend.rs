use std::path::{Path, PathBuf};

use notify::event::{AccessKind, AccessMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::backend::{
    Backend, BackendEvent, BackendWatch, TaggedBackendEvent, backend_error, nearest_existing_dir,
};
use crate::event_queue::WatchSet;
use crate::protocol::ProtocolError;

/// Recursive native-notification backend.
pub struct NotifyBackend {
    watches: WatchSet<RecommendedWatcher>,
}

impl Default for NotifyBackend {
    fn default() -> Self {
        Self {
            watches: WatchSet::new(),
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "Backend trait methods are async; this backend completes synchronously"
)]
impl Backend for NotifyBackend {
    fn event_generation(&self) -> u64 {
        self.watches.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        self.watches.next().await
    }

    async fn watch(&mut self, path: PathBuf) -> Result<BackendWatch, ProtocolError> {
        // The directory can vanish after the monitor resolved it.
        let path = nearest_existing_dir(&path)
            .ok_or(ProtocolError::InvalidPath)?
            .to_path_buf();
        let tag = self.watches.allocate();
        let sink = self.watches.sink();
        let rescan_root = path.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            for event in normalize(result, &rescan_root) {
                if !sink.send(Some(tag), event) {
                    return;
                }
            }
        })
        .map_err(backend_error("create native watcher"))?;
        watcher
            .watch(&path, RecursiveMode::Recursive)
            .map_err(backend_error("add native recursive watch"))?;
        self.watches.insert(tag, watcher);
        tracing::debug!(watch = %path.display(), "added native recursive watch");
        Ok(tag)
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.watches.remove(watch);
        tracing::debug!(watch = watch.0, "removed native recursive watch");
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.watches.take_all();
        Ok(())
    }
}

/// Opening or reading a file is not a change: Unison's own scan opens every
/// file it hashes, so reporting those accesses would make it scan again. Only
/// closing a file opened for writing counts.
///
/// Explicit overflow remains recoverable. A callback error cannot guarantee
/// continued coverage, so it is fatal rather than an attempted rescan.
/// Rescans carry the watched path so the monitor scopes them to the owning
/// replica instead of rescanning every replica on one watch's signal.
fn normalize(result: notify::Result<Event>, rescan_root: &Path) -> Vec<BackendEvent> {
    match result {
        Ok(Event {
            kind: EventKind::Access(access),
            ..
        }) if access != AccessKind::Close(AccessMode::Write) => Vec::new(),
        Ok(event) if event.need_rescan() || event.paths.is_empty() => {
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        }
        Ok(event) => event.paths.into_iter().map(BackendEvent::Changed).collect(),
        Err(error) => {
            tracing::warn!(%error, "native watcher reported a failure");
            vec![BackendEvent::Failed]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_watcher_failure_is_not_a_recoverable_rescan() {
        assert_eq!(
            normalize(
                Err(notify::Error::generic("runtime error")),
                Path::new("/watched")
            ),
            vec![BackendEvent::Failed]
        );
    }

    #[test]
    fn only_closing_a_written_file_counts_as_an_access_change() {
        let access = |kind| {
            normalize(
                Ok(Event::new(EventKind::Access(kind)).add_path("/watched/file".into())),
                Path::new("/watched"),
            )
        };
        for read in [
            AccessKind::Open(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Read,
        ] {
            assert_eq!(access(read), Vec::new(), "{read:?}");
        }
        assert_eq!(
            access(AccessKind::Close(AccessMode::Write)),
            vec![BackendEvent::Changed("/watched/file".into())]
        );
    }

    #[test]
    fn an_event_without_paths_rescans_the_watched_root() {
        let rescan_root = Path::new("/watched");
        assert_eq!(
            normalize(Ok(Event::default()), rescan_root),
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        );
    }

    #[tokio::test]
    async fn a_start_directory_that_vanished_watches_its_nearest_existing_ancestor() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let mut backend = NotifyBackend::default();
        backend
            .watch(dir.path().join("gone/deeper"))
            .await
            .expect("watch falls back to the existing ancestor");
    }
}
