use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::backend::{Backend, BackendEvent};
use crate::path_codec::path_from_bytes;
use crate::protocol::{Command, ProtocolError, Response};
use crate::registry::WatchRegistry;

/// A pathological burst must degrade to one conservative rescan rather than
/// growing protocol state without bound.
const MAX_PENDING_PATHS: usize = 4_096;

#[derive(Debug)]
struct Replica {
    fspath: PathBuf,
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
}

impl<B: Backend> Monitor<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            replicas: HashMap::new(),
            active_scan: None,
            waiting: HashSet::new(),
            watches: WatchRegistry::default(),
            next_logical_id: 1,
        }
    }

    /// Handle one command. All non-WAIT commands cancel registered waiters
    /// before changing state, as required by Unison's protocol.
    pub fn command(&mut self, command: Command) -> Result<Vec<Response>, ProtocolError> {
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
            } => self.start(replica, fspath, path),
            Command::Dir(path) => self.add_path(path, false),
            Command::Link(path) => self.add_path(path, true),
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
                self.reset(&replica)?;
                Ok(Vec::new())
            }
        }
    }

    /// Route a normalized backend event. Uncertain events conservatively
    /// schedule a whole-replica rescan.
    pub fn event(&mut self, event: BackendEvent) -> Vec<Response> {
        match event {
            BackendEvent::Changed(path) => {
                for replica in self.replicas.values_mut() {
                    for route in &replica.routes {
                        if let Ok(relative) = path.strip_prefix(&route.source) {
                            queue_path(&mut replica.pending, route.report.join(relative));
                        } else if route.source != route.physical
                            && path.starts_with(&route.physical)
                        {
                            // A followed link may be a file, so its backend
                            // watch is its parent. Events for that parent are
                            // conservatively attributed to the link instead
                            // of escaping its logical replica namespace.
                            queue_path(&mut replica.pending, route.report.clone());
                        }
                    }
                }
            }
            BackendEvent::RescanRequired(path) | BackendEvent::WatchFailed(path) => {
                for replica in self.replicas.values_mut() {
                    if path.as_os_str().is_empty()
                        || path.starts_with(&replica.fspath)
                        || replica.fspath.starts_with(&path)
                    {
                        queue_path(&mut replica.pending, PathBuf::new());
                    }
                }
            }
            BackendEvent::Failed => {
                for replica in self.replicas.values_mut() {
                    queue_path(&mut replica.pending, PathBuf::new());
                }
            }
        }
        self.notify_waiters()
    }

    pub fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.backend.shutdown()
    }

    /// Access the event source owned by the selected backend. The executable
    /// still keeps all monitor mutation and stdout writes in its single task.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    fn start(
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
        let report = physical
            .strip_prefix(&fspath)
            .map_err(|_| ProtocolError::InvalidPath)?
            .to_path_buf();
        self.active_scan = Some(ScanContext {
            replica: replica.clone(),
        });
        let generation = self
            .replicas
            .get(&replica)
            .map_or(1, |existing| existing.generation.saturating_add(1));
        if let Some(stale) = self.replicas.remove(&replica) {
            self.watches
                .remove_many(&mut self.backend, stale.logical_watches)?;
        }
        let logical_id = self.allocate_logical_id();
        self.watches
            .add(&mut self.backend, logical_id, physical.clone())?;
        tracing::debug!(replica = ?replica, watch = %physical.display(), "added replica watch");
        self.replicas.insert(
            replica,
            Replica {
                fspath,
                scan_base,
                scan_relative: relative.clone(),
                logical_watches: vec![logical_id],
                routes: vec![Route {
                    source: physical.clone(),
                    physical,
                    report,
                }],
                pending: BTreeSet::new(),
                generation,
            },
        );
        Ok(vec![Response::Ok])
    }

    fn add_path(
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
        let (source, report) = if follow_link {
            (resolved, logical)
        } else {
            (
                physical.clone(),
                physical
                    .strip_prefix(
                        &self
                            .replicas
                            .get(&replica_id)
                            .expect("active scan has a replica")
                            .fspath,
                    )
                    .map_err(|_| ProtocolError::InvalidPath)?
                    .to_path_buf(),
            )
        };
        let logical_id = self.allocate_logical_id();
        self.watches
            .add(&mut self.backend, logical_id, physical.clone())?;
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
            .map(|path| path_bytes(&path).map(Response::Recursive))
            .collect::<Result<Vec<_>, _>>()?;
        responses.push(Response::Done);
        Ok(responses)
    }

    fn reset(&mut self, replica: &[u8]) -> Result<(), ProtocolError> {
        self.waiting.remove(replica);
        self.active_scan = self
            .active_scan
            .take()
            .filter(|context| context.replica.as_slice() != replica);
        if let Some(state) = self.replicas.remove(replica) {
            self.watches
                .remove_many(&mut self.backend, state.logical_watches)?;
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

#[cfg(windows)]
fn path_bytes(path: &Path) -> Result<Vec<u8>, ProtocolError> {
    path.to_str()
        .map(|value| value.as_bytes().to_vec())
        .ok_or(ProtocolError::InvalidPath)
}

fn queue_path(pending: &mut BTreeSet<PathBuf>, path: PathBuf) {
    if pending.iter().any(|ancestor| path.starts_with(ancestor)) {
        return;
    }
    pending.retain(|descendant| !descendant.starts_with(&path));
    if pending.len() >= MAX_PENDING_PATHS {
        pending.clear();
        pending.insert(PathBuf::new());
        return;
    }
    pending.insert(path);
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::backend::{BackendWatch, WatchRequest};

    #[derive(Default, Debug)]
    struct FakeBackend {
        watched: HashSet<PathBuf>,
        next: u64,
    }

    impl Backend for FakeBackend {
        fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
            self.watched.insert(request.path);
            self.next += 1;
            Ok(BackendWatch(self.next))
        }
        fn unwatch(&mut self, _watch: BackendWatch) -> Result<(), ProtocolError> {
            Ok(())
        }
        fn shutdown(&mut self) -> Result<(), ProtocolError> {
            Ok(())
        }
    }

    fn start(monitor: &mut Monitor<FakeBackend>, replica: &[u8]) -> PathBuf {
        let root = std::env::current_dir().expect("current directory");
        assert_eq!(
            monitor
                .command(Command::Start {
                    replica: replica.to_vec(),
                    fspath: path_bytes(&root).expect("encode root"),
                    path: Vec::new(),
                })
                .unwrap(),
            vec![Response::Ok]
        );
        root
    }

    #[test]
    fn wait_and_drain_are_atomic_and_coalesce_paths() {
        let mut monitor = Monitor::new(FakeBackend::default());
        let root = start(&mut monitor, b"one");
        assert!(
            monitor
                .command(Command::Wait(b"one".to_vec()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            monitor.event(BackendEvent::Changed(root.join("a/b"))),
            vec![Response::Changes(b"one".to_vec())]
        );
        monitor.event(BackendEvent::Changed(root.join("a")));
        assert_eq!(
            monitor.command(Command::Changes(b"one".to_vec())).unwrap(),
            vec![Response::Recursive(b"a".to_vec()), Response::Done]
        );
    }

    #[test]
    fn reset_is_idempotent_and_shared_watches_outlive_one_owner() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one");
        start(&mut monitor, b"two");
        assert_eq!(monitor.watches.physical_count(), 1);
        monitor.command(Command::Reset(b"one".to_vec())).unwrap();
        assert_eq!(monitor.watches.physical_count(), 1);
        monitor.command(Command::Reset(b"one".to_vec())).unwrap();
        monitor.command(Command::Reset(b"two".to_vec())).unwrap();
        assert_eq!(monitor.watches.physical_count(), 0);
    }

    #[test]
    fn non_wait_commands_cancel_waiters_and_rescan_is_conservative() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one");
        monitor.command(Command::Wait(b"one".to_vec())).unwrap();
        monitor.command(Command::Done).unwrap();
        assert!(monitor.event(BackendEvent::Failed).is_empty());
        assert_eq!(
            monitor.command(Command::Changes(b"one".to_vec())).unwrap(),
            vec![Response::Recursive(Vec::new()), Response::Done]
        );
    }

    #[test]
    fn global_rescan_notifies_every_waiting_replica() {
        let mut monitor = Monitor::new(FakeBackend::default());
        start(&mut monitor, b"one");
        start(&mut monitor, b"two");
        monitor.command(Command::Wait(b"one".to_vec())).unwrap();
        monitor.command(Command::Wait(b"two".to_vec())).unwrap();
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
        for number in 0..=MAX_PENDING_PATHS {
            queue_path(&mut pending, PathBuf::from(format!("path-{number}")));
        }
        assert_eq!(pending, BTreeSet::from([PathBuf::new()]));
    }

    #[test]
    fn file_and_missing_start_paths_report_once_from_the_replica_root() {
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
            .expect("start file path");
        monitor.event(BackendEvent::Changed(base.join("file")));
        assert_eq!(
            monitor.command(Command::Changes(b"file".to_vec())).unwrap(),
            vec![Response::Recursive(b"file".to_vec()), Response::Done]
        );

        monitor
            .command(Command::Start {
                replica: b"missing".to_vec(),
                fspath: root,
                path: b"nested/missing".to_vec(),
            })
            .expect("start missing path");
        monitor.event(BackendEvent::Changed(base.join("nested/missing")));
        assert_eq!(
            monitor
                .command(Command::Changes(b"missing".to_vec()))
                .unwrap(),
            vec![
                Response::Recursive(b"nested/missing".to_vec()),
                Response::Done
            ]
        );
        std::fs::remove_dir_all(base).expect("remove root");
    }

    #[cfg(unix)]
    #[test]
    fn followed_link_events_are_reported_through_the_link_path() {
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
            .expect("start replica");
        assert_eq!(
            monitor.command(Command::Link(b"linked".to_vec())).unwrap(),
            vec![Response::Ok]
        );
        monitor.event(BackendEvent::Changed(canonical_target.join("changed.txt")));
        assert_eq!(
            monitor.command(Command::Changes(b"one".to_vec())).unwrap(),
            vec![
                Response::Recursive(b"linked/changed.txt".to_vec()),
                Response::Done
            ]
        );
        std::fs::remove_dir_all(base).expect("remove temporary root");
    }
}
