/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Test-only trigger program.
//!
//! The `trigger_saved_state` integration tests record trigger executions by
//! registering a generated `/bin/sh` script as the trigger `command`. Hosts
//! without a POSIX shell (Windows) cannot exec those fixtures, so they
//! register this binary instead; each mode replays the recording contract of
//! one script so the trigger pipeline — spawn, environment contract, stdin
//! delivery, exit status — is exercised identically.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "a test helper fails loudly instead of propagating errors"
)]

use std::fmt::Write as _;
use std::io::{Read, Write};

fn append(path: &str, bytes: &[u8]) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap_or_else(|err| panic!("open {path}: {err}"));
    file.write_all(bytes).unwrap();
}

fn env_or_empty(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

fn read_stdin() -> Vec<u8> {
    let mut stdin = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut stdin);
    stdin
}

/// `record-trigger.sh`: dump the trigger env contract and argv, then append
/// any stdin payload verbatim (`cat >>`).
fn record(output: &str, args: &[String]) {
    let mut record = String::new();
    writeln!(record, "cwd={}", std::env::current_dir().unwrap().display()).unwrap();
    for var in [
        "WATCHMAN_ROOT",
        "WATCHMAN_SOCK",
        "WATCHMAN_TRIGGER",
        "WATCHMAN_RELATIVE_ROOT",
        "WATCHMAN_FILES_OVERFLOW",
        "WATCHMAN_CLOCK",
        "WATCHMAN_SINCE",
    ] {
        writeln!(record, "{var}={}", env_or_empty(var)).unwrap();
    }
    writeln!(
        record,
        "WATCHMAN_SINCE_IS_SET={}",
        if std::env::var_os("WATCHMAN_SINCE").is_some() {
            "true"
        } else {
            ""
        }
    )
    .unwrap();
    writeln!(record, "args={}", args.join(" ")).unwrap();
    append(output, record.as_bytes());

    let stdin = read_stdin();
    if !stdin.is_empty() {
        append(output, &stdin);
    }
}

/// `record-arguments.sh` / `created-after-failure.sh`: `printf '%s\n' "$*"`.
fn args_line(output: &str, args: &[String]) {
    append(output, format!("{}\n", args.join(" ")).as_bytes());
}

/// `stdin-trigger.sh`: append the mode marker to `runs`; on `fail` sleep so
/// the daemon must not block writing a large stdin payload, otherwise copy
/// the payload to `output`.
fn stdin_mode(mode_file: &str, runs: &str, output: &str) {
    let mode = std::fs::read_to_string(mode_file).unwrap();
    let mode = mode.trim();
    append(runs, format!("{mode}\n").as_bytes());
    if mode == "fail" {
        std::thread::sleep(std::time::Duration::from_secs(1));
    } else {
        std::fs::write(output, read_stdin()).unwrap();
    }
}

/// `sleepy-trigger.sh`: bracket argv with start/end markers around a delay.
fn sleep_record(output: &str, args: &[String]) {
    append(
        output,
        format!("start args={}\n", args.join(" ")).as_bytes(),
    );
    std::thread::sleep(std::time::Duration::from_secs(1));
    append(output, format!("end args={}\n", args.join(" ")).as_bytes());
}

fn main() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    match args.first().map(String::as_str) {
        Some("--record") => record(&args[1], &args[2..]),
        Some("--args-line") => args_line(&args[1], &args[2..]),
        Some("--stdin-mode") => stdin_mode(&args[1], &args[2], &args[3]),
        Some("--sleep-record") => sleep_record(&args[1], &args[2..]),
        _ => {
            // Copied-executable mode: the spawn-retry fixture copies this
            // binary under a path that does not exist at registration time,
            // so it can carry no mode flag. It records argv under the watched
            // root like the generated script it replaces.
            let output =
                std::path::Path::new(&env_or_empty("WATCHMAN_ROOT")).join("trigger-output.txt");
            args_line(output.to_str().unwrap(), &args);
        }
    }
}
