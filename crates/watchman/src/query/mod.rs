/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Query execution: parse a query object, snapshot the view, and report the
//! selected files.

mod eval;
mod expensive;
mod generate;
pub(crate) mod glob;
mod parse;
mod render;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::view::InMemoryView;
use eval::QueryRuntime;
#[cfg(test)]
pub use expensive::ExpensiveFieldCacheStats;
pub use expensive::{ExpensiveField, ExpensiveFieldCaches};
pub(crate) use parse::ParsedQuery;
use parse::QuerySince;
pub(crate) use parse::{
    DEFAULT_QUERY_FIELDS, parse_bool_param, parse_query_sync_timeout, parse_relative_root,
    term_capabilities,
};
pub(crate) use render::field_capabilities;

const DEFAULT_QUERY_LOCK_TIMEOUT_MS: u64 = 60_000;

/// Why a query did not produce a result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum QueryError {
    /// The query is malformed.
    Parse(String),
    /// The query was valid but could not be evaluated.
    Exec(String),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Parse(message) | Self::Exec(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for QueryError {}

/// What a query reads: a root's view and the caches of its expensive fields.
#[derive(Clone, Copy)]
pub struct QueryTarget<'a> {
    pub view: &'a InMemoryView,
    pub caches: &'a ExpensiveFieldCaches,
}

/// What a query found.
#[derive(Clone, Debug)]
pub struct QueryResult {
    pub clock: String,
    pub is_fresh_instance: bool,
    pub files: Vec<Value>,
}

impl QueryResult {
    /// The `query` response envelope.
    pub fn into_response(self) -> Value {
        json!({
            "version": crate::PROTOCOL_VERSION,
            "is_fresh_instance": self.is_fresh_instance,
            "clock": self.clock,
            "files": self.files,
        })
    }
}

/// Reads `query` for `target`, rejecting a malformed one.
pub(crate) fn parse_for_target(
    target: QueryTarget<'_>,
    query: &Value,
) -> Result<ParsedQuery, QueryError> {
    parse::parse_query(query, target.view.case_sensitive()).map_err(QueryError::Parse)
}

/// Runs `query` against the target.
pub fn execute_query(
    target: QueryTarget<'_>,
    query: &Value,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
) -> Result<QueryResult, QueryError> {
    run_query(target, &parse_for_target(target, query)?, scm_changed_files)
}

/// Runs a parsed query. `scm_changed_files` is the file set a source control
/// `since` selected, which replaces the view's own notion of what changed.
pub(crate) fn run_query(
    target: QueryTarget<'_>,
    parsed: &ParsedQuery,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
) -> Result<QueryResult, QueryError> {
    if let Some(request_id) = parsed.request_id.as_deref() {
        crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("request_id = {request_id}"),
        );
    }
    let lock_timeout = parsed.lock_timeout.unwrap_or(DEFAULT_QUERY_LOCK_TIMEOUT_MS);

    let since_clock = match parsed.since.as_ref() {
        Some(QuerySince::Clock(clock)) => Some(clock.as_str()),
        Some(QuerySince::Timestamp(_)) | None => None,
    };
    let mut snapshot = target
        .view
        .query_snapshot_with_timeout(since_clock, Duration::from_millis(lock_timeout))
        .map_err(QueryError::Exec)?;
    check_relative_root(&snapshot, parsed).map_err(QueryError::Exec)?;
    // A timestamp `since` is not a clock: the snapshot has no boundary for
    // it, and results are never a fresh instance.
    if matches!(parsed.since, Some(QuerySince::Timestamp(_))) {
        snapshot.is_fresh_instance = false;
        snapshot.since_tick = None;
    }
    let files = if parsed.omit_changed_files
        || (snapshot.is_fresh_instance && parsed.empty_on_fresh_instance)
    {
        vec![]
    } else {
        let mut runtime = QueryRuntime::new(&snapshot, target.caches);
        render::render_files(&snapshot, parsed, scm_changed_files, &mut runtime)
    };

    Ok(QueryResult {
        is_fresh_instance: snapshot.is_fresh_instance,
        clock: snapshot.current_clock(),
        files,
    })
}

