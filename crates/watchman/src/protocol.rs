/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;

use crate::config;
use crate::cookie_sync::SyncResult;
use crate::daemon_diagnostics::DaemonDiagnostics;
use crate::debug_cmds;
#[cfg(unix)]
use crate::delegate::CppDelegate;
use crate::logging;
use crate::persistence;
use crate::poison;
use crate::root::{RootDiagnosticsSnapshot, RootRegistry, RootResolution, WatchedRoot};
use crate::scm::ScmQueryResult;
use crate::session::{ClientSession, SessionResponse};
use crate::signals;
use crate::subscription::{SubscriptionAction, SubscriptionPolicies};
use crate::trigger::TriggerRegistry;
use crate::view::QueryableView;
use crate::watcher::WatcherOutcome;

fn watched_root_resolution_error(request: &[serde_json::Value]) -> String {
    let path = request_path(request);
    let rendered = path
        .as_deref()
        .map(Path::display)
        .map(|display| display.to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    let missing = path.as_deref().is_none_or(|path| !path.exists());
    let missing_detail = if missing {
        ": No such file or directory"
    } else {
        ""
    };
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {rendered}{missing_detail}: failed to resolve root: directory {rendered} is not watched"
    )
}

fn watch_path_resolution_error(path: &Path, err: &std::io::Error) -> String {
    let path = path.display().to_string();
    let message = err.to_string();
    if err.kind() == std::io::ErrorKind::NotFound {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: realpath({path}) -> No such file or directory"
        );
    }
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        if message.contains("illegal_fstypes")
            || message.contains("configured watchman to prevent watching this path")
            || message.contains("cannot watch ")
        {
            return format!("unable to resolve root {path}: {message}");
        }
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: opendir({path}) -> Permission denied"
        );
    }
    if err.kind() == std::io::ErrorKind::InvalidData {
        return format!("unable to resolve root {path}: {err}");
    }
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {err}"
    )
}

fn watch_project_resolution_error(path: &Path, err: &std::io::Error) -> String {
    let path = path.display().to_string();
    if err.kind() == std::io::ErrorKind::NotFound {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: realpath({path}) -> No such file or directory"
        );
    }
    let message = err.to_string();
    if message.contains("enforce_root_files is set to true") {
        let root_files_detail = message
            .split_once("root_files is defined by ")
            .map(|(_, detail)| detail)
            .map(|detail| detail.replace(".  Try pulling", ". Try pulling"))
            .unwrap_or_default();
        return format!(
            "watchman::CommandValidationError: failed to validate command: resolve_projpath:  None of the files listed in global config root_files are present in path `{path}` or any of its parent directories.  root_files is defined by {root_files_detail}"
        );
    }
    if err.kind() == std::io::ErrorKind::InvalidData {
        return format!("unable to resolve root {path}: {err}");
    }
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {err}"
    )
}

pub const COMMAND_CLOCK: &str = "clock";
pub const COMMAND_GET_SOCKNAME: &str = "get-sockname";
pub const COMMAND_GET_PID: &str = "get-pid";
pub const COMMAND_LIST_CAPABILITIES: &str = "list-capabilities";
pub const COMMAND_FIND: &str = "find";
pub const COMMAND_GET_CONFIG: &str = "get-config";
pub const COMMAND_LOG: &str = "log";
pub const COMMAND_LOG_LEVEL: &str = "log-level";
pub const COMMAND_GLOBAL_LOG_LEVEL: &str = "global-log-level";
pub const COMMAND_GET_LOG: &str = "get-log";
pub use watchman_client::COMMAND_SHUTDOWN_SERVER;
pub const COMMAND_SUBSCRIBE: &str = "subscribe";
pub const COMMAND_UNSUBSCRIBE: &str = "unsubscribe";
pub const COMMAND_FLUSH_SUBSCRIPTIONS: &str = "flush-subscriptions";
pub const COMMAND_SINCE: &str = "since";
pub const COMMAND_STATE_ENTER: &str = "state-enter";
pub const COMMAND_STATE_LEAVE: &str = "state-leave";
pub const COMMAND_QUERY: &str = "query";
pub const COMMAND_VERSION: &str = "version";
pub const COMMAND_WATCH: &str = "watch";
pub const COMMAND_WATCH_DEL: &str = "watch-del";
pub const COMMAND_WATCH_DEL_ALL: &str = "watch-del-all";
pub const COMMAND_WATCH_LIST: &str = "watch-list";
pub const COMMAND_WATCH_PROJECT: &str = "watch-project";
pub const COMMAND_TRIGGER: &str = "trigger";
pub const COMMAND_TRIGGER_DEL: &str = "trigger-del";
pub const COMMAND_TRIGGER_LIST: &str = "trigger-list";
pub const COMMAND_DEBUG_POISON: &str = "debug-poison";
pub const COMMAND_DEBUG_ROOT_STATUS: &str = "debug-root-status";
pub const COMMAND_DEBUG_RECRAWL: &str = "debug-recrawl";
pub const COMMAND_DEBUG_SHOW_CURSORS: &str = "debug-show-cursors";
pub const COMMAND_DEBUG_AGEOUT: &str = "debug-ageout";
pub const COMMAND_DEBUG_DROP_PRIVS: &str = "debug-drop-privs";
pub const COMMAND_DEBUG_SET_PARALLEL_CRAWL: &str = "debug-set-parallel-crawl";
pub const COMMAND_DEBUG_SET_SUBSCRIPTIONS_PAUSED: &str = "debug-set-subscriptions-paused";
pub const COMMAND_DEBUG_GET_SUBSCRIPTIONS: &str = "debug-get-subscriptions";
pub const COMMAND_DEBUG_GET_ASSERTED_STATES: &str = "debug-get-asserted-states";
pub const COMMAND_DEBUG_STATUS: &str = "debug-status";
pub const COMMAND_DEBUG_WATCHER_INFO: &str = "debug-watcher-info";
pub const COMMAND_DEBUG_WATCHER_INFO_CLEAR: &str = "debug-watcher-info-clear";
pub const COMMAND_DEBUG_CONTENTHASH: &str = "debug-contenthash";
pub const COMMAND_DEBUG_SYMLINK_TARGET_CACHE: &str = "debug-symlink-target-cache";
const MAX_SYNC_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
const DEFAULT_SYNC_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_SINCE_FIELDS: &[&str] = &[
    "name", "exists", "new", "size", "mode", "uid", "gid", "ino", "dev", "nlink", "cclock",
    "oclock", "ctime", "mtime",
];
const DEFAULT_LEGACY_FIND_FIELDS: &[&str] = DEFAULT_SINCE_FIELDS;

const SUPPORTED_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "clock-sync-timeout",
    "cmd-clock",
    "cmd-find",
    "cmd-get-config",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-list-capabilities",
    "cmd-query",
    "cmd-shutdown-server",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "cmd-version",
    "cmd-watch-del",
    "cmd-watch-del-all",
    "cmd-watch-list",
    "cmd-watch-project",
    "dedup_results",
    "field-cclock",
    "field-content.sha1hex",
    "field-atime",
    "field-atime_f",
    "field-atime_ms",
    "field-atime_ns",
    "field-atime_us",
    "field-ctime",
    "field-ctime_f",
    "field-ctime_ms",
    "field-ctime_ns",
    "field-ctime_us",
    "field-dev",
    "field-exists",
    "field-gid",
    "field-ino",
    "field-mode",
    "field-mtime",
    "field-mtime_f",
    "field-mtime_ms",
    "field-mtime_ns",
    "field-mtime_us",
    "field-name",
    "field-new",
    "field-nlink",
    "field-oclock",
    "field-size",
    "field-symlink_target",
    "field-type",
    "field-uid",
    "glob_generator",
    "relative_root",
    "suffix-set",
    "term-allof",
    "term-anyof",
    "term-dirname",
    "term-empty",
    "term-exists",
    "term-false",
    "term-idirname",
    "term-imatch",
    "term-iname",
    "term-ipcre",
    "term-match",
    "term-name",
    "term-not",
    "term-pcre",
    "term-since",
    "term-size",
    "term-suffix",
    "term-true",
    "term-type",
    "wildmatch",
    "wildmatch-multislash",
];

#[cfg(not(target_os = "macos"))]
const WATCHER_CAPABILITY: Option<&str> = Some("watcher-inotify");

#[cfg(target_os = "macos")]
const WATCHER_CAPABILITY: Option<&str> = Some("watcher-fsevents");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Json,
    BserV1,
    BserV2,
}

/// The blocking cookie synchronization a request needs before it can be
/// handled, resolved without waiting so the daemon can perform the wait
/// without holding the daemon-wide state lock.
pub struct RequestSync {
    pub(crate) root: Arc<WatchedRoot>,
    pub(crate) timeout: Duration,
}

#[derive(Debug)]
struct PreparedSync {
    root: Arc<WatchedRoot>,
    timeout: Duration,
    result: std::io::Result<SyncResult>,
}

#[derive(Debug, Default)]
pub struct ProtocolState {
    roots: RootRegistry,
    default_session: ClientSession,
    daemon_session_roots: BTreeMap<u64, BTreeSet<PathBuf>>,
    daemon_session_subscriptions: BTreeMap<u64, crate::subscription::SubscriptionRegistry>,
    daemon_session_asserted_states: BTreeMap<u64, BTreeMap<String, BTreeSet<String>>>,
    daemon_session_unilateral: BTreeMap<u64, Vec<Value>>,
    daemon_session_overflowed: BTreeSet<u64>,
    pending_subscription_roots: BTreeSet<PathBuf>,
    triggers: TriggerRegistry,
    statefile: Option<PathBuf>,
    statefile_writable: bool,
    daemon_diagnostics: Arc<DaemonDiagnostics>,
    #[cfg(unix)]
    cpp_delegate: Option<CppDelegate>,
    prepared_sync: Option<PreparedSync>,
}

