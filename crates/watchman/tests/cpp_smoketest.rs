/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]
#![recursion_limit = "256"]

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;
use watchman::CanonicalPath;
use watchman::Connector;
use watchman::SubscriptionData;
use watchman::Value as BserValue;
use watchman::fields::NameOnly;
use watchman::pdu::SubscribeRequest;

const SMOKE_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "cmd-clock",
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
    "cmd-watch-list",
    "cmd-watch-project",
];

fn cpp_parity_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_smoke_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_smoke_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_smoke_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized smoke snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_execution_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_trigger_execution_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_execution_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_capability_surface_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_capability_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_capability_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized capability snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_watcher_runtime_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_watcher_runtime_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_watcher_runtime_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized watcher snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_delivery_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_delivery_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_delivery_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized subscription snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_semantics_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_query_semantics_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_semantics_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_since_command_surface_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_since_command_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_since_command_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized since-command snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_query_debug_cookie_surface_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_query_debug_cookie_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_query_debug_cookie_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized query-debug snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_git_always_include_directories_scope_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_git_always_include_directories_scope_scenario(Implementation::Rust {
        bin: rust_bin,
    })
    .await;
    let cpp_snapshot = run_git_always_include_directories_scope_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized SCM always_include_directories snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_cli_request_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_cli_request_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_cli_request_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized CLI snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_cli_autospawn_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_cli_autospawn_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_cli_autospawn_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized CLI autospawn snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_short_alias_cli_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_short_alias_cli_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_short_alias_cli_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized short-alias CLI snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_binaries_match_on_version_flag_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_version_flag_scenario(&rust_bin);
    let cpp_snapshot = run_version_flag_scenario(&PathBuf::from(cpp_bin));

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized version-flag snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_daemon_lifecycle_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_daemon_lifecycle_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_daemon_lifecycle_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized lifecycle snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_inetd_lifecycle_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_inetd_lifecycle_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_inetd_lifecycle_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized inetd lifecycle snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_error_surface_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_error_surface_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_error_surface_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized error snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_scm_saved_state_scenario() {
    let _guard = cpp_parity_test_lock();
    if !tool_available("git") {
        return;
    }

    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_scm_saved_state_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_scm_saved_state_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized SCM/saved-state snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_subscription_disconnect_cleanup_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot =
        run_subscription_disconnect_cleanup_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_subscription_disconnect_cleanup_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized disconnect-cleanup snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_restart_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_trigger_restart_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_restart_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-restart snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_trigger_overlap_scenario() {
    let _guard = cpp_parity_test_lock();
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_trigger_overlap_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_trigger_overlap_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized trigger-overlap snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[derive(Clone)]
enum Implementation {
    Rust { bin: PathBuf },
    Cpp { bin: PathBuf },
}

impl Implementation {
    fn name(&self) -> &'static str {
        match self {
            Self::Rust { .. } => "rust",
            Self::Cpp { .. } => "cpp",
        }
    }

    fn bin(&self) -> &Path {
        match self {
            Self::Rust { bin } | Self::Cpp { bin } => bin.as_path(),
        }
    }

    fn daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "--foreground".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "--foreground".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }

    fn background_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        let named_pipe = paths.base.join("watchman.pipe");
        match self {
            Self::Rust { .. } => vec![
                "-S".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--named-pipe-path={}", named_pipe.display()),
                format!("--logfile={}", paths.log.display()),
                "--log-level=0".to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "-S".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--named-pipe-path={}", named_pipe.display()),
                format!("--logfile={}", paths.log.display()),
                "--log-level=0".to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }

    fn inetd_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "--foreground".to_string(),
                "--inetd".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "--foreground".to_string(),
                "--inetd".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }

    fn short_alias_daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "-f".to_string(),
                "-u".to_string(),
                paths.sock.display().to_string(),
                "-o".to_string(),
                paths.log.display().to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "-f".to_string(),
                "-U".to_string(),
                paths.sock.display().to_string(),
                "-o".to_string(),
                paths.log.display().to_string(),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }
}

struct ScenarioPaths {
    base: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    log: PathBuf,
    state: PathBuf,
    pid: PathBuf,
}

struct ChildGuard {
    implementation: &'static str,
    log: PathBuf,
    child: Child,
}

impl ChildGuard {
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("try_wait should succeed")
    }

    fn wait(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.try_wait().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

async fn run_smoke_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(implementation.name());
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let version = request_json(&client, vec![json!("version")]).await;
    let sockname = request_json(&client, vec![json!("get-sockname")]).await;
    let pid = request_json(&client, vec![json!("get-pid")]).await;
    assert!(pid["pid"].as_i64().unwrap_or_default() > 0);

    let capabilities = request_json(&client, vec![json!("list-capabilities")]).await;
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let watch_list = request_json(&client, vec![json!("watch-list")]).await;
    let get_config = request_json(&client, vec![json!("get-config"), json!(watch_root)]).await;

    let initial_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let clock = request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let since_clock = clock["clock"].clone();

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root),
            json!({
                "name": "smoke-trigger",
                "command": ["/bin/true"],
            }),
        ],
    )
    .await;
    let trigger_list = request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await;

    fs::write(paths.root.join("nested/added.txt"), b"added\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/added.txt").await;

    let since_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": since_clock,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("smoke-trigger"),
        ],
    )
    .await;
    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "version": version,
            "get_sockname": sockname,
            "get_pid": pid,
            "list_capabilities": capabilities,
            "watch_project": watch_project,
            "watch_list": watch_list,
            "get_config": get_config,
            "initial_query": initial_query,
            "clock": clock,
            "trigger_create": trigger_create,
            "trigger_list": trigger_list,
            "since_query": since_query,
            "trigger_delete": trigger_delete,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_execution_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-exec-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/existing.rs"), b"fn main() {}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root),
            json!({
                "name": "smoke-trigger",
                "command": [script, output],
                "append_files": true,
                "expression": ["suffix", "rs"],
            }),
        ],
    )
    .await;
    wait_for_file_contains(&paths.base.join("trigger-output.txt"), "nested/existing.rs");
    let create_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    fs::remove_file(paths.base.join("trigger-output.txt")).unwrap();

    let trigger_replace = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root),
            json!({
                "name": "smoke-trigger",
                "command": [paths.base.join("record-trigger.sh"), paths.base.join("trigger-output.txt")],
                "append_files": true,
                "expression": ["suffix", "txt"],
            }),
        ],
    )
    .await;
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "nested/existing.txt",
    );
    let replace_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("smoke-trigger"),
        ],
    )
    .await;
    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "create_output": create_output,
            "trigger_replace": trigger_replace,
            "replace_output": replace_output,
            "trigger_delete": trigger_delete,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_capability_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("capability-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let version_plain = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["version"]"#,
    );
    let version_negotiated = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "version",
            {
                "optional": [
                    "cmd-get-pid",
                    "term-match",
                    "field-atime",
                    expected_watcher_capability(),
                ],
                "required": [
                    "cmd-shutdown-server",
                    "cmd-unknown-capability",
                ],
            }
        ]))
        .unwrap()
        .as_slice(),
    );
    let list_capabilities = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["list-capabilities"]"#,
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    let mut all_capabilities = list_capabilities["capabilities"].clone();
    sort_string_array(&mut all_capabilities);

    normalize_snapshot(
        json!({
            "version_plain": {
                "version": version_plain["version"].clone(),
                "buildinfo": version_plain["buildinfo"].clone(),
                "has_capabilities": version_plain.get("capabilities").is_some(),
            },
            "version_negotiated": {
                "version": version_negotiated["version"].clone(),
                "buildinfo": version_negotiated["buildinfo"].clone(),
                "requested": version_negotiated["capabilities"].clone(),
                "error": version_negotiated["error"].clone(),
            },
            "all_capabilities": all_capabilities,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_watcher_runtime_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("watcher-runtime-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/file.txt"), b"hello\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let root_status =
        request_json(&client, vec![json!("debug-root-status"), json!(watch_root)]).await;
    let watcher_info = request_json(
        &client,
        vec![json!("debug-watcher-info"), json!(watch_root)],
    )
    .await;
    let watcher_clear = request_json(
        &client,
        vec![json!("debug-watcher-info-clear"), json!(watch_root)],
    )
    .await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": {
                "watch": watch_project["watch"].clone(),
                "relative_path": watch_project["relative_path"].clone(),
                "watcher": watch_project["watcher"].clone(),
            },
            "root_status": {
                "watcher": root_status["root_status"]["watcher"].clone(),
                "path": root_status["root_status"]["path"].clone(),
                "fstype": root_status["root_status"]["fstype"].clone(),
            },
            "watcher_info": {
                "watcher": watcher_info["watcher-debug-info"]
                    .get("watcher")
                    .and_then(serde_json::Value::as_str)
                    .map(serde_json::Value::from)
                    .or_else(|| {
                        watcher_info["watcher-debug-info"]["watcher"]
                            .get("name")
                            .cloned()
                    })
                    .or_else(|| {
                        root_status["root_status"]["watcher"]
                            .as_str()
                            .map(serde_json::Value::from)
                    }),
            },
            "watcher_clear": watcher_clear,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_delivery_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("subscription-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("a")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("a/lemon.txt"), b"lemon\n").unwrap();
    fs::write(paths.root.join("b.txt"), b"b\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    let initial = match wait_for_subscription_event(&mut sub).await {
        SubscriptionData::FilesChanged(result) => render_subscription_result(result),
        other => panic!("expected initial FilesChanged event, got {other:?}"),
    };

    fs::write(paths.root.join("a/new.txt"), b"new\n").unwrap();
    let live_update = wait_for_subscription_file(&mut sub, "a/new.txt").await;

    let watch_del = request_json(
        &client,
        vec![
            json!("watch-del"),
            json!(paths.root.canonicalize().unwrap()),
        ],
    )
    .await;

    let canceled = match wait_for_subscription_event(&mut sub).await {
        SubscriptionData::Canceled => json!({"kind": "canceled"}),
        other => panic!("expected canceled event, got {other:?}"),
    };

    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "subscribe_setup": {
                "subscribe": "<subname>",
                "clock": setup.clock,
                "asserted-states": setup.asserted_states,
                "saved-state-info": setup.saved_state_info,
                "version": setup.version,
            },
            "initial_event": initial,
            "live_update": live_update,
            "watch_del": watch_del,
            "canceled": canceled,
        }),
        &paths,
    )
}