fn check_relative_root(
    snapshot: &crate::view::QuerySnapshot,
    query: &ParsedQuery,
) -> Result<(), String> {
    let Some(relative_root) = query.relative_root.as_ref() else {
        return Ok(());
    };

    if query.glob.is_some() && !snapshot.root_path.join(relative_root).is_dir() {
        return Err(format!(
            "glob_generator could not resolve {}, check your relative_root parameter!",
            relative_root.display()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_lock_timeout_matches_the_compatibility_profile() {
        let profile: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/compatibility-profile.json"))
                .unwrap();
        assert_eq!(
            profile["relevant_defaults"]["query_lock_timeout_ms"],
            DEFAULT_QUERY_LOCK_TIMEOUT_MS
        );
    }

    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use crate::file_metadata::PlatformMetadataExt;

    struct Fixture {
        view: Arc<InMemoryView>,
        caches: ExpensiveFieldCaches,
    }

    impl Fixture {
        fn new(root: &Path) -> Self {
            Self::with_cache_limits(root, 256, 256)
        }

        fn with_cache_limits(root: &Path, sha1hex: usize, symlink_target: usize) -> Self {
            let view = Arc::new(InMemoryView::new(root.to_path_buf(), 1));
            view.reconcile_with_disk();
            Self {
                view,
                caches: ExpensiveFieldCaches::new(sha1hex, symlink_target),
            }
        }

        fn query(&self, query: &Value) -> Value {
            execute_query(
                QueryTarget {
                    view: &self.view,
                    caches: &self.caches,
                },
                query,
                None,
            )
            .map_or_else(
                |error| json!({"error": error.to_string()}),
                QueryResult::into_response,
            )
        }

        fn field_value(&self, field: &str) -> Value {
            let response = self.query(&json!({"fields": ["name", field]}));
            response["files"][0][field].clone()
        }

        /// Sorted names matched by a query that selects only `name`.
        fn matched_names(&self, mut query: Value) -> Vec<String> {
            query["fields"] = json!(["name"]);
            let response = self.query(&query);
            let mut names: Vec<String> = response["files"]
                .as_array()
                .unwrap_or_else(|| panic!("query failed: {response}"))
                .iter()
                .map(|name| {
                    name.as_str()
                        .expect("a lone field renders bare")
                        .to_string()
                })
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn time_fields_report_the_file_timestamps_in_each_unit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sample.txt");
        let file = fs::File::create(&path).unwrap();
        let epoch = std::time::SystemTime::UNIX_EPOCH;
        // NTFS stores timestamps in units of 100 ns.
        file.set_times(
            fs::FileTimes::new()
                .set_modified(epoch + Duration::new(1_700_000_000, 123_456_700))
                .set_accessed(epoch + Duration::new(1_600_000_000, 987_654_300)),
        )
        .unwrap();
        drop(file);
        let fixture = Fixture::new(root.path());

        assert_eq!(fixture.field_value("mtime"), json!(1_700_000_000));
        assert_eq!(
            fixture.field_value("mtime_ms"),
            json!(1_700_000_000_123_i64)
        );
        assert_eq!(
            fixture.field_value("mtime_us"),
            json!(1_700_000_000_123_456_i64)
        );
        assert_eq!(
            fixture.field_value("mtime_ns"),
            json!(1_700_000_000_123_456_700_i64)
        );
        assert_eq!(fixture.field_value("atime"), json!(1_600_000_000));
        assert_eq!(
            fixture.field_value("atime_ms"),
            json!(1_600_000_000_987_i64)
        );
        assert_eq!(
            fixture.field_value("atime_ns"),
            json!(1_600_000_000_987_654_300_i64)
        );
        let mtime_f = fixture.field_value("mtime_f").as_f64().unwrap();
        assert!((mtime_f - 1_700_000_000.123_456).abs() < 1e-3);
        let ctime = fs::symlink_metadata(&path).unwrap().ctime();
        assert_eq!(fixture.field_value("ctime"), json!(ctime));
    }

    #[test]
    fn content_sha1hex_is_cached_until_the_file_changes() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("sample.txt");
        fs::write(&file, "one").unwrap();
        let fixture = Fixture::new(root.path());

        for _ in 0..2 {
            assert_eq!(
                fixture.field_value("content.sha1hex"),
                json!("fe05bcdcdc4928012781a5f1a2a77cbb5398e106")
            );
        }
        let stats = fixture.caches.stats(ExpensiveField::Sha1Hex);
        assert_eq!((stats.hits, stats.misses), (1, 1));

        // A different size changes the cache key without depending on
        // timestamp granularity.
        fs::write(&file, "three").unwrap();
        fixture.view.reconcile_with_disk();
        assert_eq!(
            fixture.field_value("content.sha1hex"),
            json!("b802f384302cb24fbab0a44997e820bf2e8507bb")
        );
        assert_eq!(fixture.caches.stats(ExpensiveField::Sha1Hex).misses, 2);
    }

    #[test]
    fn content_sha1hex_hashes_files_larger_than_one_read() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.bin"), vec![b'a'; 200_000]).unwrap();
        let fixture = Fixture::new(root.path());

        assert_eq!(
            fixture.field_value("content.sha1hex"),
            json!("ec99adda39f462070e2c7ecbc8433e70dc9fb54c")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_is_cached_until_the_link_changes() {
        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("current");
        symlink("target-a", &link).unwrap();
        let fixture = Fixture::new(root.path());

        for _ in 0..2 {
            assert_eq!(fixture.field_value("symlink_target"), json!("target-a"));
        }
        let stats = fixture.caches.stats(ExpensiveField::SymlinkTarget);
        assert_eq!((stats.hits, stats.misses), (1, 1));

        fs::remove_file(&link).unwrap();
        symlink("target-bb", &link).unwrap();
        fixture.view.reconcile_with_disk();
        assert_eq!(fixture.field_value("symlink_target"), json!("target-bb"));
        assert_eq!(
            fixture.caches.stats(ExpensiveField::SymlinkTarget).misses,
            2
        );
    }

    #[test]
    fn glob_matches_non_ascii_names() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("caf\u{e9}.txt"), "").unwrap();
        fs::write(root.path().join("cafe.txt"), "").unwrap();
        let fixture = Fixture::new(root.path());

        assert_eq!(
            fixture.matched_names(json!({"glob": ["caf\u{e9}.*"]})),
            ["caf\u{e9}.txt"]
        );
        assert_eq!(
            fixture.matched_names(json!({"expression": ["match", "caf\u{e9}.txt", "wholename"]})),
            ["caf\u{e9}.txt"]
        );
    }

    #[test]
    fn glob_star_stays_within_a_component_and_double_star_crosses_them() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("a/b")).unwrap();
        fs::write(root.path().join("top.rs"), "").unwrap();
        fs::write(root.path().join("a/mid.rs"), "").unwrap();
        fs::write(root.path().join("a/b/deep.rs"), "").unwrap();
        let fixture = Fixture::new(root.path());
        let glob = |pattern: &str| fixture.matched_names(json!({"glob": [pattern]}));

        assert_eq!(glob("*.rs"), ["top.rs"]);
        assert_eq!(glob("**/*.rs"), ["a/b/deep.rs", "a/mid.rs", "top.rs"]);
        assert_eq!(glob("a/*.rs"), ["a/mid.rs"]);
        assert_eq!(glob("a?mid.rs"), [] as [std::string::String; 0]);
    }

    #[test]
    fn glob_dotfiles_need_a_literal_dot_unless_included() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".config")).unwrap();
        fs::write(root.path().join(".hidden.rs"), "").unwrap();
        fs::write(root.path().join("shown.rs"), "").unwrap();
        fs::write(root.path().join(".config/.local"), "").unwrap();
        fs::write(root.path().join(".config/shared"), "").unwrap();
        fs::create_dir_all(root.path().join("pkg/.storybook")).unwrap();
        fs::write(root.path().join("pkg/.storybook/.eslintrc.js"), "").unwrap();
        let fixture = Fixture::new(root.path());

        assert_eq!(
            fixture.matched_names(json!({"glob": ["*.rs"]})),
            ["shown.rs"]
        );
        assert_eq!(
            fixture.matched_names(json!({"glob": [".*.rs"]})),
            [".hidden.rs"]
        );
        assert_eq!(
            fixture.matched_names(json!({"glob": [".config/*"]})),
            [".config/shared"]
        );
        assert_eq!(
            fixture.matched_names(json!({"glob": ["**/.eslintrc.js"]})),
            ["pkg/.storybook/.eslintrc.js"]
        );
        assert_eq!(
            fixture.matched_names(json!({"glob": ["**"]})),
            [
                "pkg",
                "pkg/.storybook",
                "pkg/.storybook/.eslintrc.js",
                "shown.rs"
            ]
        );
        assert_eq!(
            fixture.matched_names(json!({"glob": ["**/*"], "glob_includedotfiles": true})),
            [
                ".config",
                ".config/.local",
                ".config/shared",
                ".hidden.rs",
                "pkg",
                "pkg/.storybook",
                "pkg/.storybook/.eslintrc.js",
                "shown.rs"
            ]
        );
    }

    #[test]
    fn expression_terms_accept_the_array_form() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "").unwrap();
        let fixture = Fixture::new(root.path());

        assert_eq!(
            fixture.matched_names(json!({"expression": ["true"]})),
            ["a.txt"]
        );
        assert_eq!(
            fixture.matched_names(json!({"expression": ["false"]})),
            [] as [String; 0]
        );
    }

    #[test]
    fn relative_root_cannot_climb_above_the_root() {
        let root = tempfile::tempdir().unwrap();
        let fixture = Fixture::new(root.path());

        let response = fixture.query(&json!({"relative_root": "a/../.."}));
        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("relative_root"))
        );
    }

    #[test]
    fn pcre_expression_reports_invalid_patterns_when_the_query_is_parsed() {
        let fixture = Fixture::new(Path::new("/nonexistent"));

        let response = fixture.query(&json!({"expression": ["pcre", "("]}));

        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("invalid pcre"))
        );
    }
}
