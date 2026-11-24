/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_bser::bytestring::ByteString;

use super::command::{SCM_COMMAND_TIMEOUT, run, run_text};
use crate::root_relative::{relative_to_root, stays_inside};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScmKind {
    Git,
    Mercurial,
}

/// The git or Mercurial repository that holds a watched root.
#[derive(Clone, Debug)]
pub(super) struct ScmRepo {
    kind: ScmKind,
    root: PathBuf,
    watched_root: PathBuf,
    /// The daemon's socket, handed to `hg` so its fsmonitor extension talks to
    /// this daemon rather than the one named in its configuration.
    daemon_socket: Option<OsString>,
}

impl ScmRepo {
    pub(super) fn detect(
        watched_root: &Path,
        daemon_socket: Option<&OsStr>,
    ) -> Result<Self, String> {
        for ancestor in watched_root.ancestors() {
            let kind = if ancestor.join(".git").exists() {
                ScmKind::Git
            } else if ancestor.join(".hg").is_dir() {
                ScmKind::Mercurial
            } else {
                continue;
            };
            return Ok(Self {
                kind,
                root: ancestor.to_path_buf(),
                watched_root: watched_root.to_path_buf(),
                daemon_socket: daemon_socket.map(OsStr::to_os_string),
            });
        }
        Err(format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        ))
    }

    pub(super) fn merge_base(
        &self,
        mergebase_with: &str,
        request_id: Option<&str>,
    ) -> Result<String, String> {
        match self.kind {
            ScmKind::Git => run_text(self.git(&["merge-base", "HEAD", mergebase_with])),
            ScmKind::Mercurial => run_text(self.hg(
                &[
                    "log",
                    "-r",
                    &format!("ancestor(., {})", quote_revset_string(mergebase_with)),
                    "-T",
                    "{node}",
                ],
                request_id,
            )),
        }
    }

    /// Files changed since `commit` that lie under the watched root, relative
    /// to it.
    pub(super) fn changed_files(
        &self,
        commit: &str,
        request_id: Option<&str>,
    ) -> Result<BTreeSet<PathBuf>, String> {
        let command = match self.kind {
            ScmKind::Git => {
                self.git(&["diff", "--name-only", "-z", "--diff-filter=ACMRTD", commit])
            }
            ScmKind::Mercurial => self.hg(
                &[
                    "status",
                    "-n",
                    "-0",
                    "--rev",
                    commit,
                    "--modified",
                    "--added",
                    "--removed",
                    "--deleted",
                ],
                request_id,
            ),
        };
        let output = run(command, SCM_COMMAND_TIMEOUT)?;
        Ok(output
            .split(|byte| *byte == b'\0')
            .filter(|path| !path.is_empty())
            .filter_map(|path| PathBuf::try_from(ByteString::from(path.to_vec())).ok())
            .filter_map(|path| self.watched_relative(&path))
            .collect())
    }

    pub(super) fn commits_prior_to_and_including(
        &self,
        commit: &str,
        max_commits: usize,
    ) -> Result<Vec<String>, String> {
        let count = max_commits.to_string();
        let output = match self.kind {
            ScmKind::Git => run_text(self.git(&["rev-list", "--max-count", &count, commit]))?,
            ScmKind::Mercurial => run_text(self.hg(
                &[
                    "log",
                    "-r",
                    &format!("ancestors({})", quote_revset_string(commit)),
                    "-l",
                    &count,
                    "-T",
                    "{node}\n",
                ],
                None,
            ))?,
        };
        Ok(output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    /// A repository-relative path from command output, relative to the
    /// watched root; `None` when it lies outside the root.
    fn watched_relative(&self, raw: &Path) -> Option<PathBuf> {
        if raw.as_os_str().is_empty() || raw.is_absolute() {
            return None;
        }
        // Backslashes separate components only on Windows; on Unix they are
        // ordinary filename bytes that must stay part of the path.
        let repo_relative = if cfg!(windows) {
            PathBuf::from(raw.to_string_lossy().replace('\\', "/"))
        } else {
            raw.to_path_buf()
        };
        if !stays_inside(&repo_relative) {
            return None;
        }
        relative_to_root(&self.watched_root, &self.root.join(repo_relative))
    }

    fn git(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.root)
            // An inherited GIT_DIR or GIT_WORK_TREE would point git away from
            // the repository root.
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        command
    }

    fn hg(&self, args: &[&str], request_id: Option<&str>) -> Command {
        let mut command = Command::new("hg");
        command.args(args).current_dir(&self.root);
        if let Some(socket) = &self.daemon_socket {
            command.env("WATCHMAN_SOCK", socket);
        }
        if let Some(request_id) = request_id {
            command.env("HGREQUESTID", request_id);
        }
        command
    }
}

fn quote_revset_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sock_env(command: &Command) -> Option<&OsStr> {
        command
            .get_envs()
            .find_map(|(name, value)| (name == "WATCHMAN_SOCK").then_some(value))
            .flatten()
    }

    #[test]
    fn mercurial_is_told_which_socket_reaches_this_daemon() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".hg")).unwrap();

        let repo = ScmRepo::detect(dir.path(), Some(OsStr::new("/run/wm.sock"))).unwrap();
        assert_eq!(
            sock_env(&repo.hg(&["status"], None)),
            Some(OsStr::new("/run/wm.sock"))
        );
        assert_eq!(sock_env(&repo.git(&["status"])), None);

        let repo = ScmRepo::detect(dir.path(), None).unwrap();
        assert_eq!(sock_env(&repo.hg(&["status"], None)), None);
    }
}
