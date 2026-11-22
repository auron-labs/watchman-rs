use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, nearest_existing_dir,
};
use crate::path_codec::{path_from_bytes, path_to_bytes};
use crate::protocol::{Command, ProtocolError, Response};
use crate::registry::WatchRegistry;

#[derive(Debug)]
struct Replica {
    fspath: PathBuf,
    /// Canonical spelling of `fspath` for matching canonicalized backend
    /// rescan paths.
    fspath_canonical: PathBuf,
    /// The `START` route first, then one per `DIR`/`LINK`.
    routes: Vec<Route>,
    pending: BTreeSet<PathBuf>,
    generation: u64,
}

#[derive(Debug)]
struct Route {
    /// Logical watch registered for this route in the [`WatchRegistry`].
    logical_id: u64,
    /// Existing physical directory actually watched by a backend.
    physical: PathBuf,
    /// The physical path whose descendants correspond to `report`.
    source: PathBuf,
    /// Canonical spelling of `physical`/`source` for matching backend events:
    /// macOS FSEvents reports canonical paths while other backends report the
    /// registered (literal) path, so events are matched against both.
    canonical_physical: PathBuf,
    canonical_source: PathBuf,
    /// Location of `source` in the replica namespace.
    report: PathBuf,
}

impl Route {
    fn new(logical_id: u64, physical: PathBuf, source: PathBuf, report: PathBuf) -> Self {
        Self {
            logical_id,
            canonical_physical: canonical_or_literal(&physical),
            canonical_source: canonical_or_literal(&source),
            physical,
            source,
            report,
        }
    }
}

/// Serial protocol state. Callers invoke [`Monitor::command`] and
/// [`Monitor::event_tagged`] only from the process task that owns stdout.
#[derive(Debug)]
pub struct Monitor<B> {
    backend: B,
    replicas: HashMap<Vec<u8>, Replica>,
    /// The replica charged by `DIR` and `LINK` until `DONE`.
    active_scan: Option<Vec<u8>>,
    waiting: HashSet<Vec<u8>>,
    watches: WatchRegistry,
    next_logical_id: u64,
    limits: BackendLimits,
}

impl<B: Backend> Monitor<B> {
    pub fn new(backend: B) -> Self {
        Self::with_limits(backend, BackendLimits::default())
    }

    pub fn with_limits(backend: B, limits: BackendLimits) -> Self {
        Self {
            backend,
            replicas: HashMap::new(),
            active_scan: None,
            waiting: HashSet::new(),
            watches: WatchRegistry::default(),
            next_logical_id: 1,
            limits,
        }
    }

    /// Handle one command. All non-WAIT commands cancel registered waiters
    /// before changing state, as required by Unison's protocol.
    pub async fn command(&mut self, command: Command) -> Result<Vec<Response>, ProtocolError> {
        if !matches!(command, Command::Wait(_)) {
            self.waiting.clear();
        }
        match command {
            Command::Version => Ok(vec![Response::Version(1)]),
            Command::Debug => {
                crate::logging::enable_debug();
                tracing::debug!("debug logging enabled by protocol command");
                Ok(Vec::new())
            }
            Command::Start {
                replica,
                fspath,
                path,
            } => self.start(replica, fspath, path).await,
            Command::Dir(path) => self.add_path(path, false).await,
            Command::Link(path) => self.add_path(path, true).await,
            Command::Done => {
                self.active_scan = None;
                Ok(Vec::new())
            }
            Command::Wait(replica) => {
                let replica_state = self
                    .replicas
                    .get(&replica)
                    .ok_or(ProtocolError::InvalidState)?;
                if replica_state.pending.is_empty() {
                    self.waiting.insert(replica);
                    Ok(Vec::new())
                } else {
                    Ok(vec![Response::Changes(replica)])
                }
            }
            Command::Changes(replica) => self.drain(&replica),
            Command::Reset(replica) => {
                self.reset(&replica).await?;
                Ok(Vec::new())
            }
        }
    }