async fn run_query_semantics_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-semantics-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("empty-dir")).unwrap();
    fs::create_dir_all(paths.root.join("includes/second")).unwrap();
    fs::create_dir_all(paths.root.join("Hello")).unwrap();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::create_dir_all(paths.root.join("scoped")).unwrap();
    fs::create_dir_all(paths.root.join("src/inner")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("includes/second/bar.h"), b"bar\n").unwrap();
    fs::write(paths.root.join(".hidden.c"), b"hidden\n").unwrap();
    fs::write(paths.root.join(".hidden.RS"), b"hidden-rs\n").unwrap();
    fs::write(paths.root.join("HelloFile"), b"x\n").unwrap();
    fs::write(paths.root.join("hello.c"), b"x\n").unwrap();
    fs::write(paths.root.join("escape*star.h"), b"x\n").unwrap();
    fs::write(paths.root.join("src/main.rs"), b"main\n").unwrap();
    fs::write(paths.root.join("src/inner/helper.TXT"), b"helper\n").unwrap();
    fs::write(paths.root.join("empty.txt"), b"").unwrap();
    fs::write(paths.root.join("hashed.txt"), b"watchman").unwrap();
    fs::write(paths.root.join("nested/nonempty.txt"), b"nonempty\n").unwrap();
    fs::write(paths.root.join("permission-denied.txt"), b"forbidden").unwrap();
    fs::write(paths.root.join("scoped/keep.txt"), b"keep\n").unwrap();
    symlink("src/main.rs", paths.root.join("src-link")).unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![
            json!("watch-project"),
            json!(paths.root.join("includes/second")),
        ],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let watch_project_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "relative_root": "includes/second",
            }),
        ],
    )
    .await;

    let fresh_instance_empty = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": ["name"],
                "empty_on_fresh_instance": true,
            }),
        ],
    )
    .await;

    let default_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
            }),
        ],
    )
    .await;

    let rich_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": [
                    "name",
                    "exists",
                    "type",
                    "size",
                    "cclock",
                    "oclock",
                    "symlink_target",
                    "content.sha1hex",
                ],
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                    {"path": "src-link", "depth": 0},
                    {"path": "empty.txt", "depth": 0},
                ],
            }),
        ],
    )
    .await;

    let scalar_fields = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({
                "fields": [
                    "name",
                    "uid",
                    "gid",
                    "mode",
                    "mtime",
                    "mtime_ms",
                    "mtime_us",
                    "mtime_ns",
                    "mtime_f",
                    "ctime",
                    "ctime_ms",
                    "ctime_us",
                    "ctime_ns",
                    "ctime_f",
                    "atime",
                    "atime_ms",
                    "atime_us",
                    "atime_ns",
                    "atime_f",
                    "ino",
                    "dev",
                    "nlink",
                    "type",
                ],
                "path": [
                    {"path": "src/main.rs", "depth": 0},
                ],
            }),
        ],
    )
    .await;

    let relative_root = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h"],
                "relative_root": "includes\\second",
            }),
        ],
    )
    .await;

    let dotfiles_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["*.c"]}),
        ],
    )
    .await;

    let dotfiles_enabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["*.c"], "glob_includedotfiles": true}),
        ],
    )
    .await;

    let noescape_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": false}),
        ],
    )
    .await;

    let noescape_enabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": true}),
        ],
    )
    .await;

    let case_sensitive_true = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
        ],
    )
    .await;

    let case_sensitive_false = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
        ],
    )
    .await;

    let dedup_overlap = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
            }),
        ],
    )
    .await;

    let path_depth_unlimited = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [{"path": "includes/second/bar.h", "depth": -1}],
            }),
        ],
    )
    .await;

    let suffix_string = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": "c"}),
        ],
    )
    .await;

    let suffix_array = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": ["c", "txt"]}),
        ],
    )
    .await;

    let empty_glob = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "glob": []}),
        ],
    )
    .await;

    let empty_path = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "path": []}),
        ],
    )
    .await;

    let empty_suffix = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "suffix": []}),
        ],
    )
    .await;

    let suffix_glob_conflict = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"suffix\":[\"c\"],\"glob\":[\"**/*.h\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let absolute_glob = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"//fbandroid/*.cpp\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let bad_glob_noescape = run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--sockname",
            paths.sock.to_str().unwrap(),
        ],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"**/*.h\"],\"glob_noescape\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let match_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true, "noescape": false}],
            }),
        ],
    )
    .await;

    let match_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "hello*", "basename"],
            }),
        ],
    )
    .await;

    let match_dotfiles = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true}],
            }),
        ],
    )
    .await;

    let match_noescape = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["match", "escape\\*star.h", "basename", {"noescape": false}],
            }),
        ],
    )
    .await;

    let ipcre_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["ipcre", "helper\\.txt$", "basename"],
            }),
        ],
    )
    .await;

    let imatch_basename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["imatch", "*.txt", "basename"],
            }),
        ],
    )
    .await;

    let suffix_set_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["suffix", ["rs", "txt"]],
            }),
        ],
    )
    .await;

    let name_array_wholename = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["name", ["src/main.rs", "empty.txt"], "wholename"],
            }),
        ],
    )
    .await;

    let pcre_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["pcre", "helper\\.txt$", "basename"],
            }),
        ],
    )
    .await;

    let dirname = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["dirname", "src", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let idirname = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["idirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let dirname_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["dirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
    )
    .await;

    let boolean_combinators = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": [
                    "allof",
                    ["type", "f"],
                    [
                        "anyof",
                        ["name", "HelloFile"],
                        ["imatch", "*.txt", "basename"]
                    ],
                    ["not", ["name", "hello.c"]]
                ],
            }),
        ],
    )
    .await;

    let true_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "true",
            }),
        ],
    )
    .await;

    let false_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "HelloFile", "depth": 0},
                    {"path": "hello.c", "depth": 0},
                    {"path": "src/inner/helper.TXT", "depth": 0},
                ],
                "expression": "false",
            }),
        ],
    )
    .await;

    let empty_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": "empty",
            }),
        ],
    )
    .await;

    let size_zero_expression = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "nested/nonempty.txt", "depth": 0},
                ],
                "expression": ["size", "eq", 0],
            }),
        ],
    )
    .await;

    let type_file = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "f"],
            }),
        ],
    )
    .await;

    let type_directory = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [
                    {"path": "empty.txt", "depth": 0},
                    {"path": "empty-dir", "depth": 0},
                    {"path": "src-link", "depth": 0},
                ],
                "expression": ["type", "d"],
            }),
        ],
    )
    .await;

    let type_symlink = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "expression": ["type", "l"],
            }),
        ],
    )
    .await;

    let name_case_insensitive = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["name", "SRC/INNER/HELPER.TXT", "wholename"],
            }),
        ],
    )
    .await;

    let stat_since_mtime = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "path": [{"path": "src/main.rs", "depth": 0}],
                "expression": ["since", 0, "mtime"],
            }),
        ],
    )
    .await;

    let stat_since_invalid_clock = run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--sockname",
            paths.sock.to_str().unwrap(),
        ],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"since\",\"c:1:1\",\"mtime\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let invalid_lock_timeout = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"lock_timeout\":-1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let invalid_always_include_directories = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"always_include_directories\":1}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let initial_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let initial_clock_value = initial_clock["clock"].clone();

    let since_null_clock = request_json(
        &client,
        vec![json!("since"), json!(watch_root), json!("c:0:0:0:0")],
    )
    .await;

    fs::write(paths.root.join("changed-outside.txt"), b"changed\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "changed-outside.txt").await;

    let since_pattern = request_json(
        &client,
        vec![
            json!("since"),
            json!(watch_root),
            initial_clock_value.clone(),
            json!("*.txt"),
        ],
    )
    .await;

    let since_plus_path = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "path": [{"path": "scoped/keep.txt", "depth": 0}],
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    fs::write(paths.root.join("src/fresh.rs"), b"fresh\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/fresh.rs").await;

    let since_plus_glob = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value.clone(),
                "glob": ["**/*.rs"],
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let invalid_relative_root = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"glob\":[\"*/*.h\"],\"relative_root\":\"bogus\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let malformed_name_expression = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":\"name\"}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let malformed_name_arity = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            "[\"query\",\"{}\",{{\"fields\":[\"name\"],\"expression\":[\"name\",\"one\",\"two\",\"three\"]}}]",
            watch_root.display()
        )
        .as_bytes(),
    );

    let delete_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let delete_clock_value = delete_clock["clock"].clone();
    fs::remove_file(paths.root.join("hashed.txt")).unwrap();

    let deleted_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "since": delete_clock_value,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let directory_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "empty-dir"],
            }),
        ],
    )
    .await;

    let mut denied_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    denied_perms.set_mode(0o000);
    fs::set_permissions(paths.root.join("permission-denied.txt"), denied_perms).unwrap();

    let unreadable_sha1 = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "permission-denied.txt"],
            }),
        ],
    )
    .await;

    let mut restored_perms = fs::metadata(paths.root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    restored_perms.set_mode(0o644);
    fs::set_permissions(paths.root.join("permission-denied.txt"), restored_perms).unwrap();

    fs::write(paths.root.join("src/new.rs"), b"new\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/new.rs").await;

    let since_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": initial_clock_value,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "watch_project_query": watch_project_query,
            "fresh_instance_empty": fresh_instance_empty,
            "default_fields": default_fields,
            "rich_fields": rich_fields,
            "scalar_fields": scalar_fields,
            "relative_root": relative_root,
            "dotfiles_disabled": dotfiles_disabled,
            "dotfiles_enabled": dotfiles_enabled,
            "noescape_disabled": noescape_disabled,
            "noescape_enabled": noescape_enabled,
            "case_sensitive_true": case_sensitive_true,
            "case_sensitive_false": case_sensitive_false,
            "dedup_overlap": dedup_overlap,
            "path_depth_unlimited": path_depth_unlimited,
            "suffix_string": suffix_string,
            "suffix_array": suffix_array,
            "empty_glob": empty_glob,
            "empty_path": empty_path,
            "empty_suffix": empty_suffix,
            "suffix_glob_conflict": suffix_glob_conflict,
            "absolute_glob": absolute_glob,
            "bad_glob_noescape": bad_glob_noescape,
            "match_basename": match_basename,
            "match_case_insensitive": match_case_insensitive,
            "match_dotfiles": match_dotfiles,
            "match_noescape": match_noescape,
            "ipcre_basename": ipcre_basename,
            "imatch_basename": imatch_basename,
            "suffix_set_expression": suffix_set_expression,
            "name_array_wholename": name_array_wholename,
            "pcre_case_insensitive": pcre_case_insensitive,
            "dirname": dirname,
            "idirname": idirname,
            "dirname_case_insensitive": dirname_case_insensitive,
            "boolean_combinators": boolean_combinators,
            "true_expression": true_expression,
            "false_expression": false_expression,
            "empty_expression": empty_expression,
            "size_zero_expression": size_zero_expression,
            "type_file": type_file,
            "type_directory": type_directory,
            "type_symlink": type_symlink,
            "name_case_insensitive": name_case_insensitive,
            "stat_since_mtime": stat_since_mtime,
            "stat_since_invalid_clock": stat_since_invalid_clock,
            "invalid_lock_timeout": invalid_lock_timeout,
            "invalid_always_include_directories": invalid_always_include_directories,
            "initial_clock": initial_clock,
            "since_null_clock": since_null_clock,
            "since_pattern": since_pattern,
            "since_plus_path": since_plus_path,
            "since_plus_glob": since_plus_glob,
            "invalid_relative_root": invalid_relative_root,
            "malformed_name_expression": malformed_name_expression,
            "malformed_name_arity": malformed_name_arity,
            "deleted_sha1": deleted_sha1,
            "directory_sha1": directory_sha1,
            "unreadable_sha1": unreadable_sha1,
            "since_query": since_query,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_since_command_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("since-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("changed.txt"), b"before\n").unwrap();
    fs::write(paths.root.join("changed.rs"), b"before\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap();
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    let initial_clock =
        request_json(&client, vec![json!("clock"), json!(watch_root.clone()), json!({})]).await;
    let initial_clock_value = initial_clock["clock"].clone();

    fs::write(paths.root.join("changed.txt"), b"after\n").unwrap();
    fs::write(paths.root.join("changed.rs"), b"after\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "changed.txt").await;
    wait_for_name_in_query(&client, &watch_root, "changed.rs").await;

    let since_null_clock = request_json(
        &client,
        vec![json!("since"), json!(watch_root.clone()), json!("c:0:0:0:0")],
    )
    .await;
    let since_pattern = request_json(
        &client,
        vec![
            json!("since"),
            json!(watch_root.clone()),
            initial_clock_value,
            json!("*.txt"),
        ],
    )
    .await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "since_null_clock": since_null_clock,
            "since_pattern": since_pattern,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_query_debug_cookie_surface_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("query-debug-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap();
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(watch_project["watch"].as_str().unwrap());

    let query_default = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let query_sync_disabled = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root.clone()),
            json!({"fields": ["name"], "sync_timeout": 0}),
        ],
    )
    .await;

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "query_default": query_default,
            "query_sync_disabled": query_sync_disabled,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_git_always_include_directories_scope_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!("git-always-include-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();

    init_git_repo(&paths.root);
    git_run(&paths.root, &["checkout", "-b", "feature"]);
    fs::create_dir_all(paths.root.join("adir")).unwrap();
    fs::write(paths.root.join("adir/file"), b"changed\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "add nested file"]);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );
    let watch_root = watch_project["watch"]
        .as_str()
        .expect("watch-project response should contain watch path");

    let response = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "expression": [
                    "anyof",
                    ["match", "adir", "basename"],
                    ["dirname", "adir"],
                ],
                "fields": ["name", "type"],
                "since": {"scm": {"mergebase-with": "main"}},
                "sync_timeout": 0,
                "always_include_directories": true,
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "response": response,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_cli_request_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-request-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        b"{\"test-key\":\"test-value\"}\n",
    )
    .unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();
    let missing_sock = paths.base.join("missing.sock");

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.join("nested").to_str().unwrap(),
        ],
    );

    let get_config = run_cli_json_request(
        implementation.bin(),
        &[
            "--pretty",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-config",
            paths.root.to_str().unwrap(),
        ],
    );

    let no_pretty_output = run_cli_raw_request(
        implementation.bin(),
        &[
            "--pretty",
            "--no-pretty",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ],
    );

    let named_pipe_compat = run_cli_json_request(
        implementation.bin(),
        &[
            "--named-pipe-path",
            paths.base.join("watchman.pipe").to_str().unwrap(),
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ],
    );

    let server_encoding_json = run_cli_bser_request(
        implementation.bin(),
        &[
            "--server-encoding",
            "json",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser-v2",
            "get-sockname",
        ],
        false,
    );

    let server_encoding_bser_v2 = run_cli_json_request(
        implementation.bin(),
        &[
            "--server-encoding",
            "bser-v2",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ],
    );

    let bser_stdin_request = serde_bser::ser::serialize(Vec::new(), &vec![json!("get-sockname")])
        .expect("BSER stdin request should serialize");
    let json_command_bser_stdin = run_cli_bser_stdin_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        &bser_stdin_request,
    );

    let json_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["get-sockname"]"#,
    );

    let no_spawn = run_cli_bser_request(
        implementation.bin(),
        &[
            "--no-spawn",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser-v2",
            "get-sockname",
        ],
        false,
    );

    let no_spawn_client_mode_query = run_cli_json_command(
        implementation.bin(),
        &[
            "-j",
            "--no-spawn",
            "--sockname",
            missing_sock.to_str().unwrap(),
        ],
        format!(
            r#"["query","{}",{{"fields":["name"]}}]"#,
            paths.root.display()
        )
        .as_bytes(),
    );

    let no_local = run_cli_json_command_failure(
        implementation.bin(),
        &[
            "-j",
            "--no-spawn",
            "--no-local",
            "--sockname",
            missing_sock.to_str().unwrap(),
        ],
        format!(
            r#"["query","{}",{{"fields":["name"]}}]"#,
            paths.root.display()
        )
        .as_bytes(),
    );

    let bser_v1 = run_cli_request_failure(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser-v1",
            "get-sockname",
        ],
    );

    let bser_alias = run_cli_bser_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--output-encoding",
            "bser",
            "get-sockname",
        ],
        true,
    );

    let mut persistent = Command::new(implementation.bin())
        .args([
            "--persistent",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "get-sockname",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("persistent CLI request failed to launch: {err}"));
    std::thread::sleep(Duration::from_millis(250));
    let persistent_running_before_shutdown = persistent
        .try_wait()
        .expect("persistent request wait should succeed")
        .is_none();

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    let persistent_output = persistent
        .wait_with_output()
        .expect("persistent CLI request should finish after shutdown");
    let persistent_output = json!({
        "status": persistent_output.status.code(),
        "stdout": serde_json::from_slice::<serde_json::Value>(&persistent_output.stdout)
            .expect("persistent CLI output should decode as JSON"),
    });
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "get_config": get_config,
            "no_pretty_output": no_pretty_output,
            "named_pipe_compat": named_pipe_compat,
            "server_encoding_json": server_encoding_json,
            "server_encoding_bser_v2": server_encoding_bser_v2,
            "json_command_bser_stdin": json_command_bser_stdin,
            "json_command": json_command,
            "no_spawn": no_spawn,
            "no_spawn_client_mode_query": no_spawn_client_mode_query,
            "no_local": no_local,
            "bser_v1": bser_v1,
            "bser_alias": bser_alias,
            "persistent_running_before_shutdown": persistent_running_before_shutdown,
            "persistent_output": persistent_output,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_cli_autospawn_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("cli-autospawn-{}", implementation.name()));
    let runtime_dir = paths.base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();

    let output = Command::new(implementation.bin())
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .args([
            "-S",
            "--sockname",
            paths.sock.to_str().unwrap(),
            "--pidfile",
            paths.pid.to_str().unwrap(),
            "--logfile",
            paths.log.to_str().unwrap(),
            "--statefile",
            paths.state.to_str().unwrap(),
            "--output-encoding",
            "bser-v2",
            "get-sockname",
        ])
        .output()
        .unwrap_or_else(|err| panic!("CLI autospawn request failed to launch: {err}"));
    assert!(
        output.status.success(),
        "CLI autospawn request failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let get_sockname =
        decode_bser_response(&output.stdout).expect("CLI autospawn BSER decode should succeed");

    wait_for_file(&paths.sock);
    wait_for_daemon_ready_for_path(&paths.sock);
    wait_for_file(&paths.pid);
    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "pidfile": pidfile,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_short_alias_cli_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("short-alias-cli-{}", implementation.name()));

    let mut daemon = spawn_daemon_with_args(
        &implementation,
        &paths,
        implementation.short_alias_daemon_args(&paths),
    );
    wait_for_socket(&mut daemon, &paths.sock);

    let get_sockname = run_cli_json_request(
        implementation.bin(),
        &["-U", paths.sock.to_str().unwrap(), "get-sockname"],
    );

    let json_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "-U", paths.sock.to_str().unwrap()],
        br#"["get-sockname"]"#,
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &["-U", paths.sock.to_str().unwrap(), "shutdown-server"],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "json_command": json_command,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

