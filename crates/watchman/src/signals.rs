/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::atomic::{AtomicBool, Ordering};

static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn request_shutdown() {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn request_reload() {
    RELOAD_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn should_stop() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

pub fn should_reload() -> bool {
    RELOAD_REQUESTED.load(Ordering::Relaxed)
}

pub fn consume_reload_request() -> bool {
    RELOAD_REQUESTED.swap(false, Ordering::Relaxed)
}

#[cfg(unix)]
extern "C" fn termination_signal_handler(signal: libc::c_int) {
    if signal == libc::SIGTERM || signal == libc::SIGINT {
        request_shutdown();
    } else if signal == libc::SIGHUP {
        request_reload();
    }
}

#[cfg(unix)]
pub fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
pub fn install_signal_handlers() {}

pub fn reset_stop_state_for_test() {
    STOP_REQUESTED.store(false, Ordering::Relaxed);
}

pub fn reset_reload_state_for_test() {
    RELOAD_REQUESTED.store(false, Ordering::Relaxed);
}

#[cfg(unix)]
pub fn handle_signal_for_test(signal: libc::c_int) {
    termination_signal_handler(signal);
}
