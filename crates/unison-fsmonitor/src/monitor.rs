use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::backend::{Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent};
use crate::path_codec::path_from_bytes;
use crate::protocol::{Command, ProtocolError, Response};
use crate::registry::WatchRegistry;

#[derive(Debug)]
struct Replica {
    fspath: PathBuf,
    /// Canonical spelling of `fspath` for matching canonicalized backend
    /// rescan paths.
    fspath_canonical: PathBuf,
    scan_base: PathBuf,
    scan_relative: PathBuf,
    logical_watches: Vec<u64>,
    routes: Vec<Route>,
    pending: BTreeSet<PathBuf>,
    generation: u64,
}

#[derive(Debug)]
struct Route {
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

#[derive(Debug)]
struct ScanContext {
    replica: Vec<u8>,
}

/// Serial protocol state. Callers invoke [`Monitor::command`] and
/// [`Monitor::event`] only from the process task that owns stdout.
#[derive(Debug)]
pub struct Monitor<B> {
    backend: B,
    replicas: HashMap<Vec<u8>, Replica>,
    active_scan: Option<ScanContext>,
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
            Command::Version(1) => Ok(vec![Response::Version(1)]),
            Command::Version(_) => Err(ProtocolError::UnsupportedVersion),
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

    /// Route a normalized backend event. Uncertain events conservatively
    /// schedule a whole-replica rescan.
    pub fn event(&mut self, event: BackendEvent) -> Vec<Response> {
        self.event_tagged(TaggedBackendEvent {
            watch: None,
            generation: u64::MAX,
            event,
        })
    }

    /// Route an event tagged with the physical watch that produced it. Late
    /// events from a watch that has already been removed are rejected rather
    /// than allowed to dirty a replica's newer generation. For a shared watch
    /// that outlives an owner, the delivery is rejected only for owners that
    /// (re)joined after the event was produced.
    pub fn event_tagged(&mut self, tagged: TaggedBackendEvent) -> Vec<Response> {
        if self.is_stale(tagged.watch) {
            tracing::debug!(watch = ?tagged.watch, "dropping late event from a removed watch");
            return Vec::new();
        }
        self.route_event(tagged.watch, tagged.generation, tagged.event)
    }

    /// Whether an event tag refers to a watch that is no longer live.
    pub fn is_stale(&self, watch: Option<BackendWatch>) -> bool {
        watch.is_some_and(|watch| !self.watches.is_live(watch))
    }

    fn route_event(
        &mut self,
        watch: Option<BackendWatch>,
        generation: u64,
        event: BackendEvent,
    ) -> Vec<Response> {
        let max_pending_paths = self.limits.max_pending_paths;
        match event {
            BackendEvent::Changed(path) => {
                for replica in self.replicas.values_mut() {
                    for (logical_id, route) in
                        replica.logical_watches.iter().zip(replica.routes.iter())
                    {
                        if watch.is_some() && stale_link(&self.watches, *logical_id, generation) {
                            // Queued before this owner (re)joined: a new
                            // replica generation must not be dirtied by the
                            // previous incarnation's shared-watch event.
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
                            // A followed link may be a file, so its backend
                            // watch is its parent. Events for that parent are
                            // conservatively attributed to the link instead
                            // of escaping its logical replica namespace.
                            queue_path(
                                &mut replica.pending,
                                route.report.clone(),
                                max_pending_paths,
                            );
                        }
                    }
                }
            }
            BackendEvent::RescanRequired(path) | BackendEvent::WatchFailed(path) => {
                for replica in self.replicas.values_mut() {
                    if stale_replica(&self.watches, replica, watch, generation) {
                        continue;
                    }
                    if path.as_os_str().is_empty()
                        || path.starts_with(&replica.fspath)
                        || replica.fspath.starts_with(&path)
                        || path.starts_with(&replica.fspath_canonical)
                        || replica.fspath_canonical.starts_with(&path)
                    {
                        queue_path(&mut replica.pending, PathBuf::new(), max_pending_paths);
                    }
                }
            }
            BackendEvent::Failed => {
                for replica in self.replicas.values_mut() {
                    if stale_replica(&self.watches, replica, watch, generation) {
                        continue;
                    }
                    queue_path(&mut replica.pending, PathBuf::new(), max_pending_paths);
                }
            }
        }
        self.notify_waiters()
    }