fn run_version_flag_scenario(bin: &Path) -> serde_json::Value {
    let long = Command::new(bin)
        .arg("--version")
        .output()
        .unwrap_or_else(|err| panic!("version scenario --version failed to launch: {err}"));
    assert!(
        long.status.success(),
        "--version failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&long.stdout),
        String::from_utf8_lossy(&long.stderr),
    );

    let short = Command::new(bin)
        .arg("-v")
        .output()
        .unwrap_or_else(|err| panic!("version scenario -v failed to launch: {err}"));
    assert!(
        short.status.success(),
        "-v failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&short.stdout),
        String::from_utf8_lossy(&short.stderr),
    );

    let long = String::from_utf8(long.stdout).expect("--version output should be UTF-8");
    let short = String::from_utf8(short.stdout).expect("-v output should be UTF-8");
    json!({
        "long_matches_short": long == short,
        "long_has_trailing_newline": long.ends_with('\n'),
        "short_has_trailing_newline": short.ends_with('\n'),
        "long_trimmed_nonempty": !long.trim().is_empty(),
        "short_trimmed_nonempty": !short.trim().is_empty(),
    })
}

async fn run_daemon_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("daemon-lifecycle-{}", implementation.name()));
    let runtime_dir = paths.base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();

    let startup = Command::new(implementation.bin())
        .args(implementation.background_daemon_args(&paths))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .output()
        .unwrap_or_else(|err| panic!("daemon lifecycle startup failed to launch: {err}"));
    assert!(
        startup.status.success(),
        "daemon lifecycle startup failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&startup.stdout),
        String::from_utf8_lossy(&startup.stderr),
    );

    wait_for_file(&paths.sock);
    wait_for_daemon_ready_for_path(&paths.sock);
    wait_for_file(&paths.pid);

    let pidfile = fs::read_to_string(&paths.pid).expect("pidfile should be readable");

    let suppressed =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","startup-suppressed"]"#);
    let log_after_suppressed = fs::read_to_string(&paths.log).unwrap_or_default();
    let set_level = wait_for_socket_json_response(&paths.sock, br#"["log-level","debug"]"#);
    let enabled =
        wait_for_socket_json_response(&paths.sock, br#"["log","debug","enabled-after-update"]"#);

    let null_command = Command::new(implementation.bin())
        .args(implementation.background_daemon_args(&paths))
        .output()
        .unwrap_or_else(|err| panic!("daemon lifecycle null-command failed to launch: {err}"));
    assert!(
        null_command.status.success(),
        "daemon lifecycle null-command failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&null_command.stdout),
        String::from_utf8_lossy(&null_command.stderr),
    );

    let shutdown = Command::new(implementation.bin())
        .args([
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ])
        .output()
        .unwrap_or_else(|err| panic!("daemon lifecycle shutdown failed to launch: {err}"));
    assert!(
        shutdown.status.success(),
        "daemon lifecycle shutdown failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&shutdown.stdout),
        String::from_utf8_lossy(&shutdown.stderr),
    );
    let shutdown: serde_json::Value = serde_json::from_slice(&shutdown.stdout)
        .expect("daemon lifecycle shutdown JSON decode should succeed");

    normalize_snapshot(
        json!({
            "startup_status": startup.status.code(),
            "pidfile": pidfile,
            "startup_log_suppressed_response": suppressed,
            "startup_log_suppressed_absent": !log_after_suppressed.contains("startup-suppressed"),
            "runtime_log_level_response": set_level,
            "runtime_log_enabled_response": enabled,
            "null_command_stdout": String::from_utf8(null_command.stdout)
                .expect("null command stdout should be UTF-8"),
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_inetd_lifecycle_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("inetd-lifecycle-{}", implementation.name()));
    let runtime_dir = paths.base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();

    let listener = UnixListener::bind(&paths.sock).unwrap();
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    let stdin_file = unsafe { fs::File::from_raw_fd(stdin_fd) };

    let child = Command::new(implementation.bin())
        .args(implementation.inetd_daemon_args(&paths))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .stdin(Stdio::from(stdin_file))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!(
                "failed to spawn {} inetd watchman at {}: {err}",
                implementation.name(),
                implementation.bin().display()
            )
        });

    let mut daemon = ChildGuard {
        implementation: implementation.name(),
        log: paths.log.clone(),
        child,
    };
    drop(listener);

    wait_for_file(&paths.pid);
    wait_for_daemon_ready(&mut daemon, &paths.sock);

    let get_sockname = wait_for_socket_json_response(&paths.sock, br#"["get-sockname"]"#);
    let shutdown = wait_for_socket_json_response(&paths.sock, br#"["shutdown-server"]"#);
    daemon.wait(Duration::from_secs(5));

    let socket_exists_after_shutdown = paths.sock.exists();

    let _ = fs::remove_file(&paths.sock);
    let _ = fs::remove_dir_all(&runtime_dir);

    normalize_snapshot(
        json!({
            "get_sockname": get_sockname,
            "shutdown_server": shutdown,
            "socket_exists_after_shutdown": socket_exists_after_shutdown,
        }),
        &paths,
    )
}

async fn run_error_surface_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("error-surface-{}", implementation.name()));
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let unknown_command = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["unknown-command"]"#,
    );

    let required_capability = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        br#"["version", {"required": ["cmd-unknown-capability"]}]"#,
    );

    let _watch_root = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );

    let malformed_query = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name", "unknown_field"]}}]"#,
            paths.root.display()
        )
        .as_bytes(),
    );

    let unwatched_root = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"]}}]"#,
            paths.root.join("nested").display()
        )
        .as_bytes(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "unknown_command": unknown_command,
            "required_capability": required_capability,
            "malformed_query": malformed_query,
            "unwatched_root": unwatched_root,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_scm_saved_state_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("scm-saved-state-{}", implementation.name()));
    let storage = paths.base.join("storage");
    fs::create_dir_all(&paths.root).unwrap();
    fs::create_dir_all(&storage).unwrap();

    init_git_repo(&paths.root);
    fs::write(paths.root.join("deleted.txt"), b"deleted\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "add deleted"]);
    git_run(&paths.root, &["checkout", "-b", "feature1"]);
    fs::create_dir_all(paths.root.join("a/b/c")).unwrap();
    fs::write(paths.root.join("a/b/c/f1"), b"f1\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "feature1"]);
    git_run(&paths.root, &["checkout", "main"]);
    fs::write(paths.root.join("m1"), b"m1\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "main-progress"]);
    git_run(&paths.root, &["checkout", "-b", "feature"]);
    fs::write(paths.root.join("changed.txt"), b"changed\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "changed"]);
    let changed_only = git_output(&paths.root, &["rev-parse", "HEAD~1"]);
    fs::remove_file(paths.root.join("deleted.txt")).unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "delete"]);

    fs::create_dir_all(storage.join("demo")).unwrap();
    fs::write(storage.join("demo").join(&changed_only), b"saved\n").unwrap();

    fs::write(paths.root.join("after.txt"), b"after\n").unwrap();
    git_run(&paths.root, &["add", "."]);
    git_run(&paths.root, &["commit", "-m", "after"]);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let watch_project = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "watch-project",
            paths.root.to_str().unwrap(),
        ],
    );
    let watch_root = watch_project["watch"].as_str().unwrap().to_string();

    let scm_query = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#,
            watch_root
        )
        .as_bytes(),
    );

    let always_include_directories_git = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "expression": [
                    "anyof",
                    ["match", "a", "basename"],
                    ["dirname", "a"],
                ],
                "fields": ["name", "type"],
                "since": {"scm": {"mergebase-with": "main"}},
                "always_include_directories": true,
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    fs::write(paths.root.join("working.txt"), b"working\n").unwrap();
    let fat_clock_followup = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": scm_query["clock"].clone(),
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    git_run(&paths.root, &["checkout", "-f", "feature1"]);
    let fat_clock_mergebase_change = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": fat_clock_followup["clock"].clone(),
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    let saved_state_hit = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": {
                    "scm": {
                        "mergebase-with": "main",
                        "saved-state": {
                            "storage": "local",
                            "config": {
                                "project": "demo",
                                "local-storage-path": storage.display().to_string(),
                            }
                        }
                    }
                }
            }
        ]))
        .unwrap()
        .as_slice(),
    );
    let saved_state_hit_omit_changed_files = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "omit_changed_files": true,
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "since": {
                    "scm": {
                        "mergebase-with": "main",
                        "saved-state": {
                            "storage": "local",
                            "config": {
                                "project": "demo",
                                "local-storage-path": storage.display().to_string(),
                            }
                        }
                    }
                }
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    let deleted_generator = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "path": ["unmatched"], "since": {{"scm": {{"mergebase-with": "main"}}}}}}]"#,
            watch_root
        )
        .as_bytes(),
    );

    let saved_state_miss = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        format!(
            r#"["query", "{}", {{"fields": ["name"], "expression": ["name", "base.txt", "wholename"], "since": {{"scm": {{"mergebase-with": "main", "saved-state": {{"storage": "local", "config": {{"project": "missing", "local-storage-path": "{}"}}}}}}}}}}]"#,
            watch_root,
            storage.display()
        )
        .as_bytes(),
    );

    let fail_if_no_saved_state = run_cli_json_command(
        implementation.bin(),
        &["-j", "--sockname", paths.sock.to_str().unwrap()],
        serde_json::to_vec(&json!([
            "query",
            watch_root,
            {
                "fields": ["name"],
                "expression": ["not", ["anyof", ["name", ".git"], ["dirname", ".git"]]],
                "fail_if_no_saved_state": true,
                "since": {
                    "scm": {
                        "mergebase-with": "main",
                        "saved-state": {
                            "storage": "local",
                            "config": {
                                "project": "missing",
                                "local-storage-path": storage.display().to_string(),
                            }
                        }
                    }
                }
            }
        ]))
        .unwrap()
        .as_slice(),
    );

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "scm_query": scm_query,
            "always_include_directories_git": always_include_directories_git,
            "fat_clock_followup": fat_clock_followup,
            "fat_clock_mergebase_change": fat_clock_mergebase_change,
            "saved_state_hit": saved_state_hit,
            "saved_state_hit_omit_changed_files": saved_state_hit_omit_changed_files,
            "deleted_generator": deleted_generator,
            "saved_state_miss": saved_state_miss,
            "fail_if_no_saved_state": fail_if_no_saved_state,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_subscription_disconnect_cleanup_scenario(
    implementation: Implementation,
) -> serde_json::Value {
    let paths = scenario_paths(&format!(
        "subscription-disconnect-{}",
        implementation.name()
    ));
    fs::create_dir_all(&paths.root).unwrap();
    fs::write(
        paths.root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":2}"#,
    )
    .unwrap();
    fs::write(paths.root.join("tracked.txt"), b"tracked\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&paths.root).unwrap())
        .await
        .unwrap();

    let (sub, _setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();

    let before_disconnect = request_json(&client, vec![json!("watch-list")]).await;

    let idle_keeper = StdUnixStream::connect(&paths.sock)
        .unwrap_or_else(|err| panic!("{} idle keeper failed: {err}", implementation.name()));

    drop(sub);
    drop(client);

    std::thread::sleep(Duration::from_secs(3));
    let after_disconnect = run_cli_json_request(
        implementation.bin(),
        &["--sockname", paths.sock.to_str().unwrap(), "watch-list"],
    );

    drop(idle_keeper);

    let shutdown = run_cli_json_request(
        implementation.bin(),
        &[
            "--sockname",
            paths.sock.to_str().unwrap(),
            "shutdown-server",
        ],
    );
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "before_disconnect": before_disconnect,
            "after_disconnect": after_disconnect,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_restart_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-restart-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = paths.base.join("trigger-output.txt");
    let script = write_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root.clone()),
            json!({
                "name": "restart-trigger",
                "command": [script, output],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
    )
    .await;

    let first_shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    let mut restarted = spawn_daemon(&implementation, &paths);
    wait_for_daemon_ready(&mut restarted, &paths.sock);

    let restarted_client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| {
            panic!(
                "{} restarted client connect failed: {err}",
                implementation.name()
            )
        });

    let watch_list = request_json(&restarted_client, vec![json!("watch-list")]).await;
    let trigger_list = request_json(
        &restarted_client,
        vec![json!("trigger-list"), json!(watch_root.clone())],
    )
    .await;

    fs::write(paths.root.join("src/after-restart.txt"), b"after\n").unwrap();
    wait_for_name_in_query(&restarted_client, &watch_root, "src/after-restart.txt").await;
    wait_for_file_contains(
        &paths.base.join("trigger-output.txt"),
        "src/after-restart.txt",
    );
    let trigger_output = fs::read_to_string(paths.base.join("trigger-output.txt")).unwrap();

    let second_shutdown = request_json(&restarted_client, vec![json!("shutdown-server")]).await;
    drop(restarted_client);
    restarted.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "first_shutdown": first_shutdown,
            "watch_list_after_restart": watch_list,
            "trigger_list_after_restart": trigger_list,
            "trigger_output": trigger_output,
            "second_shutdown": second_shutdown,
        }),
        &paths,
    )
}

