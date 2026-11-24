/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Root-relative paths: the one place that decides whether a path lies inside
//! a watched root and how a client-supplied relative path is read.
//!
//! Backslash policy. Paths a client or the configuration supplies as
//! root-relative text (a query's `relative_root`, `ignore_dirs`, `ignore_vcs`)
//! accept `\` as a separator on every host, as upstream Watchman does when it
//! canonicalizes a client path; `tests/query_semantics.rs` pins this for
//! `relative_root`. Names read from the filesystem and from source control
//! output follow the host: `\` separates components only on Windows and is an
//! ordinary filename byte on Unix.

use std::path::{Component, Path, PathBuf};

/// Whether `path` can only name something below the directory it is joined
/// to: no root, drive prefix or `..` component.
pub(crate) fn stays_inside(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// The components of `path` below `root`, or `None` when `path` is the root
/// itself or is not inside it.
pub(crate) fn relative_to_root(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| macos_alias_relative_path(root, path))?;
    if relative.as_os_str().is_empty() || !stays_inside(&relative) {
        return None;
    }
    Some(relative.components().collect())
}

/// `path` re-rooted at `root` with `.` and `..` resolved, or `None` when it
/// is the root itself or is not under it.
pub(crate) fn rebase_under_root(root: &Path, path: &Path) -> Option<PathBuf> {
    relative_to_root(root, &normalize_lexically(path)?).map(|relative| root.join(relative))
}

/// A client-supplied root-relative path whose `..` components climb above
/// the root.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EscapesRoot;

/// Reads a client-supplied root-relative path spelled with `/` or `\\`:
/// `Ok(None)` names the root itself.
pub(crate) fn normalize_relative_root(path: &str) -> Result<Option<PathBuf>, EscapesRoot> {
    normalize_relative_root_path(&PathBuf::from(path.replace('\\', "/")))
}

/// As [`normalize_relative_root`] for an already-built path; a leading root
/// or drive prefix is dropped.
pub(crate) fn normalize_relative_root_path(path: &Path) -> Result<Option<PathBuf>, EscapesRoot> {
    let below_root: PathBuf = path
        .components()
        .filter(|component| !matches!(component, Component::RootDir | Component::Prefix(_)))
        .collect();
    let normalized = normalize_lexically(&below_root).ok_or(EscapesRoot)?;
    Ok((!normalized.as_os_str().is_empty()).then_some(normalized))
}

/// Resolves `.` and `..` without touching the filesystem; `None` if `..`
/// climbs above the start of the path. This is the one edge rule for every
/// lexical normalization in the daemon.
pub(crate) fn normalize_lexically(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    Some(normalized)
}

/// FSEvents and `realpath` spell paths under `/var` as `/private/var` on
/// macOS.
#[cfg(target_os = "macos")]
fn prefer_private_var(path: &Path) -> PathBuf {
    match path.strip_prefix("/var") {
        Ok(rest) => Path::new("/private/var").join(rest),
        Err(_) => path.to_path_buf(),
    }
}

#[cfg(target_os = "macos")]
fn macos_alias_relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    prefer_private_var(path)
        .strip_prefix(prefer_private_var(root))
        .ok()
        .map(Path::to_path_buf)
}

#[cfg(not(target_os = "macos"))]
fn macos_alias_relative_path(_root: &Path, _path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_under_root_resolves_dot_segments_and_rejects_escapes() {
        let root = Path::new("/tmp/root");
        assert_eq!(
            rebase_under_root(root, Path::new("/tmp/root/./a/../b.txt")),
            Some(PathBuf::from("/tmp/root/b.txt"))
        );
        assert_eq!(rebase_under_root(root, Path::new("/tmp/root/../x")), None);
        assert_eq!(rebase_under_root(root, Path::new("/tmp/rootless/x")), None);
        assert_eq!(
            rebase_under_root(root, Path::new("/../../tmp/root/x")),
            None
        );
    }

    #[test]
    fn relative_to_root_excludes_the_root_and_paths_outside_it() {
        let root = Path::new("/watched");
        assert_eq!(
            relative_to_root(root, Path::new("/watched/a/b")),
            Some(PathBuf::from("a/b"))
        );
        assert_eq!(relative_to_root(root, Path::new("/watched")), None);
        assert_eq!(relative_to_root(root, Path::new("/other/a")), None);
        assert_eq!(relative_to_root(root, Path::new("/watched/../a")), None);
    }

    #[test]
    fn normalize_relative_root_reads_backslashes_and_resolves_dots() {
        assert_eq!(
            normalize_relative_root("includes\\second"),
            Ok(Some(PathBuf::from("includes/second")))
        );
        assert_eq!(
            normalize_relative_root("./a/../b"),
            Ok(Some(PathBuf::from("b")))
        );
        assert_eq!(normalize_relative_root("."), Ok(None));
        assert_eq!(
            normalize_relative_root("/a/b"),
            Ok(Some(PathBuf::from("a/b")))
        );
    }

    #[test]
    fn climbing_above_the_start_escapes() {
        assert_eq!(normalize_relative_root("a/../.."), Err(EscapesRoot));
        assert_eq!(normalize_lexically(Path::new("/../x")), None);
        assert_eq!(
            normalize_lexically(Path::new("/tmp/./a/../b")),
            Some(PathBuf::from("/tmp/b"))
        );
    }
}