    pub async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.backend.shutdown().await
    }

    /// Access the event source owned by the selected backend. The executable
    /// still keeps all monitor mutation and stdout writes in its single task.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    async fn start(
        &mut self,
        replica: Vec<u8>,
        fspath: Vec<u8>,
        path: Vec<u8>,
    ) -> Result<Vec<Response>, ProtocolError> {
        let fspath = native_path(fspath)?;
        if !fspath.is_absolute() {
            return Err(ProtocolError::InvalidPath);
        }
        let relative = relative_path(native_path(path)?)?;
        let scan_base = fspath.join(&relative);
        let physical = watch_ancestor(&scan_base)?;
        if physical.strip_prefix(&fspath).is_err() {
            return Err(ProtocolError::InvalidPath);
        }
        // Watches stay on the literal path, but events are also matched
        // against canonical spellings: macOS FSEvents reports canonical paths,
        // so a replica root under a symlink (e.g. TMPDIR under /var) would
        // otherwise drop every event.
        let fspath_canonical = std::fs::canonicalize(&fspath).unwrap_or_else(|_| fspath.clone());
        let canonical_source =
            std::fs::canonicalize(&scan_base).unwrap_or_else(|_| scan_base.clone());
        let canonical_physical =
            std::fs::canonicalize(&physical).unwrap_or_else(|_| physical.clone());
        self.active_scan = Some(ScanContext {
            replica: replica.clone(),
        });
        let generation = self
            .replicas
            .get(&replica)
            .map_or(1, |existing| existing.generation.saturating_add(1));
        if let Some(stale) = self.replicas.remove(&replica) {
            self.watches
                .remove_many(&mut self.backend, stale.logical_watches)
                .await?;
        }
        let logical_id = self.allocate_logical_id();
        self.watches
            .add(&mut self.backend, logical_id, generation, physical.clone())
            .await?;
        tracing::debug!(replica = ?replica, watch = %physical.display(), "added replica watch");
        self.replicas.insert(
            replica,
            Replica {
                fspath,
                fspath_canonical,
                scan_base: scan_base.clone(),
                scan_relative: relative.clone(),
                logical_watches: vec![logical_id],
                routes: vec![Route {
                    source: scan_base,
                    physical,
                    canonical_source,
                    canonical_physical,
                    report: relative,
                }],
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
            .as_ref()
            .ok_or(ProtocolError::InvalidState)?
            .replica
            .clone();
        let relative = relative_path(native_path(path)?)?;
        let current = self
            .replicas
            .get(&replica_id)
            .ok_or(ProtocolError::InvalidState)?;
        let requested = current.scan_base.join(&relative);
        let logical = current.scan_relative.join(&relative);
        let resolved = if follow_link {
            std::fs::canonicalize(&requested).map_err(|_| ProtocolError::InvalidPath)?
        } else {
            requested
        };
        let physical = watch_ancestor(&resolved)?;
        // `source` is the requested (or link-resolved) path so events outside
        // it are filtered, while `physical` retains the watched ancestor for
        // conservative reports. Canonical spellings are kept alongside for
        // matching canonicalized backend events (macOS FSEvents).
        let canonical_source =
            std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
        let canonical_physical =
            std::fs::canonicalize(&physical).unwrap_or_else(|_| physical.clone());
        let (source, report) = (resolved, logical);
        let logical_id = self.allocate_logical_id();
        let generation = self
            .replicas
            .get(&replica_id)
            .ok_or(ProtocolError::InvalidState)?
            .generation;
        self.watches
            .add(&mut self.backend, logical_id, generation, physical.clone())
            .await?;
        self.replicas
            .get_mut(&replica_id)
            .expect("active scan has a replica")
            .logical_watches
            .push(logical_id);
        self.replicas
            .get_mut(&replica_id)
            .expect("active scan has a replica")
            .routes
            .push(Route {
                physical,
                source,
                canonical_source,
                canonical_physical,
                report,
            });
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
            .map(|path| logical_path_bytes(&path).map(Response::Recursive))
            .collect::<Result<Vec<_>, _>>()?;
        responses.push(Response::Done);
        Ok(responses)
    }

    async fn reset(&mut self, replica: &[u8]) -> Result<(), ProtocolError> {
        self.waiting.remove(replica);
        self.active_scan = self
            .active_scan
            .take()
            .filter(|context| context.replica.as_slice() != replica);
        if let Some(state) = self.replicas.remove(replica) {
            self.watches
                .remove_many(&mut self.backend, state.logical_watches)
                .await?;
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

fn relative_path(path: PathBuf) -> Result<PathBuf, ProtocolError> {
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
    let mut candidate = path;
    if candidate.is_file() {
        candidate = candidate.parent().ok_or(ProtocolError::InvalidPath)?;
    }
    loop {
        if candidate.is_dir() {
            return Ok(candidate.to_path_buf());
        }
        candidate = candidate.parent().ok_or(ProtocolError::InvalidPath)?;
    }
}

#[cfg(unix)]
fn native_path(bytes: Vec<u8>) -> Result<PathBuf, ProtocolError> {
    Ok(path_from_bytes(bytes))
}

#[cfg(windows)]
fn native_path(bytes: Vec<u8>) -> Result<PathBuf, ProtocolError> {
    path_from_bytes(bytes)
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    use std::os::unix::ffi::OsStrExt;

    Ok(path.as_os_str().as_bytes().to_vec())
}

// Only test fixtures encode absolute replica roots on Windows.
#[cfg(all(windows, test))]
fn path_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    path.to_str()
        .map(|value| value.as_bytes().to_vec())
        .ok_or(ProtocolError::InvalidPath)
}

/// Encode a replica-relative logical path for the wire. Unison paths always
/// use '/' separators, so a pending PathBuf on Windows must render its
/// components that way instead of leaking the native '\' separator.
#[cfg(unix)]
fn logical_path_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    path_bytes(path)
}

#[cfg(windows)]
fn logical_path_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    let mut rendered = String::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(ProtocolError::InvalidPath);
        };
        if !rendered.is_empty() {
            rendered.push('/');
        }
        rendered.push_str(part.to_str().ok_or(ProtocolError::InvalidPath)?);
    }
    Ok(rendered.into_bytes())
}