struct StateTransition<'a> {
    root: &'a Path,
    clock: &'a str,
    name: &'a str,
    metadata: Option<&'a Value>,
    entering: bool,
    asserted_states: &'a BTreeSet<String>,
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

    pub fn restore_from_statefile(
        statefile: Option<PathBuf>,
    ) -> std::io::Result<(Self, Vec<String>)> {
        let mut state = Self::with_statefile(statefile.clone());
        let mut warnings = Vec::new();
        if let Some(path) = statefile.as_ref() {
            let report =
                persistence::restore_statefile(path, &mut state.roots, &mut state.triggers)?;
            state.statefile_writable = report.can_persist;
            warnings = report.warnings;
        }
        Ok((state, warnings))
    }

    pub fn handle_request(
        &mut self,
        request: &[serde_json::Value],
        sockname: &str,
    ) -> Vec<serde_json::Value> {
        let mut session = std::mem::take(&mut self.default_session);
        let response = self
            .handle_request_for_session_impl(&mut session, request, sockname, true)
            .envelopes();
        self.prune_inactive_subscriptions(&mut session);
        self.default_session = session;
        response
    }

    pub fn handle_request_for_session(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        sockname: &str,
    ) -> SessionResponse {
        self.handle_request_for_session_impl(session, request, sockname, false)
    }

    fn handle_request_for_session_impl(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        sockname: &str,
        client_mode: bool,
    ) -> SessionResponse {
        let cmd = match validate_request_slice(request) {
            Ok(cmd) => cmd,
            Err(err) => return SessionResponse::immediate(vec![err]),
        };

        if cmd == COMMAND_DEBUG_POISON {
            return SessionResponse::immediate(vec![self.handle_debug_poison(request)]);
        }

        if let Some(reason) = poison::poisoned_reason() {
            if !matches!(
                cmd,
                COMMAND_GET_SOCKNAME
                    | COMMAND_GET_PID
                    | COMMAND_LIST_CAPABILITIES
                    | COMMAND_SHUTDOWN_SERVER
            ) {
                return SessionResponse::immediate(vec![command_error(&reason)]);
            }
        }

        if cmd == COMMAND_GET_SOCKNAME {
            return SessionResponse::immediate(vec![get_sockname_response(sockname)]);
        }
        if cmd == COMMAND_GET_PID {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PROTOCOL_VERSION, "pid": std::process::id()}),
            ]);
        }
        if cmd == COMMAND_GET_LOG {
            return SessionResponse::immediate(vec![self.handle_get_log(request)]);
        }
        if cmd == COMMAND_LIST_CAPABILITIES {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PROTOCOL_VERSION, "capabilities": capability_list()}),
            ]);
        }
        if cmd == COMMAND_VERSION {
            return SessionResponse::immediate(vec![version_response(request)]);
        }
        if cmd == COMMAND_SHUTDOWN_SERVER {
            if !session.is_owner() {
                return SessionResponse::immediate(vec![command_error(
                    "you must be the process owner to execute 'shutdown-server'",
                )]);
            }
            signals::request_shutdown();
            return SessionResponse::immediate(vec![json!({
                "version":crate::PROTOCOL_VERSION,
                "shutdown-server": true
            })]);
        }
        if cmd == COMMAND_WATCH {
            return SessionResponse::immediate(vec![self.handle_watch(session, request)]);
        }
        if cmd == COMMAND_WATCH_PROJECT {
            return SessionResponse::immediate(vec![self.handle_watch_project(session, request)]);
        }
        if cmd == COMMAND_WATCH_LIST {
            let roots: Vec<serde_json::Value> = self
                .roots
                .list_roots()
                .iter()
                .map(|root| crate::protocol_value::path_value(root))
                .collect();
            return SessionResponse::immediate(vec![
                json!({"version":crate::PROTOCOL_VERSION, "roots": roots}),
            ]);
        }
        if cmd == COMMAND_CLOCK {
            return SessionResponse::immediate(vec![self.handle_clock(request)]);
        }
        if cmd == COMMAND_FIND {
            return SessionResponse::immediate(vec![self.handle_find(request, client_mode)]);
        }
        if cmd == COMMAND_GET_CONFIG {
            return SessionResponse::immediate(vec![self.handle_get_config(request)]);
        }
        if cmd == COMMAND_QUERY {
            if request.get(2).is_some_and(query_requests_scm) {
                return SessionResponse::immediate(vec![self.handle_scm_query(request)]);
            }
            return SessionResponse::immediate(vec![self.handle_query(request)]);
        }
        if cmd == COMMAND_SINCE {
            return SessionResponse::immediate(vec![self.handle_since(request)]);
        }
        if cmd == COMMAND_WATCH_DEL {
            return SessionResponse::immediate(vec![self.handle_watch_del(session, request)]);
        }
        if cmd == COMMAND_WATCH_DEL_ALL {
            if !session.is_owner() {
                return SessionResponse::immediate(vec![command_error(
                    "you must be the process owner to execute 'watch-del-all'",
                )]);
            }
            let roots = self.roots.remove_all();
            self.triggers.remove_roots(roots.iter().cloned());
            for root in &roots {
                self.purge_root_subscriptions(root);
            }
            if let Err(err) = self.persist_state() {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "failed to persist statefile: {err}"
                ))]);
            }
            if let Err(err) = self.sync_cpp_delegate() {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "failed to sync delegated C++ daemon: {err}"
                ))]);
            }
            let roots: Vec<serde_json::Value> = roots
                .iter()
                .map(|root| crate::protocol_value::path_value(root))
                .collect();
            return SessionResponse::immediate(vec![
                json!({"version":crate::PROTOCOL_VERSION, "roots": roots}),
            ]);
        }
        if cmd == COMMAND_SUBSCRIBE {
            if request.len() != 4 {
                return SessionResponse::immediate(vec![command_error(
                    "wrong number of arguments for subscribe",
                )]);
            }
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let Some(sub) = request.get(2).and_then(|value| value.as_str()) else {
                return SessionResponse::immediate(vec![command_error(
                    "expected 2nd parameter to be subscription name",
                )]);
            };
            if request.get(3).is_some_and(query_requests_scm) {
                return self.handle_scm_subscribe_for_session(session, request, sub, root);
            }
            // Upstream subscribe.cpp checks duplicate names in the client-local
            // subscription map before root association, so uniqueness is scoped
            // to a single client session (across all watched roots), not per
            // root and not daemon-wide.
            let query = request.get(3).expect("subscribe argument count checked");
            let query = inject_relative_root(query, root.relative_path.as_deref());
            let (defer, drop, defer_vcs) = match subscribe_policies(&query) {
                Ok(policies) => policies,
                Err(err) => {
                    return SessionResponse::immediate(vec![query_error(&err)]);
                }
            };
            let initial =
                crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
            if initial.get("error").is_some() {
                return SessionResponse::immediate(vec![initial]);
            }
            let duplicate_response = if session.has_seen_subscription(sub) {
                let response = duplicate_subscription_response(
                    &root.root,
                    sub,
                    json!(root.root.current_clock_string()),
                    root.root.asserted_states().into_iter().collect(),
                    true,
                );
                if response.get("error").is_some() {
                    return SessionResponse::immediate(vec![response]);
                }
                // A warning still accepts the new query and replays its since
                // range. Django uses this to refresh watches after requests.
                session.subscriptions_mut().unsubscribe(sub);
                Some(response)
            } else {
                None
            };
            if let Err(err) = session.subscriptions_mut().register(
                sub,
                root.root.canonical_path().to_path_buf(),
                query.clone(),
                json!(root.root.current_clock_string()),
                SubscriptionPolicies {
                    defer,
                    drop,
                    defer_vcs,
                },
            ) {
                return SessionResponse::immediate(vec![command_error(&err)]);
            }
            session.remember_subscription(sub);
            let immediate = vec![
                duplicate_response.unwrap_or_else(|| {
                    subscribe_response(
                        sub,
                        json!(root.root.current_clock_string()),
                        root.root.asserted_states().into_iter().collect(),
                        None,
                    )
                }),
                unilateral_response(
                    sub,
                    root.root.canonical_path(),
                    initial["is_fresh_instance"].as_bool().unwrap_or(false),
                    json!(root.root.current_clock_string()),
                    None,
                    None,
                    initial["files"].clone(),
                ),
            ];
            return SessionResponse::immediate(immediate);
        }
        if cmd == COMMAND_UNSUBSCRIBE {
            let sub = request.get(2).and_then(|v| v.as_str()).unwrap_or_default();
            session.subscriptions_mut().unsubscribe(sub);
            session.forget_subscription(sub);
            return SessionResponse::immediate(vec![
                json!({"version":crate::PROTOCOL_VERSION,"unsubscribe":sub}),
            ]);
        }
        if cmd == COMMAND_FLUSH_SUBSCRIPTIONS {
            if request.len() != 3 {
                return SessionResponse::immediate(vec![command_error(
                    "wrong number of arguments to 'flush-subscriptions'",
                )]);
            }
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let sync_timeout = match parse_flush_subscriptions_sync_timeout(request.get(2)) {
                Ok(sync_timeout) => sync_timeout,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            let selected = request
                .get(2)
                .and_then(|value| value.get("subscriptions"))
                .map(parse_subscription_selection)
                .transpose();
            let selected = match selected {
                Ok(selected) => selected,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            if let Some(selected) = selected.as_ref() {
                for name in selected {
                    let Some(entry) = session.subscriptions().subscriptions.get(name) else {
                        return SessionResponse::immediate(vec![command_error(&format!(
                            "this client does not have a subscription named '{}'",
                            name
                        ))]);
                    };
                    if entry.root.as_path() != root.root.canonical_path() {
                        return SessionResponse::immediate(vec![command_error(&format!(
                            "subscription '{}' is on root '{}' different from command root '{}'",
                            name,
                            entry.root.display(),
                            root.root.canonical_path().display(),
                        ))]);
                    }
                }
            }
            if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
                if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                    return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                }
            }
            let response =
                self.handle_flush_subscriptions_for_session(session, &root, selected.as_ref());
            return SessionResponse::immediate(response);
        }
        if cmd == COMMAND_STATE_ENTER || cmd == COMMAND_STATE_LEAVE {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let state_arg = match parse_state_argument(request, cmd) {
                Ok(state_arg) => state_arg,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            let root_name = root.root.canonical_path().display().to_string();
            if cmd == COMMAND_STATE_ENTER {
                if root.root.asserted_states().contains(&state_arg.name) {
                    return SessionResponse::immediate(vec![command_error(&format!(
                        "state {} is already asserted",
                        state_arg.name
                    ))]);
                }
                if state_arg
                    .sync_timeout
                    .is_some_and(|timeout| timeout > MAX_SYNC_TIMEOUT_MS)
                {
                    return SessionResponse::immediate(vec![command_error(&format!(
                        "the sync_timeout option passed to '{}' must be <= {}",
                        cmd, MAX_SYNC_TIMEOUT_MS
                    ))]);
                }
                root.root.set_asserted_state(&state_arg.name, true);
                session.remember_asserted_state(&root_name, &state_arg.name);
                session.subscriptions_mut().recompute_policies_for_root(
                    root.root.canonical_path(),
                    &root.root.asserted_states(),
                    &root.root.current_clock_string(),
                );
                if let Some(timeout_ms) = state_arg.sync_timeout.filter(|timeout| *timeout > 0) {
                    if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                        return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                    }
                }
                if state_arg.notify_transition {
                    self.queue_state_transition_for_daemon_sessions(StateTransition {
                        root: root.root.canonical_path(),
                        clock: &root.root.current_clock_string(),
                        name: &state_arg.name,
                        metadata: state_arg.metadata.as_ref(),
                        entering: true,
                        asserted_states: &root.root.asserted_states(),
                    });
                }
                return SessionResponse::immediate(self.state_transition_response(
                    session,
                    root.root.canonical_path(),
                    &root.root.current_clock_string(),
                    &state_arg.name,
                    state_arg.metadata.clone(),
                    state_arg.notify_transition,
                ));
            }
            if !session.owns_asserted_state(&root_name, &state_arg.name) {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "state {} is not asserted",
                    state_arg.name
                ))]);
            }
            if state_arg
                .sync_timeout
                .is_some_and(|timeout| timeout > MAX_SYNC_TIMEOUT_MS)
            {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "the sync_timeout option passed to '{}' must be <= {}",
                    cmd, MAX_SYNC_TIMEOUT_MS
                ))]);
            }
            root.root.set_asserted_state(&state_arg.name, false);
            session.forget_asserted_state(&root_name, &state_arg.name);
            session.subscriptions_mut().recompute_policies_for_root(
                root.root.canonical_path(),
                &root.root.asserted_states(),
                &root.root.current_clock_string(),
            );
            if let Some(timeout_ms) = state_arg.sync_timeout.filter(|timeout| *timeout > 0) {
                if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                    return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                }
            }
            self.queue_state_transition_for_daemon_sessions(StateTransition {
                root: root.root.canonical_path(),
                clock: &root.root.current_clock_string(),
                name: &state_arg.name,
                metadata: state_arg.metadata.as_ref(),
                entering: false,
                asserted_states: &root.root.asserted_states(),
            });
            return SessionResponse::immediate(self.state_transition_response(
                session,
                root.root.canonical_path(),
                &root.root.current_clock_string(),
                &state_arg.name,
                state_arg.metadata,
                false,
            ));
        }
        if cmd == COMMAND_TRIGGER {
            return SessionResponse::immediate(vec![self.handle_trigger(session, request)]);
        }
        if cmd == COMMAND_LOG_LEVEL {
            return SessionResponse::immediate(vec![
                self.handle_log_level(request, COMMAND_LOG_LEVEL),
            ]);
        }
        if cmd == COMMAND_GLOBAL_LOG_LEVEL {
            return SessionResponse::immediate(vec![
                self.handle_log_level(request, COMMAND_GLOBAL_LOG_LEVEL),
            ]);
        }
        if cmd == COMMAND_LOG {
            return SessionResponse::immediate(vec![self.handle_log(request)]);
        }
        if cmd == COMMAND_TRIGGER_DEL {
            return SessionResponse::immediate(vec![self.handle_trigger_del(request)]);
        }
        if cmd == COMMAND_TRIGGER_LIST {
            return SessionResponse::immediate(vec![self.handle_trigger_list(request)]);
        }
        if cmd == COMMAND_DEBUG_ROOT_STATUS {
            return SessionResponse::immediate(vec![self.handle_debug_root_status(request)]);
        }
        if cmd == COMMAND_DEBUG_RECRAWL {
            return SessionResponse::immediate(vec![self.handle_debug_recrawl(request)]);
        }
        if cmd == COMMAND_DEBUG_SHOW_CURSORS {
            return SessionResponse::immediate(vec![self.handle_debug_show_cursors(request)]);
        }
        if cmd == COMMAND_DEBUG_AGEOUT {
            return SessionResponse::immediate(vec![self.handle_debug_ageout(request)]);
        }
        if cmd == COMMAND_DEBUG_DROP_PRIVS {
            return SessionResponse::immediate(vec![
                self.handle_debug_drop_privs(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_SET_PARALLEL_CRAWL {
            return SessionResponse::immediate(vec![self.handle_debug_set_parallel_crawl(request)]);
        }
        if cmd == COMMAND_DEBUG_SET_SUBSCRIPTIONS_PAUSED {
            return SessionResponse::immediate(vec![
                self.handle_debug_set_subscriptions_paused(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_GET_SUBSCRIPTIONS {
            return SessionResponse::immediate(vec![
                self.handle_debug_get_subscriptions(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_GET_ASSERTED_STATES {
            return SessionResponse::immediate(vec![
                self.handle_debug_get_asserted_states(request),
            ]);
        }
        if cmd == COMMAND_DEBUG_STATUS {
            return SessionResponse::immediate(vec![self.handle_debug_status(session, request)]);
        }
        if cmd == COMMAND_DEBUG_WATCHER_INFO {
            return SessionResponse::immediate(vec![self.handle_debug_watcher_info(request)]);
        }
        if cmd == COMMAND_DEBUG_WATCHER_INFO_CLEAR {
            return SessionResponse::immediate(vec![self.handle_debug_watcher_info_clear(request)]);
        }
        if cmd == COMMAND_DEBUG_CONTENTHASH || cmd == COMMAND_DEBUG_SYMLINK_TARGET_CACHE {
            return SessionResponse::immediate(vec![self.handle_debug_cache_stats(request, cmd)]);
        }

        SessionResponse::immediate(vec![unknown_command(cmd)])
    }

    fn handle_watch(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() && self.roots.resolve_existing(&path).ok().flatten().is_none() {
            return command_error("you must be the process owner to execute 'watch'");
        }

        match self.roots.watch_path(&path) {
            Ok(root) => {
                if let Err(err) = root.prepare_for_use() {
                    return command_error(&format!("failed to attach watcher backend: {err}"));
                }
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                let mut response = json!({
                    "version": crate::PROTOCOL_VERSION,
                    "watch": crate::protocol_value::path_value(root.canonical_path()),
                    "watcher": root.watcher(),
                });
                attach_root_warning(&mut response, root.warning());
                response
            }
            Err(err) => command_error(&watch_path_resolution_error(&path, &err)),
        }
    }

    fn handle_watch_project(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() && self.roots.resolve_existing(&path).ok().flatten().is_none() {
            return command_error("you must be the process owner to execute 'watch-project'");
        }

        match self.roots.watch_project_path(&path) {
            Ok(resolution) => {
                if let Err(err) = resolution.root.prepare_for_use() {
                    return command_error(&format!("failed to attach watcher backend: {err}"));
                }
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                let mut response = serde_json::Map::new();
                response.insert("version".to_string(), json!(crate::PROTOCOL_VERSION));
                response.insert(
                    "watch".to_string(),
                    crate::protocol_value::path_value(resolution.root.canonical_path()),
                );
                response.insert("watcher".to_string(), json!(resolution.root.watcher()));
                if let Some(relative_path) = resolution.relative_path {
                    response.insert(
                        "relative_path".to_string(),
                        crate::protocol_value::path_value(&relative_path),
                    );
                }
                let mut response = serde_json::Value::Object(response);
                attach_root_warning(&mut response, resolution.root.warning());
                response
            }
            Err(err) => command_error(&watch_project_resolution_error(&path, &err)),
        }
    }

    fn handle_clock(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if !(request.len() == 2 || request.len() == 3) {
            return command_error("wrong number of arguments to 'clock'");
        }

        if let Some(opts) = request.get(2) {
            if !opts.is_object() {
                return command_error("the third argument to 'clock' must be an optional object");
            }
        }

        let sync_timeout = match parse_sync_timeout_option(request.get(2), "clock") {
            Ok(sync_timeout) => sync_timeout,
            Err(err) => return command_error(&err),
        };

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };

        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let clock = if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
            if let Err(err) = self.request_root_sync(&root.root, Duration::from_millis(timeout_ms))
            {
                return command_error(&err.to_string());
            }
            root.root.view().sync_clock_string()
        } else {
            root.root.current_clock_string()
        };

        json!({"version":crate::PROTOCOL_VERSION, "clock": clock})
    }

    fn handle_find(
        &mut self,
        request: &[serde_json::Value],
        client_mode: bool,
    ) -> serde_json::Value {
        if request.len() < 2 {
            return command_error("not enough arguments for 'find'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }

        let query = match build_legacy_find_query(request, 2, client_mode) {
            Ok(query) => inject_relative_root(&query, root.relative_path.as_deref()),
            Err(err) => return query_parse_error(&err),
        };
        let sync_timeout = match crate::query::parse_query_sync_timeout(&query) {
            Ok(sync_timeout) => sync_timeout,
            Err(error) => return query_parse_error(&error),
        };

        let mut cookie_files = Vec::new();
        let should_sync = sync_timeout.unwrap_or(DEFAULT_SYNC_TIMEOUT_MS);
        if should_sync > 0 {
            let sync = match self.request_root_sync(&root.root, Duration::from_millis(should_sync))
            {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
            self.pending_subscription_roots
                .insert(root.root.canonical_path().to_path_buf());
            self.queue_live_subscription_updates_for_root(&root.root);
        }

        let mut response =
            crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None, false);
        if response.get("error").is_some() {
            return response;
        }
        remove_query_debug(&mut response);
        attach_root_warning(&mut response, root.root.warning());
        let mut response = json!({
            "version": crate::PROTOCOL_VERSION,
            "clock": response["clock"].clone(),
            "files": response["files"].clone(),
        });
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_watch_del(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'watch-del'");
        }

        match self.roots.resolve_existing(&path) {
            Ok(None) => command_error(&watched_root_resolution_error(request)),
            Ok(Some(_)) => match self.roots.remove(&path) {
                Ok(Some(root)) => {
                    self.triggers.remove_root(root.canonical_path());
                    self.purge_root_subscriptions(root.canonical_path());
                    if let Err(err) = self.persist_state() {
                        return command_error(&format!("failed to persist statefile: {err}"));
                    }
                    if let Err(err) = self.sync_cpp_delegate() {
                        return command_error(&format!(
                            "failed to sync delegated C++ daemon: {err}"
                        ));
                    }
                    json!({
                        "version": crate::PROTOCOL_VERSION,
                        "watch-del": true,
                        "root": crate::protocol_value::path_value(root.canonical_path()),
                    })
                }
                Ok(None) => command_error(&watched_root_resolution_error(request)),
                Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
            },
            Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
        }
    }

    fn handle_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }

        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };

        let query = inject_relative_root(query, root.relative_path.as_deref());
        let sync_timeout = match crate::query::parse_query_sync_timeout(&query) {
            Ok(sync_timeout) => sync_timeout,
            Err(error) => return query_parse_error(&error),
        };
        let mut cookie_files = Vec::new();
        let should_sync = sync_timeout.unwrap_or(DEFAULT_SYNC_TIMEOUT_MS);
        if should_sync > 0 {
            let sync = match self.request_root_sync(&root.root, Duration::from_millis(should_sync))
            {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
            self.pending_subscription_roots
                .insert(root.root.canonical_path().to_path_buf());
            self.queue_live_subscription_updates_for_root(&root.root);
        }

        let mut response =
            crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None, false);
        remove_query_debug(&mut response);
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_since(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() < 3 {
            return command_error("not enough arguments for 'since'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let Some(clockspec) = request.get(2).and_then(Value::as_str) else {
            return command_error("expected argument 2 to be a valid clockspec");
        };

        let mut query = match build_legacy_find_query(request, 3, false) {
            Ok(query) => query
                .as_object()
                .cloned()
                .expect("legacy find query should be an object"),
            Err(err) => return query_parse_error(&err),
        };
        query.insert("fields".to_string(), json!(DEFAULT_SINCE_FIELDS));
        query.insert("since".to_string(), json!(clockspec));

        let query = inject_relative_root(&Value::Object(query), root.relative_path.as_deref());
        let sync = match self
            .request_root_sync(&root.root, Duration::from_millis(DEFAULT_SYNC_TIMEOUT_MS))
        {
            Ok(sync) => sync,
            Err(err) => return command_error(&err.to_string()),
        };
        let mut response = crate::query::execute_query(
            root.root.view(),
            &query,
            None,
            &sync.cookie_file_names,
            None,
            false,
        );
        remove_query_debug(&mut response);
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_scm_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        // SCM queries answer from saved state/mergebase data and deliberately
        // perform no cookie synchronization. `sync_root_for_request` only
        // applies queued watcher events, so this path cannot block on a
        // stalled watcher and needs no unlocked pre-sync.
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };
        let scm_since_has_prior_clock = query
            .as_object()
            .and_then(|query| query.get("since"))
            .and_then(Value::as_object)
            .and_then(|since| since.get("clock"))
            .and_then(Value::as_str)
            .is_some();
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return command_error(&err),
        };

        let mut effective_query = query.clone();
        if let Some(clock) = scm.since_clock_override.as_ref() {
            if let Some(query_object) = effective_query.as_object_mut() {
                query_object.insert("since".to_string(), json!(clock));
            }
        }

        let mut response = crate::query::execute_query(
            root.root.view(),
            &effective_query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
            scm.always_include_directories_supported,
        );
        remove_query_debug(&mut response);
        if scm_since_has_prior_clock {
            response["is_fresh_instance"] = json!(false);
        }
        response["clock"] = scm.clock;
        if let Some(saved_state_info) = scm.saved_state_info {
            response["saved-state-info"] = saved_state_info;
        }
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_get_config(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'get-config'");
        }

        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };
        let config = match self.roots.resolve_existing(&path) {
            Ok(Some(root)) => root.root.local_config_object().unwrap_or_else(|| json!({})),
            Ok(None) => match config::Configuration::for_root(&path) {
                Ok(config) => config.local_object().unwrap_or_else(|| json!({})),
                Err(err) => return command_error(&format!("failed to load config: {err}")),
            },
            Err(err) => return command_error(&format!("failed to load config: {err}")),
        };
        json!({
            "version": crate::PROTOCOL_VERSION,
            "config": config,
        })
    }

    fn handle_flush_subscriptions_for_session(
        &self,
        session: &mut ClientSession,
        root: &RootResolution,
        selected: Option<&BTreeSet<String>>,
    ) -> Vec<serde_json::Value> {
        let root_path = root.root.canonical_path();
        let selected_names = session
            .subscriptions()
            .subscriptions
            .iter()
            .filter(|(name, entry)| {
                entry.root.as_path() == root_path
                    && selected.is_none_or(|selected| selected.contains(*name))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();

        let mut synced = Vec::new();
        let mut no_sync_needed = Vec::new();
        let mut dropped = Vec::new();
        let mut envelopes = Vec::new();

        for name in selected_names {
            let Some(entry) = session.subscriptions().subscriptions.get(&name).cloned() else {
                continue;
            };

            if entry.dropped {
                dropped.push(name);
                continue;
            }

            let query = subscription_query_for_delivery(&entry.query, &entry.since);
            let result =
                crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
            let clock = result["clock"].clone();
            let files = result["files"].clone();
            let is_fresh_instance = result["is_fresh_instance"].as_bool().unwrap_or(false);
            let has_files = files.as_array().is_some_and(|files| !files.is_empty());
            session
                .subscriptions_mut()
                .set_since_value(&name, clock.clone());
            if let Some(entry) = session.subscriptions_mut().subscriptions.get_mut(&name) {
                entry.deferred = false;
            }

            if has_files || is_fresh_instance {
                synced.push(name.clone());
                envelopes.push(unilateral_response(
                    &name,
                    root.root.canonical_path(),
                    is_fresh_instance,
                    clock,
                    Some(entry.since.clone()),
                    None,
                    files,
                ));
            } else {
                no_sync_needed.push(name);
            }
        }

        envelopes.push(json!({
            "version": crate::PROTOCOL_VERSION,
            "clock": root.root.current_clock_string(),
            "synced": synced,
            "no_sync_needed": no_sync_needed,
            "dropped": dropped,
        }));
        envelopes
    }

    fn state_transition_response(
        &self,
        session: &ClientSession,
        root: &std::path::Path,
        clock: &str,
        name: &str,
        metadata: Option<Value>,
        entering: bool,
    ) -> Vec<serde_json::Value> {
        let mut response = if entering {
            vec![json!({"version":crate::PROTOCOL_VERSION,"state-enter":name})]
        } else {
            vec![json!({"version":crate::PROTOCOL_VERSION,"state-leave":name})]
        };

        for (sub_name, entry) in &session.subscriptions().subscriptions {
            if entry.root.as_path() != root
                || (!entry.defer.contains(name) && !entry.drop.contains(name))
            {
                continue;
            }
            let mut pdu = json!({
                "version": crate::PROTOCOL_VERSION,
                "subscription": sub_name,
                "root": crate::protocol_value::path_value(root),
                "clock": clock,
                "unilateral": true,
            });
            if entering {
                pdu["state-enter"] = json!(name);
            } else {
                pdu["state-leave"] = json!(name);
            }
            if let Some(metadata) = metadata.clone() {
                pdu["metadata"] = metadata;
            }
            response.push(pdu);
        }

        response
    }

    fn queue_state_transition_for_daemon_sessions(&mut self, transition: StateTransition<'_>) {
        let mut queued = Vec::new();
        for (session_id, registry) in self.daemon_session_subscriptions.iter_mut() {
            registry.recompute_policies_for_root(
                transition.root,
                transition.asserted_states,
                transition.clock,
            );
            let envelopes = registry
                .subscriptions
                .iter()
                .filter(|(_, entry)| {
                    entry.root.as_path() == transition.root
                        && (entry.defer.contains(transition.name)
                            || entry.drop.contains(transition.name))
                })
                .map(|(sub_name, _)| {
                    let mut pdu = json!({
                        "version": crate::PROTOCOL_VERSION,
                        "subscription": sub_name,
                        "root": crate::protocol_value::path_value(transition.root),
                        "clock": transition.clock,
                        "unilateral": true,
                    });
                    if transition.entering {
                        pdu["state-enter"] = json!(transition.name);
                    } else {
                        pdu["state-leave"] = json!(transition.name);
                    }
                    if let Some(metadata) = transition.metadata {
                        pdu["metadata"] = metadata.clone();
                    }
                    pdu
                })
                .take(crate::session::MAX_PENDING_UNILATERAL + 1)
                .collect::<Vec<_>>();
            if !envelopes.is_empty() {
                queued.push((*session_id, envelopes));
            }
        }
        for (session_id, envelopes) in queued {
            self.queue_daemon_session_unilateral(session_id, envelopes);
        }
    }

    fn queue_daemon_session_unilateral(
        &mut self,
        session_id: u64,
        envelopes: impl IntoIterator<Item = Value>,
    ) {
        if self.daemon_session_overflowed.contains(&session_id) {
            return;
        }

        let pending = self
            .daemon_session_unilateral
            .get(&session_id)
            .map_or(0, Vec::len);
        let capacity = crate::session::MAX_PENDING_UNILATERAL.saturating_sub(pending);
        let mut envelopes = envelopes.into_iter();
        let mut accepted = Vec::with_capacity(capacity.saturating_add(1));
        while accepted.len() <= capacity {
            let Some(envelope) = envelopes.next() else {
                break;
            };
            accepted.push(envelope);
        }

        if accepted.len() > capacity {
            self.clear_daemon_session_subscriptions(session_id);
            self.daemon_session_overflowed.insert(session_id);
            return;
        }

        if !accepted.is_empty() {
            self.daemon_session_unilateral
                .entry(session_id)
                .or_default()
                .extend(accepted);
        }
    }

    fn handle_scm_subscribe_for_session(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        sub: &str,
        root: RootResolution,
    ) -> SessionResponse {
        let Some(query) = request.get(3) else {
            return SessionResponse::immediate(vec![command_error(
                "expected query object as fourth argument",
            )]);
        };
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let (defer, drop, defer_vcs) = match subscribe_policies(&query) {
            Ok(policies) => policies,
            Err(err) => return SessionResponse::immediate(vec![query_error(&err)]),
        };
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return SessionResponse::immediate(vec![query_error(&err)]),
        };

        let initial = crate::query::execute_query(
            root.root.view(),
            &query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
            scm.always_include_directories_supported,
        );
        if initial.get("error").is_some() {
            return SessionResponse::immediate(vec![initial]);
        }
        let mut response = subscribe_response(
            sub,
            scm.clock.clone(),
            root.root.asserted_states().into_iter().collect(),
            scm.saved_state_info.clone(),
        );
        if session.has_seen_subscription(sub) {
            let duplicate = duplicate_subscription_response(
                &root.root,
                sub,
                scm.clock.clone(),
                root.root.asserted_states().into_iter().collect(),
                true,
            );
            if duplicate.get("error").is_some() {
                return SessionResponse::immediate(vec![duplicate]);
            }
            response["warning"] = duplicate["warning"].clone();
            session.subscriptions_mut().unsubscribe(sub);
        }
        if let Err(err) = session.subscriptions_mut().register(
            sub,
            root.root.canonical_path().to_path_buf(),
            query.clone(),
            scm.clock.clone(),
            SubscriptionPolicies {
                defer,
                drop,
                defer_vcs,
            },
        ) {
            return SessionResponse::immediate(vec![command_error(&err)]);
        }
        session.remember_subscription(sub);
        let initial_files = initial.get("files").cloned().unwrap_or_else(|| json!([]));
        let initial_since = scm_initial_since(&scm.clock);

        SessionResponse::immediate(vec![
            response,
            unilateral_response(
                sub,
                root.root.canonical_path(),
                initial["is_fresh_instance"].as_bool().unwrap_or(false),
                scm.clock,
                Some(initial_since),
                scm.saved_state_info,
                initial_files,
            ),
        ])
    }

    fn handle_trigger(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'trigger'");
        }
        let Some(raw_trigger) = request.get(2) else {
            return command_error("not enough arguments for 'trigger'");
        };
        let trigger = if raw_trigger.is_string() {
            match build_legacy_trigger_definition(request) {
                Ok(trigger) => trigger,
                Err(err) => return command_error(&err),
            }
        } else {
            raw_trigger.clone()
        };
        match self.triggers.register(
            root.root.canonical_path(),
            trigger,
            root.root.current_clock_string(),
        ) {
            Ok((name, disposition)) => {
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                json!({
                    "version": crate::PROTOCOL_VERSION,
                    "triggerid": name,
                    "disposition": disposition.as_str(),
                })
            }
            Err(err) => command_error(&err),
        }
    }

    fn handle_trigger_del(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(name) = request.get(2).and_then(|value| value.as_str()) else {
            return command_error("expected 2nd parameter to be trigger name");
        };
        let deleted = self.triggers.remove(root.root.canonical_path(), name);
        if deleted {
            if let Err(err) = self.persist_state() {
                return command_error(&format!("failed to persist statefile: {err}"));
            }
            if let Err(err) = self.sync_cpp_delegate() {
                return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
            }
        }
        json!({"version":crate::PROTOCOL_VERSION, "deleted": deleted, "trigger": name})
    }

    fn handle_trigger_list(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let root = match self.resolve_root(request) {
            Some(root) => root,
            None => {
                let Some(path) = request_path(request) else {
                    return command_error(&watched_root_resolution_error(request));
                };
                let path = path.display();
                return command_error(&format!(
                    "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: directory {path} is not watched"
                ));
            }
        };
        json!({
            "version": crate::PROTOCOL_VERSION,
            "triggers": self.triggers.list(root.root.canonical_path()),
        })
    }

    fn handle_debug_poison(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let (path, options) = if let Some(path) = request.get(1).and_then(Value::as_str) {
            (path, request.get(2).and_then(Value::as_object))
        } else if let Some(options) = request.get(1).and_then(Value::as_object) {
            (
                options
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>"),
                Some(options),
            )
        } else {
            return command_error(
                "second argument to 'debug-poison' must be either a path string or an object",
            );
        };
        let syscall = options
            .and_then(|opts| opts.get("syscall"))
            .and_then(Value::as_str)
            .unwrap_or("debug-poison");
        let err = options
            .and_then(|opts| opts.get("message"))
            .and_then(Value::as_str)
            .map(std::io::Error::other)
            .unwrap_or_else(|| std::io::Error::other("Cannot allocate memory"));
        poison::set_poison_state(path, std::time::SystemTime::now(), syscall, &err);
        json!({
            "version": crate::PROTOCOL_VERSION,
            "poison": poison::poisoned_reason().unwrap_or_default(),
        })
    }

    fn handle_debug_root_status(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };

        let options = request.get(2).and_then(Value::as_object);
        if let Some(simulated_warning) = options
            .and_then(|opts| opts.get("simulate_warning"))
            .and_then(Value::as_str)
        {
            root.root.set_warning(Some(simulated_warning.to_string()));
            root.root.mark_recrawl_with_warning(
                "simulated warning",
                Some(simulated_warning.to_string()),
            );
        }
        if let Some(simulated_failure) = options
            .and_then(|opts| opts.get("simulate_failure"))
            .and_then(Value::as_str)
        {
            root.root
                .cancel_with_failure_reason(simulated_failure.to_string());
        }

        let recrawl_info = root.root.view().recrawl_info().map(|info| {
            json!({
                "reason": info.reason,
                "at_tick": info.at_tick,
                "warning": info.warning,
            })
        });

        json!({
            "version": crate::PROTOCOL_VERSION,
            "root": crate::protocol_value::path_value(root.root.canonical_path()),
            "root_status": debug_cmds::root_status(&root.root),
            "warning": root.root.warning(),
            "failure_reason": root.root.failure_reason(),
            "canceled": root.root.is_canceled(),
            "recrawl_info": recrawl_info,
        })
    }

    fn handle_debug_recrawl(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-recrawl'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        root.root.mark_debug_recrawl();
        self.pending_subscription_roots
            .insert(root.root.canonical_path().to_path_buf());
        json!({"version":crate::PROTOCOL_VERSION, "recrawl": true})
    }

    fn handle_debug_show_cursors(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-show-cursors'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        json!({"version":crate::PROTOCOL_VERSION, "cursors": root.root.view().named_cursors()})
    }

    fn handle_debug_ageout(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments for 'debug-ageout'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(min_age) = request.get(2).and_then(Value::as_i64) else {
            return command_error("third argument to 'debug-ageout' must be an integer");
        };
        root.root.view().perform_age_out(min_age);
        json!({"version":crate::PROTOCOL_VERSION, "ageout": true})
    }

    fn handle_debug_drop_privs(
        &self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments for 'debug-drop-privs'");
        }
        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'debug-drop-privs'");
        }
        json!({"version":crate::PROTOCOL_VERSION, "owner": session.drop_privileges()})
    }

    fn handle_debug_set_parallel_crawl(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments for 'debug-set-parallel-crawl'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(enabled) = request.get(2).and_then(Value::as_bool) else {
            return command_error("third argument to 'debug-set-parallel-crawl' must be a boolean");
        };
        root.root.set_parallel_crawl(enabled);
        json!({"version":crate::PROTOCOL_VERSION, "enable_parallel_crawl": root.root.parallel_crawl_enabled()})
    }

    fn handle_debug_set_subscriptions_paused(
        &self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-set-subscriptions-paused'");
        }
        let Some(paused) = request.get(1).and_then(Value::as_object) else {
            return command_error(
                "second argument to 'debug-set-subscriptions-paused' must be an object",
            );
        };
        match session.subscriptions_mut().debug_set_paused(paused) {
            Ok(paused) => json!({"version":crate::PROTOCOL_VERSION, "paused": paused}),
            Err(err) => command_error(&err),
        }
    }

    fn handle_debug_get_subscriptions(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        json!({
            "version":crate::PROTOCOL_VERSION,
            "root": crate::protocol_value::path_value(root.root.canonical_path()),
            "subscriptions": session.subscriptions().debug_subscriptions_for_root(root.root.canonical_path()),
            "unilateral_info": {"queued": 0},
        })
    }

    fn handle_debug_get_asserted_states(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let root_name = root.root.canonical_path().display().to_string();
        let mut states = root.root.asserted_states().into_iter().collect::<Vec<_>>();
        for session_states in self.daemon_session_asserted_states.values() {
            if let Some(asserted) = session_states.get(&root_name) {
                states.extend(asserted.iter().cloned());
            }
        }
        json!({
            "version":crate::PROTOCOL_VERSION,
            "root": crate::protocol_value::path_value(root.root.canonical_path()),
            "states": states,
        })
    }

    fn handle_debug_status(
        &self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        debug_status_response(
            request,
            &self.roots.active_roots(),
            session,
            &self.daemon_diagnostics,
        )
    }

    fn handle_debug_watcher_info(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        debug_cmds::watcher_info(&root.root)
    }

    fn handle_debug_watcher_info_clear(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        root.root.view().clear_watcher_debug_info();
        json!({"version":crate::PROTOCOL_VERSION})
    }

    fn handle_debug_cache_stats(
        &mut self,
        request: &[serde_json::Value],
        command: &str,
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error(&format!("wrong number of arguments for '{command}'"));
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        debug_cmds::cache_stats_response(&root.root, command)
    }

    fn handle_log_level(&self, request: &[serde_json::Value], command: &str) -> serde_json::Value {
        if request.len() != 2 {
            return command_error(&format!("wrong number of arguments to '{command}'"));
        }
        let Some(level) = request.get(1).and_then(Value::as_str) else {
            return command_error(&format!("invalid log level for '{command}'"));
        };
        let Some(level) = logging::LogLevel::parse(level) else {
            return command_error(&format!("invalid log level for '{command}'"));
        };
        logging::set_log_level(level);
        json!({"version":crate::PROTOCOL_VERSION, "log_level": level.as_str()})
    }

    fn handle_log(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments to 'log'");
        }
        let Some(level) = request.get(1).and_then(Value::as_str) else {
            return command_error("invalid log level for 'log'");
        };
        let Some(level) = logging::LogLevel::parse(level) else {
            return command_error("invalid log level for 'log'");
        };
        let Some(text) = request.get(2).and_then(Value::as_str) else {
            return command_error("expected argument 2 to be a string");
        };
        if let Err(err) = logging::write_log(level, text) {
            return command_error(&format!("failed to write log: {err}"));
        }
        json!({"version":crate::PROTOCOL_VERSION, "logged": true})
    }

    fn handle_get_log(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments to 'get-log'");
        }
        json!({
            "version": crate::PROTOCOL_VERSION,
            "log": logging::log_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        })
    }

    fn resolve_root(&self, request: &[serde_json::Value]) -> Option<RootResolution> {
        let path = request_path(request)?;
        let resolved = self.roots.resolve_exact(path).ok().flatten();
        if let Some(root) = resolved.as_ref() {
            root.root.note_client_activity();
        }
        resolved
    }

    /// Resolves the blocking cookie synchronization a read-only request needs,
    /// without waiting for it. The daemon performs the wait with the state lock
    /// released so a stalled watcher cannot freeze unrelated clients.
    ///
    /// Commands whose handlers mutate or validate state before synchronizing
    /// (`flush-subscriptions`, `state-enter`, `state-leave`) are deliberately
    /// excluded so their existing ordering is preserved.
    pub fn plan_request_sync(&self, request: &[serde_json::Value]) -> Option<RequestSync> {
        let cmd = request.first().and_then(Value::as_str)?;
        let timeout_ms = match cmd {
            COMMAND_CLOCK => {
                if !(request.len() == 2 || request.len() == 3) {
                    return None;
                }
                if let Some(opts) = request.get(2) {
                    if !opts.is_object() {
                        return None;
                    }
                }
                parse_sync_timeout_option(request.get(2), COMMAND_CLOCK)
                    .ok()
                    .flatten()?
            }
            COMMAND_FIND => {
                let query = build_legacy_find_query(request, 2, false).ok()?;
                crate::query::parse_query_sync_timeout(&query)
                    .ok()?
                    .unwrap_or(DEFAULT_SYNC_TIMEOUT_MS)
            }
            COMMAND_QUERY => {
                let query = request.get(2)?;
                if query_requests_scm(query) {
                    return None;
                }
                crate::query::parse_query_sync_timeout(query)
                    .ok()?
                    .unwrap_or(DEFAULT_SYNC_TIMEOUT_MS)
            }
            COMMAND_SINCE => {
                if request.len() < 3 {
                    return None;
                }
                request.get(2)?.as_str()?;
                DEFAULT_SYNC_TIMEOUT_MS
            }
            _ => return None,
        };
        if timeout_ms == 0 {
            return None;
        }
        let resolution = self.resolve_root(request)?;
        Some(RequestSync {
            root: resolution.root,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    pub fn set_prepared_sync(
        &mut self,
        root: Arc<WatchedRoot>,
        timeout: Duration,
        result: std::io::Result<SyncResult>,
    ) {
        self.prepared_sync = Some(PreparedSync {
            root,
            timeout,
            result,
        });
    }

    pub fn clear_prepared_sync(&mut self) {
        self.prepared_sync = None;
    }

    /// Returns a cookie sync result prepared by the daemon outside the state
    /// lock when both the root and timeout match, otherwise synchronizes
    /// inline. Matching the timeout keeps a prepared observation from being
    /// used for a request that asked for different synchronization.
    fn request_root_sync(
        &mut self,
        root: &Arc<WatchedRoot>,
        timeout: Duration,
    ) -> std::io::Result<SyncResult> {
        if let Some(prepared) = self.prepared_sync.take() {
            if Arc::ptr_eq(&prepared.root, root) && prepared.timeout == timeout {
                return prepared.result;
            }
            self.prepared_sync = Some(prepared);
        }
        root.sync_to_now(timeout)
    }

    pub fn apply_subscription_action_for_test(
        &mut self,
        name: &str,
        action: SubscriptionAction,
        current_clock: &str,
    ) {
        self.default_session
            .subscriptions_mut()
            .apply_action(name, action, current_clock);
    }

    pub fn subscription_since_for_test(&self, name: &str) -> Option<String> {
        self.default_session
            .subscriptions()
            .subscriptions
            .get(name)
            .map(|entry| entry.since_clock.clone())
    }

    pub fn roots_for_test(&self) -> &RootRegistry {
        &self.roots
    }

    pub fn sync_daemon_session_subscriptions(&mut self, session_id: u64, session: &ClientSession) {
        let subscriptions = session.subscriptions().clone();
        let roots = session
            .subscriptions()
            .subscriptions
            .values()
            .map(|entry| entry.root.clone())
            .collect::<BTreeSet<_>>();
        if roots.is_empty() {
            self.daemon_session_roots.remove(&session_id);
            self.daemon_session_subscriptions.remove(&session_id);
        } else {
            self.daemon_session_roots.insert(session_id, roots);
            self.daemon_session_subscriptions
                .insert(session_id, subscriptions);
        }
    }

    pub fn sync_daemon_session_asserted_states(
        &mut self,
        session_id: u64,
        session: &ClientSession,
    ) {
        let asserted_states = session.asserted_states().clone();
        if asserted_states.is_empty() {
            self.daemon_session_asserted_states.remove(&session_id);
        } else {
            self.daemon_session_asserted_states
                .insert(session_id, asserted_states);
        }
    }

    pub fn clear_daemon_session_subscriptions(&mut self, session_id: u64) {
        self.daemon_session_overflowed.remove(&session_id);
        self.daemon_session_roots.remove(&session_id);
        self.daemon_session_subscriptions.remove(&session_id);
        self.daemon_session_unilateral.remove(&session_id);
        if let Some(asserted_states) = self.daemon_session_asserted_states.remove(&session_id) {
            for (root_name, states) in asserted_states {
                if let Ok(Some(root)) = self.roots.resolve_existing(&root_name) {
                    for state in states {
                        root.root.set_asserted_state(&state, false);
                        self.queue_state_transition_for_daemon_sessions(StateTransition {
                            root: root.root.canonical_path(),
                            clock: &root.root.current_clock_string(),
                            name: &state,
                            metadata: None,
                            entering: false,
                            asserted_states: &root.root.asserted_states(),
                        });
                    }
                }
            }
        }
    }

    pub fn reconcile_daemon_session_subscriptions(
        &mut self,
        session_id: u64,
        session: &mut ClientSession,
    ) {
        self.prune_inactive_subscriptions(session);
        self.sync_daemon_session_subscriptions(session_id, session);
        self.sync_daemon_session_asserted_states(session_id, session);
    }

    pub fn drain_daemon_session_unilateral(
        &mut self,
        session_id: u64,
        session: &mut ClientSession,
    ) -> bool {
        if self.daemon_session_overflowed.contains(&session_id) {
            return true;
        }
        if let Some(subscriptions) = self.daemon_session_subscriptions.get(&session_id).cloned() {
            session.replace_subscriptions(subscriptions);
        }
        for envelope in self
            .daemon_session_unilateral
            .remove(&session_id)
            .unwrap_or_default()
        {
            if !session.try_queue_unilateral(envelope) {
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    pub fn has_daemon_subscription_root_for_test(&self, root: &std::path::Path) -> bool {
        self.daemon_session_roots
            .values()
            .any(|roots| roots.contains(root))
    }

    pub fn apply_watcher_outcome_for_test(
        &mut self,
        path: &std::path::Path,
        outcome: WatcherOutcome,
    ) -> bool {
        self.apply_watcher_outcome(path, outcome)
            .expect("failed to apply watcher outcome")
    }

    pub fn apply_watcher_outcome(
        &mut self,
        path: &std::path::Path,
        outcome: WatcherOutcome,
    ) -> std::io::Result<bool> {
        let Some(root) = self.roots.resolve_existing(path).ok().flatten() else {
            return Ok(false);
        };
        if !matches!(outcome, WatcherOutcome::CancelRoot) {
            self.pending_subscription_roots
                .insert(root.root.canonical_path().to_path_buf());
        }
        root.root.apply_watcher_outcome(outcome.clone());
        self.triggers
            .record_watcher_outcome(root.root.canonical_path(), &outcome);
        if matches!(outcome, WatcherOutcome::CancelRoot) {
            self.triggers.remove_root(root.root.canonical_path());
            self.purge_root_subscriptions(root.root.canonical_path());
            self.persist_state()?;
            self.sync_cpp_delegate()?;
            return Ok(true);
        }
        if !root.root.has_backend() {
            if let Err(err) = self
                .triggers
                .execute_pending(root.root.canonical_path(), root.root.view())
            {
                let _ = crate::logging::write_log(
                    crate::logging::LogLevel::Err,
                    &format!(
                        "trigger execution failed for {}: {err}",
                        root.root.canonical_path().display()
                    ),
                );
            }
        }
        // This method is also the synchronous watcher-event seam used by
        // embedders and tests. Its event must wake live subscriptions just as
        // an outcome consumed by `poll_runtime_activity` does.
        self.queue_live_subscription_updates_for_root(&root.root);
        Ok(true)
    }

    fn queue_live_subscription_updates_for_root(&mut self, root: &crate::root::WatchedRoot) {
        let root_path = root.canonical_path();
        let Some(_) = self.pending_subscription_roots.take(root_path) else {
            return;
        };

        let session_ids = self
            .daemon_session_roots
            .iter()
            .filter(|(_, roots)| roots.contains(root_path))
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();

        let mut queued = Vec::new();
        for session_id in session_ids {
            let Some(registry) = self.daemon_session_subscriptions.get_mut(&session_id) else {
                continue;
            };

            let selected_names = registry
                .subscriptions
                .iter()
                .filter(|(_, entry)| entry.root.as_path() == root_path)
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();

            let mut envelopes = Vec::new();
            for name in selected_names {
                let Some(entry) = registry.subscriptions.get(&name).cloned() else {
                    continue;
                };
                if entry.dropped || entry.deferred || entry.debug_paused {
                    continue;
                }
                if entry.defer_vcs && vcs_lock_exists(root.canonical_path()) {
                    if let Some(entry) = registry.subscriptions.get_mut(&name) {
                        entry.deferred = true;
                    }
                    continue;
                }

                let query = subscription_query_for_delivery(&entry.query, &entry.since);
                let scm = query_requests_scm(&query)
                    .then(|| {
                        resolve_scm_query(
                            root.canonical_path(),
                            &query,
                            &root.current_clock_string(),
                        )
                    })
                    .transpose();
                let scm = match scm {
                    Ok(scm) => scm,
                    Err(_) => continue,
                };
                let mut effective_query = query.clone();
                if let Some(clock) = scm
                    .as_ref()
                    .and_then(|scm| scm.since_clock_override.as_ref())
                {
                    if let Some(query_object) = effective_query.as_object_mut() {
                        query_object.insert("since".to_string(), json!(clock));
                    }
                }
                let result = crate::query::execute_query(
                    root.view(),
                    &effective_query,
                    scm.as_ref().and_then(|scm| scm.saved_state_info.clone()),
                    &[],
                    scm.as_ref().and_then(|scm| scm.changed_files.as_ref()),
                    scm.as_ref()
                        .is_some_and(|scm| scm.always_include_directories_supported),
                );
                let clock = scm
                    .as_ref()
                    .map(|scm| scm.clock.clone())
                    .unwrap_or_else(|| result["clock"].clone());
                let files = if scm.is_some() {
                    wrap_name_string_files(result["files"].clone())
                } else {
                    result["files"].clone()
                };
                let is_fresh_instance = result["is_fresh_instance"].as_bool().unwrap_or(false);
                let warning = root.warning().map(Value::String);
                registry.set_since_value(&name, clock.clone());

                if files.as_array().is_some_and(|files| !files.is_empty())
                    || is_fresh_instance
                    || warning.is_some()
                {
                    let mut response = unilateral_response(
                        &name,
                        root.canonical_path(),
                        is_fresh_instance,
                        clock,
                        Some(entry.since.clone()),
                        None,
                        files,
                    );
                    if let Some(warning) = warning {
                        response["warning"] = warning;
                    }
                    envelopes.push(response);
                    if envelopes.len() > crate::session::MAX_PENDING_UNILATERAL {
                        break;
                    }
                }
            }

            if !envelopes.is_empty() {
                queued.push((session_id, envelopes));
            }
        }
        for (session_id, envelopes) in queued {
            self.queue_daemon_session_unilateral(session_id, envelopes);
        }
    }

    fn sync_root_for_request(&mut self, root: &crate::root::WatchedRoot) -> Result<(), String> {
        let outcomes = root
            .sync_from_backend()
            .map_err(|err| format!("failed to process watcher events: {err}"))?;
        let root_path = root.canonical_path();
        let mut canceled = false;

        for outcome in outcomes {
            if !matches!(outcome, WatcherOutcome::CancelRoot) {
                self.pending_subscription_roots
                    .insert(root_path.to_path_buf());
            }
            self.triggers.record_watcher_outcome(root_path, &outcome);
            if matches!(outcome, WatcherOutcome::CancelRoot) {
                self.triggers.remove_root(root_path);
                canceled = true;
            }
        }

        if canceled || root.is_canceled() {
            self.purge_root_subscriptions(root_path);
            self.persist_state()
                .map_err(|err| format!("failed to persist statefile after cancel: {err}"))?;
            self.sync_cpp_delegate().map_err(|err| {
                format!("failed to sync delegated C++ daemon after cancel: {err}")
            })?;
            return Ok(());
        }

        if self.triggers.has_pending(root_path) && self.triggers.has_running(root_path) {
            self.triggers
                .execute_pending(root_path, root.view())
                .map_err(|err| {
                    format!(
                        "trigger execution failed for {}: {err}",
                        root_path.display()
                    )
                })?;
        }
        self.queue_live_subscription_updates_for_root(root);

        Ok(())
    }

    fn cancel_root_daemon_subscriptions(&mut self, root: &std::path::Path) {
        self.pending_subscription_roots.remove(root);
        let session_ids = self
            .daemon_session_subscriptions
            .iter()
            .filter(|(_, registry)| {
                registry
                    .subscriptions
                    .values()
                    .any(|entry| entry.root.as_path() == root)
            })
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();

        for session_id in session_ids {
            let (removed, registry_empty) = {
                let Some(registry) = self.daemon_session_subscriptions.get_mut(&session_id) else {
                    continue;
                };
                let removed = registry
                    .subscriptions
                    .iter()
                    .filter(|(_, entry)| entry.root.as_path() == root)
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                registry
                    .subscriptions
                    .retain(|_, entry| entry.root.as_path() != root);
                (removed, registry.subscriptions.is_empty())
            };

            if removed.is_empty() {
                continue;
            }

            self.queue_daemon_session_unilateral(
                session_id,
                removed.iter().map(|name| {
                    json!({
                        "version": crate::PROTOCOL_VERSION,
                        "subscription": name,
                        "unilateral": true,
                        "canceled": true,
                    })
                }),
            );

            if registry_empty {
                self.daemon_session_subscriptions.remove(&session_id);
            }
        }
    }

    pub fn poll_runtime_activity(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if signals::consume_reload_request() {
            if let Err(err) = config::reload_global_config() {
                errors.push(format!("failed to reload global config: {err}"));
            }
        }
        for root in self.roots.active_roots() {
            if let Err(err) = self.triggers.reap_finished(root.canonical_path()) {
                errors.push(format!(
                    "failed to reap trigger processes for {}: {err}",
                    root.canonical_path().display()
                ));
            }
            let mut canceled_during_poll = false;
            let mut saw_watcher_outcome = false;
            match root.sync_from_backend() {
                Ok(outcomes) => {
                    for outcome in outcomes {
                        saw_watcher_outcome = true;
                        if !matches!(outcome, WatcherOutcome::CancelRoot) {
                            self.pending_subscription_roots
                                .insert(root.canonical_path().to_path_buf());
                        }
                        self.triggers
                            .record_watcher_outcome(root.canonical_path(), &outcome);
                        if matches!(outcome, WatcherOutcome::CancelRoot) {
                            self.triggers.remove_root(root.canonical_path());
                            canceled_during_poll = true;
                        }
                    }
                }
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::PermissionDenied {
                        root.cancel_with_failure_reason(format!(
                            "sync_from_backend({}) -> {}. Root is inaccessible; cancelling watch",
                            root.canonical_path().display(),
                            err
                        ));
                    } else {
                        root.set_warning(Some(format!(
                            "sync_from_backend({}) -> {}. Marking this portion of the tree deleted",
                            root.canonical_path().display(),
                            err
                        )));
                    }
                    errors.push(format!(
                        "failed to process watcher events for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            }

            if canceled_during_poll {
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            if root.is_canceled() {
                self.triggers.remove_root(root.canonical_path());
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            let has_triggers = !self.triggers.list(root.canonical_path()).is_empty();
            let has_subscribers = self.has_subscribers_for_root(root.canonical_path());
            let should_reap_idle = match root.should_reap_idle(has_triggers, has_subscribers) {
                Ok(should_reap_idle) => should_reap_idle,
                Err(err) => {
                    errors.push(format!(
                        "failed to read idle reap config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };
            if should_reap_idle {
                root.cancel_with_failure_reason(
                    "root was idle for longer than idle_reap_age_seconds".to_string(),
                );
                self.triggers.remove_root(root.canonical_path());
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after idle reap for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after idle reap for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            let gc_age = match root.gc_age_seconds() {
                Ok(gc_age) => gc_age,
                Err(err) => {
                    errors.push(format!(
                        "failed to read gc_age_seconds config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };
            let gc_interval = match root.gc_interval_seconds() {
                Ok(gc_interval) => gc_interval,
                Err(err) => {
                    errors.push(format!(
                        "failed to read gc_interval_seconds config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };

            root.view().consider_age_out(gc_age, gc_interval);

            // The configured local `settle` period is a genuine quiet window:
            // every watcher event updates the root activity timestamp, so a
            // trigger batch is only dispatched once the watcher has been idle
            // for the configured period. A watcher event must not bypass this.
            let settle_ready = root.poll_settle_ready(root.settle_period());
            let has_pending_triggers = self.triggers.has_pending(root.canonical_path());
            let trigger_overlap_ready =
                has_pending_triggers && self.triggers.has_running(root.canonical_path());
            let warning_update_ready = saw_watcher_outcome && root.warning().is_some();
            let execute_triggers = settle_ready || trigger_overlap_ready;
            // A regular watcher event must wake subscriptions on its own, even
            // while trigger dispatch is still waiting for the settle period.
            if saw_watcher_outcome || warning_update_ready || execute_triggers {
                if execute_triggers {
                    if let Err(err) = self
                        .triggers
                        .execute_pending(root.canonical_path(), root.view())
                    {
                        errors.push(format!(
                            "trigger execution failed for {}: {err}",
                            root.canonical_path().display()
                        ));
                    }
                }
                self.queue_live_subscription_updates_for_root(&root);
            }
        }
        errors
    }

    pub fn should_proxy_saved_state_subscription(&self, request: &[serde_json::Value]) -> bool {
        // The delegated C++ daemon is Unix-socket-only; on other platforms there
        // is nothing to proxy to.
        #[cfg(unix)]
        let has_delegate = self.cpp_delegate.is_some();
        #[cfg(not(unix))]
        let has_delegate = false;
        has_delegate
            && request.first().and_then(Value::as_str) == Some(COMMAND_SUBSCRIBE)
            && request.get(3).is_some_and(query_requests_scm)
            && request
                .get(3)
                .and_then(Value::as_object)
                .and_then(|query| query.get("since"))
                .and_then(Value::as_object)
                .and_then(|since| since.get("scm"))
                .and_then(Value::as_object)
                .is_some_and(|scm| scm.get("saved-state").is_some())
    }

    #[cfg(unix)]
    pub fn open_cpp_delegate_stream(&self) -> std::io::Result<Option<UnixStream>> {
        self.cpp_delegate
            .as_ref()
            .map(|delegate| delegate.connect())
            .transpose()
    }

    #[cfg(unix)]
    pub fn configure_cpp_delegate(&mut self, delegate: CppDelegate) -> std::io::Result<()> {
        self.cpp_delegate = Some(delegate);
        self.sync_cpp_delegate()
    }

    fn persist_state(&self) -> std::io::Result<()> {
        if !self.statefile_writable {
            return Ok(());
        }
        let Some(path) = self.statefile.as_ref() else {
            return Ok(());
        };
        persistence::save_statefile(path, &self.roots, &self.triggers)
    }

    #[cfg(unix)]
    fn sync_cpp_delegate(&self) -> std::io::Result<()> {
        let Some(delegate) = self.cpp_delegate.as_ref() else {
            return Ok(());
        };
        delegate.sync(&self.roots, &self.triggers)
    }

    #[cfg(not(unix))]
    fn sync_cpp_delegate(&self) -> std::io::Result<()> {
        Ok(())
    }

    pub fn persist_and_sync(&self) -> std::io::Result<()> {
        self.persist_state()?;
        self.sync_cpp_delegate()
    }

    fn has_subscribers_for_root(&self, root: &std::path::Path) -> bool {
        self.default_session
            .subscriptions()
            .subscriptions
            .values()
            .any(|entry| entry.root.as_path() == root)
            || self
                .daemon_session_roots
                .values()
                .any(|roots| roots.contains(root))
    }

    fn purge_root_subscriptions(&mut self, root: &std::path::Path) {
        self.cancel_root_daemon_subscriptions(root);
        self.default_session.remove_subscriptions_for_root(root);
        self.daemon_session_roots.retain(|_, roots| {
            roots.remove(root);
            !roots.is_empty()
        });
    }

    fn prune_inactive_subscriptions(&self, session: &mut ClientSession) {
        let inactive_roots = session
            .subscriptions()
            .subscriptions
            .values()
            .filter(|entry| {
                self.roots
                    .resolve_existing(&entry.root)
                    .ok()
                    .flatten()
                    .is_none()
            })
            .map(|entry| entry.root.clone())
            .collect::<BTreeSet<_>>();
        for root in inactive_roots {
            session.remove_subscriptions_for_root(&root);
        }
    }
}

pub fn handle_client_mode_request(
    request: &[serde_json::Value],
    sockname: &str,
) -> Option<Vec<serde_json::Value>> {
    let cmd = match validate_request_slice(request) {
        Ok(cmd) => cmd,
        Err(err) => return Some(vec![err]),
    };
    match cmd {
        COMMAND_VERSION => Some(vec![version_response(request)]),
        COMMAND_LIST_CAPABILITIES => Some(vec![json!({
            "version": crate::PROTOCOL_VERSION,
            "capabilities": capability_list(),
        })]),
        COMMAND_GET_SOCKNAME => Some(vec![get_sockname_response(sockname)]),
        COMMAND_FIND => Some(vec![handle_client_mode_find(request)]),
        COMMAND_QUERY if !request.get(2).is_some_and(query_requests_scm) => {
            Some(vec![handle_client_mode_query(request)])
        }
        _ => None,
    }
}

fn get_sockname_response(sockname: &str) -> serde_json::Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "sockname": sockname,
    })
}

fn unknown_command(cmd: &str) -> serde_json::Value {
    json!({
        "version":crate::PROTOCOL_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: unknown command {}", cmd)
    })
}

pub fn parse_untyped_request(
    request: serde_json::Value,
) -> Result<Vec<serde_json::Value>, serde_json::Value> {
    let serde_json::Value::Array(request) = request else {
        return Err(command_validation_error(
            "invalid command (expected an array with some elements!)",
        ));
    };

    validate_request_slice(&request).map_err(|err| err.clone())?;
    Ok(request)
}

fn validate_request_slice(request: &[serde_json::Value]) -> Result<&str, serde_json::Value> {
    if request.is_empty() {
        return Err(command_validation_error(
            "invalid command (expected an array with some elements!)",
        ));
    }

    request
        .first()
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            command_validation_error("invalid command: expected element 0 to be the command name")
        })
}

fn command_validation_error(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: {message}")
    })
}

fn handle_client_mode_find(request: &[serde_json::Value]) -> serde_json::Value {
    if request.len() < 2 {
        return command_error("not enough arguments for 'find'");
    }

    let Some(root) = resolve_root_for_client_mode(request) else {
        return command_error(&watched_root_resolution_error(request));
    };

    let query = match build_legacy_find_query(request, 2, true) {
        Ok(query) => inject_relative_root(&query, root.relative_path.as_deref()),
        Err(err) => return query_parse_error(&err),
    };

    let response = crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
    json!({
        "version": crate::PROTOCOL_VERSION,
        "clock": response["clock"].clone(),
        "files": response["files"].clone(),
    })
}

fn handle_client_mode_query(request: &[serde_json::Value]) -> serde_json::Value {
    if request.len() != 3 {
        return command_error("wrong number of arguments for 'query', expected 3");
    }

    let Some(root) = resolve_root_for_client_mode(request) else {
        return command_error(&watched_root_resolution_error(request));
    };
    let Some(query) = request.get(2) else {
        return command_error("expected query object as third argument");
    };

    let query = inject_relative_root(query, root.relative_path.as_deref());
    let mut response =
        crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
    remove_query_debug(&mut response);
    response
}

fn resolve_root_for_client_mode(request: &[serde_json::Value]) -> Option<RootResolution> {
    let path = request_path(request)?;
    let mut roots = RootRegistry::default();
    let resolution = roots.watch_project_path(path).ok()?;
    resolution.root.mark_ready();
    Some(resolution)
}

fn inject_relative_root(
    query: &serde_json::Value,
    relative_path: Option<&std::path::Path>,
) -> serde_json::Value {
    let Some(relative_path) = relative_path else {
        return query.clone();
    };
    let Some(query_obj) = query.as_object() else {
        return query.clone();
    };

    let mut query_obj = query_obj.clone();
    let relative_root = match query_obj.get("relative_root") {
        Some(existing) => match crate::protocol_value::path_from_value(existing) {
            Some(existing) => relative_path.join(existing),
            None => relative_path.to_path_buf(),
        },
        None => relative_path.to_path_buf(),
    };
    query_obj.insert(
        "relative_root".to_string(),
        crate::protocol_value::path_value(&relative_root),
    );
    serde_json::Value::Object(query_obj)
}

pub(crate) fn debug_status_response(
    request: &[serde_json::Value],
    roots: &[Arc<WatchedRoot>],
    session: &ClientSession,
    diagnostics: &DaemonDiagnostics,
) -> serde_json::Value {
    if request.len() != 1 {
        return command_error("wrong number of arguments for 'debug-status'");
    }
    if let Some(reason) = poison::poisoned_reason() {
        return command_error(&reason);
    }
    debug_cmds::debug_status_with_diagnostics(roots, session, diagnostics)
}

fn command_error(message: &str) -> serde_json::Value {
    json!({"version":crate::PROTOCOL_VERSION, "error": message})
}

fn remove_query_debug(response: &mut serde_json::Value) {
    if let Some(response) = response.as_object_mut() {
        response.remove("debug");
    }
}

fn attach_root_warning(response: &mut serde_json::Value, warning: Option<String>) {
    let Some(warning) = warning else {
        return;
    };
    if let Some(object) = response.as_object_mut() {
        object.insert("warning".to_string(), json!(warning));
    }
}

fn query_parse_error(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("watchman::QueryParseError: failed to parse query: {message}")
    })
}

fn query_error(message: &str) -> serde_json::Value {
    if message.starts_with("watchman::") {
        return command_error(message);
    }
    query_parse_error(message)
}

fn request_path(request: &[serde_json::Value]) -> Option<PathBuf> {
    request.get(1).and_then(path_argument)
}

/// Extracts a path argument from a protocol value. Valid UTF-8 strings are
/// ordinary text; a tagged byte string (see [`crate::protocol_value`]) carries
/// the raw Unix path bytes losslessly.
fn path_argument(value: &serde_json::Value) -> Option<PathBuf> {
    crate::protocol_value::path_from_value(value)
}

fn request_root_path(request: &[serde_json::Value]) -> Result<PathBuf, &'static str> {
    let Some(path) = request_path(request) else {
        return Err("second argument must be a string expressing an absolute root path");
    };
    if !path.is_absolute() {
        return Err("root path must be absolute");
    }
    Ok(path)
}

fn build_legacy_trigger_definition(request: &[Value]) -> Result<Value, String> {
    let name = request
        .get(2)
        .and_then(|value| value.as_str())
        .ok_or_else(|| "expected trigger name as third argument".to_string())?;
    let separator = request
        .iter()
        .enumerate()
        .skip(3)
        .find_map(|(index, value)| (value.as_str() == Some("--")).then_some(index))
        .ok_or_else(|| "no command was specified".to_string())?;
    let mut terms = Vec::new();
    for value in &request[3..separator] {
        let pattern = value
            .as_str()
            .ok_or_else(|| "legacy trigger patterns must be strings".to_string())?;
        terms.push(json!(["match", pattern, "wholename"]));
    }

    if separator + 1 >= request.len() {
        return Err("no command was specified".to_string());
    }
    let mut command = Vec::new();
    for value in &request[(separator + 1)..] {
        let arg = value.as_str().ok_or_else(|| {
            "failed to parse query: rule @ position 4 is not a string value".to_string()
        })?;
        command.push(Value::String(arg.to_string()));
    }

    let mut expression = vec![Value::String("anyof".to_string())];
    expression.extend(terms);

    Ok(json!({
        "name": name,
        "append_files": true,
        "stdin": ["name", "exists", "new", "size", "mode"],
        "expression": expression,
        "command": command,
    }))
}

fn build_legacy_find_query(
    request: &[Value],
    start: usize,
    client_mode: bool,
) -> Result<Value, String> {
    let mut include = true;
    let mut negated = false;
    let mut term_name = "match";
    let mut included_terms = Vec::new();
    let mut excluded_terms = Vec::new();

    for (index, value) in request.iter().enumerate().skip(start) {
        if value.as_str().is_none() {
            return Err(format!("rule @ position {} is not a string value", index));
        }
    }

    for value in request.iter().skip(start) {
        let arg = value.as_str().expect("checked above");
        if arg == "--" {
            break;
        }
        if arg == "-X" {
            include = false;
            continue;
        }
        if arg == "-I" {
            include = true;
            continue;
        }
        if arg == "!" {
            negated = true;
            continue;
        }
        if arg == "-P" {
            term_name = "ipcre";
            continue;
        }
        if arg == "-p" {
            term_name = "pcre";
            continue;
        }

        let mut term = json!([term_name, arg, "wholename"]);
        if negated {
            term = json!(["not", term]);
        }
        if include {
            included_terms.push(term);
        } else {
            excluded_terms.push(term);
        }
        negated = false;
        term_name = "match";
    }

    let expression = match (included_terms.is_empty(), excluded_terms.is_empty()) {
        (true, true) => None,
        (false, true) => Some(json!(prepend_anyof(included_terms))),
        (true, false) => Some(json!(["not", prepend_anyof(excluded_terms)])),
        (false, false) => Some(json!([
            "allof",
            ["not", prepend_anyof(excluded_terms)],
            prepend_anyof(included_terms)
        ])),
    };

    let mut query = serde_json::Map::new();
    if let Some(expression) = expression {
        query.insert("expression".to_string(), expression);
    }
    query.insert("fields".to_string(), json!(DEFAULT_LEGACY_FIND_FIELDS));
    if client_mode {
        query.insert("sync_timeout".to_string(), json!(0));
    }
    Ok(Value::Object(query))
}

fn prepend_anyof(mut terms: Vec<Value>) -> Vec<Value> {
    let mut expression = Vec::with_capacity(terms.len() + 1);
    expression.push(Value::String("anyof".to_string()));
    expression.append(&mut terms);
    expression
}

fn query_requests_scm(query: &Value) -> bool {
    query
        .as_object()
        .and_then(|query| query.get("since"))
        .and_then(|since| since.as_object())
        .and_then(|since| since.get("scm"))
        .is_some()
}

struct ResolvedScmQuery {
    clock: Value,
    saved_state_info: Option<Value>,
    changed_files: Option<BTreeSet<PathBuf>>,
    since_clock_override: Option<String>,
    always_include_directories_supported: bool,
}

fn resolve_scm_query(
    watched_root: &std::path::Path,
    query: &Value,
    current_clock: &str,
) -> Result<ResolvedScmQuery, String> {
    let query_object = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    let since = query_object
        .get("since")
        .and_then(|since| since.as_object())
        .ok_or_else(|| "source control clock must be an object".to_string())?;
    let scm = since
        .get("scm")
        .and_then(|scm| scm.as_object())
        .ok_or_else(|| "source control clock must be an object".to_string())?;
    let prior_clock = since
        .get("clock")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let prior_mergebase = scm.get("mergebase").and_then(Value::as_str);
    let mergebase_with = scm
        .get("mergebase-with")
        .and_then(Value::as_str)
        .ok_or_else(|| "key 'mergebase-with' is not present in this json object".to_string())?;
    let request_id = match query_object.get("request_id") {
        Some(Value::String(request_id)) => Some(request_id.as_str()),
        Some(_) => return Err("'request_id' must be a string".to_string()),
        None => None,
    };
    let ScmQueryResult {
        mergebase_with,
        mergebase,
        changed_files,
        always_include_directories_supported,
    } = crate::scm::query_changed_files(watched_root, mergebase_with, request_id)?;
    let mut changed_files = Some(changed_files);

    let mut saved_state_info = None;
    let mut saved_state_clock = None;
    if let Some(saved_state) = scm.get("saved-state").and_then(Value::as_object) {
        let lookup =
            crate::saved_state::lookup_local_saved_state(watched_root, saved_state, &mergebase)?;
        if let Some(commit_id) = lookup.commit_id.as_deref() {
            changed_files = Some(crate::scm::changed_files_since(watched_root, commit_id)?);
        } else if query_object
            .get("fail_if_no_saved_state")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(
                "watchman::QueryExecError: query failed: The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error"
                    .to_string(),
            );
        } else {
            changed_files = None;
        }
        saved_state_clock = Some(lookup.clock_saved_state);
        saved_state_info = Some(lookup.info);
    }

    let since_clock_override =
        if saved_state_info.is_none() && prior_mergebase == Some(mergebase.as_str()) {
            prior_clock
        } else {
            None
        };
    if since_clock_override.is_some() {
        changed_files = None;
    }

    let mut scm_payload = serde_json::Map::new();
    scm_payload.insert("mergebase".to_string(), json!(mergebase));
    scm_payload.insert("mergebase-with".to_string(), json!(mergebase_with));
    if let Some(saved_state_clock) = saved_state_clock {
        scm_payload.insert("saved-state".to_string(), saved_state_clock);
    }

    Ok(ResolvedScmQuery {
        clock: json!({"clock": current_clock, "scm": scm_payload}),
        saved_state_info,
        changed_files,
        since_clock_override,
        always_include_directories_supported,
    })
}

type SubscribePolicySelection = (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
    bool,
);

fn subscribe_policies(query: &serde_json::Value) -> Result<SubscribePolicySelection, String> {
    let Some(query) = query.as_object() else {
        return Err("query must be an object".to_string());
    };

    let parse_state_names = |name: &str| {
        let Some(value) = query.get(name) else {
            return Ok(Default::default());
        };
        let Some(entries) = value.as_array() else {
            return Err(format!("{name} field must be an array of strings"));
        };
        entries
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(ToString::to_string)
                    .ok_or_else(|| format!("{name} field must be an array of strings"))
            })
            .collect()
    };

    let defer = parse_state_names("defer")?;
    let drop = parse_state_names("drop")?;
    let defer_vcs = match query.get("defer_vcs") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err("defer_vcs must be a boolean".to_string()),
    };
    Ok((defer, drop, defer_vcs))
}

fn parse_subscription_selection(
    raw: &serde_json::Value,
) -> Result<std::collections::BTreeSet<String>, String> {
    let Some(entries) = raw.as_array() else {
        return Err(
            "the subscriptions option passed to 'flush-subscriptions' must be an array".to_string(),
        );
    };
    let mut out = std::collections::BTreeSet::new();
    for entry in entries {
        let Some(name) = entry.as_str() else {
            return Err(
                "the subscriptions option passed to 'flush-subscriptions' must contain strings"
                    .to_string(),
            );
        };
        out.insert(name.to_string());
    }
    Ok(out)
}

fn vcs_lock_exists(root: &std::path::Path) -> bool {
    root.join(".hg/wlock").exists()
}

fn scm_initial_since(clock: &Value) -> Value {
    let scm = clock
        .get("scm")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut initial_scm = serde_json::Map::new();
    if let Some(mergebase_with) = scm.get("mergebase-with") {
        initial_scm.insert("mergebase-with".to_string(), mergebase_with.clone());
    }
    initial_scm.insert("mergebase".to_string(), json!(""));
    json!({
        "clock": clock.get("clock").cloned().unwrap_or_else(|| json!("")),
        "scm": initial_scm,
    })
}

fn wrap_name_string_files(files: Value) -> Value {
    let Value::Array(files) = files else {
        return files;
    };
    Value::Array(
        files
            .into_iter()
            .map(|file| {
                // A non-UTF-8 name is carried as a tagged byte string, not a
                // JSON string, but it is still a bare name and must be wrapped.
                if file.is_string() || crate::protocol_value::as_byte_string(&file).is_some() {
                    json!({"name": file})
                } else {
                    file
                }
            })
            .collect(),
    )
}

fn subscribe_response(
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
    saved_state_info: Option<Value>,
) -> Value {
    let mut response = json!({
        "version":crate::PROTOCOL_VERSION,
        "subscribe":name,
        "clock":clock,
        "asserted-states":asserted_states,
    });
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

fn subscribe_duplicate_warning_response(
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
) -> Value {
    let mut response = subscribe_response(name, clock, asserted_states, None);
    response["warning"] = json!(format!("subscription name '{}' is not unique", name));
    response
}

fn duplicate_subscription_response(
    root: &crate::root::WatchedRoot,
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
    reject_when_enforced: bool,
) -> Value {
    match root.enforce_unique_subscription_names() {
        Ok(true) if reject_when_enforced => {
            command_error(&format!("subscription name '{}' is not unique", name))
        }
        Ok(_) => subscribe_duplicate_warning_response(name, clock, asserted_states),
        Err(err) => command_error(&format!("failed to load config: {err}")),
    }
}

fn unilateral_response(
    name: &str,
    root: &std::path::Path,
    is_fresh_instance: bool,
    clock: Value,
    since: Option<Value>,
    saved_state_info: Option<Value>,
    files: Value,
) -> Value {
    let mut response = json!({
        "version":crate::PROTOCOL_VERSION,
        "subscription":name,
        "root":crate::protocol_value::path_value(root),
        "unilateral":true,
        "is_fresh_instance":is_fresh_instance,
        "clock":clock,
    });
    if !files.as_array().is_some_and(Vec::is_empty) {
        response["files"] = files;
    }
    if let Some(since) = since {
        response["since"] = since;
    }
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

fn subscription_query_for_delivery(query: &Value, since: &Value) -> Value {
    let mut query = query.as_object().cloned().unwrap_or_default();
    query.insert("since".to_string(), since.clone());
    Value::Object(query)
}

fn version_response(request: &[serde_json::Value]) -> serde_json::Value {
    let options = request.get(1).and_then(|v| v.as_object());
    let optional = options
        .and_then(|m| m.get("optional"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let required = options
        .and_then(|m| m.get("required"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let requested_capabilities = !optional.is_empty() || !required.is_empty();

    let mut capabilities = serde_json::Map::new();
    for name in optional.iter().chain(required.iter()) {
        if let Some(name) = name.as_str() {
            capabilities.insert(
                name.to_string(),
                serde_json::Value::Bool(capability_supported(name)),
            );
        }
    }

    let unsupported_required: Vec<String> = required
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|name| !capability_supported(name))
        .map(ToOwned::to_owned)
        .collect();

    let mut response = serde_json::Map::new();
    response.insert(
        "version".to_string(),
        serde_json::Value::String(crate::PROTOCOL_VERSION.to_string()),
    );
    if requested_capabilities {
        response.insert(
            "capabilities".to_string(),
            serde_json::Value::Object(capabilities),
        );
    }
    if !unsupported_required.is_empty() {
        response.insert(
            "error".to_string(),
            serde_json::Value::String(format!(
                "client required capabilities [{}] not supported by this server",
                unsupported_required.join(", ")
            )),
        );
    }
    serde_json::Value::Object(response)
}

fn capability_supported(name: &str) -> bool {
    WATCHER_CAPABILITY == Some(name) || SUPPORTED_CAPABILITIES.contains(&name)
}

fn capability_list() -> Vec<&'static str> {
    let mut capabilities = SUPPORTED_CAPABILITIES.to_vec();
    if let Some(watcher_capability) = WATCHER_CAPABILITY {
        capabilities.push(watcher_capability);
    }
    capabilities
}

struct StateArgument {
    name: String,
    metadata: Option<Value>,
    sync_timeout: Option<u64>,
    notify_transition: bool,
}

fn parse_state_argument(
    request: &[serde_json::Value],
    command: &str,
) -> Result<StateArgument, String> {
    if request.len() != 3 {
        return Err(format!(
            "invalid number of arguments, expected 3, got {}",
            request.len()
        ));
    }

    let Some(state_arg) = request.get(2) else {
        return Err("state name is required".to_string());
    };

    if let Some(name) = state_arg.as_str() {
        return Ok(StateArgument {
            name: name.to_string(),
            metadata: None,
            sync_timeout: None,
            notify_transition: true,
        });
    }

    let Some(name) = state_arg
        .as_object()
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
    else {
        return Err("state name is required".to_string());
    };

    let sync_timeout = state_arg.get("sync_timeout");
    let notify_transition = !(command == COMMAND_STATE_ENTER
        && sync_timeout.is_some()
        && sync_timeout.and_then(Value::as_i64).is_none()
        && sync_timeout.and_then(Value::as_u64).is_none());

    Ok(StateArgument {
        name: name.to_string(),
        metadata: state_arg.get("metadata").cloned(),
        sync_timeout: parse_state_sync_timeout_option(sync_timeout)?,
        notify_transition,
    })
}

fn parse_state_sync_timeout_option(sync_timeout: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = sync_timeout else {
        return Ok(None);
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err("sync_timeout must be >= 0".to_string())
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        return Ok(Some(sync_timeout));
    }

    Ok(None)
}

fn parse_sync_timeout_option(
    options: Option<&Value>,
    command: &str,
) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = options.and_then(|value| value.get("sync_timeout")) else {
        return Ok(None);
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err(format!(
                "the sync_timeout option passed to '{}' must be a non-negative integer",
                command
            ))
        } else if sync_timeout as u64 > MAX_SYNC_TIMEOUT_MS {
            Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                command, MAX_SYNC_TIMEOUT_MS
            ))
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        if sync_timeout > MAX_SYNC_TIMEOUT_MS {
            return Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                command, MAX_SYNC_TIMEOUT_MS
            ));
        }
        return Ok(Some(sync_timeout));
    }

    Err(format!(
        "the sync_timeout option passed to '{}' must be an integer",
        command
    ))
}

fn parse_flush_subscriptions_sync_timeout(options: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = options.and_then(|value| value.get("sync_timeout")) else {
        return Err("'sync_timeout' must be an integer".to_string());
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err(format!(
                "the sync_timeout option passed to '{}' must be a non-negative integer",
                COMMAND_FLUSH_SUBSCRIPTIONS
            ))
        } else if sync_timeout as u64 > MAX_SYNC_TIMEOUT_MS {
            Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                COMMAND_FLUSH_SUBSCRIPTIONS, MAX_SYNC_TIMEOUT_MS
            ))
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        if sync_timeout > MAX_SYNC_TIMEOUT_MS {
            return Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                COMMAND_FLUSH_SUBSCRIPTIONS, MAX_SYNC_TIMEOUT_MS
            ));
        }
        return Ok(Some(sync_timeout));
    }

    Err("'sync_timeout' must be an integer".to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    use super::handle_client_mode_request;
    use super::{parse_flush_subscriptions_sync_timeout, parse_sync_timeout_option};
    #[cfg(unix)]
    use crate::delegate::CppDelegate;
    use crate::session::ClientSession;
    use crate::watcher::{FileChange, FileChangeKind, WatcherOutcome};
    use serde_json::json;

    #[test]
    fn invalid_root_config_errors_do_not_add_a_root_resolve_wrapper() {
        let path = PathBuf::from("/tmp/root");
        let error = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ignore_vcs must be an array of strings",
        );

        assert_eq!(
            super::watch_path_resolution_error(&path, &error),
            "unable to resolve root /tmp/root: ignore_vcs must be an array of strings"
        );
        assert_eq!(
            super::watch_project_resolution_error(&path, &error),
            "unable to resolve root /tmp/root: ignore_vcs must be an array of strings"
        );
    }

    #[test]
    fn parse_sync_timeout_rejects_large_u64_values() {
        let options = json!({"sync_timeout": u64::MAX});

        assert!(
            parse_sync_timeout_option(Some(&options), "flush-subscriptions")
                .unwrap_err()
                .contains("must be <=")
        );
    }

    #[test]
    fn parse_flush_subscriptions_sync_timeout_requires_integer_shape() {
        assert_eq!(
            parse_flush_subscriptions_sync_timeout(Some(&json!("bad"))).unwrap_err(),
            "'sync_timeout' must be an integer"
        );
        assert_eq!(
            parse_flush_subscriptions_sync_timeout(Some(&json!({}))).unwrap_err(),
            "'sync_timeout' must be an integer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn saved_state_subscribe_proxy_gate_requires_delegate_and_saved_state_scm_since() {
        let request = vec![
            json!("subscribe"),
            json!("/tmp/root"),
            json!("saved_state_sub"),
            json!({
                "fields": ["name"],
                "since": {
                    "scm": {
                        "mergebase-with": "main",
                        "saved-state": {
                            "storage": "local",
                            "config": {
                                "project": "demo",
                                "local-storage-path": "/tmp/cache"
                            }
                        }
                    }
                }
            }),
        ];

        let mut state = super::ProtocolState::default();
        assert!(!state.should_proxy_saved_state_subscription(&request));

        state.cpp_delegate = Some(CppDelegate::for_rust_daemon(
            PathBuf::from("/tmp/watchman.sock").as_path(),
            None,
            None,
            None,
        ));
        assert!(state.should_proxy_saved_state_subscription(&request));

        let non_saved_state = vec![
            json!("subscribe"),
            json!("/tmp/root"),
            json!("plain_scm_sub"),
            json!({
                "fields": ["name"],
                "since": {
                    "scm": {
                        "mergebase-with": "main"
                    }
                }
            }),
        ];
        assert!(!state.should_proxy_saved_state_subscription(&non_saved_state));
    }

    #[test]
    fn client_mode_get_sockname_matches_protocol_fields() {
        let responses =
            handle_client_mode_request(&[json!("get-sockname")], "/tmp/watchman.sock").unwrap();

        let response = responses.into_iter().next().unwrap();
        assert_eq!(response["version"], crate::PROTOCOL_VERSION);
        assert_eq!(response["sockname"], "/tmp/watchman.sock");
        assert!(response.get("unix_domain").is_none());
    }

    #[test]
    fn client_mode_query_omits_local_debug_diagnostics() {
        let root = std::env::temp_dir().join(format!(
            "watchman-client-mode-query-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"contents").unwrap();

        let responses = handle_client_mode_request(
            &[json!("query"), json!(root), json!({"fields": ["name"]})],
            "/tmp/watchman.sock",
        )
        .unwrap();

        assert_eq!(responses.len(), 1);
        assert!(responses[0].get("debug").is_none());
        assert_eq!(responses[0]["files"], json!(["file.txt"]));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_subscribe_surfaces_invalid_enforcement_config() {
        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-sub-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":"yes"}
"#,
        )
        .unwrap();

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );

        let duplicate = state.handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );

        assert_eq!(
            duplicate.envelopes()[0]["error"],
            json!(
                "failed to load config: Expected config value enforce_unique_subscription_names to be a boolean"
            )
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_subscribe_with_enforcement_enabled_returns_error_without_unilateral() {
        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-sub-enforced-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":true}
"#,
        )
        .unwrap();

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root.clone())],
            "/tmp/sock",
        );
        let initial = state
            .handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root.clone()),
                    json!("sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            )
            .envelopes();
        assert_eq!(initial.len(), 2);

        let original = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("original subscription should exist")
            .clone();

        let duplicate = state
            .handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root.clone()),
                    json!("sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            )
            .envelopes();

        assert_eq!(duplicate.len(), 1);
        assert_eq!(
            duplicate[0]["error"],
            json!("subscription name 'sub' is not unique")
        );
        assert!(duplicate[0].get("unilateral").is_none());
        assert!(duplicate[0].get("subscription").is_none());

        let current = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("duplicate subscribe must preserve original subscription");
        assert_eq!(session.subscriptions().subscriptions.len(), 1);
        assert_eq!(current.root, original.root);
        assert_eq!(current.query, original.query);
        assert_eq!(current.since, original.since);
        assert_eq!(current.since_clock, original.since_clock);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_scm_subscribe_with_enforcement_enabled_returns_error_without_unilateral() {
        if !tool_available("git") {
            return;
        }

        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-scm-sub-enforced-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        run(&root, "git", &["init", "-b", "main"]);
        run(
            &root,
            "git",
            &["config", "user.email", "watchman@example.com"],
        );
        run(&root, "git", &["config", "user.name", "Watchman Test"]);
        std::fs::write(root.join("base.txt"), b"base\n").unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":true}
"#,
        )
        .unwrap();
        run(&root, "git", &["add", "."]);
        run(&root, "git", &["commit", "-m", "base"]);
        run(&root, "git", &["checkout", "-b", "feature"]);
        std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
        run(&root, "git", &["add", "."]);
        run(&root, "git", &["commit", "-m", "changed"]);

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();
        let request = [
            json!("subscribe"),
            json!(root.clone()),
            json!("sub"),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ];

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root.clone())],
            "/tmp/sock",
        );
        let initial = state
            .handle_request_for_session(&mut session, &request, "/tmp/sock")
            .envelopes();
        assert_eq!(initial.len(), 2);

        let original = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("original scm subscription should exist")
            .clone();

        let duplicate = state
            .handle_request_for_session(&mut session, &request, "/tmp/sock")
            .envelopes();

        assert_eq!(duplicate.len(), 1);
        assert_eq!(
            duplicate[0]["error"],
            json!("subscription name 'sub' is not unique")
        );
        assert!(duplicate[0].get("unilateral").is_none());
        assert!(duplicate[0].get("subscription").is_none());

        let current = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("duplicate scm subscribe must preserve original subscription");
        assert_eq!(session.subscriptions().subscriptions.len(), 1);
        assert_eq!(current.root, original.root);
        assert_eq!(current.query, original.query);
        assert_eq!(current.since, original.since);
        assert_eq!(current.since_clock, original.since_clock);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn tool_available(tool: &str) -> bool {
        Command::new(tool)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn run(root: &std::path::Path, program: &str, args: &[&str]) {
        let status = Command::new(program)
            .current_dir(root)
            .args(args)
            .status()
            .unwrap_or_else(|err| panic!("failed to run {program}: {err}"));
        assert!(
            status.success(),
            "command failed: {} {}",
            program,
            args.join(" ")
        );
    }

    #[test]
    fn state_enter_queues_subscription_event_for_other_daemon_session() {
        let root = std::env::temp_dir().join(format!(
            "watchman-state-enter-cross-session-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let mut owner = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"], "defer": ["busy"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);

        let enter = state.handle_request_for_session(
            &mut owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        );
        assert_eq!(enter.envelopes()[0]["state-enter"], json!("busy"));

        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-enter"], json!("busy"));
    }

    #[test]
    fn ordinary_watcher_changes_queue_live_subscription_updates() {
        let root = std::env::temp_dir().join(format!(
            "watchman-live-subscription-change-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join(".watchmanconfig"), "{}\n").expect("write root marker");
        // Watch registration canonicalizes the root, so the fixture must emit
        // watcher events under the same canonical path on platforms where the
        // temp dir is a symlink.
        let root = std::fs::canonicalize(&root).expect("canonicalize root");

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);
        std::fs::write(root.join("changed.txt"), b"changed")
            .expect("create changed file before applying its watcher event");
        let _ = state.apply_watcher_outcome_for_test(
            &root,
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: root.join("changed.txt"),
                kind: FileChangeKind::Create,
            }]),
        );
        state.poll_runtime_activity();
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        // The real native watcher can report the write as well as this
        // explicit outcome. Duplicates are safe; missing the change is not.
        assert!(queued.iter().any(|envelope| {
            envelope["subscription"] == json!("sub") && envelope["files"] == json!(["changed.txt"])
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn abandoned_state_queues_leave_event_for_other_daemon_session() {
        let root = std::env::temp_dir().join(format!(
            "watchman-state-cleanup-cross-session-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let mut owner = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"], "defer": ["busy"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);

        let _ = state.handle_request_for_session(
            &mut owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(2, &mut owner);
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let _ = subscriber.poll_unilateral();

        state.clear_daemon_session_subscriptions(2);
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-leave"], json!("busy"));
    }

    #[test]
    fn daemon_session_delivery_overflow_terminates_only_slow_session() {
        let mut state = super::ProtocolState::default();
        state
            .daemon_session_subscriptions
            .insert(1, Default::default());
        state
            .daemon_session_subscriptions
            .insert(2, Default::default());

        state.queue_daemon_session_unilateral(
            1,
            (0..crate::session::MAX_PENDING_UNILATERAL).map(|index| json!({"index": index})),
        );
        state.queue_daemon_session_unilateral(2, vec![json!({"index": 1})]);
        assert_eq!(
            state
                .daemon_session_unilateral
                .get(&1)
                .expect("slow session queue")
                .len(),
            crate::session::MAX_PENDING_UNILATERAL
        );

        state.queue_daemon_session_unilateral(1, vec![json!({"index": 256})]);
        assert!(state.daemon_session_overflowed.contains(&1));
        assert!(!state.daemon_session_overflowed.contains(&2));

        let mut slow = ClientSession::default();
        assert!(state.drain_daemon_session_unilateral(1, &mut slow));

        state.queue_daemon_session_unilateral(2, vec![json!({"index": 2})]);
        let mut healthy = ClientSession::default();
        assert!(!state.drain_daemon_session_unilateral(2, &mut healthy));
        assert_eq!(healthy.poll_unilateral().len(), 2);
    }

    #[test]
    fn trigger_dispatch_waits_for_configured_settle_and_resets_on_activity() {
        let root = std::env::temp_dir().join(format!(
            "watchman-settle-gate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join(".watchmanconfig"), br#"{"settle":500}"#).expect("write config");
        std::fs::write(root.join("changed.txt"), b"changed").expect("write changed file");
        // Daemon registration canonicalizes roots, so the fixture must use the
        // canonical path on platforms where the temp dir is a symlink.
        let root = std::fs::canonicalize(&root).expect("canonicalize root");

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();
        let watched = state
            .handle_request_for_session(
                &mut session,
                &[json!("watch-project"), json!(root)],
                "/tmp/sock",
            )
            .envelopes();
        assert!(watched[0]["watch"].is_string());
        let watched = state
            .roots_for_test()
            .resolve_exact(&root)
            .expect("resolve root")
            .expect("root should be watched")
            .root;
        // Keep the watcher silent so only the explicit activity below can
        // reset the settle period.
        watched.install_silent_backend_for_test();

        let registered = state.handle_request_for_session(
            &mut session,
            &[
                json!("trigger"),
                json!(root),
                json!({
                    "name": "settle-gate",
                    "command": ["/bin/true"],
                    "expression": ["suffix", "nomatch"],
                }),
            ],
            "/tmp/sock",
        );
        assert_eq!(registered.envelopes()[0]["triggerid"], json!("settle-gate"));
        assert!(state.triggers.has_pending(&root));

        // A 25ms readiness shortcut would dispatch long before the configured
        // 500ms quiet period has elapsed.
        std::thread::sleep(Duration::from_millis(150));
        state.poll_runtime_activity();
        assert!(
            state.triggers.has_pending(&root),
            "configured settle period must delay dispatch"
        );

        // A fresh watcher event restarts the quiet window.
        state.apply_watcher_outcome_for_test(
            &root,
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: root.join("changed.txt"),
                kind: FileChangeKind::Modify,
            }]),
        );
        // Without the reset, 150ms + 400ms would exceed the settled window.
        std::thread::sleep(Duration::from_millis(400));
        state.poll_runtime_activity();
        assert!(
            state.triggers.has_pending(&root),
            "watcher activity must restart the quiet period"
        );

        std::thread::sleep(Duration::from_millis(300));
        state.poll_runtime_activity();
        assert!(
            !state.triggers.has_pending(&root),
            "triggers dispatch once the watcher has been quiet for the configured period"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn state_with_silent_watched_root(
        name: &str,
    ) -> (super::ProtocolState, ClientSession, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "watchman-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("write root marker");

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();
        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let watched = state
            .roots_for_test()
            .resolve_exact(&root)
            .expect("resolve root")
            .expect("root should be watched")
            .root;
        watched.install_silent_backend_for_test();
        (state, session, root)
    }

    #[test]
    fn daemon_pre_sync_covers_only_read_only_sync_paths() {
        let (state, _session, root) = state_with_silent_watched_root("plan-sync");

        let read_only = [
            json!(["clock", root, {"sync_timeout": 5}]),
            json!(["find", root, "-p", ".*\\.txt$"]),
            json!(["query", root, {"fields": ["name"], "sync_timeout": 5}]),
            json!(["since", root, "c:0:1"]),
        ];
        for request in &read_only {
            assert!(
                state
                    .plan_request_sync(request.as_array().expect("request array"))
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
                    .plan_request_sync(request.as_array().expect("request array"))
                    .is_none(),
                "state mutation/validation ordering must be preserved: {request}"
            );
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn flush_subscriptions_validates_selection_before_syncing() {
        let (mut state, mut session, root) =
            state_with_silent_watched_root("flush-selection-order");

        let start = std::time::Instant::now();
        let response = state.handle_request_for_session(
            &mut session,
            &[
                json!("flush-subscriptions"),
                json!(root),
                json!({"sync_timeout": 1200, "subscriptions": ["missing"]}),
            ],
            "/tmp/sock",
        );
        let elapsed = start.elapsed();
        let envelopes = response.envelopes();
        let error = envelopes[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("does not have a subscription named 'missing'"),
            "unexpected response: {envelopes:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "selection validation must precede synchronization, waited {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn state_enter_already_asserted_error_precedes_synchronization() {
        let (mut state, mut session, root) = state_with_silent_watched_root("state-enter-order");

        let entered = state.handle_request_for_session(
            &mut session,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        );
        assert_eq!(entered.envelopes()[0]["state-enter"], json!("busy"));

        let start = std::time::Instant::now();
        let repeated = state.handle_request_for_session(
            &mut session,
            &[
                json!("state-enter"),
                json!(root),
                json!({"name": "busy", "sync_timeout": 1200}),
            ],
            "/tmp/sock",
        );
        let elapsed = start.elapsed();
        let envelopes = repeated.envelopes();
        let error = envelopes[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("already asserted"),
            "unexpected response: {envelopes:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "already-asserted validation must precede synchronization, waited {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn prepared_synchronization_is_single_use_and_timeout_matched() {
        let (mut state, mut session, root) =
            state_with_silent_watched_root("prepared-sync-single-use");
        let watched = state
            .roots_for_test()
            .resolve_exact(&root)
            .expect("resolve root")
            .expect("root should be watched")
            .root;
        let prepared = crate::cookie_sync::SyncResult {
            cookie_file_names: vec![root.join(".watchman-cookie-prepared")],
        };
        let query = json!(["query", root, {"fields": ["name"], "sync_timeout": 5}]);
        let query = query.as_array().expect("query request array");

        // A prepared observation matching the root and timeout is consumed
        // instead of synchronizing against the silent watcher.
        state.set_prepared_sync(
            Arc::clone(&watched),
            Duration::from_millis(5),
            Ok(prepared.clone()),
        );
        let matched = state.handle_request_for_session(&mut session, query, "/tmp/sock");
        let matched_envelopes = matched.envelopes();
        assert!(
            matched_envelopes[0].get("error").is_none(),
            "prepared observation should have been used: {matched_envelopes:?}"
        );

        // It was single-use: a second identical request must observe for real
        // and therefore time out against the silent watcher.
        let consumed = state.handle_request_for_session(&mut session, query, "/tmp/sock");
        let consumed_envelopes = consumed.envelopes();
        let error = consumed_envelopes[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("timed out waiting for cookie"),
            "consumed observation must not be reused: {consumed_envelopes:?}"
        );

        // A prepared observation for a different timeout must not satisfy a
        // request that asked for different synchronization.
        state.set_prepared_sync(
            Arc::clone(&watched),
            Duration::from_millis(50),
            Ok(prepared),
        );
        let mismatched = state.handle_request_for_session(&mut session, query, "/tmp/sock");
        let mismatched_envelopes = mismatched.envelopes();
        let error = mismatched_envelopes[0]["error"]
            .as_str()
            .unwrap_or_default();
        assert!(
            error.contains("timed out waiting for cookie"),
            "timeout mismatch must not reuse the observation: {mismatched_envelopes:?}"
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
