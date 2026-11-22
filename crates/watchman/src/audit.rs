/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::ErrorKind;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::config::VCS_DIRS;
use crate::prelude::*;
use crate::{Client, Connector, Endpoint, ResolvedRoot};
use ahash::AHashMap;
use clap::Args;
use jwalk::WalkDir;
use serde::Deserialize;

const DEFAULT_SYNC_TIMEOUT_SECS: u64 = 120;

/// The `--socket` and `--watchman-cli-path` flags shared by the audit,
/// diagnostic and legacy rage commands.
#[derive(Args, Debug)]
pub struct ConnectorArgs {
    #[arg(long = "socket")]
    pub(crate) socket: Option<PathBuf>,

    #[arg(long = "watchman-cli-path")]
    pub(crate) watchman_cli_path: Option<PathBuf>,
}

impl ConnectorArgs {
    pub(crate) fn connector(&self) -> Connector {
        let mut connector = if let Some(socket) = self.socket.as_deref() {
            Connector::default().endpoint(Endpoint::from_path(socket))
        } else {
            Connector::new()
        };
        if let Some(path) = self.watchman_cli_path.as_deref() {
            connector = connector.watchman_cli_path(path);
        }
        connector
    }
}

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

fn is_cookie<T: AsRef<Path>>(name: T) -> bool {
    name.as_ref()
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with(crate::cookie_sync::COOKIE_NAME_PREFIX))
}

#[cfg(windows)]
/// Windows epoch starts at 1601-01-01 00:00:00 UTC. This function converts
/// Windows epoch time to Unix epoch time. 0x019D_B1DE_D53E_8000 is Windows epoch
/// for 1970-01-01 00:00:00 UTC.
fn from_windows_epoch(epoch: i64) -> i64 {
    (epoch - 0x019D_B1DE_D53E_8000) / 10_000_000
}

#[derive(Debug)]
pub struct AuditOption {
    pub settle_period_ms: Option<u64>,
    pub settle_timeout_ms: Option<u64>,
    pub sync_timeout_secs: u64,
    pub crawl_limit: Option<usize>,
    pub silent: bool,
}

