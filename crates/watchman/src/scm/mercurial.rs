/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;

use super::{command_output, command_output_bytes, output_lines, output_nul_paths};

pub fn merge_base(repo_root: &Path, mergebase_with: &str) -> Result<String, String> {
    command_output(
        repo_root,
        "hg",
        &[
            "log",
            "-r",
            &format!("ancestor(., {})", quote_revset_string(mergebase_with)),
            "-T",
            "{node}",
        ],
    )
}

pub fn changed_files(repo_root: &Path, mergebase: &str) -> Result<Vec<String>, String> {
    Ok(output_nul_paths(command_output_bytes(
        repo_root,
        "hg",
        &[
            "status",
            "-n",
            "-0",
            "--rev",
            mergebase,
            "--modified",
            "--added",
            "--removed",
            "--deleted",
        ],
    )?)
    .into_iter()
    .collect())
}

fn quote_revset_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

pub fn commits_prior_to_and_including(
    repo_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let limit = max_commits.to_string();
    Ok(output_lines(command_output(
        repo_root,
        "hg",
        &[
            "log",
            "-r",
            &format!("ancestors({})", quote_revset_string(commit)),
            "-l",
            &limit,
            "-T",
            "{node}\n",
        ],
    )?))
}
