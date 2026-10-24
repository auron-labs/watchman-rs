/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;

use crate::daemon_diagnostics::{DaemonDiagnostics, process_thread_count};
use crate::root::{RootRegistry, WatchedRoot};
use crate::session::ClientSession;
use crate::view::ExpensiveFieldCacheStats;
use crate::view::QueryableView;

fn cache_stats_fields(
    stats: ExpensiveFieldCacheStats,
    negative_cache_items: Option<usize>,
) -> serde_json::Value {
    json!({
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
        "negativeCacheItems": negative_cache_items,
    })
}

pub fn cache_stats_response(root: &WatchedRoot, command: &str) -> serde_json::Value {
    let stats = match command {
        crate::protocol::COMMAND_DEBUG_CONTENTHASH => root.content_hash_cache_stats(),
        crate::protocol::COMMAND_DEBUG_SYMLINK_TARGET_CACHE => root.symlink_target_cache_stats(),
        _ => ExpensiveFieldCacheStats::default(),
    };

    let negative_cache_items = match command {
        crate::protocol::COMMAND_DEBUG_CONTENTHASH => None,
        crate::protocol::COMMAND_DEBUG_SYMLINK_TARGET_CACHE => None,
        _ => None,
    };

    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
    });

    response
        .as_object_mut()
        .expect("cache stats response should be an object")
        .extend(
            cache_stats_fields(stats, negative_cache_items)
                .as_object()
                .expect("cache stats fields should be an object")
                .clone(),
        );

    response
}

pub fn root_status(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "path": root.canonical_path(),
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
        "recrawl_info": root.view().recrawl_info().map(|info| json!({
            "reason": info.reason,
            "at_tick": info.at_tick,
            "warning": info.warning,
        })),
    })
}

pub fn debug_status(roots: &RootRegistry, session: &ClientSession) -> serde_json::Value {
    let active_roots = roots.active_roots();
    debug_status_with_diagnostics(&active_roots, session, &DaemonDiagnostics::default())
}

pub(crate) fn debug_status_with_diagnostics(
    roots: &[std::sync::Arc<WatchedRoot>],
    session: &ClientSession,
    diagnostics: &DaemonDiagnostics,
) -> serde_json::Value {
    let (threads, thread_count_source) = process_thread_count();
    json!({
        "version": crate::PROTOCOL_VERSION,
        "connections": diagnostics.connections(),
        "threads": threads,
        "thread_count_source": thread_count_source,
        "current_global_lock_hold_ms": diagnostics.current_global_lock_hold_ms(),
        "roots": roots
            .iter()
            .map(|root| root_status(root.as_ref()))
            .collect::<Vec<_>>(),
        "clients": [session.debug_status()],
    })
}

pub fn watcher_info(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "watcher-debug-info": {
            "root": root.canonical_path(),
            "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
            "pending_changes": root.view().pending_changes().len(),
            "files": root.view().snapshot_files().len(),
        },
    })
}