impl Default for AuditOption {
    fn default() -> Self {
        AuditOption {
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: DEFAULT_SYNC_TIMEOUT_SECS,
            crawl_limit: None,
            silent: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedAuditRepo {
    resolved: Arc<ResolvedRoot>,
    ignore_dirs: Vec<PathBuf>,
}

impl PreparedAuditRepo {
    pub(crate) fn resolved(&self) -> &ResolvedRoot {
        self.resolved.as_ref()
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
    pub(crate) crawl_limit: Option<usize>,
    pub(crate) crawl_truncated: bool,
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
    entries: AHashMap<PathBuf, std::fs::Metadata>,
    duration: Duration,
    truncated: bool,
}

pub(crate) async fn prepare_audit_repo(
    client: &Client,
    repo: &Path,
) -> anyhow::Result<PreparedAuditRepo> {
    let resolved = Arc::new(
        client
            .resolve_root(CanonicalPath::canonicalize(repo)?)
            .await?,
    );

    let config = client.get_config(&resolved).await?;
    let mut ignore_dirs = config.ignore_dirs.unwrap_or_default().clone();
    ignore_dirs.extend(VCS_DIRS.map(PathBuf::from));

    Ok(PreparedAuditRepo {
        resolved,
        ignore_dirs,
    })
}

pub(crate) async fn run_audit_sanity_check(
    client: &Client,
    prepared: &PreparedAuditRepo,
    option: &AuditOption,
) -> anyhow::Result<AuditSanityCheckReport> {
    let crawl_root = prepared.resolved().path();
    let ignore_dirs = prepared.ignore_dirs.clone();
    let (crawl_limit, silent) = (option.crawl_limit, option.silent);
    let crawled_filesystem_state = tokio::task::spawn_blocking(move || {
        crawl_filesystem_state(&crawl_root, &ignore_dirs, crawl_limit, silent)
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
                    option.crawl_limit.is_some(),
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
    let crawl_duration = crawled_filesystem_state.duration;
    let crawl_truncated = crawled_filesystem_state.truncated;
    let diff_start = Instant::now();

    let watchman_files = result
        .files
        .ok_or_else(|| anyhow::anyhow!("No files set in result"))?;

    let watchman_entries = watchman_files
        .iter()
        .filter(|file| !is_cookie(&*file.name))
        .count();
    let filesystem_entries = filesystem_state
        .keys()
        .filter(|path| !is_cookie(path))
        .count();

    let mut phantoms = vec![];
    let mut missing = vec![];
    let mut mismatches = vec![];

    let mut watchman_state: AHashMap<&Path, &AuditQueryResult> =
        AHashMap::with_capacity(watchman_files.len());
    for watchman_file in &watchman_files {
        let filename = &*watchman_file.name;
        if is_cookie(filename) {
            continue;
        }
        watchman_state.insert(filename, watchman_file);

        let Some(metadata) = filesystem_state.get(filename) else {
            phantoms.push(filename.clone());
            continue;
        };

        let diffs = diff_against_metadata(watchman_file, metadata);
        if !diffs.is_empty() {
            mismatches.push(AuditEntryMismatch {
                path: filename.clone(),
                diffs,
                oclock: format!("{:?}", *watchman_file.oclock),
            });
        }
    }

    for path in filesystem_state.keys() {
        if is_cookie(path) {
            continue;
        }
        if !watchman_state.contains_key(&path.as_path()) {
            missing.push(path.clone());
        }
    }

    phantoms.sort();
    missing.sort();
    mismatches.sort_by(|left, right| left.path.cmp(&right.path));

    Ok(AuditSanityCheckReport {
        crawl_duration,
        crawl_limit: option.crawl_limit,
        crawl_truncated,
        query_duration,
        diff_duration: diff_start.elapsed(),
        is_fresh_instance: result.is_fresh_instance,
        clock: format!("{:?}", result.clock),
        version: result.version,
        filesystem_entries,
        watchman_entries,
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

    #[cfg(unix)]
    {
        if *watchman_file.mode != u64::from(metadata.permissions().mode()) {
            diffs.push(format!(
                "watchman mode is {} vs. fs {}",
                *watchman_file.mode,
                metadata.permissions().mode()
            ));
        }

        if metadata.is_file() && *watchman_file.size != metadata.size() {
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
    }

    #[cfg(windows)]
    {
        // TODO: Add permission bit check for Windows.

        if metadata.is_file() && *watchman_file.size != metadata.file_size() {
            diffs.push(format!(
                "watchman size is {} vs. fs {}",
                *watchman_file.size,
                metadata.len()
            ));
        }

        if metadata.is_file() {
            if let Ok(last_write_time) = metadata.last_write_time().try_into() {
                let last_write_time = from_windows_epoch(last_write_time);
                if *watchman_file.mtime != last_write_time {
                    diffs.push(format!(
                        "watchman mtime is {} vs. fs {}",
                        *watchman_file.mtime, last_write_time,
                    ));
                }
            }
        }
    }

    diffs
}

#[expect(
    clippy::print_stderr,
    reason = "audit reports traversal errors on stderr"
)]
fn crawl_filesystem_state(
    resolved_path: &Path,
    ignore_dirs: &[PathBuf],
    crawl_limit: Option<usize>,
    silent: bool,
) -> CrawledFilesystemState {
    let mut filesystem_state: AHashMap<PathBuf, std::fs::Metadata> = AHashMap::new();
    let mut truncated = false;
    let start_crawl = Instant::now();

    let ignore_dirs = ignore_dirs.to_vec();
    let walk_root = resolved_path.to_path_buf();
    let walk_dir = WalkDir::new(resolved_path)
        .skip_hidden(false)
        .process_read_dir(move |_depth, path, _read_dir_state, children| {
            let Ok(from_root) = path.strip_prefix(&walk_root) else {
                return;
            };

            if from_root == Path::new("") {
                children.retain(|child| match child {
                    Ok(child) => ignore_dirs.iter().all(|i| i.as_os_str() != child.file_name),
                    Err(_) => true,
                });
            }
        });

    for entry in walk_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                if !silent {
                    eprintln!("error while traversing directory: {err}");
                }
                continue;
            }
        };

        let entry_path = entry.path();
        let relpath = match entry_path.strip_prefix(resolved_path) {
            Ok(relpath) => relpath,
            Err(err) => {
                if !silent {
                    eprintln!(
                        "unable to form relative path from {} to {}: {}",
                        resolved_path.display(),
                        entry_path.display(),
                        err
                    );
                }
                continue;
            }
        };

        if relpath.as_os_str().is_empty() {
            continue;
        }

        if crawl_limit.is_some_and(|limit| filesystem_state.len() >= limit) {
            truncated = true;
            break;
        }

        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                if err
                    .io_error()
                    .is_none_or(|e| e.kind() != ErrorKind::NotFound)
                    && !silent
                {
                    eprintln!(
                        "error fetching metadata for {}: {}",
                        entry_path.display(),
                        err
                    );
                }
                continue;
            }
        };
        filesystem_state.insert(relpath.to_path_buf(), metadata);
    }

    CrawledFilesystemState {
        entries: filesystem_state,
        duration: start_crawl.elapsed(),
        truncated,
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
    /// The Watchman query failed, including by timing out. It has its own exit
    /// status so audit logging can tell it apart from a genuine difference.
    QueryFailed,
}

impl AuditOutcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::Differences => 1,
            Self::QueryFailed => 2,
        }
    }
}