async fn run_trigger_overlap_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(&format!("trigger-overlap-{}", implementation.name()));
    fs::create_dir_all(paths.root.join("src")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = paths.base.join("trigger-overlap.txt");
    let script = write_sleepy_trigger_script(&paths.base, &output);

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.clone())],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root.clone()),
            json!({
                "name": "overlap-trigger",
                "command": [script, output],
                "append_files": true,
                "stdin": "NAME_PER_LINE",
                "expression": ["suffix", "txt"],
            }),
        ],
    )
    .await;

    fs::write(paths.root.join("src/one.txt"), b"one\n").unwrap();
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "start");

    fs::write(paths.root.join("src/two.txt"), b"two\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "src/two.txt").await;
    wait_for_file_contains(&paths.base.join("trigger-overlap.txt"), "end");
    std::thread::sleep(Duration::from_secs(2));

    let trigger_output = fs::read_to_string(paths.base.join("trigger-overlap.txt")).unwrap();

    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "watch_project": watch_project,
            "trigger_create": trigger_create,
            "trigger_output": trigger_output,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

fn spawn_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    spawn_daemon_with_args(implementation, paths, implementation.daemon_args(paths))
}

fn spawn_daemon_with_args(
    implementation: &Implementation,
    paths: &ScenarioPaths,
    args: Vec<String>,
) -> ChildGuard {
    let child = Command::new(implementation.bin())
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!(
                "failed to spawn {} watchman at {}: {err}",
                implementation.name(),
                implementation.bin().display()
            )
        });

    ChildGuard {
        implementation: implementation.name(),
        log: paths.log.clone(),
        child,
    }
}

