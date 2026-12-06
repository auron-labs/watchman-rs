/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Args;

use super::args::ConnectorArgs;
use crate::config::VCS_DIRS;
use crate::file_metadata::PlatformMetadataExt;
use crate::root::cookie_sync::is_cookie_name;
use crate::root_relative::normalize_relative_root_path;
use crate::view::IgnoreRules;
use crate::view::crawl::crawl_directory_limited;
use crate::watcher::EDEN;
use watchman_client::prelude::*;
use watchman_client::{Client, ResolvedRoot};

const DEFAULT_SYNC_TIMEOUT_SECS: u64 = 120;

#[derive(Args, Debug)]
pub struct AuditCmd {
    #[arg(value_name = "path")]
    path: PathBuf,

    #[command(flatten)]
    connector_args: ConnectorArgs,

    #[arg(
        long = "settle_period",
        help = "milliseconds to wait for filesystem change notifications to settle"
    )]
    settle_period_ms: Option<u64>,

    #[arg(
        long = "settle_timeout",
        help = "fail query if settle_timeout milliseconds elapses before settle_period is reached"
    )]
    settle_timeout_ms: Option<u64>,

    #[arg(
        long = "sync_timeout",
        help = "seconds to wait for Watchman query result",
        default_value_t = DEFAULT_SYNC_TIMEOUT_SECS
    )]
    sync_timeout_secs: u64,
}

query_result_type! {
    struct AuditQueryResult {
        name: NameField,
        mode: ModeAndPermissionsField,
        size: SizeField,
        mtime: MTimeField,
        oclock: ObservedClockField,
        ino: InodeNumberField,
    }
}

#[derive(Debug)]
pub(crate) struct AuditOption {
    pub(crate) settle_period_ms: Option<u64>,
    pub(crate) settle_timeout_ms: Option<u64>,
    pub(crate) sync_timeout_secs: u64,
}

