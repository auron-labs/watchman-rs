/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Whether the daemon's global configuration permits watching a directory.

use std::fmt;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::fs_detect::detect_watchman_filesystem_type;
use crate::config::Configuration;

/// Why the global configuration refuses to watch a directory. The `Display`
/// text is what Watchman reports to clients.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RootAdmissionError {
    /// The filesystem root itself is never watched.
    FilesystemRoot(PathBuf),
    /// The directory is on a filesystem listed in `illegal_fstypes`.
    IllegalFilesystem { fstype: String, advice: String },
    /// `enforce_root_files` is set and none of `root_files` is present.
    RootFilesMissing,
}

impl fmt::Display for RootAdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FilesystemRoot(path) => write!(f, "cannot watch {}", path.display()),
            Self::IllegalFilesystem { fstype, advice } => write!(
                f,
                "path uses the \"{fstype}\" filesystem and is disallowed by global config illegal_fstypes: {advice}"
            ),
            Self::RootFilesMissing => f.write_str(
                "Your watchman administrator has configured watchman to prevent watching this path.  None of the files listed in global config root_files are present and enforce_root_files is set to true",
            ),
        }
    }
}

impl std::error::Error for RootAdmissionError {}

impl From<RootAdmissionError> for io::Error {
    fn from(err: RootAdmissionError) -> Self {
        Self::new(ErrorKind::PermissionDenied, err)
    }
}

impl RootAdmissionError {
    /// The admission error carried by `err`, if root admission produced it.
    pub fn from_io(err: &io::Error) -> Option<&Self> {
        err.get_ref()?.downcast_ref()
    }
}

pub(super) fn validate(canonical: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if canonical.parent().is_none() {
        return Err(RootAdmissionError::FilesystemRoot(canonical.to_path_buf()).into());
    }

    let config = Configuration::global()?;
    validate_filesystem(canonical, &config)?;
    validate_root_files(canonical, &config)
}

fn validate_filesystem(path: &Path, config: &Configuration) -> io::Result<()> {
    let Some(illegal) = config.get_string_array("illegal_fstypes")? else {
        return Ok(());
    };
    let detected = detect_watchman_filesystem_type(path)?;
    if !illegal.contains(&detected) {
        return Ok(());
    }
    let advice = config.get_string(
        "illegal_fstypes_advice",
        "relocate the dir to an allowed filesystem type",
    )?;
    Err(RootAdmissionError::IllegalFilesystem {
        fstype: detected,
        advice,
    }
    .into())
}

fn validate_root_files(path: &Path, config: &Configuration) -> io::Result<()> {
    let computed = config.compute_root_files()?;
    if !computed.enforcing
        || computed
            .root_files
            .iter()
            .any(|name| path.join(name).exists())
    {
        return Ok(());
    }
    Err(RootAdmissionError::RootFilesMissing.into())
}

/// The nearest ancestor of `path` (or `path` itself) that holds one of the
/// configured `root_files`.
pub(super) fn find_project_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let root_files = Configuration::global()?.compute_root_files()?.root_files;
    Ok(path
        .ancestors()
        .find(|candidate| root_files.iter().any(|name| candidate.join(name).exists()))
        .map(Path::to_path_buf))
}
