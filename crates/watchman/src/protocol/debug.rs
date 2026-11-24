/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The `debug-*` commands.

use std::sync::Arc;

use serde_json::{Value, json};

use super::request::Request;
use super::{CommandError, CommandResult, ProtocolState, reply};
use crate::daemon_diagnostics::{DaemonDiagnostics, process_thread_count};
use crate::poison;
use crate::query::ExpensiveField;
use crate::root::WatchedRoot;
use crate::subscription::SessionStatus;
use crate::wire_value::path_value;

/// Answered without the daemon-wide lock, so it can report on a daemon whose
/// lock is stuck.
pub(crate) const DEBUG_STATUS: &str = "debug-status";

fn wrong_arguments(request: &Request<'_>, expected: usize) -> Result<(), CommandError> {
    if request.args.len() == expected {
        return Ok(());
    }
    Err(format!("wrong number of arguments for '{}'", request.name).into())
}

pub(super) fn poison(_state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let (path, options) = if let Some(path) = request.args.get(1).and_then(Value::as_str) {
        (path, request.args.get(2).and_then(Value::as_object))
    } else if let Some(options) = request.args.get(1).and_then(Value::as_object) {
        (
            options
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>"),
            Some(options),
        )
    } else {
        return Err(
            "second argument to 'debug-poison' must be either a path string or an object".into(),
        );
    };
    let option = |name: &str| {
        options
            .and_then(|options| options.get(name))
            .and_then(Value::as_str)
    };
    let err = option("message").map_or_else(
        || std::io::Error::other("Cannot allocate memory"),
        std::io::Error::other,
    );
    poison::set_poison_state(path, option("syscall").unwrap_or("debug-poison"), &err);
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "poison": poison::poisoned_reason().unwrap_or_default(),
    }))
}

pub(super) fn root_status(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let resolution = state.require_root(request)?;
    let root = &resolution.root;

    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "root": path_value(root.canonical_path()),
        "root_status": root_status_json(root),
        "warning": root.warning(),
        "failure_reason": root.failure_reason(),
        "canceled": root.is_canceled(),
        "recrawl_info": recrawl_info(root),
    }))
}

fn recrawl_info(root: &WatchedRoot) -> Option<Value> {
    root.view().recrawl_info().map(|info| {
        json!({
            "reason": info.reason,
            "at_tick": info.at_tick,
            "warning": info.warning,
        })
    })
}

fn root_status_json(root: &WatchedRoot) -> Value {
    json!({
        "path": path_value(root.canonical_path()),
        "cancelled": root.is_canceled(),
        "canceled": root.is_canceled(),
        "fstype": root.filesystem_type(),
        "watcher": root.watcher(),
        "uptime": root.uptime_seconds(),
        "crawl_status": root.crawl_status(),
        "done_initial": root.done_initial(),
        "health": root.health(),
        "pending_watcher_events": root.pending_watcher_events(),
        "warning": root.warning(),
        "failure_reason": root.failure_reason(),
        "recrawl_info": recrawl_info(root),
    })
}

pub(super) fn recrawl(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    wrong_arguments(request, 2)?;
    let root = state.require_root(request)?;
    root.root.mark_debug_recrawl();
    state
        .pending_subscription_roots
        .insert(root.root.canonical_path().to_path_buf());
    reply(json!({"version": crate::PROTOCOL_VERSION, "recrawl": true}))
}

pub(super) fn show_cursors(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    wrong_arguments(request, 2)?;
    let root = state.require_root(request)?;
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "cursors": root.root.view().named_cursors(),
    }))
}

pub(super) fn ageout(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    wrong_arguments(request, 3)?;
    let root = state.require_root(request)?;
    let min_age = request
        .args
        .get(2)
        .and_then(Value::as_i64)
        .ok_or("third argument to 'debug-ageout' must be an integer")?;
    root.root.view().perform_age_out(min_age);
    reply(json!({"version": crate::PROTOCOL_VERSION, "ageout": true}))
}

pub(super) fn drop_privs(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    wrong_arguments(request, 1)?;
    state.require_owner(request)?;
    let session = state.sessions.session(request.session);
    session.drop_privileges();
    reply(json!({"version": crate::PROTOCOL_VERSION, "owner": session.is_owner()}))
}

pub(super) fn set_parallel_crawl(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    wrong_arguments(request, 3)?;
    state.require_root(request)?;
    let enabled = request
        .args
        .get(2)
        .and_then(Value::as_bool)
        .ok_or("third argument to 'debug-set-parallel-crawl' must be a boolean")?;
    reply(json!({"version": crate::PROTOCOL_VERSION, "enable_parallel_crawl": enabled}))
}