fn run_cli_json_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI request {:?} failed to launch: {err}", args));
    assert!(
        output.status.success(),
        "CLI request {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI JSON decode failed for {:?}: {err}", args))
}

fn run_cli_raw_request(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI raw request {:?} failed to launch: {err}", args));
    assert!(
        output.status.success(),
        "CLI raw request {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("CLI raw output should be UTF-8");
    json!({
        "compact": !stdout.contains("\n  "),
        "decoded": serde_json::from_str::<serde_json::Value>(stdout.trim())
            .expect("CLI raw JSON decode should succeed"),
    })
}

fn run_cli_json_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI json-command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("json-command stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("json-command wait_with_output should succeed");
    assert!(
        output.status.success(),
        "CLI json-command {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|err| panic!("CLI json-command decode failed for {:?}: {err}", args))
}

fn run_cli_bser_stdin_command(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI BSER stdin command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("BSER stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("BSER stdin command wait_with_output should succeed");
    assert!(
        output.status.success(),
        "CLI BSER stdin command {:?} failed: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    json!({
        "uses_v1_framing": output.stdout.starts_with(&[0, 1]),
        "uses_v2_framing": output.stdout.starts_with(&[0, 2]),
        "decoded": if output.stdout.starts_with(&[0, 1]) {
            decode_bser_v1_response(&output.stdout)
        } else {
            decode_bser_response(&output.stdout).expect("BSER stdin response should decode")
        },
    })
}

fn run_cli_json_command_failure(bin: &Path, args: &[&str], stdin: &[u8]) -> serde_json::Value {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|err| panic!("CLI json-command {:?} failed to launch: {err}", args));

    child
        .stdin
        .take()
        .expect("stdin pipe should exist")
        .write_all(stdin)
        .expect("json-command stdin write should succeed");
    let output = child
        .wait_with_output()
        .expect("json-command wait_with_output should succeed");
    assert!(
        !output.status.success(),
        "CLI json-command failure {:?} unexpectedly succeeded: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

fn run_cli_bser_request(bin: &Path, args: &[&str], v1: bool) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI BSER request {:?} failed to launch: {err}", args));
    assert!(
        output.status.success(),
        "CLI BSER request {:?} failed: stdout={:?} stderr={:?}",
        args,
        output.stdout,
        String::from_utf8_lossy(&output.stderr),
    );
    if v1 {
        decode_bser_v1_response(&output.stdout)
    } else {
        decode_bser_response(&output.stdout)
            .unwrap_or_else(|err| panic!("CLI BSER decode failed for {:?}: {err}", args))
    }
}

fn run_cli_request_failure(bin: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("CLI failure request {:?} failed to launch: {err}", args));
    assert!(
        !output.status.success(),
        "CLI failure request {:?} unexpectedly succeeded: stdout={:?} stderr={:?}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    json!({
        "status": output.status.code(),
        "contains_invalid_encoding": stderr.contains("Invalid encoding 'bser-v1'"),
        "contains_supported_encodings": stderr.contains("json, bser or bser-v2"),
    })
}

