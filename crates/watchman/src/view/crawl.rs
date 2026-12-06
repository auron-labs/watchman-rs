/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Directory walks that feed the view, and the rules for which paths it
//! tracks.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::query::glob::{GlobMatcher, GlobOptions};
use crate::root_relative::relative_to_root;

/// Directories the view does not track (`ignore_dirs`), paths matching an
/// `ignore_globs` pattern, and VCS directories it tracks only to the second
/// level (`ignore_vcs`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IgnoreRules {
    ignored_dirs: Vec<PathBuf>,
    ignored_vcs_dirs: Vec<PathBuf>,
    ignored_globs: Vec<GlobMatcher>,
    /// Joined in front of a path before glob matching, for rules applied
    /// below the directory the globs are relative to.
    glob_prefix: PathBuf,
}

impl IgnoreRules {
    pub fn new(ignored_dirs: Vec<PathBuf>, ignored_vcs_dirs: Vec<PathBuf>) -> Self {
        Self {
            ignored_dirs,
            ignored_vcs_dirs,
            ..Self::default()
        }
    }

    /// Adds `ignore_globs` patterns, matched against paths with `prefix`
    /// joined in front. `*` and `?` stay within one component, `**/` spans
    /// any number of them, and dotfiles need no explicit leading `.`.
    pub(crate) fn with_globs(mut self, patterns: &[String], prefix: PathBuf) -> Self {
        let options = GlobOptions {
            noescape: false,
            include_dotfiles: true,
            case_sensitive: true,
        };
        self.ignored_globs = patterns
            .iter()
            .map(|pattern| GlobMatcher::new(pattern, options))
            .collect();
        self.glob_prefix = prefix;
        self
    }

    /// Whether `path` (relative to the root) is left out of the view. The
    /// VCS directory itself and its direct children are tracked.
    pub(super) fn ignores_path(&self, path: &Path) -> bool {
        self.ignores_entry(path)
            || path
                .ancestors()
                .skip(1)
                .any(|ancestor| self.glob_ignores(ancestor))
    }

    /// As [`Self::ignores_path`], for a walk that has already skipped every
    /// ignored directory above `path`, so only `path` itself is matched
    /// against the globs.
    fn ignores_entry(&self, path: &Path) -> bool {
        self.ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            || self.under_ignored_vcs_dir(path, 2)
            || self.glob_ignores(path)
    }

    fn glob_ignores(&self, path: &Path) -> bool {
        if self.ignored_globs.is_empty() || path.as_os_str().is_empty() {
            return false;
        }
        let path = if self.glob_prefix.as_os_str().is_empty() {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(self.glob_prefix.join(path))
        };
        self.ignored_globs
            .iter()
            .any(|glob| glob.matches_term(&path, true))
    }

    /// Whether `path` is inside an ignored VCS directory with more than
    /// `max_tracked_components` components.
    fn under_ignored_vcs_dir(&self, path: &Path, max_tracked_components: usize) -> bool {
        self.ignored_vcs_dirs.iter().any(|ignored| {
            path.starts_with(ignored) && path.components().count() > max_tracked_components
        })
    }

    /// Whether changes inside the directory `path` have to be watched. VCS
    /// directories stay watched even when ignored: sync cookies live there.
    /// Like [`Self::ignores_entry`], it expects a walk that prunes ignored
    /// directories.
    pub(crate) fn watches_dir(&self, path: &Path) -> bool {
        self.ignored_vcs_dirs.iter().any(|vcs| vcs == path) || self.should_recurse_into_dir(path)
    }

    /// A directory is entered exactly when its children would be tracked.
    fn should_recurse_into_dir(&self, path: &Path) -> bool {
        !self.ignores_entry(path) && !self.under_ignored_vcs_dir(path, 1)
    }
}

/// What a walk found under a directory.
pub(crate) struct Crawl {
    /// Paths relative to the root of every tracked file and directory.
    pub(crate) paths: BTreeSet<PathBuf>,
    /// The first directory the walk was not allowed to read.
    pub(crate) permission_denied: Option<PathBuf>,
    /// Every other error the walk hit, as walkdir reports it.
    pub(crate) other_errors: Vec<String>,
    /// The walk stopped at its limit with entries left.
    pub(crate) truncated: bool,
}

/// Walks `dir` (inside `root`) for the paths the ignore rules let the view
/// track. Symlinks are entries, not traversed.
pub(crate) fn crawl_directory(root: &Path, dir: &Path, ignore_rules: &IgnoreRules) -> Crawl {
    crawl_directory_limited(root, dir, ignore_rules, None)
}