    /// The next event from the backend. The process task polls this alongside
    /// stdin and passes each event to [`Monitor::event_tagged`].
    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        self.backend.next_event().await
    }

    /// Route an event tagged with the physical watch that produced it. Late
    /// events from a watch that has already been removed are dropped, whatever
    /// their kind, rather than allowed to dirty a replica's newer generation.
    /// For a shared watch that outlives an owner, the delivery is rejected
    /// only for owners that (re)joined after the event was produced.
    ///
    /// A terminal backend failure that is not stale is returned as
    /// [`ProtocolError::Backend`]: the helper cannot keep its promise to
    /// report every change.
    pub fn event_tagged(
        &mut self,
        tagged: TaggedBackendEvent,
    ) -> Result<Vec<Response>, ProtocolError> {
        let TaggedBackendEvent {
            watch,
            generation,
            event,
        } = tagged;
        if self.is_stale(watch) {
            tracing::debug!(?watch, "dropping late event from a removed watch");
            return Ok(Vec::new());
        }
        match event {
            BackendEvent::Changed(path) => self.route_changed(watch, generation, &path),
            BackendEvent::RescanRequired(path) => self.route_rescan(watch, generation, &path),
            BackendEvent::Failed => return Err(ProtocolError::Backend),
        }
        Ok(self.notify_waiters())
    }

    fn is_stale(&self, watch: Option<BackendWatch>) -> bool {
        watch.is_some_and(|watch| !self.watches.is_live(watch))
    }

    fn route_changed(&mut self, watch: Option<BackendWatch>, generation: u64, path: &Path) {
        let max_pending_paths = self.limits.max_pending_paths;
        for replica in self.replicas.values_mut() {
            for route in &replica.routes {
                if watch.is_some() && stale_link(&self.watches, route.logical_id, generation) {
                    // Queued before this owner (re)joined: a new replica
                    // generation must not be dirtied by the previous
                    // incarnation's shared-watch event.
                    continue;
                }
                let relative = path
                    .strip_prefix(&route.source)
                    .or_else(|_| path.strip_prefix(&route.canonical_source));
                if let Ok(relative) = relative {
                    let mapped = if relative.as_os_str().is_empty() {
                        route.report.clone()
                    } else {
                        route.report.join(relative)
                    };
                    queue_path(&mut replica.pending, mapped, max_pending_paths);
                } else if route.source != route.physical
                    && (path.starts_with(&route.physical)
                        || path.starts_with(&route.canonical_physical))
                {
                    // A followed link may be a file, so its backend watch is
                    // its parent. Events for that parent are conservatively
                    // attributed to the link instead of escaping its logical
                    // replica namespace.
                    queue_path(
                        &mut replica.pending,
                        route.report.clone(),
                        max_pending_paths,
                    );
                }
            }
        }
    }

    /// An empty `path` rescans every replica; otherwise only replicas whose
    /// root overlaps it, in either direction and in either spelling.
    fn route_rescan(&mut self, watch: Option<BackendWatch>, generation: u64, path: &Path) {
        let max_pending_paths = self.limits.max_pending_paths;
        for replica in self.replicas.values_mut() {
            if stale_replica(&self.watches, replica, watch, generation) {
                continue;
            }
            if path.as_os_str().is_empty()
                || path.starts_with(&replica.fspath)
                || replica.fspath.starts_with(path)
                || path.starts_with(&replica.fspath_canonical)
                || replica.fspath_canonical.starts_with(path)
            {
                queue_path(&mut replica.pending, PathBuf::new(), max_pending_paths);
            }
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.backend.shutdown().await
    }

    async fn start(
        &mut self,
        replica: Vec<u8>,
        fspath: Vec<u8>,
        path: Vec<u8>,
    ) -> Result<Vec<Response>, ProtocolError> {
        let fspath = path_from_bytes(fspath)?;
        if !fspath.is_absolute() {
            return Err(ProtocolError::InvalidPath);
        }
        let relative = relative_path(&path_from_bytes(path)?)?;
        let scan_base = fspath.join(&relative);
        let physical = watch_ancestor(&scan_base)?;
        if physical.strip_prefix(&fspath).is_err() {
            return Err(ProtocolError::InvalidPath);
        }
        self.active_scan = Some(replica.clone());
        let generation = self
            .replicas
            .get(&replica)
            .map_or(1, |existing| existing.generation.saturating_add(1));
        if let Some(stale) = self.replicas.remove(&replica) {
            let stale_ids = stale.routes.iter().map(|route| route.logical_id);
            self.watches
                .remove_many(&mut self.backend, stale_ids)
                .await?;
        }
        let logical_id = self.allocate_logical_id();
        self.watches
            .add(&mut self.backend, logical_id, generation, physical.clone())
            .await?;
        tracing::debug!(replica = ?replica, watch = %physical.display(), "added replica watch");
        // Watches stay on the literal path, but events are also matched
        // against canonical spellings: macOS FSEvents reports canonical paths,
        // so a replica root under a symlink (e.g. TMPDIR under /var) would
        // otherwise drop every event.
        self.replicas.insert(
            replica,
            Replica {
                fspath_canonical: canonical_or_literal(&fspath),
                fspath,
                routes: vec![Route::new(logical_id, physical, scan_base, relative)],
                pending: BTreeSet::new(),
                generation,
            },
        );
        Ok(vec![Response::Ok])
    }

    async fn add_path(
        &mut self,
        path: Vec<u8>,
        follow_link: bool,
    ) -> Result<Vec<Response>, ProtocolError> {
        let replica_id = self
            .active_scan
            .clone()
            .ok_or(ProtocolError::InvalidState)?;
        let relative = relative_path(&path_from_bytes(path)?)?;
        let current = self
            .replicas
            .get(&replica_id)
            .ok_or(ProtocolError::InvalidState)?;
        let start = &current.routes[0];
        let requested = start.source.join(&relative);
        let report = start.report.join(&relative);
        let generation = current.generation;
        let source = if follow_link {
            std::fs::canonicalize(&requested).map_err(|_| ProtocolError::InvalidPath)?
        } else {
            requested
        };
        // `source` is the requested (or link-resolved) path so events outside
        // it are filtered, while `physical` retains the watched ancestor for
        // conservative reports.
        let physical = watch_ancestor(&source)?;
        let logical_id = self.allocate_logical_id();
        self.watches
            .add(&mut self.backend, logical_id, generation, physical.clone())
            .await?;
        #[expect(
            clippy::expect_used,
            reason = "the active scan's replica was checked above"
        )]
        self.replicas
            .get_mut(&replica_id)
            .expect("active scan has a replica")
            .routes
            .push(Route::new(logical_id, physical, source, report));
        Ok(vec![Response::Ok])
    }

    fn drain(&mut self, replica: &[u8]) -> Result<Vec<Response>, ProtocolError> {
        let state = self
            .replicas
            .get_mut(replica)
            .ok_or(ProtocolError::InvalidState)?;
        let pending = std::mem::take(&mut state.pending);
        let mut responses = pending
            .into_iter()
            .map(|path| path_to_bytes(&path).map(Response::Recursive))
            .collect::<Result<Vec<_>, _>>()?;
        responses.push(Response::Done);
        Ok(responses)
    }

    async fn reset(&mut self, replica: &[u8]) -> Result<(), ProtocolError> {
        self.waiting.remove(replica);
        if self.active_scan.as_deref() == Some(replica) {
            self.active_scan = None;
        }
        if let Some(state) = self.replicas.remove(replica) {
            let ids = state.routes.iter().map(|route| route.logical_id);
            self.watches.remove_many(&mut self.backend, ids).await?;
            tracing::debug!(replica = ?replica, "removed replica watches");
        }
        Ok(())
    }

    fn notify_waiters(&mut self) -> Vec<Response> {
        let dirty: Vec<Vec<u8>> = self
            .waiting
            .iter()
            .filter(|replica| {
                self.replicas
                    .get(*replica)
                    .is_some_and(|state| !state.pending.is_empty())
            })
            .cloned()
            .collect();
        if dirty.is_empty() {
            return Vec::new();
        }
        self.waiting.clear();
        dirty.into_iter().map(Response::Changes).collect()
    }

    fn allocate_logical_id(&mut self) -> u64 {
        let id = self.next_logical_id;
        self.next_logical_id = self.next_logical_id.saturating_add(1);
        id
    }
}