fn wait_for_socket(daemon: &mut ChildGuard, sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        if let Some(status) = daemon.try_wait() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
            panic!(
                "{} daemon exited before becoming connectable with status {}. log {}:\n{}",
                daemon.implementation,
                status,
                daemon.log.display(),
                log
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
    panic!(
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        log
    );
}

fn wait_for_daemon_ready(daemon: &mut ChildGuard, sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(status) = daemon.try_wait() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
            panic!(
                "{} daemon exited before becoming connectable with status {}. log {}:\n{}",
                daemon.implementation,
                status,
                daemon.log.display(),
                log
            );
        }
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
    panic!(
        "{} daemon did not become connectable on {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        log
    );
}

fn wait_for_file(path: &Path) {
    wait_for_file_with_timeout(path, Duration::from_secs(10));
}

fn wait_for_socket_json_response(path: &Path, request: &[u8]) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(mut stream) = StdUnixStream::connect(path) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
            if stream.write_all(request).is_ok() && stream.write_all(b"\n").is_ok() {
                let mut response = vec![0; 4096];
                if let Ok(n) = stream.read(&mut response) {
                    if n > 0 {
                        if let Ok(value) =
                            serde_json::from_slice::<serde_json::Value>(&response[..n])
                        {
                            return value;
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    panic!(
        "timed out waiting for socket response on {}",
        path.display()
    );
}

fn wait_for_file_with_timeout(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

fn wait_for_daemon_ready_for_path(sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock.exists() && StdUnixStream::connect(sock).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out waiting for {} to become connectable",
        sock.display()
    );
}

async fn request_json(
    client: &watchman::Client,
    request: Vec<serde_json::Value>,
) -> serde_json::Value {
    let response: BserValue = client
        .generic_request(request)
        .await
        .expect("watchman request should succeed");
    bser_value_to_json(response)
}

fn bser_value_to_json(value: BserValue) -> serde_json::Value {
    match value {
        BserValue::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(bser_value_to_json).collect())
        }
        BserValue::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, bser_value_to_json(value)))
                .collect(),
        ),
        BserValue::ByteString(bytes) => {
            serde_json::Value::String(String::from_utf8_lossy(bytes.as_bytes()).into_owned())
        }
        BserValue::Utf8String(text) => serde_json::Value::String(text),
        BserValue::Integer(number) => serde_json::Value::Number(number.into()),
        BserValue::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        BserValue::Bool(value) => serde_json::Value::Bool(value),
        BserValue::Null => serde_json::Value::Null,
    }
}

