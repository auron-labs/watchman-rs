/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use clap::Args;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Context;
use regex::{Captures, Regex};
use serde_json::Value;

use crate::audit::{AuditOption, ConnectorArgs, prepare_audit_repo, run_audit_sanity_check};
use crate::watcher::{EDEN, WatcherNameStatus, classify_watcher_name};
use crate::{Client, Connector, Endpoint};

const DIAG_SANITY_CRAWL_LIMIT: usize = 256;

fn endpoint_kind(endpoint: &Endpoint) -> &'static str {
    match endpoint {
        #[cfg(unix)]
        Endpoint::UnixSocket(_) => "unix socket",
        #[cfg(windows)]
        Endpoint::NamedPipe(_) => "named pipe",
    }
}

/// Runs the `watchman` CLI (`watchman_cli_path`, else the one on `PATH`)
/// against `socket` and returns its trimmed stdout. A failing probe reports only
/// its exit status, because its output may contain data the report withholds.
async fn run_watchman_cli<S: AsRef<OsStr>>(
    watchman_cli_path: Option<&Path>,
    socket: &Path,
    args: &[S],
) -> anyhow::Result<String> {
    let watchman_path = watchman_cli_path.unwrap_or_else(|| Path::new("watchman"));

    let mut cmd = tokio::process::Command::new(watchman_path);
    cmd.args(args);
    cmd.env("WATCHMAN_SOCK", socket);

    #[cfg(windows)]
    cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .context("failed to execute Watchman diagnostic probe")?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }

    anyhow::bail!(
        "Watchman diagnostic probe failed with status {:?}",
        output.status.code()
    )
}

#[derive(Args, Debug)]
pub struct DiagCmd {
    #[command(flatten)]
    connector_args: ConnectorArgs,
}

struct DiagReport<'a, W> {
    out: &'a mut W,
    progress: Option<&'a mut dyn Write>,
    connector: Connector,
    watchman_cli_path: Option<PathBuf>,
}

impl DiagCmd {
    pub async fn run(&self) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let progress = (!std::io::stdout().is_terminal()).then_some(&mut stderr as &mut dyn Write);
        self.run_to_with_progress(&mut stdout, progress).await
    }

    #[cfg(test)]
    pub(crate) fn socket_override(&self) -> Option<&Path> {
        self.connector_args.socket.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn watchman_cli_path_override(&self) -> Option<&Path> {
        self.connector_args.watchman_cli_path.as_deref()
    }

    #[cfg(all(test, unix))]
    async fn run_to<W: Write>(&self, out: &mut W) -> anyhow::Result<()> {
        self.run_to_with_progress(out, None).await
    }

    async fn run_to_with_progress<'a, W: Write>(
        &self,
        out: &'a mut W,
        progress: Option<&'a mut dyn Write>,
    ) -> anyhow::Result<()> {
        let mut report = DiagReport {
            out,
            progress,
            connector: self.connector_args.connector(),
            watchman_cli_path: self.connector_args.watchman_cli_path.clone(),
        };
        report.run().await
    }
}