#[expect(clippy::print_stderr, reason = "audit reports crawl timing on stderr")]
pub async fn audit_repo(
    out: &mut (dyn Write + Send + Sync),
    client: &Client,
    repo: &Path,
    option: AuditOption,
) -> anyhow::Result<AuditOutcome> {
    let prepared = prepare_audit_repo(client, repo).await?;
    let resolved = prepared.resolved();

    if resolved.watcher() == "eden" {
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
    let report = match run_audit_sanity_check(client, &prepared, &option).await {
        Ok(report) => report,
        Err(err) => {
            writeln!(out, "Error during Watchman query: {err}")?;
            return Ok(AuditOutcome::QueryFailed);
        }
    };

    writeln!(
        out,
        "Queried Watchman in {:?} (is_fresh_instance = {}, clock = {}, version = {})",
        report.query_duration, report.is_fresh_instance, report.clock, report.version
    )?;
    if !option.silent {
        eprintln!("Crawled filesystem in {:?}", report.crawl_duration);
    }
    if let Some(limit) = report.crawl_limit {
        writeln!(
            out,
            "Filesystem crawl was bounded to {} entries{}",
            limit,
            if report.crawl_truncated {
                " and reached the limit"
            } else {
                ""
            }
        )?;
    }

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
            crawl_limit: None,
            silent: false,
        }
    }

    pub async fn run(&self) -> anyhow::Result<AuditOutcome> {
        let client = self.connector_args.connector().connect().await?;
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
    use std::sync::Mutex;
    use std::thread;

    use crate::test_support::{
        EnvVarGuard, FakeDebugStatus, env_lock, query_file_entry, request_command,
        spawn_fake_daemon, tempdir, write_envelope, write_fake_watchman_cli,
    };

    /// A root holding exactly the files the fake daemon reports.
    fn audited_root(parent: &Path) -> PathBuf {
        let root = parent.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();
        root
    }

    fn audit_cmd(root: PathBuf, socket: Option<PathBuf>, cli: Option<PathBuf>) -> AuditCmd {
        AuditCmd {
            path: root,
            connector_args: ConnectorArgs {
                socket,
                watchman_cli_path: cli,
            },
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: DEFAULT_SYNC_TIMEOUT_SECS,
        }
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn audit_run_discovers_the_socket_through_the_cli() {
        let _lock = env_lock();
        let dir = tempdir();
        let root = audited_root(dir.path());
        let sock = dir.path().join("audit.sock");
        let server = spawn_fake_daemon(&sock, &root, "inotify", 3);
        let (cli, _args_log) =
            write_fake_watchman_cli(dir.path(), &sock, &FakeDebugStatus::default());
        let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");

        let outcome = audit_cmd(root, None, Some(cli)).run().await.unwrap();

        assert_eq!(outcome, AuditOutcome::Clean);
        server.join().unwrap();
    }

    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn audit_run_explicit_socket_overrides_watchman_sock() {
        let _lock = env_lock();
        let dir = tempdir();
        let root = audited_root(dir.path());
        let sock = dir.path().join("audit.sock");
        let server = spawn_fake_daemon(&sock, &root, "inotify", 3);
        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", dir.path().join("bogus.sock"));

        let outcome = audit_cmd(root, Some(sock), None).run().await.unwrap();

        assert_eq!(outcome, AuditOutcome::Clean);
        server.join().unwrap();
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
        let outcome = audit_repo(
            &mut out,
            &client,
            &root,
            AuditOption {
                silent: true,
                ..Default::default()
            },
        )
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
    async fn run_audit_sanity_check_bounded_crawl_limits_filesystem_and_query() {
        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        for name in [".watchmanconfig", "alpha.txt", "beta.txt", "gamma.txt"] {
            fs::write(root.join(name), name).unwrap();
        }

        let sock = dir.path().join("audit.sock");
        let queried_paths = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let server = spawn_bounded_server(&sock, &root, queried_paths.clone());

        let client = Connector::default()
            .unix_domain_socket(&sock)
            .connect()
            .await
            .unwrap();
        let prepared = prepare_audit_repo(&client, &root).await.unwrap();
        let report = run_audit_sanity_check(
            &client,
            &prepared,
            &AuditOption {
                crawl_limit: Some(2),
                silent: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(report.crawl_limit, Some(2));
        assert!(report.crawl_truncated);
        assert_eq!(report.filesystem_entries, 2);
        assert_eq!(report.watchman_entries, 2);
        assert!(report.missing.is_empty(), "{report:?}");
        assert!(report.phantoms.is_empty(), "{report:?}");
        assert!(report.mismatches.is_empty(), "{report:?}");

        let queried_paths = queried_paths.lock().unwrap();
        assert_eq!(queried_paths.len(), 1, "{queried_paths:?}");
        assert_eq!(queried_paths[0].len(), 2, "{queried_paths:?}");

        server.join().unwrap();
    }

    /// Serves the watch/config/query requests of a bounded audit, answering the
    /// query with exactly the paths it names and recording them.
    fn spawn_bounded_server(
        sock: &Path,
        root: &Path,
        queried_paths: Arc<Mutex<Vec<Vec<String>>>>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock).unwrap();
        let root = root.to_path_buf();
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
                    "watch-project" => serde_json::json!({
                        "version": "<version>",
                        "watch": root,
                        "watcher": "inotify",
                    }),
                    "get-config" => serde_json::json!({
                        "version": "<version>",
                        "config": {},
                    }),
                    "query" => {
                        let request: Vec<serde_bser::value::Value> =
                            serde_bser::from_slice(&buf).unwrap();
                        let mut paths = extract_bounded_query_paths(
                            request.get(2).expect("query should include params"),
                        );
                        paths.retain(|name| root.join(name).exists());
                        queried_paths.lock().unwrap().push(paths.clone());
                        serde_json::json!({
                            "version": "<version>",
                            "is_fresh_instance": true,
                            "clock": "c:0:1",
                            "files": paths
                                .into_iter()
                                .map(|name| query_file_entry(&root, &name))
                                .collect::<Vec<_>>(),
                        })
                    }
                    other => panic!("unexpected request: {other}"),
                };
                write_envelope(&mut stream, &response);
            }
        })
    }

    fn extract_bounded_query_paths(value: &serde_bser::value::Value) -> Vec<String> {
        match value {
            serde_bser::value::Value::Array(values)
                if matches!(
                    values.first(),
                    Some(serde_bser::value::Value::Utf8String(kind)) if kind == "name"
                ) || matches!(
                    values.first(),
                    Some(serde_bser::value::Value::ByteString(kind)) if kind.as_ref() == b"name"
                ) =>
            {
                match (values.get(1), values.get(2)) {
                    (
                        Some(serde_bser::value::Value::Array(paths)),
                        Some(serde_bser::value::Value::Utf8String(scope)),
                    ) if scope == "wholename" => {
                        paths.iter().filter_map(bser_value_to_string).collect()
                    }
                    (
                        Some(serde_bser::value::Value::Array(paths)),
                        Some(serde_bser::value::Value::ByteString(scope)),
                    ) if scope.as_ref() == b"wholename" => {
                        paths.iter().filter_map(bser_value_to_string).collect()
                    }
                    _ => Vec::new(),
                }
            }
            serde_bser::value::Value::Array(values) => values
                .iter()
                .flat_map(extract_bounded_query_paths)
                .collect(),
            serde_bser::value::Value::Object(values) => values
                .get("expression")
                .map_or_default(extract_bounded_query_paths),
            _ => Vec::new(),
        }
    }

    fn bser_value_to_string(value: &serde_bser::value::Value) -> Option<String> {
        match value {
            serde_bser::value::Value::Utf8String(value) => Some(value.clone()),
            serde_bser::value::Value::ByteString(value) => std::str::from_utf8(value.as_ref())
                .ok()
                .map(ToOwned::to_owned),
            _ => None,
        }
    }
}