impl Default for AuditOption {
    fn default() -> Self {
        AuditOption {
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: DEFAULT_SYNC_TIMEOUT_SECS,
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedAuditRepo {
    resolved: ResolvedRoot,
    ignore_rules: IgnoreRules,
}

impl PreparedAuditRepo {
    pub(crate) fn resolved(&self) -> &ResolvedRoot {
        &self.resolved
    }
}

#[derive(Debug)]
pub(crate) struct AuditEntryMismatch {
    pub(crate) path: PathBuf,
    pub(crate) diffs: Vec<String>,
    pub(crate) oclock: String,
}

#[derive(Debug)]
pub(crate) struct AuditSanityCheckReport {
    pub(crate) crawl_duration: Duration,
    pub(crate) crawl_truncated: bool,
    /// What the crawl could not read.
    pub(crate) crawl_warnings: Vec<String>,
    pub(crate) query_duration: Duration,
    pub(crate) diff_duration: Duration,
    pub(crate) is_fresh_instance: bool,
    pub(crate) clock: String,
    pub(crate) version: String,
    pub(crate) filesystem_entries: usize,
    pub(crate) watchman_entries: usize,
    pub(crate) phantoms: Vec<PathBuf>,
    pub(crate) missing: Vec<PathBuf>,
    pub(crate) mismatches: Vec<AuditEntryMismatch>,
}

struct CrawledFilesystemState {
    entries: BTreeMap<PathBuf, std::fs::Metadata>,
    duration: Duration,
    truncated: bool,
    warnings: Vec<String>,
}

pub(crate) async fn prepare_audit_repo(
    client: &Client,
    repo: &Path,
) -> anyhow::Result<PreparedAuditRepo> {
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(repo)?)
        .await?;

    let config = client.get_config(&resolved).await?;
    // `ignore_dirs` are relative to the project root but the crawl is relative to
    // the audited directory, so keep the entries below it and strip its prefix.
    let audited_subdir = resolved.project_relative_path();
    // The query leaves out version control directories, so the crawl must too.
    let ignored_dirs = config
        .ignore_dirs
        .unwrap_or_default()
        .iter()
        .filter_map(|dir| normalize_relative_root_path(dir).ok().flatten())
        .filter_map(|dir| match audited_subdir {
            Some(subdir) => dir
                .strip_prefix(subdir)
                .ok()
                .filter(|below| !below.as_os_str().is_empty())
                .map(Path::to_path_buf),
            None => Some(dir),
        })
        .chain(VCS_DIRS.map(PathBuf::from))
        .collect();
    // Globs cannot be rebased, so crawled paths get the prefix back instead.
    let ignore_rules = IgnoreRules::new(ignored_dirs, Vec::new()).with_globs(
        &config.ignore_globs.unwrap_or_default(),
        audited_subdir.map_or_else(PathBuf::new, Path::to_path_buf),
    );

    Ok(PreparedAuditRepo {
        resolved,
        ignore_rules,
    })
}

/// Compares the filesystem under the root with what Watchman reports. A
/// `crawl_limit` bounds the comparison to that many filesystem entries.
pub(crate) async fn run_audit_sanity_check(
    client: &Client,
    prepared: &PreparedAuditRepo,
    option: &AuditOption,
    crawl_limit: Option<usize>,
) -> anyhow::Result<AuditSanityCheckReport> {
    let crawl_root = prepared.resolved().path();
    let ignore_rules = prepared.ignore_rules.clone();
    let crawled_filesystem_state = tokio::task::spawn_blocking(move || {
        crawl_filesystem_state(&crawl_root, &ignore_rules, crawl_limit)
    })
    .await?;

    let start_query = Instant::now();

    // Do not ignore fresh instance results: the goal is to validate the
    // correctness of query results against the filesystem state, no
    // matter what happened in the crawler.

    let result = client
        .query::<AuditQueryResult>(
            prepared.resolved(),
            QueryRequestCommon {
                expression: Some(audit_query_expression(
                    crawled_filesystem_state.entries.keys(),
                    crawl_limit.is_some(),
                )),
                settle_period: option
                    .settle_period_ms
                    .map(Duration::from_millis)
                    .map(SettleDurationMs),
                settle_timeout: option
                    .settle_timeout_ms
                    .map(Duration::from_millis)
                    .map(SettleDurationMs),
                sync_timeout: SyncTimeout::Duration(Duration::new(option.sync_timeout_secs, 0)),
                ..Default::default()
            },
        )
        .await?;
    let query_duration = start_query.elapsed();

    let filesystem_state = crawled_filesystem_state.entries;
    let diff_start = Instant::now();

    let watchman_files = result
        .files
        .ok_or_else(|| anyhow::anyhow!("No files set in result"))?;
    let watchman_state = watchman_files
        .iter()
        .filter(|file| !is_cookie_name(&file.name))
        .map(|file| (file.name.as_path(), file))
        .collect::<BTreeMap<_, _>>();
    let filesystem_entries = filesystem_state
        .keys()
        .filter(|path| !is_cookie_name(path))
        .count();

    let mut phantoms = vec![];
    let mut mismatches = vec![];
    for (&path, &watchman_file) in &watchman_state {
        let Some(metadata) = filesystem_state.get(path) else {
            phantoms.push(path.to_path_buf());
            continue;
        };

        let diffs = diff_against_metadata(watchman_file, metadata);
        if !diffs.is_empty() {
            mismatches.push(AuditEntryMismatch {
                path: path.to_path_buf(),
                diffs,
                oclock: format!("{:?}", *watchman_file.oclock),
            });
        }
    }

    let missing = filesystem_state
        .keys()
        .filter(|path| !is_cookie_name(path) && !watchman_state.contains_key(path.as_path()))
        .cloned()
        .collect();

    Ok(AuditSanityCheckReport {
        crawl_duration: crawled_filesystem_state.duration,
        crawl_truncated: crawled_filesystem_state.truncated,
        crawl_warnings: crawled_filesystem_state.warnings,
        query_duration,
        diff_duration: diff_start.elapsed(),
        is_fresh_instance: result.is_fresh_instance,
        clock: format!("{:?}", result.clock),
        version: result.version,
        filesystem_entries,
        watchman_entries: watchman_state.len(),
        phantoms,
        missing,
        mismatches,
    })
}

fn diff_against_metadata(
    watchman_file: &AuditQueryResult,
    metadata: &std::fs::Metadata,
) -> Vec<String> {
    let mut diffs = Vec::new();

    if *watchman_file.mode != u64::from(metadata.mode()) {
        diffs.push(format!(
            "watchman mode is {} vs. fs {}",
            *watchman_file.mode,
            metadata.mode()
        ));
    }

    if metadata.is_file() && *watchman_file.size != metadata.len() {
        diffs.push(format!(
            "watchman size is {} vs. fs {}",
            *watchman_file.size,
            metadata.len()
        ));
    }

    if metadata.is_file() && *watchman_file.mtime != metadata.mtime() {
        diffs.push(format!(
            "watchman mtime is {} vs. fs {}",
            *watchman_file.mtime,
            metadata.mtime()
        ));
    }

    if *watchman_file.ino != metadata.ino() {
        diffs.push(format!(
            "watchman ino is {} vs. fs {}",
            *watchman_file.ino,
            metadata.ino()
        ));
    }

    diffs
}

fn crawl_filesystem_state(
    root: &Path,
    ignore_rules: &IgnoreRules,
    crawl_limit: Option<usize>,
) -> CrawledFilesystemState {
    let start_crawl = Instant::now();
    let crawl = crawl_directory_limited(root, root, ignore_rules, crawl_limit);
    let mut warnings = Vec::new();
    if let Some(directory) = crawl.permission_denied {
        warnings.push(format!(
            "error while traversing directory: permission denied for {}",
            directory.display()
        ));
    }
    warnings.extend(
        crawl
            .other_errors
            .iter()
            .map(|err| format!("error while traversing directory: {err}")),
    );

    let mut entries = BTreeMap::new();
    for path in crawl.paths {
        let full_path = root.join(&path);
        match std::fs::symlink_metadata(&full_path) {
            Ok(metadata) => {
                entries.insert(path, metadata);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => warnings.push(format!(
                "error fetching metadata for {}: {err}",
                full_path.display()
            )),
        }
    }

    CrawledFilesystemState {
        entries,
        duration: start_crawl.elapsed(),
        truncated: crawl.truncated,
        warnings,
    }
}

fn audit_query_expression<'a>(
    crawled_paths: impl Iterator<Item = &'a PathBuf>,
    bounded: bool,
) -> Expr {
    use Expr::{All, Any, DirName, Exists, False, Name, Not};

    let mut terms = vec![Exists];
    if bounded {
        let paths = crawled_paths.cloned().collect::<Vec<_>>();
        terms.push(if paths.is_empty() {
            False
        } else {
            Name(NameTerm {
                paths,
                wholename: true,
            })
        });
    }

    let vcs_terms = VCS_DIRS.iter().flat_map(|dir| {
        [
            DirName(DirNameTerm {
                path: (*dir).into(),
                depth: None,
            }),
            Name(NameTerm {
                paths: vec![(*dir).into()],
                wholename: true,
            }),
        ]
    });
    terms.push(Not(Box::new(Any(vcs_terms.collect()))));

    All(terms)
}

/// How an audit ended. The command-line tool reports it as the exit status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditOutcome {
    Clean,
    /// The filesystem and Watchman's view disagree.
    Differences,
    /// Watchman could not be audited: it could not be reached, the root could
    /// not be resolved, or the query failed, including by timing out. It has
    /// its own exit status so audit logging can tell it apart from a genuine
    /// difference.
    Failed,
}

impl AuditOutcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Differences => 1,
            Self::Failed => 2,
        }
    }
}