/// Whether an event carrying `generation` was produced before this owner
/// joined its physical watch, making it stale for that owner. The check is
/// against the owner's own membership, not the tag's handle: a fallback
/// route on another watch must not accept an event its owner never
/// witnessed as a member.
fn stale_link(watches: &WatchRegistry, logical_id: u64, generation: u64) -> bool {
    watches
        .owner_join_own(logical_id)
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
        .logical_watches
        .iter()
        .filter_map(|id| watches.owner_join_own(*id))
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
    use crate::fake_backend::FakeBackend;

    async fn start(monitor: &mut Monitor<FakeBackend>, replica: &[u8]) -> PathBuf {
        let root = std::env::current_dir().expect("current directory");
        assert_eq!(
            monitor
                .command(Command::Start {
                    replica: replica.to_vec(),
                    fspath: path_bytes(&root).expect("encode root"),
                    path: Vec::new(),
                })
                .await
                .unwrap(),
            vec![Response::Ok]
        );
        root
    }

    #[tokio::test]
    async fn wait_and_drain_are_atomic_and_coalesce_paths() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        assert!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            monitor.event(BackendEvent::Changed(root.join("a/b"))),
            vec![Response::Changes(b"one".to_vec())]
        );
        monitor.event(BackendEvent::Changed(root.join("a")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"a".to_vec()), Response::Done]
        );
    }

    #[tokio::test]
    async fn scan_context_switches_to_latest_start_and_done_is_idempotent() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        monitor.command(Command::Done).await.unwrap();
        // DONE without an active scan is harmless.
        monitor.command(Command::Done).await.unwrap();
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
        assert_eq!(monitor.replicas[b"two".as_slice()].logical_watches.len(), 2);
        assert_eq!(monitor.replicas[b"one".as_slice()].logical_watches.len(), 1);
    }

    #[tokio::test]
    async fn wait_on_a_dirty_replica_notifies_immediately() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        monitor.event(BackendEvent::Changed(root.join("dirty")));
        assert_eq!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Changes(b"one".to_vec())]
        );
        // Draining clears pending, so a later WAIT parks until the next event.
        monitor
            .command(Command::Changes(b"one".to_vec()))
            .await
            .unwrap();
        assert!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn events_after_a_drain_enter_the_replacement_pending_set() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        monitor.event(BackendEvent::Changed(root.join("first")));
        monitor
            .command(Command::Changes(b"one".to_vec()))
            .await
            .unwrap();
        monitor.event(BackendEvent::Changed(root.join("second")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"second".to_vec()), Response::Done]
        );
    }

    #[tokio::test]
    async fn reset_is_idempotent_and_shared_watches_outlive_one_owner() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        assert_eq!(monitor.watches.physical_count(), 1);
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        assert_eq!(monitor.watches.physical_count(), 1);
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        monitor
            .command(Command::Reset(b"two".to_vec()))
            .await
            .unwrap();
        assert_eq!(monitor.watches.physical_count(), 0);
        assert_eq!(
            monitor.backend_mut().operations(),
            &[
                crate::fake_backend::Operation::Watch(
                    crate::backend::WatchRequest {
                        logical_id: 1,
                        generation: 1,
                        path: std::env::current_dir().expect("current directory"),
                    },
                    crate::backend::BackendWatch(1),
                ),
                crate::fake_backend::Operation::Unwatch(crate::backend::BackendWatch(1))
            ]
        );
    }

    #[tokio::test]
    async fn late_events_from_a_removed_watch_are_rejected() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        let dead = match monitor.backend_mut().operations().last() {
            Some(crate::fake_backend::Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        };
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        // Re-START the same replica: the generation advances and the fresh
        // physical watch gets a new handle.
        start(&mut monitor, b"one").await;
        let live = match monitor.backend_mut().operations().last() {
            Some(crate::fake_backend::Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        };
        // A late event from the removed watch is rejected: nothing queues.
        assert!(
            monitor
                .event_tagged(TaggedBackendEvent {
                    watch: Some(dead),
                    generation: 1,
                    event: BackendEvent::Changed(root.join("stale")),
                })
                .is_empty()
        );
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Done]
        );
        // The live watch's events still route to the new generation.
        monitor
            .backend
            .emit_for(live, BackendEvent::Changed(root.join("live")))
            .expect("queue live event");
        let tagged = monitor.backend.next_event().await.expect("queued event");
        monitor.event_tagged(tagged);
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"live".to_vec()), Response::Done]
        );
    }

    /// Shared physical watch: an event queued before replica "one" resets and
    /// re-STARTs must still reach surviving owner "two" while being rejected
    /// for the restarted generation — never dirtying it.
    #[tokio::test]
    async fn shared_watch_rejects_stale_events_for_one_owner_only() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        assert_eq!(monitor.watches.physical_count(), 1);
        let shared = match monitor.backend.operations().last() {
            Some(crate::fake_backend::Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        };
        // Queue the event before "one" resets: it predates the new generation.
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("queued")))
            .expect("queue shared event");
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        start(&mut monitor, b"one").await;
        assert_eq!(monitor.watches.physical_count(), 1);
        let tagged = monitor.backend.next_event().await.expect("queued event");
        monitor.event_tagged(tagged);
        // The stale event dirties surviving owner "two" but not restarted "one".
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Done]
        );
        assert_eq!(
            monitor
                .command(Command::Changes(b"two".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"queued".to_vec()), Response::Done]
        );
        // Events produced after the rejoin still reach the new generation.
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("fresh")))
            .expect("queue fresh event");
        let tagged = monitor.backend.next_event().await.expect("fresh event");
        monitor.event_tagged(tagged);
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"fresh".to_vec()), Response::Done]
        );
    }

    /// The queued event is stale for the restarted replica as a whole, not
    /// only for the shared link it arrived on: a fallback route registered
    /// after the reset must not accept it either. Reproduces a shared /root
    /// event queued before RESET+START that would otherwise dirty the new
    /// incarnation through a later `DIR sub` route on a different physical
    /// watch — while surviving owner "two" still receives it.
    #[tokio::test]
    async fn shared_watch_rejects_stale_events_on_fallback_routes() {
        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-fallback-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let root = base.join("root");
        std::fs::create_dir_all(root.join("sub")).expect("create root and sub");
        let root_bytes = path_bytes(&root).expect("encode root");

        let mut monitor = Monitor::new(FakeBackend::default());
        for replica in [b"one", b"two"] {
            monitor
                .command(Command::Start {
                    replica: replica.to_vec(),
                    fspath: root_bytes.clone(),
                    path: Vec::new(),
                })
                .await
                .expect("start replica on shared root");
        }
        assert_eq!(monitor.watches.physical_count(), 1);
        let shared = match monitor.backend.operations().last() {
            Some(crate::fake_backend::Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        };

        // Queue the event under the future fallback path, before "one"
        // resets and re-registers.
        monitor
            .backend
            .emit_for(shared, BackendEvent::Changed(root.join("sub/queued.txt")))
            .expect("queue shared event");
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        monitor
            .command(Command::Start {
                replica: b"one".to_vec(),
                fspath: root_bytes.clone(),
                path: Vec::new(),
            })
            .await
            .expect("restart replica");
        // The new incarnation registers a fallback route on its own physical
        // watch — created after the queued event's generation.
        monitor
            .command(Command::Dir(b"sub".to_vec()))
            .await
            .expect("register fallback route");
        assert_eq!(monitor.watches.physical_count(), 2);

        let tagged = monitor.backend.next_event().await.expect("queued event");
        monitor.event_tagged(tagged);
        // Neither "one"'s restarted root route nor its post-join fallback
        // route may accept the stale event; "two" still receives it.
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Done]
        );
        assert_eq!(
            monitor
                .command(Command::Changes(b"two".to_vec()))
                .await
                .unwrap(),
            vec![
                Response::Recursive(b"sub/queued.txt".to_vec()),
                Response::Done
            ]
        );
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }

    /// A terminal failure queued on a watch whose last owner is reset before
    /// the failure is consumed is a late event: rejected per tag instead of
    /// dirtying replicas as a backend-global failure would.
    #[tokio::test]
    async fn queued_failure_from_a_removed_watch_is_rejected() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        let handle = match monitor.backend.operations().last() {
            Some(crate::fake_backend::Operation::Watch(_, handle)) => *handle,
            other => panic!("expected a watch operation, got {other:?}"),
        };
        // The replica drains first so a stray global failure would be visible.
        monitor.event(BackendEvent::Changed(
            std::env::current_dir()
                .expect("current directory")
                .join("drained"),
        ));
        monitor
            .command(Command::Changes(b"one".to_vec()))
            .await
            .unwrap();
        monitor
            .backend
            .emit_for(handle, BackendEvent::Failed)
            .expect("queue watch failure");
        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        let tagged = monitor.backend.next_event().await.expect("queued failure");
        assert!(monitor.is_stale(tagged.watch));
        assert!(monitor.event_tagged(tagged).is_empty());
        start(&mut monitor, b"one").await;
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Done]
        );
    }

    #[tokio::test]
    async fn non_wait_commands_cancel_waiters_and_rescan_is_conservative() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        monitor
            .command(Command::Wait(b"one".to_vec()))
            .await
            .unwrap();
        monitor.command(Command::Done).await.unwrap();
        assert!(monitor.event(BackendEvent::Failed).is_empty());
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(Vec::new()), Response::Done]
        );
    }

    #[tokio::test]
    async fn global_rescan_notifies_every_waiting_replica() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one").await;
        start(&mut monitor, b"two").await;
        monitor
            .command(Command::Wait(b"one".to_vec()))
            .await
            .unwrap();
        monitor
            .command(Command::Wait(b"two".to_vec()))
            .await
            .unwrap();
        let mut notifications = monitor.event(BackendEvent::RescanRequired(PathBuf::new()));
        notifications.sort_by_key(|response| response.encode());
        assert_eq!(
            notifications,
            vec![
                Response::Changes(b"one".to_vec()),
                Response::Changes(b"two".to_vec())
            ]
        );
    }

    #[test]
    fn too_many_pending_paths_collapse_to_one_conservative_rescan() {
        let mut pending = BTreeSet::new();
        for number in 0..=BackendLimits::default().max_pending_paths {
            queue_path(
                &mut pending,
                PathBuf::from(format!("path-{number}")),
                BackendLimits::default().max_pending_paths,
            );
        }
        assert_eq!(pending, BTreeSet::from([PathBuf::new()]));
    }

    #[tokio::test]
    async fn injected_pending_path_limit_collapses_changes_to_root() {
        let limits = BackendLimits {
            max_pending_paths: 2,
            ..BackendLimits::default()
        };
        let mut monitor = Monitor::with_limits(FakeBackend::default(), limits);
        let root = start(&mut monitor, b"one").await;
        monitor.event(BackendEvent::Changed(root.join("a")));
        monitor.event(BackendEvent::Changed(root.join("b")));
        monitor.event(BackendEvent::Changed(root.join("c")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(Vec::new()), Response::Done]
        );
    }

    #[tokio::test]
    async fn missing_start_paths_filter_events_to_the_requested_path() {
        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-filter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("create root");
        let root = path_bytes(&base).expect("encode root");

        let mut monitor = Monitor::new(FakeBackend::default());
        monitor
            .command(Command::Start {
                replica: b"one".to_vec(),
                fspath: root,
                path: b"sub".to_vec(),
            })
            .await
            .expect("start replica");

        // Events inside the missing subtree map back into replica space.
        monitor.event(BackendEvent::Changed(base.join("sub/deep")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"sub/deep".to_vec()), Response::Done]
        );
        // Events under the watched ancestor but outside the requested subtree
        // conservatively rescan the requested item instead of reporting
        // unrelated sibling paths.
        monitor.event(BackendEvent::Changed(base.join("elsewhere")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"sub".to_vec()), Response::Done]
        );
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }

    #[tokio::test]
    async fn file_watches_report_ancestor_events_conservatively_and_dotdot_is_rejected() {
        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-dotdot-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("create root");
        std::fs::write(base.join("watched"), b"file").expect("create watched file");
        let root = path_bytes(&base).expect("encode root");

        let mut monitor = Monitor::new(FakeBackend::default());
        monitor
            .command(Command::Start {
                replica: b"one".to_vec(),
                fspath: root,
                path: b"watched".to_vec(),
            })
            .await
            .expect("start replica");
        // The file's own event reports the file; a sibling event under the
        // watched parent conservatively reports the file rather than the
        // sibling.
        monitor.event(BackendEvent::Changed(base.join("watched")));
        monitor.event(BackendEvent::Changed(base.join("unrelated")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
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
        let mut fresh = Monitor::new(FakeBackend::default());
        assert_eq!(
            fresh
                .command(Command::Start {
                    replica: b"one".to_vec(),
                    fspath: path_bytes(&base).expect("encode root"),
                    path: b"../escape".to_vec(),
                })
                .await,
            Err(ProtocolError::InvalidPath)
        );
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }

    #[tokio::test]
    async fn file_and_missing_start_paths_report_once_from_the_replica_root() {
        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-route-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).expect("create root");
        std::fs::write(base.join("file"), b"file").expect("create file");
        let root = path_bytes(&base).expect("encode root");

        let mut monitor = Monitor::new(FakeBackend::default());
        monitor
            .command(Command::Start {
                replica: b"file".to_vec(),
                fspath: root.clone(),
                path: b"file".to_vec(),
            })
            .await
            .expect("start file path");
        monitor.event(BackendEvent::Changed(base.join("file")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"file".to_vec()))
                .await
                .unwrap(),
            vec![Response::Recursive(b"file".to_vec()), Response::Done]
        );

        monitor
            .command(Command::Start {
                replica: b"missing".to_vec(),
                fspath: root,
                path: b"nested/missing".to_vec(),
            })
            .await
            .expect("start missing path");
        monitor.event(BackendEvent::Changed(base.join("nested/missing")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"missing".to_vec()))
                .await
                .unwrap(),
            vec![
                Response::Recursive(b"nested/missing".to_vec()),
                Response::Done
            ]
        );
        std::fs::remove_dir_all(base).expect("remove root");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_link_target_routes_per_owner_and_outlives_one_owner() {
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-shared-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let root = base.join("root");
        let target = base.join("target");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::create_dir_all(&target).expect("create target");
        symlink(&target, root.join("one")).expect("create first link");
        symlink(&target, root.join("two")).expect("create second link");
        let canonical = std::fs::canonicalize(&target).expect("resolve target");
        let root_bytes = path_bytes(&root).expect("encode root");

        let mut monitor = Monitor::new(FakeBackend::default());
        for (replica, link) in [(b"one", "one"), (b"two", "two")] {
            monitor
                .command(Command::Start {
                    replica: replica.to_vec(),
                    fspath: root_bytes.clone(),
                    path: Vec::new(),
                })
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
        assert_eq!(monitor.watches.physical_count(), 2);

        monitor.event(BackendEvent::Changed(canonical.join("changed")));
        for (replica, link) in [(b"one", "one"), (b"two", "two")] {
            assert_eq!(
                monitor
                    .command(Command::Changes(replica.to_vec()))
                    .await
                    .unwrap(),
                vec![
                    Response::Recursive(format!("{link}/changed").into_bytes()),
                    Response::Done
                ]
            );
        }

        monitor
            .command(Command::Reset(b"one".to_vec()))
            .await
            .unwrap();
        assert_eq!(monitor.watches.physical_count(), 2);
        monitor
            .command(Command::Reset(b"two".to_vec()))
            .await
            .unwrap();
        assert_eq!(monitor.watches.physical_count(), 0);
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn followed_link_events_are_reported_through_the_link_path() {
        use std::os::unix::fs::symlink;
        use std::time::{SystemTime, UNIX_EPOCH};

        let base = std::env::temp_dir().join(format!(
            "unison-fsmonitor-link-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let root = base.join("root");
        let target = base.join("target");
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::create_dir_all(&target).expect("create target");
        symlink(&target, root.join("linked")).expect("create followed link");
        // A followed link is watched at its canonical target, so backend events
        // arrive under the canonical path even when TMPDIR is a symlinked
        // spelling such as macOS's /var -> /private/var.
        let canonical_target =
            std::fs::canonicalize(root.join("linked")).expect("resolve followed link");

        let mut monitor = Monitor::new(FakeBackend::default());
        monitor
            .command(Command::Start {
                replica: b"one".to_vec(),
                fspath: path_bytes(&root).expect("encode root"),
                path: Vec::new(),
            })
            .await
            .expect("start replica");
        assert_eq!(
            monitor
                .command(Command::Link(b"linked".to_vec()))
                .await
                .unwrap(),
            vec![Response::Ok]
        );
        monitor.event(BackendEvent::Changed(canonical_target.join("changed.txt")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"one".to_vec()))
                .await
                .unwrap(),
            vec![
                Response::Recursive(b"linked/changed.txt".to_vec()),
                Response::Done
            ]
        );
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }
}