fn canonical_or_literal(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn relative_path(path: &Path) -> Result<PathBuf, ProtocolError> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(component) => normalized.push(component),
            _ => return Err(ProtocolError::InvalidPath),
        }
    }
    Ok(normalized)
}

/// Choose the existing directory passed to a recursive backend. A directory
/// is watched directly; files and missing paths are covered by their nearest
/// existing ancestor. The route preserves the logical path independently.
fn watch_ancestor(path: &Path) -> Result<PathBuf, ProtocolError> {
    nearest_existing_dir(path)
        .map(Path::to_path_buf)
        .ok_or(ProtocolError::InvalidPath)
}

/// Whether an event carrying `generation` was produced before this owner
/// joined its physical watch, making it stale for that owner. The check is
/// against the owner's own membership, not the tag's handle: a fallback
/// route on another watch must not accept an event its owner never
/// witnessed as a member.
fn stale_link(watches: &WatchRegistry, logical_id: u64, generation: u64) -> bool {
    watches
        .joined_after(logical_id)
        .is_some_and(|joined_after| generation < joined_after)
}

/// Whether every owner link this replica's current incarnation holds was
/// created after the event was produced. A replica with a live link — one
/// that predates the event — treats it as meaningful, preserving the
/// conservative path-based fallback.
fn stale_replica(
    watches: &WatchRegistry,
    replica: &Replica,
    watch: Option<BackendWatch>,
    generation: u64,
) -> bool {
    if watch.is_none() {
        return false;
    }
    let mut linked = false;
    for joined_after in replica
        .routes
        .iter()
        .filter_map(|route| watches.joined_after(route.logical_id))
    {
        if generation >= joined_after {
            // A live link makes the event meaningful for this replica.
            return false;
        }
        linked = true;
    }
    linked
}

