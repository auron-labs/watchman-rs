/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static POISONED_REASON: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn poison_slot() -> &'static Mutex<Option<String>> {
    POISONED_REASON.get_or_init(|| Mutex::new(None))
}

pub fn set_poison_state(dir: &str, now: SystemTime, syscall: &str, err: &io::Error) {
    let mut slot = poison_slot().lock().expect("poison lock poisoned");
    if slot.is_some() {
        return;
    }
    let timestamp = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let message = format!(
        "A non-recoverable condition has triggered.  Watchman needs your help!\n\
The triggering condition was at timestamp={}: {}({}) -> {}\n\
All requests will continue to fail with this message until you resolve\n\
the underlying problem.  You will find more information on fixing this at\n\
{}#poison-{}\n",
        timestamp,
        syscall,
        dir,
        err,
        trouble_url(),
        syscall
    );
    let _ = crate::logging::write_log(crate::logging::LogLevel::Err, &message);
    *slot = Some(message);
}

pub fn poisoned_reason() -> Option<String> {
    poison_slot().lock().expect("poison lock poisoned").clone()
}

pub fn clear_poison_state_for_test() {
    *poison_slot().lock().expect("poison lock poisoned") = None;
}

fn trouble_url() -> String {
    std::env::var("WATCHMAN_TROUBLE_URL").unwrap_or_else(|_| {
        "https://facebook.github.io/watchman/docs/troubleshooting.html".to_string()
    })
}
