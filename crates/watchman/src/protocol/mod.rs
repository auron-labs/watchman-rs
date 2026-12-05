/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Command handling: the command table, the state every command shares, and
//! the entry points the daemon and the daemonless CLI call.

mod capabilities;
mod debug;
mod errors;
mod log;
mod query;
mod request;
mod runtime;
mod state;
mod subscriptions;
mod triggers;
mod watch;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::daemon_diagnostics::DaemonDiagnostics;
use crate::persistence;
use crate::poison;
use crate::root::{RootDiagnosticsSnapshot, RootRegistry, RootResolution, WatchedRoot};
use crate::scm::query_requests_scm;
use crate::signals;
use crate::subscription::{OutputLimitExceeded, Session, SessionHandle, SessionId, Sessions};
use crate::trigger::TriggerRegistry;

pub(crate) use debug::{DEBUG_STATUS, debug_status_envelope};
pub(crate) use errors::CommandError;
use request::Request;
pub(crate) use request::{PendingSync, PreparedSync};

type CommandResult = Result<Vec<Value>, CommandError>;
type Handler = fn(&mut ProtocolState, &Request<'_>) -> CommandResult;
/// The cookie synchronization, in milliseconds, a request asks for before its
/// handler runs, read from the same arguments the handler parses.
type PreSync = fn(&[Value]) -> Option<u64>;

/// The result of a command that answers with one envelope.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the success form of a handler's `CommandResult`"
)]
fn reply(response: Value) -> CommandResult {
    Ok(vec![response])
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ClientMode {
    /// Needs the daemon.
    Unsupported,
    /// The daemonless CLI can answer it from the file system.
    Supported,
    /// As [`Self::Supported`] unless the query resolves a source control `since`.
    WithoutScm,
}

struct Command {
    name: &'static str,
    handler: Handler,
    /// Still answered after the daemon is poisoned.
    poisoned_ok: bool,
    client_mode: ClientMode,
    pre_sync: Option<PreSync>,
    /// Announced to clients as the `cmd-<name>` capability.
    advertised: bool,
    /// Takes the watched root's path as its second element.
    takes_root: bool,
}

impl Command {
    const fn new(name: &'static str, handler: Handler) -> Self {
        Self {
            name,
            handler,
            poisoned_ok: false,
            client_mode: ClientMode::Unsupported,
            pre_sync: None,
            advertised: false,
            takes_root: false,
        }
    }

    const fn takes_root(mut self) -> Self {
        self.takes_root = true;
        self
    }

    const fn advertised(mut self) -> Self {
        self.advertised = true;
        self
    }

    const fn poisoned_ok(mut self) -> Self {
        self.poisoned_ok = true;
        self
    }

    const fn client_mode(mut self, mode: ClientMode) -> Self {
        self.client_mode = mode;
        self
    }

    const fn pre_sync(mut self, pre_sync: PreSync) -> Self {
        self.pre_sync = Some(pre_sync);
        self
    }
}

const COMMANDS: &[Command] = &[
    Command::new("clock", query::clock)
        .advertised()
        .pre_sync(query::clock_pre_sync)
        .takes_root(),
    Command::new("find", query::find)
        .advertised()
        .client_mode(ClientMode::Supported)
        .pre_sync(query::find_pre_sync)
        .takes_root(),
    Command::new("get-config", watch::get_config)
        .advertised()
        .takes_root(),
    Command::new("get-pid", get_pid).advertised().poisoned_ok(),
    Command::new("get-sockname", get_sockname)
        .advertised()
        .poisoned_ok()
        .client_mode(ClientMode::Supported),
    Command::new("list-capabilities", capabilities::list_capabilities)
        .advertised()
        .poisoned_ok()
        .client_mode(ClientMode::Supported),
    Command::new("query", query::query)
        .advertised()
        .client_mode(ClientMode::WithoutScm)
        .pre_sync(query::query_pre_sync)
        .takes_root(),
    Command::new("shutdown-server", shutdown_server)
        .advertised()
        .poisoned_ok(),
    Command::new("trigger", triggers::trigger)
        .advertised()
        .takes_root(),
    Command::new("trigger-del", triggers::trigger_del)
        .advertised()
        .takes_root(),
    Command::new("trigger-list", triggers::trigger_list)
        .advertised()
        .takes_root(),
    Command::new("version", capabilities::version)
        .advertised()
        .client_mode(ClientMode::Supported),
    Command::new("watch-del", watch::watch_del)
        .advertised()
        .takes_root(),
    Command::new("watch-del-all", watch::watch_del_all).advertised(),
    Command::new("watch-list", watch::watch_list).advertised(),
    Command::new("watch-project", watch::watch_project)
        .advertised()
        .takes_root(),
    Command::new("watch", watch::watch).takes_root(),
    Command::new("since", query::since)
        .pre_sync(query::since_pre_sync)
        .takes_root(),
    Command::new("subscribe", subscriptions::subscribe).takes_root(),
    Command::new("unsubscribe", subscriptions::unsubscribe).takes_root(),
    Command::new("flush-subscriptions", subscriptions::flush_subscriptions).takes_root(),
    Command::new("state-enter", state::state_enter).takes_root(),
    Command::new("state-leave", state::state_leave).takes_root(),
    Command::new("log", log::log),
    Command::new("log-level", log::log_level),
    Command::new("global-log-level", log::log_level),
    Command::new("get-log", log::get_log),
    Command::new("debug-poison", debug::poison).poisoned_ok(),
    Command::new("debug-root-status", debug::root_status).takes_root(),
    Command::new("debug-recrawl", debug::recrawl).takes_root(),
    Command::new("debug-show-cursors", debug::show_cursors).takes_root(),
    Command::new("debug-ageout", debug::ageout).takes_root(),
    Command::new("debug-drop-privs", debug::drop_privs),
    Command::new("debug-set-parallel-crawl", debug::set_parallel_crawl).takes_root(),
    Command::new(
        "debug-set-subscriptions-paused",
        debug::set_subscriptions_paused,
    ),
    Command::new("debug-get-subscriptions", debug::get_subscriptions).takes_root(),
    Command::new("debug-get-asserted-states", debug::get_asserted_states),
    Command::new(DEBUG_STATUS, debug::status),
    Command::new("debug-watcher-info", debug::watcher_info).takes_root(),
    Command::new("debug-watcher-info-clear", debug::watcher_info_clear).takes_root(),
    Command::new("debug-contenthash", debug::contenthash),
    Command::new("debug-symlink-target-cache", debug::symlink_target_cache).takes_root(),
];

fn command(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// The command a request names, or the validation error upstream reports.
fn command_name(request: &[Value]) -> Result<&str, CommandError> {
    crate::wire_codec::command_name(request)
        .map_err(|message| CommandError::CommandValidation(message.into()))
}

/// Whether `name` is a command whose second element is a watched root's path.
pub fn takes_root(name: &str) -> bool {
    command(name).is_some_and(|command| command.takes_root)
}

/// Whether the daemonless CLI can answer `request` itself.
pub fn supports_client_mode(request: &[Value]) -> bool {
    let Some(command) = request.first().and_then(Value::as_str).and_then(command) else {
        return false;
    };
    match command.client_mode {
        ClientMode::Unsupported => false,
        ClientMode::Supported => true,
        ClientMode::WithoutScm => !request.get(2).is_some_and(query_requests_scm),
    }
}

/// Answers `request` from the file system without a daemon, or `None` when
/// the command needs one.
pub fn handle_client_mode_request(request: &[Value], sockname: &str) -> Option<Vec<Value>> {
    if let Err(err) = command_name(request) {
        return Some(vec![err.into_envelope()]);
    }
    if !supports_client_mode(request) {
        return None;
    }
    let mut state = ProtocolState {
        daemonless: true,
        sockname: Some(sockname.into()),
        ..ProtocolState::default()
    };
    let session = SessionHandle::new();
    Some(state.handle_request_for_session(&session, request))
}

#[derive(Debug, Default)]
pub struct ProtocolState {
    roots: RootRegistry,
    sessions: Sessions,
    /// The session `handle_request` serves.
    implicit_session: Option<SessionHandle>,
    pending_subscription_roots: BTreeSet<PathBuf>,
    triggers: TriggerRegistry,
    statefile: Option<PathBuf>,
    statefile_writable: bool,
    daemon_diagnostics: Arc<DaemonDiagnostics>,
    prepared_sync: Option<PreparedSync>,
    /// Serving one request from the file system: roots are resolved by
    /// project and never synchronized with a watcher.
    daemonless: bool,
    /// The daemon's socket, which `get-sockname` reports and trigger and
    /// source control commands see as `WATCHMAN_SOCK`.
    sockname: Option<OsString>,
}

impl ProtocolState {
    pub(crate) fn daemon_diagnostics(&self) -> Arc<DaemonDiagnostics> {
        Arc::clone(&self.daemon_diagnostics)
    }

    pub(crate) fn root_diagnostics_snapshot(&self) -> Arc<RootDiagnosticsSnapshot> {
        self.roots.diagnostic_snapshot()
    }

    pub fn with_statefile(statefile: Option<PathBuf>) -> Self {
        Self {
            statefile,
            statefile_writable: true,
            ..Self::default()
        }
    }

    /// A state restored from `statefile`, serving the daemon listening on
    /// `sockname`.
    pub fn restore_from_statefile(
        statefile: Option<PathBuf>,
        sockname: &str,
    ) -> std::io::Result<(Self, Vec<String>)> {
        let mut state = Self::with_statefile(statefile);
        state.sockname = Some(sockname.into());
        let mut warnings = Vec::new();
        if let Some(path) = &state.statefile {
            let report =
                persistence::restore_statefile(path, &mut state.roots, &mut state.triggers)?;
            state.statefile_writable = report.can_persist;
            warnings = report.warnings;
        }
        Ok((state, warnings))
    }

    /// Ends `session`, releasing the states it asserted.
    pub fn close_session(&mut self, session: &SessionHandle) {
        let released = self.sessions.close(session.id());
        self.release_states(released);
    }

    /// The subscriptions `session` holds.
    pub fn subscriptions(
        &self,
        session: &SessionHandle,
    ) -> &crate::subscription::SubscriptionRegistry {
        static NONE: crate::subscription::SubscriptionRegistry =
            crate::subscription::SubscriptionRegistry::new();
        self.sessions
            .get(session.id())
            .map_or(&NONE, |session| session.subscriptions())
    }

    /// Takes the unilateral output waiting for `session`.
    pub fn take_unilateral(
        &mut self,
        session: &SessionHandle,
    ) -> Result<Vec<Value>, OutputLimitExceeded> {
        self.sessions.take_unilateral(session.id())
    }

    /// Serves `request` for an implicit session of its own.
    pub fn handle_request(&mut self, request: &[Value]) -> Vec<Value> {
        let session = self
            .implicit_session
            .get_or_insert_with(SessionHandle::new)
            .clone();
        self.handle_request_for_session(&session, request)
    }

    pub fn handle_request_for_session(
        &mut self,
        session: &SessionHandle,
        request: &[Value],
    ) -> Vec<Value> {
        self.handle(session, request, None)
    }

    /// The root `request` has to see attached before it is served, so the
    /// caller can attach it ([`WatchedRoot::prepare_for_use`]) without
    /// holding the state lock. Ask again afterwards, until there is none.
    pub(crate) fn plan_attach(
        &mut self,
        session: &SessionHandle,
        request: &[Value],
    ) -> Option<Arc<WatchedRoot>> {
        let command = command(request.first()?.as_str()?).filter(|command| command.takes_root)?;
        if poison::poisoned_reason().is_some() {
            return None;
        }
        let path = request
            .get(1)
            .and_then(crate::wire_value::path_from_value)?;
        let watches = matches!(command.name, "watch" | "watch-project");
        if watches
            && (!path.is_absolute()
                || (!self.is_owner(session.id())
                    && self.roots.resolve_existing(&path).ok()?.is_none()))
        {
            return None;
        }
        // A root that cannot be created is left for the handler to report.
        let root = match command.name {
            "watch" => self.roots.stage_path(&path).ok()?,
            "watch-project" => self.roots.stage_project_path(&path).ok()?.root,
            _ => self.roots.unready_root(&path)?,
        };
        match root.attach_succeeded() {
            None => Some(root),
            Some(true) => {
                self.roots.promote(&root);
                None
            }
            Some(false) => None,
        }
    }

    /// Attaches `root` for a command, unless that already happened. A root
    /// that fails is no longer watched.
    fn attach(&mut self, root: &Arc<WatchedRoot>) -> Result<(), CommandError> {
        root.prepare_for_use().map_err(|err| {
            self.roots.set_aside(root);
            format!("failed to attach watcher backend: {err}").into()
        })
    }

    /// The cookie synchronization `request` would wait for, so the caller can
    /// perform it ([`PendingSync::wait`]) without holding the state lock and
    /// hand the result to [`Self::handle`].
    pub(crate) fn plan_sync(&mut self, request: &[Value]) -> Option<PendingSync> {
        let pre_sync = command(request.first()?.as_str()?)?.pre_sync?;
        let timeout = pre_sync(request).filter(|ms| *ms > 0)?;
        let resolution = self.resolve_root(request).ok().flatten()?;
        Some(PendingSync {
            root: resolution.root,
            timeout: Duration::from_millis(timeout),
        })
    }

    /// Serves `request`, using `prepared` instead of synchronizing again when
    /// it covers the request's root and timeout.
    pub(crate) fn handle(
        &mut self,
        session: &SessionHandle,
        request: &[Value],
        prepared: Option<PreparedSync>,
    ) -> Vec<Value> {
        self.prepared_sync = prepared;
        self.sessions.ensure(session);
        let responses = self
            .dispatch(session.id(), request)
            .unwrap_or_else(|err| vec![err.into_envelope()]);
        self.prepared_sync = None;
        self.drop_inactive_subscriptions(session.id());
        self.sessions.session(session.id()).publish_status();
        responses
    }

    fn dispatch(&mut self, session: SessionId, args: &[Value]) -> CommandResult {
        let name = command_name(args)?;
        let command = command(name);
        if let Some(reason) = poison::poisoned_reason() {
            if !command.is_some_and(|command| command.poisoned_ok) {
                return Err(reason.into());
            }
        }
        let command = command.ok_or_else(|| CommandError::UnknownCommand(name.to_string()))?;
        let request = Request {
            name: command.name,
            session,
            args,
        };
        (command.handler)(self, &request)
    }

    /// The root `request` names, as the daemon resolves it: exactly, among the
    /// roots it watches. Without a daemon it is the project root, read from
    /// the file system.
    fn resolve_root(&mut self, request: &[Value]) -> io::Result<Option<RootResolution>> {
        let Some(path) = request.get(1).and_then(crate::wire_value::path_from_value) else {
            return Ok(None);
        };
        if self.daemonless {
            let resolution = self.roots.watch_project_path(path)?;
            resolution.root.mark_ready();
            return Ok(Some(resolution));
        }
        let resolved = self.roots.resolve_exact(path)?;
        if let Some(resolved) = &resolved {
            resolved.root.note_client_activity();
        }
        Ok(resolved)
    }

    /// As [`Self::resolve_root`], failing the way an unwatched root does.
    fn require_root(&mut self, request: &Request<'_>) -> Result<RootResolution, CommandError> {
        let path = request.path();
        match self.resolve_root(request.args) {
            Ok(Some(resolution)) => Ok(resolution),
            Ok(None) => Err(CommandError::root_not_watched(path.as_deref())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Err(CommandError::root_not_watched(path.as_deref()))
            }
            Err(err) => Err(match path {
                Some(path) => watch::watch_project_error(&path, &err),
                None => err.to_string().into(),
            }),
        }
    }

    fn is_owner(&self, session: SessionId) -> bool {
        self.sessions.get(session).is_none_or(Session::is_owner)
    }

    /// Fails unless the request's session is the process owner.
    fn require_owner(&self, request: &Request<'_>) -> Result<(), CommandError> {
        if self.is_owner(request.session) {
            return Ok(());
        }
        Err(format!(
            "you must be the process owner to execute '{}'",
            request.name
        )
        .into())
    }

    #[cfg(test)]
    pub(crate) fn roots(&self) -> &RootRegistry {
        &self.roots
    }
}

fn get_pid(_state: &mut ProtocolState, _request: &Request<'_>) -> CommandResult {
    reply(json!({"version": crate::PROTOCOL_VERSION, "pid": std::process::id()}))
}

fn get_sockname(state: &mut ProtocolState, _request: &Request<'_>) -> CommandResult {
    let sockname = state
        .sockname
        .as_deref()
        .ok_or("the daemon socket is not known")?;
    reply(json!({"version": crate::PROTOCOL_VERSION, "sockname": sockname.to_string_lossy()}))
}

fn shutdown_server(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    state.require_owner(request)?;
    signals::request_shutdown();
    reply(json!({"version": crate::PROTOCOL_VERSION, "shutdown-server": true}))
}

#[cfg(test)]
pub(crate) mod fixtures {
    use serde_json::json;

    use super::ProtocolState;

    /// A state watching a fresh root whose watcher never reports anything.
    pub(crate) fn state_with_silent_watched_root(name: &str) -> (ProtocolState, tempfile::TempDir) {
        let root_dir = tempfile::Builder::new()
            .prefix(&format!("watchman-{name}-"))
            .tempdir()
            .expect("create root");
        let root = root_dir.path().to_path_buf();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("write root marker");

        let mut state = ProtocolState::default();
        let _ = state.handle_request(&[json!("watch-project"), json!(root)]);
        let watched = state
            .roots()
            .resolve_exact(&root)
            .expect("resolve root")
            .expect("root should be watched")
            .root;
        watched.install_silent_backend_for_test();
        (state, root_dir)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;

    use super::fixtures::state_with_silent_watched_root;
    use super::{PreparedSync, ProtocolState, SessionHandle};

    #[test]
    fn a_root_is_not_watched_until_its_attach_has_finished() {
        let (_dir, root) = test_support::temp_root();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("write root marker");
        let mut state = ProtocolState::default();
        let session = SessionHandle::new();
        let watch = [json!("watch-project"), json!(root)];
        let clock = [json!("clock"), json!(root)];

        let attaching = state.plan_attach(&session, &watch).expect("attach planned");
        assert_eq!(state.roots().list_roots(), Vec::<std::path::PathBuf>::new());
        assert!(
            state.plan_attach(&session, &clock).is_some(),
            "a request naming the root waits for the same attach"
        );

        attaching.prepare_for_use().expect("attach");
        assert!(state.plan_attach(&session, &clock).is_none());
        assert_eq!(state.roots().list_roots(), [root]);
    }

    #[test]
    fn daemon_pre_sync_covers_only_read_only_sync_paths() {
        let (mut state, root_dir) = state_with_silent_watched_root("plan-sync");
        let root = root_dir.path().to_path_buf();

        let read_only = [
            json!(["clock", root, {"sync_timeout": 5}]),
            json!(["find", root, "-p", ".*\\.txt$"]),
            json!(["query", root, {"fields": ["name"], "sync_timeout": 5}]),
            json!(["since", root, "c:0:1"]),
        ];
        for request in &read_only {
            assert!(
                state
                    .plan_sync(request.as_array().expect("request array"))
                    .is_some(),
                "read-only synchronization should be planned without the lock: {request}"
            );
        }

        let order_sensitive = [
            json!(["flush-subscriptions", root, {"sync_timeout": 5}]),
            json!(["state-enter", root, {"name": "busy", "sync_timeout": 5}]),
            json!(["state-leave", root, {"name": "busy", "sync_timeout": 5}]),
        ];
        for request in &order_sensitive {
            assert!(
                state
                    .plan_sync(request.as_array().expect("request array"))
                    .is_none(),
                "state mutation/validation ordering must be preserved: {request}"
            );
        }
    }

    #[test]
    fn prepared_synchronization_is_single_use_and_timeout_matched() {
        let (mut state, root_dir) = state_with_silent_watched_root("prepared-sync-single-use");
        let root = root_dir.path().to_path_buf();
        let watched = state
            .roots()
            .resolve_exact(&root)
            .expect("resolve root")
            .expect("root should be watched")
            .root;
        let session = SessionHandle::new();
        let query = [
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": 5}),
        ];
        let observed = |timeout_ms| PreparedSync {
            root: Arc::clone(&watched),
            timeout: Duration::from_millis(timeout_ms),
            result: Ok(()),
        };

        let matched = state.handle(&session, &query, Some(observed(5)));
        assert!(
            matched[0].get("error").is_none(),
            "prepared observation should have been used: {matched:?}"
        );

        let unprepared = state.handle_request_for_session(&session, &query);
        let error = unprepared[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("timed out waiting for cookie"),
            "a request without a prepared observation must observe for real: {unprepared:?}"
        );

        let mismatched = state.handle(&session, &query, Some(observed(50)));
        let error = mismatched[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("timed out waiting for cookie"),
            "timeout mismatch must not reuse the observation: {mismatched:?}"
        );
    }

    #[test]
    fn poison_state_blocks_non_lifecycle_requests_with_stable_message() {
        let _lock = test_support::env_lock();
        crate::poison::set_poison_state(
            "test-path",
            "open",
            &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );

        let mut state = ProtocolState::default();
        let watch_one = state.handle_request(&[json!("watch"), json!(std::env::temp_dir())]);
        let watch_two = state.handle_request(&[json!("watch"), json!(std::env::temp_dir())]);

        let err_one = watch_one[0]["error"].as_str().unwrap();
        let err_two = watch_two[0]["error"].as_str().unwrap();
        assert_eq!(err_one, err_two);
        assert!(err_one.contains("All requests will continue to fail"));

        let pid = state.handle_request(&[json!("get-pid")]);
        assert!(pid[0]["pid"].as_u64().is_some());

        crate::poison::clear_poison_state_for_test();
    }

    #[test]
    fn debug_poison_returns_message_string_not_boolean() {
        let _lock = test_support::env_lock();
        crate::poison::clear_poison_state_for_test();

        let mut state = ProtocolState::default();
        let responses = state.handle_request(&[json!("debug-poison"), json!("/tmp/test-root")]);
        assert_eq!(responses.len(), 1);
        let response = &responses[0];

        let poison = response["poison"]
            .as_str()
            .expect("poison should be a string");
        assert!(poison.contains("A non-recoverable condition has triggered"));
        assert!(poison.contains("/tmp/test-root"));
        assert!(poison.contains("All requests will continue to fail"));

        assert!(
            response.get("poisoned").is_none(),
            "response should not include 'poisoned' field, got: {response}"
        );

        crate::poison::clear_poison_state_for_test();
    }
}