impl<W: Write> DiagReport<'_, W> {
    async fn run(&mut self) -> anyhow::Result<()> {
        writeln!(self.out, "watchman diag report")?;
        writeln!(self.out)?;

        self.progress("discovery")?;
        let endpoint = match self.connector.resolve_endpoint().await {
            Ok(endpoint) => {
                self.write_section("discovery", Ok(discovery_section(&endpoint)))?;
                Some(endpoint)
            }
            Err(err) => {
                self.write_section("discovery", Err(err.into()))?;
                None
            }
        };

        self.progress("system")?;
        self.write_section("system", Ok(system_section()))?;

        self.progress("environment")?;
        self.write_section("environment", Ok(watchman_env_section()))?;

        self.progress("state-log")?;
        self.write_section(
            "state-log",
            state_log_section(endpoint.as_ref().map(Endpoint::path)),
        )?;

        if let Some(endpoint) = endpoint {
            let socket = &endpoint.path();
            self.progress("debug-status")?;
            self.write_section(
                "debug-status",
                self.run_cli_probe(socket, &["--pretty", "debug-status"])
                    .await,
            )?;

            match Connector::default()
                .endpoint(endpoint.clone())
                .connect()
                .await
            {
                Ok(client) => {
                    self.progress("version")?;
                    self.write_section("version", self.version_section(&client).await)?;

                    self.progress("watch-list")?;
                    let watches = client.watch_list().await;
                    self.write_section("watch-list", watch_list_section(&watches))?;
                    if let Ok(watches) = watches {
                        for (index, root) in watches.roots.iter().enumerate() {
                            let title = format!("watch {}", index + 1);
                            self.progress(&title)?;
                            self.write_section(&title, self.watch_section(&client, root).await)?;
                        }
                    }
                }
                Err(err) => {
                    self.write_section("connect", Err(err.into()))?;
                }
            }
        }

        Ok(())
    }

    fn progress(&mut self, marker: &str) -> anyhow::Result<()> {
        if let Some(progress) = self.progress.as_deref_mut() {
            writeln!(progress, "[watchman diag] {marker}")?;
            progress.flush()?;
        }
        Ok(())
    }

    fn write_section(&mut self, title: &str, result: anyhow::Result<String>) -> anyhow::Result<()> {
        writeln!(self.out, "## {title}")?;
        match result {
            Ok(body) if body.trim().is_empty() => writeln!(self.out, "(empty)")?,
            Ok(body) => writeln!(self.out, "{body}")?,
            Err(err) => writeln!(self.out, "status: failed\n{}", redact_error(&err))?,
        }
        writeln!(self.out)?;
        Ok(())
    }

    async fn version_section(&self, client: &Client) -> anyhow::Result<String> {
        let version = client.version().await?;
        let mut body = format!(
            "status: ok\nversion: {}",
            redact_diagnostic_text(&version.version)
        );
        if let Some(buildinfo) = version.buildinfo {
            write!(
                &mut body,
                "\nbuildinfo: {}",
                redact_diagnostic_text(&buildinfo)
            )?;
        }
        Ok(body)
    }

    async fn watch_section(&self, client: &Client, root: &Path) -> anyhow::Result<String> {
        let prepared = prepare_audit_repo(client, root).await?;
        let resolved = prepared.resolved();
        let project_root = resolved.project_root();
        let is_eden = resolved.watcher() == EDEN;
        let watcher_name = redact_diagnostic_text(resolved.watcher());

        let mut body = String::from("status: ok");
        write!(&mut body, "\nwatcher: {watcher_name}")?;

        for probe in WATCH_PROBES {
            if is_eden && probe.skip_on_eden {
                write!(&mut body, "\n{}: skipped", probe.label)?;
                write!(
                    &mut body,
                    "\n{} reason: EdenFS root; cache sampling is intentionally omitted",
                    probe.label
                )?;
                continue;
            }
            let request = [
                serde_json::json!(probe.command),
                serde_json::json!(project_root),
            ];
            let response = client
                .generic_request::<_, Value>(&request[..])
                .await
                .map_err(anyhow::Error::from);
            append_watch_probe(&mut body, &probe, response)?;
        }

        match classify_watcher_name(resolved.watcher()) {
            WatcherNameStatus::Supported => {
                let report = run_audit_sanity_check(
                    client,
                    &prepared,
                    &AuditOption {
                        crawl_limit: Some(DIAG_SANITY_CRAWL_LIMIT),
                        silent: true,
                        ..Default::default()
                    },
                )
                .await?;
                body.push_str("\nsanity check: ok");
                write!(
                    &mut body,
                    "\nsanity mode: bounded crawl (max {} entries)",
                    report.crawl_limit.unwrap_or(DIAG_SANITY_CRAWL_LIMIT)
                )?;
                write!(
                    &mut body,
                    "\nfilesystem crawl: {} entries in {:?}",
                    report.filesystem_entries, report.crawl_duration
                )?;
                write!(
                    &mut body,
                    "\nfilesystem crawl truncated: {}",
                    if report.crawl_truncated { "yes" } else { "no" }
                )?;
                write!(
                    &mut body,
                    "\nwatchman query: {} entries in {:?}",
                    report.watchman_entries, report.query_duration
                )?;
                write!(
                    &mut body,
                    "\nquery metadata: fresh_instance={} clock={} version={}",
                    report.is_fresh_instance,
                    redact_diagnostic_text(&report.clock),
                    redact_diagnostic_text(&report.version)
                )?;
                write!(&mut body, "\ndiff duration: {:?}", report.diff_duration)?;
                write!(
                    &mut body,
                    "\nmismatch summary: missing={} phantom={} mismatched={}",
                    report.missing.len(),
                    report.phantoms.len(),
                    report.mismatches.len()
                )?;
                if report.missing.is_empty()
                    && report.phantoms.is_empty()
                    && report.mismatches.is_empty()
                {
                    body.push_str("\nsanity result: no mismatches detected");
                } else {
                    write!(
                        &mut body,
                        "\nmissing entries: {}\nphantom entries: {}\nmetadata mismatches: {}",
                        report.missing.len(),
                        report.phantoms.len(),
                        report.mismatches.len()
                    )?;
                }
            }
            WatcherNameStatus::KnownButUnimplemented if is_eden => {
                body.push_str("\nsanity check: skipped");
                body.push_str("\nreason: EdenFS root; filesystem/query diff would be noisy and is intentionally omitted");
            }
            WatcherNameStatus::PlatformIncompatible => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{watcher_name}` is not supported on this platform by this binary"
                )?;
            }
            WatcherNameStatus::KnownButUnimplemented => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{watcher_name}` is known but not implemented in this binary"
                )?;
            }
            WatcherNameStatus::Unknown => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{watcher_name}` is unknown to this binary"
                )?;
            }
        }

        Ok(body)
    }

    async fn run_cli_probe(&self, socket: &Path, args: &[&str]) -> anyhow::Result<String> {
        let stdout = run_watchman_cli(self.watchman_cli_path.as_deref(), socket, args).await?;
        let details = summarize_probe_output(&stdout);
        if details.is_empty() {
            Ok(String::from("status: ok"))
        } else {
            Ok(format!("status: ok\n{details}"))
        }
    }
}

fn discovery_section(endpoint: &Endpoint) -> String {
    format!(
        "status: ok\nendpoint: {} (path withheld)\ncli version: {}\ncli buildinfo: {}",
        endpoint_kind(endpoint),
        crate::PACKAGE_VERSION,
        redact_diagnostic_text(crate::BUILDINFO),
    )
}

fn system_section() -> String {
    format!(
        "status: ok\nplatform: {}\narch: {}\npackage version: {}\nbuildinfo: {}\nprocess id: {}{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        crate::PACKAGE_VERSION,
        redact_diagnostic_text(crate::BUILDINFO),
        std::process::id(),
        process_identity(),
    )
}

fn watch_list_section(
    watches: &Result<crate::pdu::WatchListResponse, crate::Error>,
) -> anyhow::Result<String> {
    let watches = match watches {
        Ok(watches) => watches,
        Err(err) => return Err(anyhow::anyhow!(err.to_string())),
    };
    let mut body = String::from("status: ok");
    if watches.roots.is_empty() {
        body.push_str("\nroots: (none)");
        return Ok(body);
    }

    write!(&mut body, "\nroots: {}", watches.roots.len())?;
    Ok(body)
}

fn watchman_env_section() -> String {
    let vars = std::env::vars()
        .filter(|(key, _)| key.starts_with("WATCHMAN_"))
        .map(|(key, _)| key)
        .collect::<BTreeSet<_>>();

    if vars.is_empty() {
        return String::from("status: ok\nvariables: (none)");
    }

    let mut body = format!("status: ok\nvariables set: {}\nvariable names:", vars.len());
    for key in vars {
        let _ = write!(&mut body, "\n- {key} (value withheld)");
    }
    body
}

fn state_log_section(socket: Option<&Path>) -> anyhow::Result<String> {
    let mut body = String::from("status: ok");
    let mut roots_checked = 0;
    let mut state_dirs_found = 0;

    for root in state_log_runtime_roots(socket) {
        if !root.exists() {
            continue;
        }
        roots_checked += 1;

        let state_dirs = match state_log_probe_dirs(&root, socket) {
            Ok(state_dirs) => state_dirs,
            Err(err) => {
                write!(
                    &mut body,
                    "\nstate directory probe: failed\nerror: {}",
                    redact_diagnostic_text(&err.to_string())
                )?;
                continue;
            }
        };

        for state_dir in state_dirs {
            state_dirs_found += 1;
            append_state_log_probe(&mut body, &state_dir)?;
        }
    }

    write!(
        &mut body,
        "\nruntime roots checked: {roots_checked}\nstate directories found: {state_dirs_found}"
    )?;

    Ok(body)
}

/// What the report keeps from a successful watch probe.
enum ProbeSummary {
    /// Only that the probe succeeded.
    Succeeded,
    /// The length of the array in `field`, reported as `line`.
    ArrayLength {
        field: &'static str,
        line: &'static str,
    },
    /// Cache counters, reported as `<label> <counter>`.
    CacheStats,
}

struct WatchProbe {
    label: &'static str,
    command: &'static str,
    summary: ProbeSummary,
    /// EdenFS roots are not sampled: the cache counters are not meaningful there.
    skip_on_eden: bool,
}

const WATCH_PROBES: [WatchProbe; 5] = [
    WatchProbe {
        label: "get-config",
        command: "get-config",
        summary: ProbeSummary::Succeeded,
        skip_on_eden: false,
    },
    WatchProbe {
        label: "subscriptions",
        command: "debug-get-subscriptions",
        summary: ProbeSummary::ArrayLength {
            field: "subscriptions",
            line: "subscriptions count",
        },
        skip_on_eden: false,
    },
    WatchProbe {
        label: "asserted states",
        command: "debug-get-asserted-states",
        summary: ProbeSummary::ArrayLength {
            field: "states",
            line: "asserted states count",
        },
        skip_on_eden: false,
    },
    WatchProbe {
        label: "content-hash cache stats",
        command: "debug-contenthash",
        summary: ProbeSummary::CacheStats,
        skip_on_eden: true,
    },
    WatchProbe {
        label: "symlink-target cache stats",
        command: "debug-symlink-target-cache",
        summary: ProbeSummary::CacheStats,
        skip_on_eden: true,
    },
];

/// Appends a probe's outcome. A response is never echoed beyond the summary,
/// since it can hold configuration values the report withholds.
fn append_watch_probe(
    body: &mut String,
    probe: &WatchProbe,
    response: anyhow::Result<Value>,
) -> anyhow::Result<()> {
    let label = probe.label;
    let value = match response {
        Ok(value) => value,
        Err(err) => {
            write!(body, "\n{label}: failed")?;
            write!(body, "\n{label} error: {}", redact_error(&err))?;
            return Ok(());
        }
    };
    write!(body, "\n{label}: ok")?;
    match &probe.summary {
        ProbeSummary::Succeeded => {}
        ProbeSummary::ArrayLength { field, line } => {
            if let Some(items) = value.get(*field).and_then(Value::as_array) {
                write!(body, "\n{line}: {}", items.len())?;
            }
        }
        ProbeSummary::CacheStats => {
            for field in ["items", "maxItems", "hits", "misses", "evictions"] {
                if let Some(counter) = value.get(field).and_then(Value::as_u64) {
                    write!(body, "\n{label} {field}: {counter}")?;
                }
            }
        }
    }
    Ok(())
}

/// The real and effective user and group ids, which the report does not treat as sensitive.
#[cfg(unix)]
fn process_identity() -> String {
    format!(
        "\nreal uid: {}\neffective uid: {}\nreal gid: {}\neffective gid: {}",
        nix::unistd::getuid(),
        nix::unistd::geteuid(),
        nix::unistd::getgid(),
        nix::unistd::getegid(),
    )
}

#[cfg(not(unix))]
fn process_identity() -> String {
    String::new()
}

fn state_log_runtime_roots(socket: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !roots.iter().any(|existing| existing == &path) {
            roots.push(path);
        }
    };

    if let Some(parent) = socket.and_then(Path::parent) {
        push_unique(parent.to_path_buf());
    }

    #[cfg(unix)]
    {
        push_unique(PathBuf::from("/var/facebook/watchman"));
        push_unique(PathBuf::from("/opt/facebook/var/run/watchman"));
        push_unique(PathBuf::from("/opt/facebook/watchman/var/run/watchman"));

        push_unique(crate::daemon::runtime_dir());
        push_unique(crate::daemon::temp_runtime_dir());
    }

    #[cfg(windows)]
    {
        if let Some(path) = std::env::var_os("TEMP") {
            push_unique(PathBuf::from(path));
        }
        if let Some(path) = std::env::var_os("TMP") {
            push_unique(PathBuf::from(path));
        }
        if let Some(path) = std::env::var_os("LOCALAPPDATA") {
            push_unique(PathBuf::from(path).join("watchman"));
        }
        // There is no per-user euid to name a conventional temp runtime dir
        // on Windows, so probe any watchman-* directory there instead — the
        // same convention unix watches via `watchman-{euid}`.
        if let Ok(entries) = fs::read_dir(std::env::temp_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && is_watchman_runtime_dir(&path) {
                    push_unique(path);
                }
            }
        }
    }

    roots
}

fn state_log_probe_dirs(root: &Path, socket: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    if let Some(state_dir) = socket_state_dir_for_root(socket, root) {
        return Ok(vec![state_dir]);
    }

    if socket.is_some() {
        return Ok(Vec::new());
    }

    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !dirs.iter().any(|existing| existing == &path) {
            dirs.push(path);
        }
    };

    if is_watchman_runtime_dir(root) {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().ends_with("-state") {
                push_unique(entry.path());
            }
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn socket_state_dir_for_root(socket: Option<&Path>, root: &Path) -> Option<PathBuf> {
    let socket = socket?;
    (socket.parent()? == root).then(|| {
        let stem = socket
            .file_stem()
            .unwrap_or(socket.as_os_str())
            .to_string_lossy();
        root.join(format!("{stem}-state"))
    })
}

fn is_watchman_runtime_dir(root: &Path) -> bool {
    root.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name == "watchman" || name.starts_with("watchman-")
        })
}

fn append_state_log_probe(body: &mut String, state_dir: &Path) -> anyhow::Result<()> {
    body.push_str("\nstate directory: found");
    append_file_status(body, "state", &state_dir.join("state"))?;
    append_file_status(body, "log", &state_dir.join("log"))?;
    Ok(())
}

fn append_file_status(body: &mut String, label: &str, path: &Path) -> anyhow::Result<()> {
    let status = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => "present",
        Err(err) if err.kind() == io::ErrorKind::NotFound => "absent",
        _ => "unavailable",
    };
    write!(body, "\n{label}: {status}")?;
    Ok(())
}

fn summarize_probe_output(output: &str) -> String {
    let mut details = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line
            .chars()
            .any(|character| matches!(character, '{' | '}' | '[' | ']' | '"'))
        {
            continue;
        }
        let Some((key, _)) = line.split_once([':', '=']) else {
            continue;
        };
        let key = key.trim().trim_matches(['"', '\'']);
        if matches!(key, "status" | "threads") {
            details.push(redact_diagnostic_text(line));
        }
    }
    details.join("\n")
}

fn redact_diagnostic_text(text: &str) -> String {
    text.lines().map(redact_line).collect::<Vec<_>>().join("\n")
}

fn redact_error(error: &anyhow::Error) -> String {
    let rendered = redact_diagnostic_text(&format!("{error:#}"));
    if rendered.trim().is_empty() {
        String::from("<redacted diagnostic error>")
    } else {
        rendered
    }
}

const SENSITIVE_NAME_FRAGMENTS: [&str; 7] = [
    "auth",
    "token",
    "secret",
    "pass",
    "key",
    "cookie",
    "credential",
];

/// `name = value` or `name: value` where the name contains a sensitive
/// fragment. The value is a quoted string (an unterminated one runs to the end
/// of the line), `Bearer <credential>`, or one unquoted token.
#[expect(clippy::expect_used, reason = "the pattern is built from constants")]
static SECRET_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    let name_char = r#"[A-Za-z0-9_.\-"']"#;
    let fragments = SENSITIVE_NAME_FRAGMENTS.join("|");
    Regex::new(&format!(
        r#"(?i)(?P<head>{name_char}*(?:{fragments}){name_char}*\s*[=:]\s*)(?:(?P<dq>"(?:\\.|[^"\\])*(?P<dq_end>")?)|(?P<sq>'(?:\\.|[^'\\])*(?P<sq_end>')?)|bearer\s+[^\s,;}}\]]+|[^\s,;}}\]]+)"#
    ))
    .expect("secret assignment pattern is valid")
});

/// An absolute path: POSIX, UNC, or drive-letter. A path directly after a
/// quote runs to the matching closing quote; otherwise it ends at whitespace
/// or a delimiter.
#[expect(clippy::expect_used, reason = "the pattern is built from constants")]
static LOCAL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    let start = r"(?:[A-Za-z]:[/\\]|\\\\|/)";
    Regex::new(&format!(
        r#""{start}[^"]*|'{start}[^']*|{start}[^\s"',;)\]}}]*"#
    ))
    .expect("local path pattern is valid")
});

fn redact_assignment(captures: &Captures<'_>) -> String {
    let value = if captures.name("dq").is_some() {
        if captures.name("dq_end").is_some() {
            r#""<redacted>""#
        } else {
            r#""<redacted>"#
        }
    } else if captures.name("sq").is_some() {
        if captures.name("sq_end").is_some() {
            "'<redacted>'"
        } else {
            "'<redacted>"
        }
    } else {
        "<redacted>"
    };
    format!("{}{value}", &captures["head"])
}

fn redact_path(captures: &Captures<'_>) -> String {
    match captures[0].chars().next() {
        Some(quote @ ('"' | '\'')) => format!("{quote}<path>"),
        _ => String::from("<path>"),
    }
}

fn redact_line(line: &str) -> String {
    if let Ok(mut value) = serde_json::from_str::<Value>(line) {
        if redact_json_value(&mut value) {
            let rendered =
                serde_json::to_string(&value).unwrap_or_else(|_| String::from("<redacted>"));
            return LOCAL_PATH.replace_all(&rendered, redact_path).into_owned();
        }
    }

    let without_secrets = SECRET_ASSIGNMENT.replace_all(line, redact_assignment);
    LOCAL_PATH
        .replace_all(&without_secrets, redact_path)
        .into_owned()
}

fn redact_json_value(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut changed = false;
            for (key, child) in map.iter_mut() {
                if is_sensitive_name(key) {
                    *child = Value::String(String::from("<redacted>"));
                    changed = true;
                } else {
                    changed |= redact_json_value(child);
                }
            }
            changed
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= redact_json_value(item);
            }
            changed
        }
        _ => false,
    }
}

fn is_sensitive_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SENSITIVE_NAME_FRAGMENTS
        .iter()
        .any(|fragment| name.contains(fragment))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{EnvVarGuard, env_lock, tempdir};

    fn diag_report(out: &mut Vec<u8>) -> DiagReport<'_, Vec<u8>> {
        DiagReport {
            out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn diag_report_connects_and_captures_failed_probe_sections() {
        use crate::test_support::{FakeDebugStatus, spawn_fake_daemon, write_fake_watchman_cli};

        let _lock = env_lock();
        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();
        fs::write(root.join("missing.txt"), b"missing\n").unwrap();

        let sock = dir.path().join("diag.sock");
        let state_dir = socket_state_dir_for_root(Some(&sock), dir.path()).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(state_dir.join("state"), b"pid=123\nstate=ok\n").unwrap();
        fs::write(state_dir.join("log"), b"first\nsecond\n").unwrap();
        let server = spawn_fake_daemon(&sock, &root, crate::watcher::default_watcher(), 10);
        let (cli, _args_log) =
            write_fake_watchman_cli(dir.path(), &sock, &FakeDebugStatus::default());

        let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");
        let cmd = DiagCmd {
            connector_args: ConnectorArgs {
                socket: None,
                watchman_cli_path: Some(cli),
            },
        };
        let mut out = Vec::new();
        cmd.run_to(&mut out).await.unwrap();
        let report = String::from_utf8(out).unwrap();

        assert!(
            report.contains("## watch-list\nstatus: ok\nroots: 1"),
            "{report}"
        );
        assert!(
            report.contains(&format!("watcher: {}", crate::watcher::default_watcher())),
            "{report}"
        );
        assert!(report.contains("subscriptions count: 1"), "{report}");
        assert!(report.contains("asserted states count: 1"), "{report}");
        assert!(report.contains("sanity check: ok"), "{report}");
        assert!(
            report.contains("mismatch summary: missing=1 phantom=0 mismatched=0"),
            "{report}"
        );
        assert!(
            report.contains(
                "## debug-status\nstatus: failed\nWatchman diagnostic probe failed with status Some(7)"
            ),
            "{report}"
        );
        assert!(report.contains("state directories found: 1"), "{report}");
        assert!(report.contains("state: present\nlog: present"), "{report}");

        for withheld in [
            sock.display().to_string(),
            root.display().to_string(),
            state_dir.display().to_string(),
            "pid=123".to_string(),
            "second".to_string(),
        ] {
            assert!(!report.contains(&withheld), "{withheld} leaked: {report}");
        }

        server.join().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    #[expect(clippy::await_holding_lock)]
    async fn diag_report_skips_eden_watch_sanity_check() {
        use crate::test_support::spawn_fake_daemon;

        let _lock = env_lock();
        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();

        let sock = dir.path().join("diag.sock");
        let server = spawn_fake_daemon(&sock, &root, "eden", 7);

        let cmd = DiagCmd {
            connector_args: ConnectorArgs {
                socket: Some(sock),
                watchman_cli_path: None,
            },
        };
        let mut out = Vec::new();
        cmd.run_to(&mut out).await.unwrap();
        let report = String::from_utf8(out).unwrap();

        assert!(report.contains("watcher: eden"), "{report}");
        assert!(report.contains("subscriptions: ok"), "{report}");
        assert!(
            report.contains("content-hash cache stats: skipped"),
            "{report}"
        );
        assert!(
            report.contains("symlink-target cache stats: skipped"),
            "{report}"
        );
        assert!(
            report.contains("sanity check: skipped\nreason: EdenFS root"),
            "{report}"
        );

        server.join().unwrap();
    }

    #[test]
    fn write_section_marks_empty_bodies_and_redacts_failures() {
        let mut out = Vec::new();
        let mut report = diag_report(&mut out);

        report.write_section("empty", Ok(String::new())).unwrap();
        report
            .write_section(
                "probe",
                Err(anyhow::anyhow!("exploded; token=hunter2 at /home/me/x")),
            )
            .unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "## empty\n(empty)\n\n## probe\nstatus: failed\nexploded; token=<redacted> at <path>\n\n"
        );
    }

    #[test]
    fn watchman_env_section_withholds_all_values() {
        let _lock = env_lock();
        let _token_guard = EnvVarGuard::set("WATCHMAN_AUTH_TOKEN", "super-secret-token");
        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", "/tmp/watchman.sock");

        let rendered = watchman_env_section();

        assert!(
            rendered.contains("WATCHMAN_SOCK (value withheld)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("WATCHMAN_AUTH_TOKEN (value withheld)"),
            "{rendered}"
        );
        assert!(!rendered.contains("/tmp/watchman.sock"), "{rendered}");
        assert!(!rendered.contains("super-secret-token"), "{rendered}");
    }

    #[test]
    fn redact_line_redacts_sensitive_plaintext_and_json_values() {
        let plain = redact_line(
            "auth_token=bearer-abc123 keep=visible password: hunter2 password = whitespace-password Authorization: Bearer abc123 credential=alpha credentials: beta",
        );
        assert_eq!(
            plain,
            "auth_token=<redacted> keep=visible password: <redacted> password = <redacted> Authorization: <redacted> credential=<redacted> credentials: <redacted>"
        );

        let json = redact_line(
            r#"{"cookie":"session-cookie-value","safe":"ok","nested":{"apiKey":"xyz","Credential":"alpha"}}"#,
        );
        assert_eq!(
            json,
            r#"{"cookie":"<redacted>","nested":{"Credential":"<redacted>","apiKey":"<redacted>"},"safe":"ok"}"#
        );
    }

    #[test]
    fn redact_line_handles_quoted_values() {
        assert_eq!(
            redact_line(r#"token="a b" next=1 key='c d' rest"#),
            r#"token="<redacted>" next=1 key='<redacted>' rest"#
        );
        // An escaped quote stays inside the value.
        assert_eq!(
            redact_line(r#"token="abc\"def" next=1"#),
            r#"token="<redacted>" next=1"#
        );
        // An escaped backslash does not escape the closing quote.
        assert_eq!(
            redact_line(r#"token="abc\\" next=1"#),
            r#"token="<redacted>" next=1"#
        );
        // An unterminated quote redacts the rest of the line.
        assert_eq!(redact_line(r#"token="abc def"#), r#"token="<redacted>"#);
    }

    #[test]
    fn redact_line_withholds_local_paths() {
        assert_eq!(
            redact_line("path=/home/identifying-user/project config-file=/srv/private/config.json"),
            "path=<path> config-file=<path>"
        );
        assert_eq!(
            redact_line(r#"opened "/home/me/with space/file.txt" and C:\Users\me\x, \\host\share"#),
            r#"opened "<path>" and <path>, <path>"#
        );
    }

    #[test]
    fn summarize_probe_output_keeps_health_fields_without_raw_payloads() {
        let rendered = summarize_probe_output(
            "status: ok\nthreads: 2\nconfig: secret-value\n{\"status\":\"ok\",\"token\":\"secret\"}",
        );

        assert_eq!(rendered, "status: ok\nthreads: 2");
    }

    #[test]
    fn state_log_section_without_socket_reports_file_availability_without_contents() {
        let _lock = env_lock();
        // Sandbox the runtime-root environment so discovery sees only this
        // test's dirs. Windows probes TEMP/TMP/LOCALAPPDATA plus a temp_dir()
        // scan; unix probes XDG_RUNTIME_DIR/watchman and
        // temp_dir()/watchman-{euid}, so TMPDIR and XDG_RUNTIME_DIR are
        // redirected and the fixture dir is named for the real euid.
        let sandbox = tempdir();
        let _temp_guard = EnvVarGuard::set("TEMP", sandbox.path());
        let _tmp_guard = EnvVarGuard::set("TMP", sandbox.path());
        let _local_guard = EnvVarGuard::set("LOCALAPPDATA", sandbox.path());
        #[cfg(unix)]
        let _tmpdir_guard = EnvVarGuard::set("TMPDIR", sandbox.path());
        #[cfg(unix)]
        let _xdg_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", sandbox.path().join("xdg-runtime"));

        #[cfg(unix)]
        let runtime_name = format!("watchman-{}", nix::unistd::geteuid());
        #[cfg(not(unix))]
        let runtime_name = format!("watchman-{}", std::process::id());
        let runtime_root = std::env::temp_dir().join(runtime_name);
        fs::create_dir_all(&runtime_root).unwrap();

        let ok_state_dir = runtime_root.join("watchman-state");
        fs::create_dir_all(&ok_state_dir).unwrap();
        let state_secret = "secret-state-token";
        let log_secret = "cookie-log-value";
        fs::write(
            ok_state_dir.join("state"),
            format!("clock=c:1:1\nauth_token={state_secret}\nsettled=true\n"),
        )
        .unwrap();
        fs::write(
            ok_state_dir.join("log"),
            format!("line one\n{{\"cookie\":\"{log_secret}\",\"safe\":\"line two\"}}\n"),
        )
        .unwrap();

        let missing_state_dir = runtime_root.join("missing-watch-state");
        fs::create_dir_all(&missing_state_dir).unwrap();

        let rendered = state_log_section(None).unwrap();

        assert!(
            rendered.contains("state directories found: 2"),
            "{rendered}"
        );
        assert!(
            rendered.contains("state: present\nlog: present"),
            "{rendered}"
        );
        assert!(
            rendered.contains("state: absent\nlog: absent"),
            "{rendered}"
        );
        for withheld in [
            ok_state_dir.display().to_string(),
            missing_state_dir.display().to_string(),
            "clock=c:1:1".to_string(),
            state_secret.to_string(),
            log_secret.to_string(),
        ] {
            assert!(
                !rendered.contains(&withheld),
                "{withheld} leaked: {rendered}"
            );
        }
    }

    #[test]
    fn state_log_section_skips_unrelated_sibling_state_dirs_for_shared_runtime_roots() {
        let runtime_root = tempdir();
        let related_state_dir = runtime_root.path().join("diag-state");
        fs::create_dir_all(&related_state_dir).unwrap();
        fs::write(related_state_dir.join("state"), b"state=ok\n").unwrap();

        let unrelated_state_dir = runtime_root.path().join("someone-else-state");
        fs::create_dir_all(&unrelated_state_dir).unwrap();
        fs::write(unrelated_state_dir.join("state"), b"secret=other\n").unwrap();

        let rendered = state_log_section(Some(&runtime_root.path().join("diag.sock"))).unwrap();

        assert!(rendered.contains("state directories found: 1"));
        assert!(rendered.contains("state: present\nlog: absent"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_cli_probe_omits_command_output() {
        let dir = tempdir();
        let cli = dir.path().join("watchman");
        crate::test_support::write_executable(
            &cli,
            "#!/bin/sh\nprintf 'token=abc123\\n'\nprintf 'cookie=crumb path=/srv/private\\n' >&2\nexit 7\n",
        );

        let err = run_watchman_cli(
            Some(&cli),
            &dir.path().join("diag.sock"),
            &["--pretty", "debug-status"],
        )
        .await
        .unwrap_err();

        assert_eq!(
            format!("{err:#}"),
            "Watchman diagnostic probe failed with status Some(7)"
        );
    }

    #[tokio::test]
    async fn diag_report_writes_progress_markers_when_configured() {
        let dir = tempdir();
        let cmd = DiagCmd {
            connector_args: ConnectorArgs {
                socket: Some(dir.path().join("diag.sock")),
                // A missing CLI keeps the debug-status probe failing without
                // resolving `watchman` through PATH, which other tests poison.
                watchman_cli_path: Some(dir.path().join("missing-watchman")),
            },
        };
        let mut out = Vec::new();
        let mut progress = Vec::new();

        cmd.run_to_with_progress(&mut out, Some(&mut progress))
            .await
            .unwrap();

        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("## discovery"), "{report}");
        assert!(report.contains("status: failed"), "{report}");

        let progress = String::from_utf8(progress).unwrap();
        assert!(progress.contains("[watchman diag] discovery"), "{progress}");
        assert!(progress.contains("[watchman diag] system"), "{progress}");
        assert!(progress.contains("[watchman diag] state-log"), "{progress}");
    }
}