#[expect(
    clippy::print_stderr,
    reason = "audit reports resolution errors and crawl timing on stderr"
)]
async fn audit_repo(
    out: &mut (dyn Write + Send + Sync),
    client: &Client,
    repo: &Path,
    option: AuditOption,
) -> anyhow::Result<AuditOutcome> {
    let prepared = match prepare_audit_repo(client, repo).await {
        Ok(prepared) => prepared,
        Err(err) => {
            eprintln!("Error resolving {}: {err:#}", repo.display());
            return Ok(AuditOutcome::Failed);
        }
    };
    let resolved = prepared.resolved();

    if resolved.watcher() == EDEN {
        return Err(anyhow::anyhow!(
            "{} is an EdenFS mount - no need to audit",
            resolved.project_root().display()
        ));
    }

    writeln!(
        out,
        "Sanity checking the filesystem at {} against watchman; this may take a couple of minutes.",
        repo.display(),
    )?;
    let report = match run_audit_sanity_check(client, &prepared, &option, None).await {
        Ok(report) => report,
        Err(err) => {
            writeln!(out, "Error during Watchman query: {err}")?;
            return Ok(AuditOutcome::Failed);
        }
    };

    writeln!(
        out,
        "Queried Watchman in {:?} (is_fresh_instance = {}, clock = {}, version = {})",
        report.query_duration, report.is_fresh_instance, report.clock, report.version
    )?;
    for warning in &report.crawl_warnings {
        eprintln!("{warning}");
    }
    eprintln!("Crawled filesystem in {:?}", report.crawl_duration);

    let any_differences =
        !report.mismatches.is_empty() || !report.phantoms.is_empty() || !report.missing.is_empty();

    for mismatch in &report.mismatches {
        writeln!(
            out,
            "Conflicting information for {}:",
            mismatch.path.display()
        )?;
        for diff in &mismatch.diffs {
            writeln!(out, "  {diff}")?;
        }
        writeln!(out, "  oclock is {}", mismatch.oclock)?;
    }

    if !report.phantoms.is_empty() {
        writeln!(
            out,
            "There are {} items reported by watchman not on the filesystem:",
            report.phantoms.len()
        )?;
        for phantom in &report.phantoms {
            writeln!(out, "  {}", phantom.display())?;
        }
    }

    if !report.missing.is_empty() {
        writeln!(
            out,
            "There are {} items on the filesystem not reported by watchman:",
            report.missing.len()
        )?;
        for path in &report.missing {
            writeln!(out, "  {}", path.display())?;
        }
    }

    if any_differences {
        return Ok(AuditOutcome::Differences);
    }

    writeln!(out, "Diffed in {:#?}", report.diff_duration)?;

    Ok(AuditOutcome::Clean)
}