/// As [`crawl_directory`], stopping once `limit` paths are found.
pub(crate) fn crawl_directory_limited(
    root: &Path,
    dir: &Path,
    ignore_rules: &IgnoreRules,
    limit: Option<usize>,
) -> Crawl {
    let mut paths = BTreeSet::new();
    let mut truncated = false;
    let mut permission_denied = None;
    let mut other_errors = Vec::new();
    let mut walk = WalkDir::new(dir).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if err
                    .io_error()
                    .is_some_and(|io| io.kind() == ErrorKind::PermissionDenied)
                {
                    if permission_denied.is_none() {
                        permission_denied = err.path().map(Path::to_path_buf);
                    }
                } else {
                    other_errors.push(err.to_string());
                }
                continue;
            }
        };
        let Some(path) = relative_to_root(root, entry.path()) else {
            continue;
        };
        // `skip_current_dir` applies to the entry just yielded only when it is
        // a directory.
        let is_dir = entry.file_type().is_dir();
        if ignore_rules.ignores_entry(&path) {
            if is_dir {
                walk.skip_current_dir();
            }
            continue;
        }
        if is_dir && !ignore_rules.should_recurse_into_dir(&path) {
            walk.skip_current_dir();
        }
        if limit.is_some_and(|limit| paths.len() >= limit) {
            truncated = true;
            break;
        }
        paths.insert(path);
    }
    Crawl {
        paths,
        permission_denied,
        other_errors,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crawl(root: &Path, dir: &Path, rules: &IgnoreRules) -> Vec<PathBuf> {
        crawl_directory(root, dir, rules)
            .paths
            .into_iter()
            .collect()
    }

    #[test]
    fn an_ignored_path_below_a_directory_does_not_hide_the_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("build/_")).unwrap();
        std::fs::write(root.path().join("build/out.txt"), "").unwrap();
        std::fs::write(root.path().join("build/_/skipped.txt"), "").unwrap();
        let rules = IgnoreRules::new(vec![PathBuf::from("build/_")], Vec::new());

        assert_eq!(
            crawl(root.path(), root.path(), &rules),
            [PathBuf::from("build"), PathBuf::from("build/out.txt")]
        );
    }

    #[test]
    fn crawl_tracks_files_and_applies_ignore_rules() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["src", "node_modules", ".git/objects/pack"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        for file in [
            "a.txt",
            "src/lib.rs",
            "node_modules/x.js",
            ".git/HEAD",
            ".git/objects/pack/p",
        ] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let rules = IgnoreRules::new(
            vec![PathBuf::from("node_modules")],
            vec![PathBuf::from(".git")],
        );

        assert_eq!(
            crawl(root.path(), root.path(), &rules),
            [
                ".git",
                ".git/HEAD",
                ".git/objects",
                "a.txt",
                "src",
                "src/lib.rs"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn ignore_globs_prune_matching_paths_at_any_depth() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["node_modules/pkg", "app/node_modules/pkg", "app/src"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        for file in [
            "node_modules/pkg/a.js",
            "app/node_modules/pkg/b.js",
            "app/src/main.rs",
            "app/src/debug.log",
            ".env",
        ] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let rules = IgnoreRules::default().with_globs(
            &["**/node_modules".into(), "**/*.log".into(), "*.env".into()],
            PathBuf::new(),
        );

        assert_eq!(
            crawl(root.path(), root.path(), &rules),
            ["app", "app/src", "app/src/main.rs"].map(PathBuf::from)
        );
        assert!(!rules.watches_dir(Path::new("app/node_modules")));
        // Recursive watchers report paths inside ignored directories too.
        assert!(rules.ignores_path(Path::new("app/node_modules/pkg/b.js")));
        assert!(!rules.ignores_path(Path::new("app/src/main.rs")));
    }

    #[test]
    fn ignore_globs_match_below_their_prefix() {
        let rules = IgnoreRules::default().with_globs(&["sub/gen/**".into()], "sub".into());

        assert!(rules.ignores_path(Path::new("gen/out.txt")));
        assert!(!rules.ignores_path(Path::new("src/gen/out.txt")));
    }

    #[test]
    fn vcs_directories_are_watched_even_when_ignored() {
        let rules = IgnoreRules::new(vec![".git".into(), "out".into()], vec![".git".into()]);

        assert!(rules.watches_dir(Path::new(".git")));
        assert!(!rules.watches_dir(Path::new(".git/objects")));
        assert!(!rules.watches_dir(Path::new("out")));
        assert!(rules.watches_dir(Path::new("src")));
    }

    #[test]
    fn crawl_of_a_subdirectory_reports_paths_relative_to_the_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/c.txt"), "").unwrap();
        std::fs::write(root.path().join("top.txt"), "").unwrap();

        assert_eq!(
            crawl(root.path(), &root.path().join("a"), &IgnoreRules::default()),
            ["a/b", "a/b/c.txt"].map(PathBuf::from)
        );
    }

    #[cfg(unix)]
    #[test]
    fn crawl_reports_the_first_unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let denied = root.path().join("a/denied");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::create_dir_all(root.path().join("b")).unwrap();
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
        let restore = || {
            std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        if std::fs::read_dir(&denied).is_ok() {
            restore();
            eprintln!("skipped: directory modes are not enforced for this user (superuser)");
            return;
        }

        let crawl = crawl_directory(root.path(), root.path(), &IgnoreRules::default());
        restore();

        assert_eq!(crawl.permission_denied, Some(denied));
        assert!(crawl.paths.contains(Path::new("b")));
    }
}
