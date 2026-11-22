/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

pub mod git;
pub mod mercurial;

const SCM_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScmQueryResult {
    pub mergebase_with: String,
    pub mergebase: String,
    pub changed_files: BTreeSet<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScmKind {
    Git,
    Mercurial,
}

#[derive(Clone, Debug)]
struct ScmRepo {
    kind: ScmKind,
    root: PathBuf,
}

impl ScmRepo {
    fn detect(watched_root: &Path) -> Result<Self, String> {
        for ancestor in watched_root.ancestors() {
            if ancestor.join(".git").exists() {
                return Ok(Self {
                    kind: ScmKind::Git,
                    root: ancestor.to_path_buf(),
                });
            }
            if ancestor.join(".hg").is_dir() {
                return Ok(Self {
                    kind: ScmKind::Mercurial,
                    root: ancestor.to_path_buf(),
                });
            }
        }
        Err(format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        ))
    }

    fn merge_base(&self, mergebase_with: &str, request_id: Option<&str>) -> Result<String, String> {
        match self.kind {
            ScmKind::Git => git::merge_base(&self.root, mergebase_with),
            ScmKind::Mercurial => mercurial::merge_base(&self.root, mergebase_with, request_id),
        }
    }

    /// Files changed since `commit`, relative to `watched_root`.
    fn changed_files(
        &self,
        watched_root: &Path,
        commit: &str,
        request_id: Option<&str>,
    ) -> Result<BTreeSet<PathBuf>, String> {
        let repo_paths = match self.kind {
            ScmKind::Git => git::changed_files(&self.root, commit)?,
            ScmKind::Mercurial => mercurial::changed_files(&self.root, commit, request_id)?,
        };
        Ok(repo_paths
            .into_iter()
            .filter_map(|path| normalize_repo_output(&self.root, watched_root, &path))
            .collect())
    }

    fn commits_prior_to_and_including(
        &self,
        commit: &str,
        max_commits: usize,
    ) -> Result<Vec<String>, String> {
        match self.kind {
            ScmKind::Git => git::commits_prior_to_and_including(&self.root, commit, max_commits),
            ScmKind::Mercurial => {
                mercurial::commits_prior_to_and_including(&self.root, commit, max_commits)
            }
        }
    }
}

pub fn query_changed_files(
    watched_root: &Path,
    mergebase_with: &str,
    request_id: Option<&str>,
) -> Result<ScmQueryResult, String> {
    let repo = ScmRepo::detect(watched_root)?;
    let mergebase = repo.merge_base(mergebase_with, request_id)?;
    let changed_files = repo.changed_files(watched_root, &mergebase, request_id)?;
    Ok(ScmQueryResult {
        mergebase_with: mergebase_with.to_string(),
        mergebase,
        changed_files,
    })
}

pub fn changed_files_since(watched_root: &Path, commit: &str) -> Result<BTreeSet<PathBuf>, String> {
    ScmRepo::detect(watched_root)?.changed_files(watched_root, commit, None)
}

pub fn commits_prior_to_and_including(
    watched_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    ScmRepo::detect(watched_root)?.commits_prior_to_and_including(commit, max_commits)
}

fn normalize_repo_output(repo_root: &Path, watched_root: &Path, raw: &Path) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() || raw.is_absolute() {
        return None;
    }
    let repo_relative = normalize_repo_relative(raw);
    if repo_relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    repo_root
        .join(repo_relative)
        .strip_prefix(watched_root)
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.components().collect())
}

/// Backslashes are path separators only on Windows; on Unix they are ordinary
/// filename bytes that must stay part of the path.
#[cfg(windows)]
fn normalize_repo_relative(path: &Path) -> PathBuf {
    PathBuf::from(path.to_string_lossy().replace('\\', "/"))
}

#[cfg(not(windows))]
fn normalize_repo_relative(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Runs `program` in `repo_root` and returns its trimmed stdout as text.
pub(super) fn command_output(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<String, String> {
    let output = command_output_bytes(repo_root, program, args, extra_env)?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

pub(super) fn command_output_bytes(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(repo_root)
        // An inherited GIT_DIR or GIT_WORK_TREE would point the command away
        // from `repo_root`.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    if let Some((key, value)) = extra_env {
        command.env(key, value);
    }
    run_with_timeout(command, program, SCM_COMMAND_TIMEOUT)
}

/// Runs `command`, killing it if it outlives `timeout`. Returns stdout on
/// success and stderr (or the exit status) as the error otherwise.
fn run_with_timeout(
    mut command: Command,
    program: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to execute {program}: {err}"))?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("failed to capture {program} output"));
    };

    // Both pipes are drained concurrently so a command that fills one cannot
    // block before it exits. The readers are owned threads, not scoped ones:
    // after a timeout a grandchild may still hold the pipes open, and waiting
    // for end-of-file would defeat the timeout. Those readers are left to
    // finish on their own.
    let stdout = std::thread::spawn(move || read_all(stdout));
    let stderr = std::thread::spawn(move || read_all(stderr));

    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        outcome => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(match outcome {
                Err(err) => format!("failed to wait for {program}: {err}"),
                _ => format!("{program} timed out after {} seconds", timeout.as_secs()),
            });
        }
    };

    let collect = |name: &str, pipe: std::thread::JoinHandle<std::io::Result<Vec<u8>>>| {
        pipe.join()
            .map_err(|_| format!("{program} {name} reader panicked"))?
            .map_err(|err| format!("failed to read {program} {name}: {err}"))
    };
    let stdout = collect("stdout", stdout)?;
    let stderr = collect("stderr", stderr)?;
    if status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("{program} exited with status {status}")
    } else {
        stderr
    })
}

fn read_all(mut pipe: impl Read) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    pipe.read_to_end(&mut output)?;
    Ok(output)
}

pub(super) fn output_lines(output: &str) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(super) fn output_nul_paths(output: &[u8]) -> Vec<PathBuf> {
    output
        .split(|byte| *byte == b'\0')
        .filter(|path| !path.is_empty())
        .map(output_path_bytes)
        .collect()
}

/// Recovers a path from raw command output. On Unix the bytes are the path
/// bytes; other platforms keep their existing lossy string decoding.
#[cfg(unix)]
fn output_path_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(not(unix))]
fn output_path_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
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
        let output = run_with_timeout(
            shell("head -c 300000 /dev/zero; head -c 300000 /dev/zero >&2"),
            "sh",
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(output.len(), 300_000);
    }

    #[test]
    fn failing_command_reports_its_stderr_or_else_its_status() {
        let err = run_with_timeout(
            shell("echo boom >&2; exit 3"),
            "sh",
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert_eq!(err, "boom");

        let err = run_with_timeout(shell("exit 3"), "sh", Duration::from_secs(10)).unwrap_err();
        assert!(err.starts_with("sh exited with status"), "{err}");
    }

    #[test]
    fn command_that_outlives_the_timeout_is_killed() {
        let started = std::time::Instant::now();
        let err =
            run_with_timeout(shell("exec sleep 30"), "sh", Duration::from_millis(100)).unwrap_err();
        assert!(err.starts_with("sh timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn timeout_is_enforced_while_a_grandchild_holds_the_output_pipes() {
        let started = std::time::Instant::now();
        let err = run_with_timeout(shell("sleep 5 & wait"), "sh", Duration::from_millis(100))
            .unwrap_err();
        assert!(err.starts_with("sh timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
