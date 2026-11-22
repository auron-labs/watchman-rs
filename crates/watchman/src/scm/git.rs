/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::{Path, PathBuf};

use super::{command_output, command_output_bytes, output_lines, output_nul_paths};

pub fn merge_base(repo_root: &Path, mergebase_with: &str) -> Result<String, String> {
    command_output(
        repo_root,
        "git",
        &["merge-base", "HEAD", mergebase_with],
        None,
    )
}

pub fn changed_files(repo_root: &Path, mergebase: &str) -> Result<Vec<PathBuf>, String> {
    Ok(output_nul_paths(&command_output_bytes(
        repo_root,
        "git",
        &[
            "diff",
            "--name-only",
            "-z",
            "--diff-filter=ACMRTD",
            mergebase,
        ],
        None,
    )?))
}

pub fn commits_prior_to_and_including(
    repo_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let count = max_commits.to_string();
    Ok(output_lines(&command_output(
        repo_root,
        "git",
        &["rev-list", "--max-count", &count, commit],
        None,
    )?))
}