fn queue_path(pending: &mut BTreeSet<PathBuf>, path: PathBuf, max_pending_paths: usize) {
    if pending.iter().any(|ancestor| path.starts_with(ancestor)) {
        return;
    }
    pending.retain(|descendant| !descendant.starts_with(&path));
    if pending.len() >= max_pending_paths {
        pending.clear();
        pending.insert(PathBuf::new());
        return;
    }
    pending.insert(path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_backend::{FakeBackend, Operation};
    use crate::path_codec::path_to_bytes;

    fn encoded(path: &Path) -> Vec<u8> {
        path_to_bytes(path).expect("encode path")
    }

    async fn start_at(
        monitor: &mut Monitor<FakeBackend>,
        replica: &[u8],
        root: &Path,
        path: &[u8],
    ) -> Result<Vec<Response>, ProtocolError> {
        monitor
            .command(Command::Start {
                replica: replica.to_vec(),
                fspath: encoded(root),
                path: path.to_vec(),
            })
            .await
    }

    /// Start `replica` at the repository directory, which always exists.
    async fn start(monitor: &mut Monitor<FakeBackend>, replica: &[u8]) -> PathBuf {
        let root = std::env::current_dir().expect("current directory");
        assert_eq!(
            start_at(monitor, replica, &root, b"").await.unwrap(),
            vec![Response::Ok]
        );
        root
    }

    async fn changes(monitor: &mut Monitor<FakeBackend>, replica: &[u8]) -> Vec<Response> {
        monitor
            .command(Command::Changes(replica.to_vec()))
            .await
            .unwrap()
    }

    async fn command(monitor: &mut Monitor<FakeBackend>, command: Command) {
        monitor.command(command).await.unwrap();
    }

    /// Deliver an untagged backend event, as a backend-global signal.
    fn inject(monitor: &mut Monitor<FakeBackend>, event: BackendEvent) -> Vec<Response> {
        monitor
            .event_tagged(TaggedBackendEvent {
                watch: None,
                generation: u64::MAX,
                event,
            })
            .expect("routable event")
    }

    /// Deliver the oldest event queued on the fake backend.
    async fn deliver_next(monitor: &mut Monitor<FakeBackend>) -> Vec<Response> {
        let tagged = monitor.next_event().await.expect("queued event");
        monitor.event_tagged(tagged).expect("routable event")
    }

    fn last_watch(monitor: &Monitor<FakeBackend>) -> BackendWatch {
        match monitor.backend.operations().last() {
            Some(Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn wait_and_drain_are_atomic_and_coalesce_paths() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        assert_eq!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap(),
            [] as [Response; 0]
        );
        assert_eq!(
            inject(&mut monitor, BackendEvent::Changed(root.join("a/b"))),
            vec![Response::Changes(b"one".to_vec())]
        );
        inject(&mut monitor, BackendEvent::Changed(root.join("a")));
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"a".to_vec()), Response::Done]
        );
    }

    #[tokio::test]
    async fn scan_context_switches_to_latest_start_and_done_is_idempotent() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        command(&mut monitor, Command::Done).await;
        command(&mut monitor, Command::Done).await;
        assert_eq!(
            monitor.command(Command::Dir(b"x".to_vec())).await,
            Err(ProtocolError::InvalidState)
        );
        // A new START replaces the stale scan context: this DIR charges
        // replica "two", not "one".
        start(&mut monitor, b"two").await;
        assert_eq!(
            monitor.command(Command::Dir(b"x".to_vec())).await.unwrap(),
            vec![Response::Ok]
        );
        assert_eq!(monitor.replicas[b"two".as_slice()].routes.len(), 2);
        assert_eq!(monitor.replicas[b"one".as_slice()].routes.len(), 1);
    }

    #[tokio::test]
    async fn wait_on_a_dirty_replica_notifies_immediately() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        inject(&mut monitor, BackendEvent::Changed(root.join("dirty")));
        assert_eq!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Changes(b"one".to_vec())]
        );
        // Draining clears pending, so a later WAIT parks until the next event.
        changes(&mut monitor, b"one").await;
        assert_eq!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap(),
            [] as [Response; 0]
        );
    }

    #[tokio::test]
    async fn events_after_a_drain_enter_the_replacement_pending_set() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        inject(&mut monitor, BackendEvent::Changed(root.join("first")));
        changes(&mut monitor, b"one").await;
        inject(&mut monitor, BackendEvent::Changed(root.join("second")));
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"second".to_vec()), Response::Done]
        );
    }

    #[tokio::test]
    async fn reset_is_idempotent_and_shared_watches_outlive_one_owner() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        assert_eq!(monitor.backend.open_watches(), 1);
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        assert_eq!(monitor.backend.open_watches(), 1);
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        command(&mut monitor, Command::Reset(b"two".to_vec())).await;
        assert_eq!(
            monitor.backend.operations(),
            &[
                Operation::Watch(
                    crate::backend::WatchRequest {
                        logical_id: 1,
                        generation: 1,
                        path: std::env::current_dir().expect("current directory"),
                    },
                    BackendWatch(1),
                ),
                Operation::Unwatch(BackendWatch(1))
            ]
        );
    }

    #[tokio::test]
    async fn late_events_from_a_removed_watch_are_rejected() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        let dead = last_watch(&monitor);
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        // Re-START the same replica: the generation advances and the fresh
        // physical watch gets a new handle.
        start(&mut monitor, b"one").await;
        let live = last_watch(&monitor);
        assert_eq!(
            monitor
                .event_tagged(TaggedBackendEvent {
                    watch: Some(dead),
                    generation: 1,
                    event: BackendEvent::Changed(root.join("stale")),
                })
                .unwrap(),
            [] as [Response; 0]
        );
        assert_eq!(changes(&mut monitor, b"one").await, vec![Response::Done]);
        // The live watch's events still route to the new generation.
        monitor
            .backend
            .emit_for(live, BackendEvent::Changed(root.join("live")));
        deliver_next(&mut monitor).await;
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"live".to_vec()), Response::Done]
        );
    }

    /// Shared physical watch: an event queued before replica "one" resets and
    /// re-STARTs must still reach surviving owner "two" while being rejected
    /// for the restarted generation, never dirtying it.
    #[tokio::test]
    async fn shared_watch_rejects_stale_events_for_one_owner_only() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        let shared = last_watch(&monitor);
        // Queue the event before "one" resets: it predates the new generation.
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("queued")));
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        start(&mut monitor, b"one").await;
        assert_eq!(monitor.backend.open_watches(), 1);
        deliver_next(&mut monitor).await;
        assert_eq!(changes(&mut monitor, b"one").await, vec![Response::Done]);
        assert_eq!(
            changes(&mut monitor, b"two").await,
            vec![Response::Recursive(b"queued".to_vec()), Response::Done]
        );
        // Events produced after the rejoin still reach the new generation.
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("fresh")));
        deliver_next(&mut monitor).await;
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"fresh".to_vec()), Response::Done]
        );
    }

    /// The queued event is stale for the restarted replica as a whole, not
    /// only for the shared link it arrived on: a fallback route registered
    /// after the reset must not accept it either, while surviving owner
    /// "two" still receives it.
    #[tokio::test]
    async fn shared_watch_rejects_stale_events_on_fallback_routes() {
        let base = tempfile::tempdir().expect("create temporary root");
        let root = base.path().join("root");
        std::fs::create_dir_all(root.join("sub")).expect("create root and sub");

        let mut monitor = Monitor::new(FakeBackend::default());
        for replica in [b"one", b"two"] {
            start_at(&mut monitor, replica, &root, b"")
                .await
                .expect("start replica on shared root");
        }
        assert_eq!(monitor.backend.open_watches(), 1);
        let shared = last_watch(&monitor);
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("sub/queued.txt")));
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        start_at(&mut monitor, b"one", &root, b"")
            .await
            .expect("restart replica");
        // The new incarnation registers a fallback route on its own physical
        // watch, created after the queued event's generation.
        command(&mut monitor, Command::Dir(b"sub".to_vec())).await;
        assert_eq!(monitor.backend.open_watches(), 2);

        deliver_next(&mut monitor).await;
        assert_eq!(changes(&mut monitor, b"one").await, vec![Response::Done]);
        assert_eq!(
            changes(&mut monitor, b"two").await,
            vec![
                Response::Recursive(b"sub/queued.txt".to_vec()),
                Response::Done
            ]
        );
    }

    /// A terminal failure queued on a watch whose last owner is reset before
    /// the failure is consumed is a late event: dropped per tag instead of
    /// ending the helper as a backend-global failure would.
    #[tokio::test]
    async fn queued_failure_from_a_removed_watch_is_dropped() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        let handle = last_watch(&monitor);
        monitor.backend.emit_for(handle, BackendEvent::Failed);
        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        assert_eq!(deliver_next(&mut monitor).await, [] as [Response; 0]);
        start(&mut monitor, b"one").await;
        assert_eq!(changes(&mut monitor, b"one").await, vec![Response::Done]);
    }

    #[tokio::test]
    async fn a_terminal_failure_from_a_live_or_unattributed_watch_is_fatal() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        for watch in [Some(last_watch(&monitor)), None] {
            assert_eq!(
                monitor.event_tagged(TaggedBackendEvent {
                    watch,
                    generation: u64::MAX,
                    event: BackendEvent::Failed,
                }),
                Err(ProtocolError::Backend)
            );
        }
    }

    #[tokio::test]
    async fn non_wait_commands_cancel_waiters_and_rescan_is_conservative() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        command(&mut monitor, Command::Wait(b"one".to_vec())).await;
        command(&mut monitor, Command::Done).await;
        assert_eq!(
            inject(&mut monitor, BackendEvent::RescanRequired(PathBuf::new())),
            [] as [Response; 0]
        );
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(Vec::new()), Response::Done]
        );
    }

    #[tokio::test]
    async fn global_rescan_notifies_every_waiting_replica() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        command(&mut monitor, Command::Wait(b"one".to_vec())).await;
        command(&mut monitor, Command::Wait(b"two".to_vec())).await;
        let mut notifications = inject(&mut monitor, BackendEvent::RescanRequired(PathBuf::new()));
        notifications.sort_by_key(Response::encode);
        assert_eq!(
            notifications,
            vec![
                Response::Changes(b"one".to_vec()),
                Response::Changes(b"two".to_vec())
            ]
        );
    }

    #[tokio::test]
    async fn exceeding_the_pending_path_limit_collapses_changes_to_root() {
        let limits = BackendLimits {
            max_pending_paths: 2,
            ..BackendLimits::default()
        };
        let mut monitor = Monitor::with_limits(FakeBackend::default(), limits);
        let root = start(&mut monitor, b"one").await;
        for name in ["a", "b", "c"] {
            inject(&mut monitor, BackendEvent::Changed(root.join(name)));
        }
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(Vec::new()), Response::Done]
        );
    }

    #[tokio::test]
    async fn missing_start_paths_filter_events_to_the_requested_path() {
        let base = tempfile::tempdir().expect("create temporary root");
        let base = base.path();

        let mut monitor = Monitor::new(FakeBackend::default());
        start_at(&mut monitor, b"one", base, b"sub")
            .await
            .expect("start replica");

        // Events inside the missing subtree map back into replica space.
        inject(&mut monitor, BackendEvent::Changed(base.join("sub/deep")));
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"sub/deep".to_vec()), Response::Done]
        );
        // Events under the watched ancestor but outside the requested subtree
        // conservatively rescan the requested item instead of reporting
        // unrelated sibling paths.
        inject(&mut monitor, BackendEvent::Changed(base.join("elsewhere")));
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"sub".to_vec()), Response::Done]
        );
    }

    #[tokio::test]
    async fn file_watches_report_ancestor_events_conservatively_and_dotdot_is_rejected() {
        let base = tempfile::tempdir().expect("create temporary root");
        let base = base.path();
        std::fs::write(base.join("watched"), b"file").expect("create watched file");

        let mut monitor = Monitor::new(FakeBackend::default());
        start_at(&mut monitor, b"one", base, b"watched")
            .await
            .expect("start replica");
        // The file's own event reports the file; a sibling event under the
        // watched parent conservatively reports the file rather than the
        // sibling.
        inject(&mut monitor, BackendEvent::Changed(base.join("watched")));
        inject(&mut monitor, BackendEvent::Changed(base.join("unrelated")));
        assert_eq!(
            changes(&mut monitor, b"one").await,
            vec![Response::Recursive(b"watched".to_vec()), Response::Done]
        );

        for command in [
            Command::Dir(b"../escape".to_vec()),
            Command::Link(b"../escape".to_vec()),
            Command::Dir(b"a/../../escape".to_vec()),
        ] {
            assert_eq!(
                monitor.command(command).await,
                Err(ProtocolError::InvalidPath)
            );
        }
        assert_eq!(
            start_at(&mut monitor, b"two", base, b"../escape").await,
            Err(ProtocolError::InvalidPath)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_link_target_routes_per_owner_and_outlives_one_owner() {
        use std::os::unix::fs::symlink;

        let base = tempfile::tempdir().expect("create temporary root");
        let root = base.path().join("root");
        let target = base.path().join("target");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::create_dir_all(&target).expect("create target");
        symlink(&target, root.join("one")).expect("create first link");
        symlink(&target, root.join("two")).expect("create second link");
        // A followed link is watched at its canonical target, so backend
        // events arrive under the canonical path even when TMPDIR is a
        // symlinked spelling such as macOS's /var -> /private/var.
        let canonical = std::fs::canonicalize(&target).expect("resolve target");

        let mut monitor = Monitor::new(FakeBackend::default());
        for (replica, link) in [(b"one", "one"), (b"two", "two")] {
            start_at(&mut monitor, replica, &root, b"")
                .await
                .expect("start replica");
            assert_eq!(
                monitor
                    .command(Command::Link(link.as_bytes().to_vec()))
                    .await
                    .unwrap(),
                vec![Response::Ok]
            );
        }
        // Root plus one shared followed-link target.
        assert_eq!(monitor.backend.open_watches(), 2);

        inject(
            &mut monitor,
            BackendEvent::Changed(canonical.join("changed")),
        );
        for (replica, link) in [(b"one", "one"), (b"two", "two")] {
            assert_eq!(
                changes(&mut monitor, replica).await,
                vec![
                    Response::Recursive(format!("{link}/changed").into_bytes()),
                    Response::Done
                ]
            );
        }

        command(&mut monitor, Command::Reset(b"one".to_vec())).await;
        assert_eq!(monitor.backend.open_watches(), 2);
        command(&mut monitor, Command::Reset(b"two".to_vec())).await;
        assert_eq!(monitor.backend.open_watches(), 0);
    }
}
