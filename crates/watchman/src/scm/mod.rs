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
use std::time::{Duration, Instant};

pub mod git;
pub mod mercurial;

const SCM_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScmQueryResult {
    pub mergebase_with: String,
    pub mergebase: String,
    pub changed_files: BTreeSet<PathBuf>,
    pub always_include_directories_supported: bool,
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

pub fn query_changed_files(
    watched_root: &Path,
    mergebase_with: &str,
    request_id: Option<&str>,
) -> Result<ScmQueryResult, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    let mergebase = match repo.kind {
        ScmKind::Git => git::merge_base(&repo.root, mergebase_with)?,
        ScmKind::Mercurial => mercurial::merge_base(&repo.root, mergebase_with, request_id)?,
    };
    let repo_paths = match repo.kind {
        ScmKind::Git => git::changed_files(&repo.root, &mergebase)?,
        ScmKind::Mercurial => mercurial::changed_files(&repo.root, &mergebase, request_id)?,
    };
    let changed_files = repo_paths
        .into_iter()
        .filter_map(|path| normalize_repo_output(&repo.root, watched_root, &path))
        .collect();
    Ok(ScmQueryResult {
        mergebase_with: mergebase_with.to_string(),
        mergebase,
        changed_files,
        always_include_directories_supported: false,
    })
}

pub fn changed_files_since(watched_root: &Path, commit: &str) -> Result<BTreeSet<PathBuf>, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    let repo_paths = match repo.kind {
        ScmKind::Git => git::changed_files(&repo.root, commit)?,
        ScmKind::Mercurial => mercurial::changed_files(&repo.root, commit, None)?,
    };
    Ok(repo_paths
        .into_iter()
        .filter_map(|path| normalize_repo_output(&repo.root, watched_root, &path))
        .collect())
}

pub fn commits_prior_to_and_including(
    watched_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    match repo.kind {
        ScmKind::Git => git::commits_prior_to_and_including(&repo.root, commit, max_commits),
        ScmKind::Mercurial => {
            mercurial::commits_prior_to_and_including(&repo.root, commit, max_commits)
        }
    }
}

fn detect_repo(watched_root: &Path) -> Option<ScmRepo> {
    for ancestor in watched_root.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ScmRepo {
                kind: ScmKind::Git,
                root: ancestor.to_path_buf(),
            });
        }
        if ancestor.join(".hg").is_dir() {
            return Some(ScmRepo {
                kind: ScmKind::Mercurial,
                root: ancestor.to_path_buf(),
            });
        }
    }
    None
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

pub(super) fn command_output(
    repo_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    command_output_with_env(repo_root, program, args, None)
}

pub(super) fn command_output_with_env(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<String, String> {
    let output = command_output_bytes_with_env(repo_root, program, args, extra_env)?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

pub(super) fn command_output_bytes(
    repo_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    command_output_bytes_with_env(repo_root, program, args, None)
}

pub(super) fn command_output_bytes_with_env(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(repo_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((key, value)) = extra_env {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to execute {program}: {err}"))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture {program} stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("failed to capture {program} stderr"))?;
    let stdout_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout.read_to_end(&mut output);
        (result, output)
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stderr.read_to_end(&mut output);
        (result, output)
    });

    let deadline = Instant::now() + SCM_COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} timed out after {} seconds",
                    SCM_COMMAND_TIMEOUT.as_secs()
                ));
            }
            Err(err) => return Err(format!("failed to wait for {program}: {err}")),
        }
    };

    let stdout = join_output_reader(stdout_reader, program, "stdout")?;
    let stderr = join_output_reader(stderr_reader, program, "stderr")?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("{program} exited with status {status}")
        } else {
            stderr
        });
    }
    Ok(stdout)
}

pub(super) fn output_lines(output: String) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(super) fn output_nul_paths(output: Vec<u8>) -> Vec<PathBuf> {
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

fn join_output_reader(
    reader: std::thread::JoinHandle<(std::io::Result<usize>, Vec<u8>)>,
    program: &str,
    stream_name: &str,
) -> Result<Vec<u8>, String> {
    let (result, output) = reader
        .join()
        .map_err(|_| format!("failed to join {program} {stream_name} reader"))?;
    result
        .map(|_| output)
        .map_err(|err| format!("failed to read {program} {stream_name}: {err}"))
}