async fn wait_for_name_in_query(client: &watchman::Client, root: &Path, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let _ = request_json(client, vec![json!("clock"), json!(root), json!({})]).await;
        let response = request_json(
            client,
            vec![
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await;
        last_response = response.clone();
        let files = response["files"].as_array().cloned().unwrap_or_default();
        if files.iter().any(|entry| file_name(entry) == Some(wanted)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    panic!(
        "timed out waiting for {wanted} to appear in query results; last response: {}",
        serde_json::to_string_pretty(&last_response).unwrap()
    );
}

async fn wait_for_subscription_event(
    sub: &mut watchman::Subscription<NameOnly>,
) -> SubscriptionData<NameOnly> {
    tokio::time::timeout(Duration::from_secs(10), sub.next())
        .await
        .expect("timed out waiting for subscription event")
        .expect("subscription event should decode")
}

async fn wait_for_subscription_file(
    sub: &mut watchman::Subscription<NameOnly>,
    wanted: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = None;
    while Instant::now() < deadline {
        match wait_for_subscription_event(sub).await {
            SubscriptionData::FilesChanged(result) => {
                let rendered = render_subscription_result(result);
                last = Some(rendered.clone());
                let files = rendered["files"].as_array().cloned().unwrap_or_default();
                if files.iter().any(|entry| file_name(entry) == Some(wanted)) {
                    return rendered;
                }
            }
            other => last = Some(json!({"unexpected": format!("{other:?}")})),
        }
    }

    panic!(
        "timed out waiting for subscription file {wanted}; last event: {}",
        serde_json::to_string_pretty(&last.unwrap_or(serde_json::Value::Null)).unwrap()
    );
}

fn render_subscription_result(result: watchman::pdu::QueryResult<NameOnly>) -> serde_json::Value {
    json!({
        "version": result.version,
        "is_fresh_instance": result.is_fresh_instance,
        "files": result.files.unwrap_or_default().into_iter().map(|file| file.name.display().to_string()).collect::<Vec<_>>(),
        "saved-state-info": result.saved_state_info,
    })
}

fn wait_for_file_contains(path: &Path, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path) {
            if contents.contains(wanted) {
                return;
            }
            last = contents;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    panic!(
        "timed out waiting for {wanted} in {}. last contents:\n{}",
        path.display(),
        last
    );
}

fn write_trigger_script(dir: &Path, output: &Path) -> PathBuf {
    let script = dir.join("record-trigger.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nout=\"$1\"\nshift\nprintf 'since_set=%s\\n' \"${{WATCHMAN_SINCE+true}}\" >> \"{}\"\nprintf 'args=%s\\n' \"$*\" >> \"{}\"\n",
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn write_sleepy_trigger_script(dir: &Path, output: &Path) -> PathBuf {
    let script = dir.join("sleepy-trigger.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nout=\"$1\"\nshift\nprintf 'start args=%s\\n' \"$*\" >> \"{}\"\nsleep 1\nprintf 'end args=%s\\n' \"$*\" >> \"{}\"\n",
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn tool_available(program: &str) -> bool {
    scm_command(program, std::env::temp_dir().as_path())
        .arg("--version")
        .output()
        .is_ok()
}

fn init_git_repo(root: &Path) {
    git_run(root, &["init", "-b", "main"]);
    git_run(root, &["config", "user.email", "watchman@example.com"]);
    git_run(root, &["config", "user.name", "Watchman Test"]);
    fs::write(root.join("base.txt"), b"base\n").unwrap();
    git_run(root, &["add", "."]);
    git_run(root, &["commit", "-m", "base"]);
}

fn git_run(cwd: &Path, args: &[&str]) {
    let output = scm_command("git", cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = scm_command("git", cwd).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn scm_command(program: &str, cwd: &Path) -> Command {
    let mut command = if program == "git" {
        Command::new("/usr/bin/git")
    } else {
        Command::new(program)
    };
    command.current_dir(cwd);
    if program == "git" {
        command.env_clear();
        command.env("PATH", "/usr/bin:/bin");
        command.env("HOME", cwd);
        command.env("XDG_CONFIG_HOME", cwd.join(".config"));
        command.env("GIT_CONFIG_NOSYSTEM", "1");
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        command.env("GIT_PAGER", "cat");
        command.env("GIT_AUTHOR_NAME", "Watchman Test");
        command.env("GIT_AUTHOR_EMAIL", "watchman@example.com");
        command.env("GIT_COMMITTER_NAME", "Watchman Test");
        command.env("GIT_COMMITTER_EMAIL", "watchman@example.com");
        command.env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z");
        command.env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z");
    }
    command
}

fn decode_bser_v1_response(frame: &[u8]) -> serde_json::Value {
    assert!(
        frame.len() >= 2 && &frame[..2] == [0, 1],
        "expected BSER v1 header, got: {frame:?}"
    );
    let mut normalized = Vec::with_capacity(frame.len() + 4);
    normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
    normalized.extend_from_slice(&frame[2..]);
    decode_bser_response(&normalized).expect("normalized BSER v1 decode should succeed")
}

fn decode_bser_response(frame: &[u8]) -> Result<serde_json::Value, String> {
    let value: BserValue = serde_bser::from_slice(frame).map_err(|err| err.to_string())?;
    Ok(bser_value_to_json(value))
}

fn normalize_snapshot(value: serde_json::Value, paths: &ScenarioPaths) -> serde_json::Value {
    normalize_value(value, None, paths)
}

fn normalize_value(
    value: serde_json::Value,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut normalized = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                let mut child = normalize_value(value, Some(&key), paths);
                if key == "capabilities" {
                    normalize_capabilities(&mut child);
                }
                if key == "files" {
                    normalize_files_array(&mut child, parent_key);
                }
                if key == "roots" {
                    sort_string_array(&mut child);
                }
                if key == "triggers" {
                    sort_triggers_array(&mut child);
                }
                if key == "capabilities" && child == json!({}) {
                    continue;
                }
                if key == "debug" && child == json!({}) {
                    continue;
                }
                normalized.insert(key, child);
            }
            serde_json::Value::Object(normalized)
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(|item| normalize_value(item, parent_key, paths))
                .collect(),
        ),
        serde_json::Value::String(text) => normalize_string(text, parent_key, paths),
        serde_json::Value::Number(number) => match parent_key {
            Some("pid") => json!("<pid>"),
            Some(
                "uid" | "gid" | "mode" | "mtime" | "mtime_ms" | "mtime_us" | "mtime_ns" | "ctime"
                | "ctime_ms" | "ctime_us" | "ctime_ns" | "atime" | "atime_ms" | "atime_us"
                | "atime_ns" | "ino" | "dev" | "nlink",
            ) => {
                if number.is_i64() || number.is_u64() {
                    json!("<int>")
                } else {
                    json!("<nonint>")
                }
            }
            Some("mtime_f" | "ctime_f" | "atime_f") => {
                if number.is_f64() {
                    json!("<float>")
                } else {
                    json!("<nonfloat>")
                }
            }
            _ => serde_json::Value::Number(number),
        },
        other => other,
    }
}

fn normalize_string(
    text: String,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
) -> serde_json::Value {
    if matches!(parent_key, Some("version")) {
        return json!("<version>");
    }
    if matches!(parent_key, Some("buildinfo")) {
        return json!("<buildinfo>");
    }
    if matches!(parent_key, Some("pidfile")) {
        return json!("<pid>");
    }
    if matches!(parent_key, Some("clock" | "cclock" | "oclock")) {
        return json!("<clock>");
    }
    if text.contains("/.watchman-cookie-") {
        return json!("<cookie>");
    }

    if let Some(rewritten) = rewrite_known_paths_in_text(&text, paths) {
        return json!(rewritten);
    }

    let path = Path::new(&text);
    if paths_match(path, &paths.sock) {
        return json!("<sockname>");
    }
    if paths_match(path, &paths.root) {
        return json!("<root>");
    }
    if let Some(relative) = strip_known_prefix(path, &paths.root) {
        let rendered = if relative.as_os_str().is_empty() {
            "<root>".to_string()
        } else {
            format!("<root>/{}", relative.display())
        };
        return json!(rendered);
    }
    if let Some(relative) = strip_known_prefix(path, &paths.base) {
        let rendered = if relative.as_os_str().is_empty() {
            "<scenario>".to_string()
        } else {
            format!("<scenario>/{}", relative.display())
        };
        return json!(rendered);
    }

    json!(text)
}

fn rewrite_known_paths_in_text(text: &str, paths: &ScenarioPaths) -> Option<String> {
    let replacements = [
        (&paths.sock, "<sockname>"),
        (&paths.root, "<root>"),
        (&paths.base, "<scenario>"),
    ];

    let mut rewritten = text.to_string();
    let mut changed = false;
    for (path, marker) in replacements {
        for candidate in path_renderings(path) {
            if candidate.is_empty() || !rewritten.contains(&candidate) {
                continue;
            }
            rewritten = rewritten.replace(&candidate, marker);
            changed = true;
        }
    }

    changed.then_some(rewritten)
}

fn path_renderings(path: &Path) -> Vec<String> {
    let mut renderings = Vec::new();
    if let Some(raw) = path.to_str() {
        renderings.push(raw.to_string());
        if let Some(stripped) = raw.strip_prefix("/private") {
            renderings.push(stripped.to_string());
        }
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        let canonical = canonical.to_string_lossy().into_owned();
        renderings.push(canonical.clone());
        if let Some(stripped) = canonical.strip_prefix("/private") {
            renderings.push(stripped.to_string());
        }
    }
    renderings.sort();
    renderings.dedup();
    renderings.sort_by_key(|entry| std::cmp::Reverse(entry.len()));
    renderings
}

fn paths_match(candidate: &Path, expected: &Path) -> bool {
    candidate == expected || canonicalize_path(candidate) == canonicalize_path(expected)
}

fn strip_known_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    candidate
        .strip_prefix(expected)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| strip_canonical_prefix(candidate, expected))
}

fn strip_canonical_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    let candidate_text = canonicalize_path(candidate)?;
    let expected_text = canonicalize_path(expected)?;
    let suffix = candidate_text.strip_prefix(&expected_text)?;
    let suffix = suffix.strip_prefix('/').unwrap_or(suffix);
    Some(PathBuf::from(suffix))
}

fn canonicalize_path(path: &Path) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|canonical| canonical.to_string_lossy().into_owned())
        .or_else(|| {
            path.to_str()
                .map(|text| text.strip_prefix("/private").unwrap_or(text).to_string())
        })
}

fn sort_string_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
}

