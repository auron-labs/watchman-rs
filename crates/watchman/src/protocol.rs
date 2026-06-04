/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;

use crate::config;
use crate::debug_cmds;
use crate::delegate::CppDelegate;
use crate::logging;
use crate::persistence;
use crate::poison;
use crate::root::{RootRegistry, RootResolution};
use crate::scm::ScmQueryResult;
use crate::session::{ClientSession, SessionResponse};
use crate::signals;
use crate::subscription::SubscriptionAction;
use crate::trigger::TriggerRegistry;
use crate::view::QueryableView;
use crate::watcher::WatcherOutcome;

fn watched_root_resolution_error(request: &[serde_json::Value]) -> String {
    let path = request_path(request)
        .map(|path| format!(" for `{path}`"))
        .unwrap_or_default();
    let root_files = config::Configuration::global()
        .and_then(|config| config.compute_root_files())
        .map(|computed| computed.root_files)
        .unwrap_or_else(|_| {
            config::DEFAULT_ROOT_FILES
                .iter()
                .map(|name| (*name).to_string())
                .collect()
        });
    let listed = root_files.join(", ");
    format!(
        "unable to resolve watched root{path}; watch the root first, or run watch-project on a directory containing one of the configured root markers ({listed}). Creating a .watchmanconfig file at the repository root is the simplest option"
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
pub const COMMAND_GET_LOG: &str = "get-log";
pub const COMMAND_SHUTDOWN_SERVER: &str = "shutdown-server";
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

const SUPPORTED_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "cmd-clock",
    "cmd-debug-poison",
    "cmd-debug-ageout",
    "cmd-debug-contenthash",
    "cmd-debug-drop-privs",
    "cmd-debug-get-asserted-states",
    "cmd-debug-get-subscriptions",
    "cmd-debug-recrawl",
    "cmd-debug-root-status",
    "cmd-debug-set-parallel-crawl",
    "cmd-debug-set-subscriptions-paused",
    "cmd-debug-show-cursors",
    "cmd-debug-status",
    "cmd-debug-symlink-target-cache",
    "cmd-debug-watcher-info",
    "cmd-debug-watcher-info-clear",
    "cmd-find",
    "cmd-get-config",
    "cmd-get-log",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-list-capabilities",
    "cmd-log",
    "cmd-log-level",
    "cmd-shutdown-server",
    "cmd-subscribe",
    "cmd-unsubscribe",
    "cmd-flush-subscriptions",
    "cmd-since",
    "cmd-state-enter",
    "cmd-state-leave",
    "cmd-query",
    "cmd-version",
    "cmd-watch",
    "cmd-watch-del",
    "cmd-watch-del-all",
    "cmd-watch-list",
    "cmd-watch-project",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "saved-state-local",
    "scm-git",
    "scm-hg",
    "scm-since",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Json,
    BserV1,
    BserV2,
}

#[derive(Debug, Default)]
pub struct ProtocolState {
    roots: RootRegistry,
    default_session: ClientSession,
    daemon_session_roots: BTreeMap<u64, BTreeSet<String>>,
    daemon_session_asserted_states: BTreeMap<u64, BTreeMap<String, BTreeSet<String>>>,
    triggers: TriggerRegistry,
    statefile: Option<PathBuf>,
    cpp_delegate: Option<CppDelegate>,
}

impl ProtocolState {
    pub fn with_statefile(statefile: Option<PathBuf>) -> Self {
        Self {
            statefile,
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
        let Some(cmd) = request.first().and_then(|v| v.as_str()) else {
            return SessionResponse::immediate(vec![unknown_command("<non-string>")]);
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
                    | COMMAND_VERSION
                    | COMMAND_SHUTDOWN_SERVER
            ) {
                return SessionResponse::immediate(vec![command_error(&reason)]);
            }
        }

        if cmd == COMMAND_GET_SOCKNAME {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION,"sockname":sockname}),
            ]);
        }
        if cmd == COMMAND_GET_PID {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "pid": std::process::id()}),
            ]);
        }
        if cmd == COMMAND_GET_LOG {
            return SessionResponse::immediate(vec![self.handle_get_log(request)]);
        }
        if cmd == COMMAND_LIST_CAPABILITIES {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "capabilities": SUPPORTED_CAPABILITIES}),
            ]);
        }
        if cmd == COMMAND_VERSION {
            return SessionResponse::immediate(vec![version_response(request)]);
        }
        if cmd == COMMAND_SHUTDOWN_SERVER {
            signals::request_shutdown();
            return SessionResponse::immediate(vec![json!({
                "version":crate::PACKAGE_VERSION,
                "shutdown-server": true
            })]);
        }
        if cmd == COMMAND_WATCH {
            return SessionResponse::immediate(vec![self.handle_watch(request)]);
        }
        if cmd == COMMAND_WATCH_PROJECT {
            return SessionResponse::immediate(vec![self.handle_watch_project(request)]);
        }
        if cmd == COMMAND_WATCH_LIST {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "roots": self.roots.list_roots()}),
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
            return SessionResponse::immediate(vec![self.handle_watch_del(request)]);
        }
        if cmd == COMMAND_WATCH_DEL_ALL {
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
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "roots": roots}),
            ]);
        }
        if cmd == COMMAND_SUBSCRIBE {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            if request.get(3).is_some_and(query_requests_scm) {
                return self.handle_scm_subscribe_for_session(session, request, root);
            }
            let sub = request
                .get(2)
                .and_then(|v| v.as_str())
                .unwrap_or("subscription");
            if session.has_seen_subscription(sub) {
                return SessionResponse::immediate(vec![json!({
                    "version":crate::PACKAGE_VERSION,
                    "subscribe": sub,
                    "warning": format!("subscription name '{}' is not unique", sub)
                })]);
            }
            session.remember_subscription(sub);
            let (defer, drop, defer_vcs) = subscribe_policies(request.get(3));
            let _ = session.subscriptions_mut().register(
                sub,
                root.root.canonical_path().display().to_string(),
                root.root.current_clock_string(),
                defer,
                drop,
                defer_vcs,
            );
            let query = request.get(3).cloned().unwrap_or_else(|| json!({}));
            let query = inject_relative_root(&query, root.relative_path.as_deref());
            let initial = crate::query::execute_query(root.root.view(), &query, None, &[], None);
            let immediate = vec![
                subscribe_response(
                    sub,
                    json!(root.root.current_clock_string()),
                    Vec::new(),
                    None,
                ),
                unilateral_response(
                    sub,
                    root.root.canonical_path(),
                    root.root.is_fresh_instance(),
                    json!(root.root.current_clock_string()),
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
                json!({"version":crate::PACKAGE_VERSION,"unsubscribe":sub}),
            ]);
        }
        if cmd == COMMAND_FLUSH_SUBSCRIPTIONS {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            if !request.get(2).is_none_or(|value| value.is_object()) {
                return SessionResponse::immediate(vec![command_error(
                    "the third argument to 'flush-subscriptions' must be an optional object",
                )]);
            }
            let sync_timeout =
                match parse_sync_timeout_option(request.get(2), "flush-subscriptions") {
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
                            "subscription '{}' does not exist",
                            name
                        ))]);
                    };
                    if entry.root != root.root.canonical_path().display().to_string() {
                        return SessionResponse::immediate(vec![command_error(&format!(
                            "subscription '{}' is not for this root",
                            name
                        ))]);
                    }
                }
            }
            let _ = root.root.poll_settle_ready(Duration::from_millis(25));
            if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
                if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                    return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                }
            }
            let mut response = json!({"version":crate::PACKAGE_VERSION});
            let summary = session.subscriptions_mut().flush_summary(
                &root.root.canonical_path().display().to_string(),
                selected.as_ref(),
            );
            if let Some(summary_obj) = summary.as_object() {
                response
                    .as_object_mut()
                    .expect("flush response is an object")
                    .extend(summary_obj.clone());
            }
            return SessionResponse::immediate(vec![response]);
        }
        if cmd == COMMAND_STATE_ENTER || cmd == COMMAND_STATE_LEAVE {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let Some(name) = request
                .get(2)
                .and_then(|v| v.as_object())
                .and_then(|o| o.get("name"))
                .and_then(|v| v.as_str())
            else {
                return SessionResponse::immediate(vec![command_error("state name is required")]);
            };
            let root_name = root.root.canonical_path().display().to_string();
            if cmd == COMMAND_STATE_ENTER {
                if root.root.asserted_states().contains(name)
                    && !session.owns_asserted_state(&root_name, name)
                {
                    return SessionResponse::immediate(vec![command_error(&format!(
                        "state {name} is already asserted"
                    ))]);
                }
                root.root.set_asserted_state(name, true);
                session.remember_asserted_state(&root_name, name);
                return SessionResponse::immediate(vec![
                    json!({"version":crate::PACKAGE_VERSION,"state-enter":name}),
                ]);
            }
            if !session.owns_asserted_state(&root_name, name) {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "state {name} is not asserted"
                ))]);
            }
            root.root.set_asserted_state(name, false);
            session.forget_asserted_state(&root_name, name);
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION,"state-leave":name}),
            ]);
        }
        if cmd == COMMAND_TRIGGER {
            return SessionResponse::immediate(vec![self.handle_trigger(request)]);
        }
        if cmd == COMMAND_LOG_LEVEL {
            return SessionResponse::immediate(vec![self.handle_log_level(request)]);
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

    fn handle_watch(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(path) = request_path(request) else {
            return command_error(
                "second argument must be a string expressing the path to the watch",
            );
        };

        match self.roots.watch_path(path) {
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
                json!({
                    "version": crate::PACKAGE_VERSION,
                    "watch": root.canonical_path(),
                    "watcher": root.watcher(),
                })
            }
            Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
        }
    }

    fn handle_watch_project(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(path) = request_path(request) else {
            return command_error("second argument must be a string");
        };

        match self.roots.watch_project_path(path) {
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
                response.insert("version".to_string(), json!(crate::PACKAGE_VERSION));
                response.insert("watch".to_string(), json!(resolution.root.canonical_path()));
                response.insert("watcher".to_string(), json!(resolution.root.watcher()));
                if let Some(relative_path) = resolution.relative_path {
                    response.insert("relative_path".to_string(), json!(relative_path));
                }
                serde_json::Value::Object(response)
            }
            Err(err) => command_error(&format!("failed to resolve project watch path: {err}")),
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

        if let Err(err) = root.root.sync_from_backend() {
            return command_error(&format!("failed to process watcher events: {err}"));
        }
        let clock = if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
            if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                return command_error(&err.to_string());
            }
            root.root.view().sync_clock_string()
        } else {
            root.root.current_clock_string()
        };

        json!({"version":crate::PACKAGE_VERSION, "clock": clock})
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
        if let Err(err) = root.root.sync_from_backend() {
            return command_error(&format!("failed to process watcher events: {err}"));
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
        let should_sync = sync_timeout.unwrap_or(60_000);
        if should_sync > 0 {
            let sync = match root.root.sync_to_now(Duration::from_millis(should_sync)) {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
        }

        let response =
            crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None);
        json!({
            "version": crate::PACKAGE_VERSION,
            "clock": response["clock"].clone(),
            "files": response["files"].clone(),
        })
    }

    fn handle_watch_del(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(path) = request_path(request) else {
            return command_error(
                "second argument must be a string expressing the path to the watch",
            );
        };

        match self.roots.remove(path) {
            Ok(Some(root)) => {
                self.triggers.remove_root(root.canonical_path());
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                json!({
                    "version": crate::PACKAGE_VERSION,
                    "watch-del": true,
                    "root": root.canonical_path(),
                })
            }
            Ok(None) => json!({
                "version": crate::PACKAGE_VERSION,
                "watch-del": false,
                "root": path,
            }),
            Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
        }
    }

    fn handle_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = root.root.sync_from_backend() {
            return command_error(&format!("failed to process watcher events: {err}"));
        }

        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };

        let query = inject_relative_root(query, root.relative_path.as_deref());
        let sync_timeout = match crate::query::parse_query_sync_timeout(&query) {
            Ok(sync_timeout) => sync_timeout,
            Err(error) => return command_error(&format!("failed to parse query: {error}")),
        };
        let mut cookie_files = Vec::new();
        let should_sync = sync_timeout.unwrap_or(60_000);
        if should_sync > 0 {
            let sync = match root.root.sync_to_now(Duration::from_millis(should_sync)) {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
        }

        crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None)
    }

    fn handle_since(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() < 3 {
            return command_error("not enough arguments for 'since'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = root.root.sync_from_backend() {
            return command_error(&format!("failed to process watcher events: {err}"));
        }
        let Some(clockspec) = request.get(2).and_then(Value::as_str) else {
            return command_error("expected argument 2 to be a valid clockspec");
        };

        let mut query = serde_json::Map::new();
        query.insert("fields".to_string(), json!(["name"]));
        query.insert("since".to_string(), json!(clockspec));
        if let Some(extra) = request.get(3).and_then(Value::as_object) {
            for (key, value) in extra {
                query.insert(key.clone(), value.clone());
            }
        }

        let query = inject_relative_root(&Value::Object(query), root.relative_path.as_deref());
        crate::query::execute_query(root.root.view(), &query, None, &[], None)
    }

    fn handle_scm_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = root.root.sync_from_backend() {
            return command_error(&format!("failed to process watcher events: {err}"));
        }
        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return command_error(&err),
        };

        let mut response = crate::query::execute_query(
            root.root.view(),
            &query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
        );
        response["clock"] = scm.clock;
        if let Some(saved_state_info) = scm.saved_state_info {
            response["saved-state-info"] = saved_state_info;
        }
        response
    }

    fn handle_get_config(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'get-config'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        json!({
            "version": crate::PACKAGE_VERSION,
            "config": root.root.local_config_object().unwrap_or_else(|| json!({})),
        })
    }

    fn handle_scm_subscribe_for_session(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        root: RootResolution,
    ) -> SessionResponse {
        let Some(query) = request.get(3) else {
            return SessionResponse::immediate(vec![command_error(
                "expected query object as fourth argument",
            )]);
        };
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
        };

        let sub = request
            .get(2)
            .and_then(|v| v.as_str())
            .unwrap_or("subscription");
        if session.has_seen_subscription(sub) {
            return SessionResponse::immediate(vec![json!({
                "version":crate::PACKAGE_VERSION,
                "subscribe": sub,
                "warning": format!("subscription name '{}' is not unique", sub)
            })]);
        }

        session.remember_subscription(sub);
        let (defer, drop, defer_vcs) = subscribe_policies(request.get(3));
        let _ = session.subscriptions_mut().register(
            sub,
            root.root.canonical_path().display().to_string(),
            root.root.current_clock_string(),
            defer,
            drop,
            defer_vcs,
        );
        let initial = crate::query::execute_query(
            root.root.view(),
            &query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
        );
        let initial_files = initial.get("files").cloned().unwrap_or_else(|| json!([]));

        SessionResponse::immediate(vec![
            subscribe_response(
                sub,
                scm.clock.clone(),
                root.root.asserted_states().into_iter().collect(),
                scm.saved_state_info.clone(),
            ),
            unilateral_response(
                sub,
                root.root.canonical_path(),
                root.root.is_fresh_instance(),
                scm.clock,
                scm.saved_state_info,
                initial_files,
            ),
        ])
    }

    fn handle_trigger(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(raw_trigger) = request.get(2) else {
            return command_error("expected trigger definition as third argument");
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
                    "version": crate::PACKAGE_VERSION,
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
        json!({"version":crate::PACKAGE_VERSION, "deleted": deleted, "trigger": name})
    }

    fn handle_trigger_list(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let root = match self.resolve_root(request) {
            Some(root) => root,
            None => {
                let Some(path) = request_path(request) else {
                    return command_error(&watched_root_resolution_error(request));
                };
                return command_error(&format!(
                    "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: directory {path} is not watched"
                ));
            }
        };
        json!({
            "version": crate::PACKAGE_VERSION,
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
            .unwrap_or("open");
        let message = options
            .and_then(|opts| opts.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("operation not permitted");
        let err = std::io::Error::other(message.to_string());
        poison::set_poison_state(path, std::time::SystemTime::now(), syscall, &err);
        json!({
            "version": crate::PACKAGE_VERSION,
            "poisoned": poison::poisoned_reason().is_some(),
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
            root.root.view().mark_recrawl_with_warning(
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
            "version": crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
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
        json!({"version":crate::PACKAGE_VERSION, "recrawl": true})
    }

    fn handle_debug_show_cursors(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-show-cursors'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        json!({"version":crate::PACKAGE_VERSION, "cursors": root.root.view().named_cursors()})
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
        json!({"version":crate::PACKAGE_VERSION, "ageout": true})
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
        json!({"version":crate::PACKAGE_VERSION, "owner": session.drop_privileges()})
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
        json!({"version":crate::PACKAGE_VERSION, "enable_parallel_crawl": root.root.parallel_crawl_enabled()})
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
            Ok(paused) => json!({"version":crate::PACKAGE_VERSION, "paused": paused}),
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
        let root_name = root.root.canonical_path().display().to_string();
        json!({
            "version":crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
            "subscriptions": session.subscriptions().debug_subscriptions_for_root(&root_name),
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
        json!({
            "version":crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
            "states": root.root.asserted_states().into_iter().collect::<Vec<_>>(),
        })
    }

    fn handle_debug_status(
        &self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments for 'debug-status'");
        }
        debug_cmds::debug_status(&self.roots, session)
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
        json!({"version":crate::PACKAGE_VERSION})
    }

    fn handle_debug_cache_stats(
        &mut self,
        request: &[serde_json::Value],
        command: &str,
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error(&format!("wrong number of arguments for '{command}'"));
        }
        if self.resolve_root(request).is_none() {
            return command_error(&watched_root_resolution_error(request));
        }
        debug_cmds::cache_stats_response()
    }

    fn handle_log_level(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments to 'log-level'");
        }
        let Some(level) = request.get(1).and_then(Value::as_str) else {
            return command_error("invalid log level for 'log-level'");
        };
        if logging::LogLevel::parse(level).is_none() {
            return command_error("invalid log level for 'log-level'");
        }
        json!({"version":crate::PACKAGE_VERSION, "log_level": level})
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
        json!({"version":crate::PACKAGE_VERSION, "logged": true})
    }

    fn handle_get_log(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments to 'get-log'");
        }
        json!({
            "version": crate::PACKAGE_VERSION,
            "log": logging::log_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        })
    }

    fn resolve_root(&self, request: &[serde_json::Value]) -> Option<RootResolution> {
        let path = request_path(request)?;
        let resolved = self.roots.resolve_existing(path).ok().flatten();
        if let Some(root) = resolved.as_ref() {
            root.root.note_client_activity();
        }
        resolved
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
        let roots = session
            .subscriptions()
            .subscriptions
            .values()
            .map(|entry| entry.root.clone())
            .collect::<BTreeSet<_>>();
        if roots.is_empty() {
            self.daemon_session_roots.remove(&session_id);
        } else {
            self.daemon_session_roots.insert(session_id, roots);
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
        self.daemon_session_roots.remove(&session_id);
        if let Some(asserted_states) = self.daemon_session_asserted_states.remove(&session_id) {
            for (root_name, states) in asserted_states {
                if let Ok(Some(root)) = self.roots.resolve_existing(&root_name) {
                    for state in states {
                        root.root.set_asserted_state(&state, false);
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

    #[cfg(test)]
    pub fn has_daemon_subscription_root_for_test(&self, root: &std::path::Path) -> bool {
        let root = root.display().to_string();
        self.daemon_session_roots
            .values()
            .any(|roots| roots.contains(&root))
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
                eprintln!(
                    "trigger execution failed for {}: {err}",
                    root.root.canonical_path().display()
                );
            }
        }
        Ok(true)
    }

    pub fn poll_runtime_activity(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if signals::consume_reload_request() {
            if let Err(err) = config::reload_global_config() {
                errors.push(format!("failed to reload global config: {err}"));
            }
        }
        for root in self.roots.active_roots() {
            let mut canceled_during_poll = false;
            match root.sync_from_backend() {
                Ok(outcomes) => {
                    for outcome in outcomes {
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

            let settle_ready = root.poll_settle_ready(Duration::from_millis(25));
            let test_seam_ready =
                !root.has_backend() && self.triggers.has_pending(root.canonical_path());
            if settle_ready || test_seam_ready {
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
        }
        errors
    }

    pub fn should_proxy_saved_state_subscription(&self, request: &[serde_json::Value]) -> bool {
        let _ = request;
        false
    }

    #[cfg(unix)]
    pub fn open_cpp_delegate_stream(&self) -> std::io::Result<Option<UnixStream>> {
        self.cpp_delegate
            .as_ref()
            .map(|delegate| delegate.connect())
            .transpose()
    }

    pub fn configure_cpp_delegate(&mut self, delegate: CppDelegate) -> std::io::Result<()> {
        self.cpp_delegate = Some(delegate);
        self.sync_cpp_delegate()
    }

    fn persist_state(&self) -> std::io::Result<()> {
        let Some(path) = self.statefile.as_ref() else {
            return Ok(());
        };
        persistence::save_statefile(path, &self.roots, &self.triggers)
    }

    fn sync_cpp_delegate(&self) -> std::io::Result<()> {
        let Some(delegate) = self.cpp_delegate.as_ref() else {
            return Ok(());
        };
        delegate.sync(&self.roots, &self.triggers)
    }

    pub fn persist_and_sync(&self) -> std::io::Result<()> {
        self.persist_state()?;
        self.sync_cpp_delegate()
    }

    fn has_subscribers_for_root(&self, root: &std::path::Path) -> bool {
        let root = root.display().to_string();
        self.default_session
            .subscriptions()
            .subscriptions
            .values()
            .any(|entry| entry.root == root)
            || self
                .daemon_session_roots
                .values()
                .any(|roots| roots.contains(&root))
    }

    fn purge_root_subscriptions(&mut self, root: &std::path::Path) {
        let root = root.display().to_string();
        self.default_session.remove_subscriptions_for_root(&root);
        self.daemon_session_roots.retain(|_, roots| {
            roots.remove(&root);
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

fn unknown_command(cmd: &str) -> serde_json::Value {
    json!({
        "version":crate::PACKAGE_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: unknown command {}", cmd)
    })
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
    let relative_root = match query_obj
        .get("relative_root")
        .and_then(|value| value.as_str())
    {
        Some(existing) => relative_path.join(existing),
        None => relative_path.to_path_buf(),
    };
    query_obj.insert(
        "relative_root".to_string(),
        json!(relative_root.to_string_lossy().into_owned()),
    );
    serde_json::Value::Object(query_obj)
}

fn command_error(message: &str) -> serde_json::Value {
    json!({"version":crate::PACKAGE_VERSION, "error": message})
}

fn query_parse_error(message: &str) -> serde_json::Value {
    json!({
        "version":crate::PACKAGE_VERSION,
        "error": format!("failed to parse query: {message}")
    })
}

fn request_path(request: &[serde_json::Value]) -> Option<&str> {
    request.get(1).and_then(|value| value.as_str())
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
    if separator == 3 {
        return Err("expected at least one legacy trigger pattern".to_string());
    }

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
        let arg = value
            .as_str()
            .ok_or_else(|| "legacy trigger command arguments must be strings".to_string())?;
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
}

fn resolve_scm_query(
    watched_root: &std::path::Path,
    query: &Value,
    current_clock: &str,
) -> Result<ResolvedScmQuery, String> {
    let query_object = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    let scm = query_object
        .get("since")
        .and_then(|since| since.as_object())
        .and_then(|since| since.get("scm"))
        .and_then(|scm| scm.as_object())
        .ok_or_else(|| "source control clock must be an object".to_string())?;
    let mergebase_with = scm
        .get("mergebase-with")
        .and_then(Value::as_str)
        .ok_or_else(|| "key 'mergebase-with' is not present in this json object".to_string())?;
    let ScmQueryResult {
        mergebase_with,
        mergebase,
        changed_files,
    } = crate::scm::query_changed_files(watched_root, mergebase_with)?;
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
                "The merge base changed but no corresponding saved state was found for the new merge base"
                    .to_string(),
            );
        } else {
            changed_files = None;
        }
        saved_state_clock = Some(lookup.clock_saved_state);
        saved_state_info = Some(lookup.info);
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
    })
}

fn subscribe_policies(
    query: Option<&serde_json::Value>,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
    bool,
) {
    let Some(query) = query.and_then(|value| value.as_object()) else {
        return (Default::default(), Default::default(), false);
    };
    let defer = query
        .get("defer")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let drop = query
        .get("drop")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let defer_vcs = query
        .get("defer_vcs")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    (defer, drop, defer_vcs)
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

fn subscribe_response(
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
    saved_state_info: Option<Value>,
) -> Value {
    let mut response = json!({
        "version":crate::PACKAGE_VERSION,
        "subscribe":name,
        "clock":clock,
        "asserted-states":asserted_states,
    });
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

fn unilateral_response(
    name: &str,
    root: &std::path::Path,
    is_fresh_instance: bool,
    clock: Value,
    saved_state_info: Option<Value>,
    files: Value,
) -> Value {
    let mut response = json!({
        "version":crate::PACKAGE_VERSION,
        "subscription":name,
        "root":root,
        "unilateral":true,
        "is_fresh_instance":is_fresh_instance,
        "clock":clock,
        "files":files,
    });
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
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

    let mut capabilities = serde_json::Map::new();
    for name in optional.iter().chain(required.iter()) {
        if let Some(name) = name.as_str() {
            capabilities.insert(
                name.to_string(),
                serde_json::Value::Bool(SUPPORTED_CAPABILITIES.contains(&name)),
            );
        }
    }

    let unsupported_required: Vec<String> = required
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|name| !SUPPORTED_CAPABILITIES.contains(name))
        .map(ToOwned::to_owned)
        .collect();

    let mut response = serde_json::Map::new();
    response.insert(
        "version".to_string(),
        serde_json::Value::String(crate::PACKAGE_VERSION.to_string()),
    );
    response.insert(
        "buildinfo".to_string(),
        serde_json::Value::String(crate::package_buildinfo().to_string()),
    );
    response.insert(
        "capabilities".to_string(),
        serde_json::Value::Object(capabilities),
    );
    if !unsupported_required.is_empty() {
        response.insert(
            "error".to_string(),
            serde_json::Value::String(format!(
                "client required capabilities [{}] not supported by this server",
                unsupported_required.join(",")
            )),
        );
    }
    serde_json::Value::Object(response)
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

#[cfg(test)]
mod tests {
    use super::parse_sync_timeout_option;
    use serde_json::json;

    #[test]
    fn parse_sync_timeout_rejects_large_u64_values() {
        let options = json!({"sync_timeout": u64::MAX});

        assert!(
            parse_sync_timeout_option(Some(&options), "flush-subscriptions")
                .unwrap_err()
                .contains("must be <=")
        );
    }
}
