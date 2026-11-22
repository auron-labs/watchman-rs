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
    use nix::sys::signal::{SigHandler, Signal, signal};

    for signum in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        // SAFETY: the handler only stores to atomics, which is async-signal-safe.
        let _ = unsafe { signal(signum, SigHandler::Handler(termination_signal_handler)) };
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn installed_handler_turns_sighup_into_reload_request() {
        reset_reload_state_for_test();
        install_signal_handlers();

        nix::sys::signal::raise(nix::sys::signal::Signal::SIGHUP).unwrap();

        assert!(consume_reload_request());
        assert!(!should_reload());
    }
}
