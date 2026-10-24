/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

#[derive(Debug, Default)]
pub(crate) struct DaemonDiagnostics {
    connections: AtomicUsize,
    current_global_lock_started_ns: AtomicU64,
}

impl DaemonDiagnostics {
    pub(crate) fn connection_opened(&self) -> ConnectionGuard<'_> {
        self.connections.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard { diagnostics: self }
    }

    /// Number of client handlers currently serving accepted connections.
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub(crate) fn global_lock_acquired(&self) {
        self.current_global_lock_started_ns
            .store(monotonic_nanos(), Ordering::Release);
    }

    pub(crate) fn global_lock_released(&self) {
        self.current_global_lock_started_ns
            .store(0, Ordering::Release);
    }

    /// Age of the currently held global protocol lock, or zero when idle.
    pub(crate) fn current_global_lock_hold_ms(&self) -> f64 {
        let started = self.current_global_lock_started_ns.load(Ordering::Acquire);
        if started == 0 {
            return 0.0;
        }
        monotonic_nanos().saturating_sub(started) as f64 / 1_000_000.0
    }
}

pub(crate) struct ConnectionGuard<'a> {
    diagnostics: &'a DaemonDiagnostics,
}

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        self.diagnostics.connections.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn process_thread_count() -> (Option<usize>, &'static str) {
    #[cfg(target_os = "linux")]
    {
        let count = std::fs::read_dir("/proc/self/task")
            .ok()
            .map(|threads| threads.filter_map(Result::ok).count());
        (
            count,
            if count.is_some() {
                "procfs"
            } else {
                "unavailable"
            },
        )
    }

    #[cfg(not(target_os = "linux"))]
    {
        (None, "unavailable")
    }
}

fn monotonic_nanos() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_nanos()
        .max(1)
        .min(u64::MAX as u128) as u64
}
