/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::process::{Command, Stdio};
use std::time::Duration;

use process_control::{ChildExt, Control};

pub(super) const SCM_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `command`, killing it if it outlives `timeout`. Returns stdout on
/// success and stderr (or the exit status) as the error otherwise.
pub(super) fn run(mut command: Command, timeout: Duration) -> Result<Vec<u8>, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to execute {program}: {err}"))?;
    let output = child
        .controlled_with_output()
        .time_limit(timeout)
        .terminate_for_timeout()
        .wait()
        .map_err(|err| format!("failed to wait for {program}: {err}"))?
        .ok_or_else(|| format!("{program} timed out after {} seconds", timeout.as_secs()))?;

    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("{program} exited with status {}", output.status)
    } else {
        stderr
    })
}

/// Trimmed stdout of a successful [`run`], decoded as text.
pub(super) fn run_text(command: Command) -> Result<String, String> {
    let output = run(command, SCM_COMMAND_TIMEOUT)?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn command_output_larger_than_a_pipe_buffer_on_both_streams_does_not_deadlock() {
        let output = run(
            shell("head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2"),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(output.len(), 300_000);
    }

    #[test]
    fn failing_command_reports_its_stderr_or_else_its_status() {
        let err = run(shell("echo boom >&2; exit 3"), Duration::from_secs(10)).unwrap_err();
        assert_eq!(err, "boom");

        let err = run(shell("exit 3"), Duration::from_secs(10)).unwrap_err();
        assert!(err.starts_with("sh exited with status"), "{err}");
    }

    #[test]
    fn command_that_outlives_the_timeout_is_killed() {
        let started = std::time::Instant::now();
        let err = run(shell("exec sleep 30"), Duration::from_millis(100)).unwrap_err();
        assert!(err.starts_with("sh timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn timeout_is_enforced_while_a_grandchild_holds_the_output_pipes() {
        let started = std::time::Instant::now();
        let err = run(shell("sleep 5 & wait"), Duration::from_millis(100)).unwrap_err();
        assert!(err.starts_with("sh timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