pub(super) fn set_subscriptions_paused(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    wrong_arguments(request, 2)?;
    let paused = request
        .args
        .get(1)
        .and_then(Value::as_object)
        .ok_or("second argument to 'debug-set-subscriptions-paused' must be an object")?;
    let paused = state
        .sessions
        .session(request.session)
        .subscriptions_mut()
        .debug_set_paused(paused)?;
    reply(json!({"version": crate::PROTOCOL_VERSION, "paused": paused}))
}

pub(super) fn get_subscriptions(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let root = state.require_root(request)?;
    let session = state.sessions.session(request.session);
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "root": path_value(root.root.canonical_path()),
        "subscriptions": session
            .subscriptions()
            .debug_subscriptions_for_root(root.root.canonical_path()),
        "unilateral_info": {"queued": session.pending_unilateral()},
    }))
}

pub(super) fn get_asserted_states(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    let root = state.require_root(request)?;
    let states: Vec<Value> = root
        .root
        .asserted_states()
        .into_iter()
        .map(|name| json!({"name": name, "state": "Asserted"}))
        .collect();
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "root": path_value(root.root.canonical_path()),
        "states": states,
    }))
}

pub(super) fn status(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let session = state.sessions.session(request.session);
    session.publish_status();
    reply(debug_status(
        request.args,
        &state.roots.active_roots(),
        session.status(),
        &state.daemon_diagnostics,
    )?)
}

/// The `debug-status` response, as an envelope even when it is an error.
pub(crate) fn debug_status_envelope(
    request: &[Value],
    roots: &[Arc<WatchedRoot>],
    session: &SessionStatus,
    diagnostics: &DaemonDiagnostics,
) -> Value {
    debug_status(request, roots, session, diagnostics).unwrap_or_else(CommandError::into_envelope)
}

fn debug_status(
    request: &[Value],
    roots: &[Arc<WatchedRoot>],
    session: &SessionStatus,
    diagnostics: &DaemonDiagnostics,
) -> Result<Value, CommandError> {
    if request.len() != 1 {
        return Err("wrong number of arguments for 'debug-status'".into());
    }
    if let Some(reason) = poison::poisoned_reason() {
        return Err(reason.into());
    }
    let threads = process_thread_count();
    Ok(json!({
        "version": crate::PROTOCOL_VERSION,
        "connections": diagnostics.connections(),
        "threads": threads,
        "thread_count_source": if threads.is_some() { "procfs" } else { "unavailable" },
        "current_global_lock_hold_ms": diagnostics.current_global_lock_hold_ms(),
        "roots": roots
            .iter()
            .map(|root| root_status_json(root))
            .collect::<Vec<_>>(),
        "clients": [session.to_json()],
    }))
}

pub(super) fn watcher_info(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let resolution = state.require_root(request)?;
    let root = &resolution.root;
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "watcher-debug-info": {
            "root": path_value(root.canonical_path()),
            "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
            "pending_changes": root.view().pending_change_count(),
            "files": root.view().snapshot_files().len(),
        },
    }))
}

pub(super) fn watcher_info_clear(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    let root = state.require_root(request)?;
    root.root.view().clear_watcher_debug_info();
    reply(json!({"version": crate::PROTOCOL_VERSION}))
}

pub(super) fn contenthash(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    cache_stats(state, request, ExpensiveField::Sha1Hex)
}

pub(super) fn symlink_target_cache(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    cache_stats(state, request, ExpensiveField::SymlinkTarget)
}

fn cache_stats(
    state: &mut ProtocolState,
    request: &Request<'_>,
    field: ExpensiveField,
) -> CommandResult {
    wrong_arguments(request, 2)?;
    let root = state.require_root(request)?;
    let stats = root.root.query_target().caches.stats(field);
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "cacheHit": stats.hits,
        "cacheShare": 0,
        "cacheMiss": stats.misses,
        "cacheEvict": stats.evictions,
        "cacheStore": 0,
        "cacheLoad": 0,
        "cacheErase": 0,
        "clearCount": 0,
        "size": stats.items,
        "items": stats.items,
        "maxItems": stats.max_items,
        "hits": stats.hits,
        "misses": stats.misses,
        "evictions": stats.evictions,
        "negativeCacheItems": null,
    }))
}