impl AuditCmd {
    fn to_audit_option(&self) -> AuditOption {
        AuditOption {
            settle_period_ms: self.settle_period_ms,
            settle_timeout_ms: self.settle_timeout_ms,
            sync_timeout_secs: self.sync_timeout_secs,
        }
    }

    #[expect(
        clippy::print_stderr,
        reason = "audit reports connection errors on stderr"
    )]
    pub async fn run(&self) -> anyhow::Result<AuditOutcome> {
        let client = match self.connector_args.connector().connect().await {
            Ok(client) => client,
            Err(err) => {
                eprintln!("Error connecting to Watchman: {err:#}");
                return Ok(AuditOutcome::Failed);
            }
        };
        let mut out = std::io::stdout();

        audit_repo(&mut out, &client, &self.path, self.to_audit_option()).await
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    use std::fs;
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use serde_json::json;

    use crate::wire_codec::decode_request;
    use test_support::{
        EnvVarGuard, env_lock, query_file_entry, request_command, spawn_fake_daemon, tempdir,
        write_envelope,
    };

    /// A root holding exactly the files the fake daemon reports.
    fn audited_root(parent: &Path) -> PathBuf {
        let root = parent.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();
        root
    }

    fn audit_cmd(root: PathBuf, socket: PathBuf) -> AuditCmd {
        AuditCmd {
            path: root,
            connector_args: ConnectorArgs {
                socket: Some(socket),
                watchman_cli_path: None,
            },
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: DEFAULT_SYNC_TIMEOUT_SECS,
        }
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn an_explicit_socket_overrides_watchman_sock() {
        let _lock = env_lock();
        let dir = tempdir();
        let root = audited_root(dir.path());
        let sock = dir.path().join("audit.sock");
        let server = spawn_fake_daemon(&sock, &root, "inotify", 3);
        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", dir.path().join("bogus.sock"));

        let outcome = audit_cmd(root, sock).run().await.unwrap();

        assert_eq!(outcome, AuditOutcome::Clean);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_watchman_is_a_failure_not_a_difference() {
        let dir = tempdir();
        let root = audited_root(dir.path());

        let outcome = audit_cmd(root, dir.path().join("absent.sock"))
            .run()
            .await
            .unwrap();

        assert_eq!(outcome, AuditOutcome::Failed);
        assert_ne!(outcome.exit_code(), AuditOutcome::Differences.exit_code());
    }

    #[tokio::test]
    async fn audit_reports_files_watchman_does_not_know_about() {
        let dir = tempdir();
        let root = audited_root(dir.path());
        fs::write(root.join("unreported.txt"), b"x").unwrap();
        let sock = dir.path().join("audit.sock");
        let server = spawn_fake_daemon(&sock, &root, "inotify", 3);
        let client = Connector::default()
            .unix_domain_socket(&sock)
            .connect()
            .await
            .unwrap();

        let mut out = Vec::new();
        let outcome = audit_repo(&mut out, &client, &root, AuditOption::default())
            .await
            .unwrap();

        assert_eq!(outcome, AuditOutcome::Differences);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(
                "There are 1 items on the filesystem not reported by watchman:\n  unreported.txt"
            ),
            "{out}"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn bounded_crawl_limits_filesystem_and_query() {
        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        for name in [".watchmanconfig", "alpha.txt", "beta.txt", "gamma.txt"] {
            fs::write(root.join(name), name).unwrap();
        }

        let (queried_paths, report) = bounded_audit(dir.path(), &root, &root, &[], 2).await;

        assert!(report.crawl_truncated);
        assert_eq!(report.filesystem_entries, 2);
        assert_eq!(report.watchman_entries, 2);
        assert!(report.missing.is_empty(), "{report:?}");
        assert!(report.phantoms.is_empty(), "{report:?}");
        assert!(report.mismatches.is_empty(), "{report:?}");
        assert_eq!(queried_paths.len(), 2, "{queried_paths:?}");
    }

    #[tokio::test]
    async fn ignore_dirs_below_the_top_level_are_not_audited() {
        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/ignored.txt"), "x").unwrap();
        fs::write(root.join("a/kept.txt"), "x").unwrap();

        let (queried_paths, report) = bounded_audit(dir.path(), &root, &root, &["a/b"], 100).await;

        let mut queried_paths = queried_paths;
        queried_paths.sort();
        assert_eq!(queried_paths, ["a", "a/kept.txt"]);
        assert!(report.missing.is_empty(), "{report:?}");
    }

    #[tokio::test]
    async fn ignore_dirs_are_translated_for_an_audited_subdirectory() {
        let dir = tempdir();
        let root = dir.path().join("root");
        let sub = root.join("sub");
        fs::create_dir_all(sub.join("a/b")).unwrap();
        fs::create_dir_all(sub.join("gen")).unwrap();
        fs::write(sub.join("a/b/f.txt"), "x").unwrap();
        fs::write(sub.join("gen/g.txt"), "x").unwrap();
        fs::write(sub.join("kept.txt"), "x").unwrap();

        // "a/b" names /root/a/b, which is outside the audited subdirectory, so
        // /root/sub/a/b stays audited; "sub/gen" names /root/sub/gen.
        let (queried_paths, report) =
            bounded_audit(dir.path(), &root, &sub, &["a/b", "sub/gen"], 100).await;

        let mut queried_paths = queried_paths;
        queried_paths.sort();
        assert_eq!(
            queried_paths,
            ["a", "a/b", "a/b/f.txt", "kept.txt"],
            "{report:?}"
        );
        assert!(report.missing.is_empty(), "{report:?}");
    }

    #[test]
    fn matching_metadata_has_no_diffs_and_each_changed_field_is_named() {
        let dir = tempdir();
        let file = dir.path().join("f.txt");
        fs::write(&file, "four").unwrap();
        let metadata = fs::symlink_metadata(&file).unwrap();
        let reported = |changes: serde_json::Value| {
            let mut entry = json!({
                "name": "f.txt",
                "mode": u64::from(metadata.mode()),
                "size": metadata.len(),
                "mtime": metadata.mtime(),
                "oclock": "c:0:1",
                "ino": metadata.ino(),
            });
            entry.as_object_mut().unwrap().extend(
                changes
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
            serde_json::from_value::<AuditQueryResult>(entry).unwrap()
        };

        assert_eq!(
            diff_against_metadata(&reported(json!({})), &metadata),
            [] as [String; 0]
        );
        for (field, wrong) in [
            ("mode", json!(1)),
            ("size", json!(99)),
            ("mtime", json!(1)),
            ("ino", json!(u64::MAX)),
        ] {
            let diffs = diff_against_metadata(&reported(json!({ field: wrong })), &metadata);
            assert_eq!(diffs.len(), 1, "{field}: {diffs:?}");
            assert!(diffs[0].contains(field), "{diffs:?}");
        }
    }

    /// Runs a bounded audit of `root` against a daemon that answers the query
    /// with exactly the existing paths it names and whose config has
    /// `ignore_dirs`. `audited` is `root` or a directory below it. Returns the paths the query named.
    async fn bounded_audit(
        dir: &Path,
        root: &Path,
        audited: &Path,
        ignore_dirs: &[&str],
        crawl_limit: usize,
    ) -> (Vec<String>, AuditSanityCheckReport) {
        let sock = dir.join("audit.sock");
        let queried_paths = Arc::new(Mutex::new(Vec::new()));
        let server = spawn_bounded_server(&sock, root, audited, ignore_dirs, queried_paths.clone());

        let client = Connector::default()
            .unix_domain_socket(&sock)
            .connect()
            .await
            .unwrap();
        let prepared = prepare_audit_repo(&client, audited).await.unwrap();
        let report = run_audit_sanity_check(
            &client,
            &prepared,
            &AuditOption::default(),
            Some(crawl_limit),
        )
        .await
        .unwrap();
        server.join().unwrap();

        let queried_paths = queried_paths.lock().unwrap().clone();
        (queried_paths, report)
    }

    fn spawn_bounded_server(
        sock: &Path,
        root: &Path,
        audited: &Path,
        ignore_dirs: &[&str],
        queried_paths: Arc<Mutex<Vec<String>>>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock).unwrap();
        let root = root.to_path_buf();
        let audited = audited.to_path_buf();
        let ignore_dirs = ignore_dirs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for _ in 0..3 {
                let mut buf = vec![0; 64 * 1024];
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                let response = match request_command(&buf).as_str() {
                    "watch-project" => {
                        let mut response = json!({
                            "version": "<version>",
                            "watch": root,
                            "watcher": "inotify",
                        });
                        let relative = audited.strip_prefix(&root).unwrap();
                        if !relative.as_os_str().is_empty() {
                            response["relative_path"] = json!(relative);
                        }
                        response
                    }
                    "get-config" => json!({
                        "version": "<version>",
                        "config": {"ignore_dirs": ignore_dirs},
                    }),
                    "query" => {
                        let (_, request) = decode_request(&buf).unwrap();
                        let mut paths = named_paths(&request[2]["expression"]);
                        paths.retain(|name| audited.join(name).exists());
                        *queried_paths.lock().unwrap() = paths.clone();
                        json!({
                            "version": "<version>",
                            "is_fresh_instance": true,
                            "clock": "c:0:1",
                            "files": paths
                                .into_iter()
                                .map(|name| query_file_entry(&audited, &name))
                                .collect::<Vec<_>>(),
                        })
                    }
                    other => panic!("unexpected request: {other}"),
                };
                write_envelope(&mut stream, &response);
            }
        })
    }

    /// The names in the `name` terms of a query expression.
    fn named_paths(expression: &serde_json::Value) -> Vec<String> {
        let Some(terms) = expression.as_array() else {
            return Vec::new();
        };
        if terms.first().and_then(|term| term.as_str()) == Some("name") {
            return terms[1]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(ToOwned::to_owned))
                .collect();
        }
        terms.iter().flat_map(named_paths).collect()
    }
}