fn normalize_capabilities(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.retain(|item| {
        item.as_str()
            .is_some_and(|capability| SMOKE_CAPABILITIES.contains(&capability))
    });
    sort_string_array(value);
}

#[cfg(target_os = "macos")]
fn expected_watcher_capability() -> &'static str {
    "watcher-fsevents"
}

#[cfg(target_os = "linux")]
fn expected_watcher_capability() -> &'static str {
    "watcher-inotify"
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn expected_watcher_capability() -> &'static str {
    "watcher-unknown"
}

fn normalize_files_array(value: &mut serde_json::Value, parent_key: Option<&str>) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    if matches!(parent_key, Some("initial_query" | "since_query")) {
        items.retain(|item| {
            file_name(item).is_some_and(|name| name == ".watchmanconfig" || name.contains('.'))
        });
    }
    sort_files_array(value);
}

fn sort_files_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        file_name(left)
            .unwrap_or_default()
            .cmp(file_name(right).unwrap_or_default())
    });
}

fn file_name(value: &serde_json::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("name").and_then(serde_json::Value::as_str))
}

fn sort_triggers_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["name"].as_str().unwrap_or_default())
    });
}

fn scenario_paths(name: &str) -> ScenarioPaths {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "watchman-cpp-smoketest-{}-{}-{}",
        std::process::id(),
        name,
        id
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    // Canonicalize to avoid macOS /var vs /private/var aliasing reaching the C++ daemon.
    let base = base.canonicalize().expect("base dir should exist");

    ScenarioPaths {
        root: base.join("root"),
        sock: base.join("watchman.sock"),
        log: base.join("watchman.log"),
        state: base.join("state.json"),
        pid: base.join("watchman.pid"),
        base,
    }
}

#[test]
fn normalize_value_sorts_unordered_surfaces() {
    let paths = scenario_paths("normalize");
    let normalized = normalize_snapshot(
        json!({
            "capabilities": ["cmd-version", "unknown-capability", "bser-v2"],
            "roots": [paths.root.join("b"), paths.root.join("a")],
            "files": [{"name": "z"}, {"name": "a"}],
            "triggers": [{"name": "z"}, {"name": "a"}],
            "sockname": paths.sock,
            "version": "2026.01.01.00",
            "buildinfo": "abcdef123456",
            "pid": 42,
        }),
        &paths,
    );

    assert_eq!(
        normalized,
        json!({
            "capabilities": ["bser-v2", "cmd-version"],
            "roots": ["<root>/a", "<root>/b"],
            "files": [{"name": "a"}, {"name": "z"}],
            "triggers": [{"name": "a"}, {"name": "z"}],
            "sockname": "<sockname>",
            "version": "<version>",
            "buildinfo": "<buildinfo>",
            "pid": "<pid>",
        })
    );
}
