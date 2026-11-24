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

pub fn should_stop() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

pub fn consume_reload_request() -> bool {
    RELOAD_REQUESTED.swap(false, Ordering::Relaxed)
}

/// SIGTERM and SIGINT request shutdown; SIGHUP requests a config reload.
#[cfg(unix)]
pub fn install_signal_handlers() -> std::io::Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    use signal_hook::flag::register;

    static INSTALLED: std::sync::Once = std::sync::Once::new();
    let mut result = Ok(());
    INSTALLED.call_once(|| {
        result = register(SIGTERM, &STOP_REQUESTED)
            .and_then(|_| register(SIGINT, &STOP_REQUESTED))
            .and_then(|_| register(SIGHUP, &RELOAD_REQUESTED))
            .map(drop);
    });
    result
}

/// Windows has no signal handling; console control events are not handled.
#[cfg(windows)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible Unix signature"
)]
pub fn install_signal_handlers() -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn installed_handler_turns_sighup_into_reload_request() {
        consume_reload_request();
        install_signal_handlers().unwrap();

        signal_hook::low_level::raise(signal_hook::consts::SIGHUP).unwrap();

        assert!(consume_reload_request());
        assert!(!consume_reload_request());
    }
}
