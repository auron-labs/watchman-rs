/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::{self, ErrorKind};
use std::path::PathBuf;

use crate::config::{Configuration, VCS_DIRS};
use crate::root_relative::normalize_relative_root;
use crate::view::IgnoreRules;

/// The `ignore_dirs`, `ignore_globs` and `ignore_vcs` settings of a root,
/// parsed once.
pub(super) struct RootIgnore {
    pub(super) rules: IgnoreRules,
    /// Directories the cookie files are created in, in preference order.
    pub(super) vcs_dirs: Vec<PathBuf>,
}

impl RootIgnore {
    pub(super) fn from_config(config: &Configuration) -> io::Result<Self> {
        let dirs = string_array(config, "ignore_dirs")?.unwrap_or_default();
        let globs = string_array(config, "ignore_globs")?.unwrap_or_default();
        let vcs_dirs = string_array(config, "ignore_vcs")?
            .unwrap_or_else(|| VCS_DIRS.iter().map(|entry| (*entry).to_string()).collect());
        let normalize = |entries: Vec<String>| -> Vec<PathBuf> {
            entries
                .iter()
                .filter_map(|entry| normalize_relative_root(entry).ok().flatten())
                .collect()
        };
        let vcs_dirs = normalize(vcs_dirs);
        Ok(Self {
            rules: IgnoreRules::new(normalize(dirs), vcs_dirs.clone())
                .with_globs(&globs, PathBuf::new()),
            vcs_dirs,
        })
    }
}

/// Reads a list-of-strings setting. Every failure, including an unreadable
/// global config, is reported as a malformed setting.
fn string_array(config: &Configuration, name: &str) -> io::Result<Option<Vec<String>>> {
    config.get_string_array(name).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{name} must be an array of strings"),
        )
    })
}
