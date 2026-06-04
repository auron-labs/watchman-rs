/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;

use crate::root::{RootRegistry, WatchedRoot};
use crate::session::ClientSession;
use crate::view::QueryableView;

pub fn cache_stats_response() -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "cacheHit": 0,
        "cacheShare": 0,
        "cacheMiss": 0,
        "cacheEvict": 0,
        "cacheStore": 0,
        "cacheLoad": 0,
        "cacheErase": 0,
        "clearCount": 0,
        "size": 0,
    })
}

pub fn root_status(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "path": root.canonical_path(),
        "cancelled": root.is_canceled(),
        "canceled": root.is_canceled(),
        "fstype": root.filesystem_type(),
        "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
        "uptime": root.uptime_seconds(),
        "crawl_status": "idle",
        "done_initial": true,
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
    json!({
        "version": crate::PACKAGE_VERSION,
        "roots": roots
            .active_roots()
            .into_iter()
            .map(|root| root_status(&root))
            .collect::<Vec<_>>(),
        "clients": [session.debug_status()],
    })
}

pub fn watcher_info(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "watcher-debug-info": {
            "root": root.canonical_path(),
            "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
            "pending_changes": root.view().pending_changes().len(),
            "files": root.view().snapshot_files().len(),
        },
    })
}
