/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use clap::Args;

use std::collections::BTreeSet;
use std::fmt::Write as _;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::Value;

use super::args::ConnectorArgs;
use super::audit::{AuditOption, prepare_audit_repo, run_audit_sanity_check};
use crate::watcher::{EDEN, WatcherNameStatus, classify_watcher_name};
use watchman_client::{Client, Connector, Endpoint};

const DIAG_SANITY_CRAWL_LIMIT: usize = 256;

fn endpoint_kind(endpoint: &Endpoint) -> &'static str {
    match endpoint {
        #[cfg(unix)]
        Endpoint::UnixSocket(_) => "unix socket",
        #[cfg(windows)]
        Endpoint::NamedPipe(_) => "named pipe",
    }
}

#[derive(Args, Debug)]
pub struct DiagCmd {
    #[command(flatten)]
    connector_args: ConnectorArgs,
}

/// Legacy diagnostic command. The reporter it fed is internal to Facebook and
/// not part of this build, so it only points at `watchman diag`. The flags are
/// still accepted so existing invocations keep working.
#[derive(Args, Debug)]
pub struct RageCmd {
    #[command(flatten)]
    _connector_args: ConnectorArgs,
}

impl RageCmd {
    #[expect(clippy::print_stdout, reason = "command output")]
    pub fn run() {
        println!(
            "watchman rage is unavailable in this build; use `watchman diag` for shareable diagnostics."
        );
    }
}

struct DiagReport<'a, W> {
    out: &'a mut W,
    progress: Option<&'a mut dyn Write>,
    connector: Connector,
}

impl DiagCmd {
    pub async fn run(&self) -> anyhow::Result<()> {
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let progress = (!std::io::stdout().is_terminal()).then_some(&mut stderr as &mut dyn Write);
        self.run_to_with_progress(&mut stdout, progress).await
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
        self.write_section("environment", watchman_env_section())?;

        self.progress("state-log")?;
        self.write_section("state-log", Ok(state_log_section(endpoint.as_ref())))?;

        if let Some(endpoint) = endpoint {
            match Connector::default().endpoint(endpoint).connect().await {
                Ok(client) => {
                    self.progress("debug-status")?;
                    self.write_section("debug-status", debug_status_section(&client).await)?;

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

        // Preparing the audit read the root's config, which is the get-config probe.
        let mut body = String::from("status: ok");
        write!(&mut body, "\nwatcher: {watcher_name}")?;
        body.push_str("\nget-config: ok");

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
                crate::wire_value::path_value(project_root),
            ];
            let response = client
                .generic_request::<_, Value>(&request[..])
                .await
                .map_err(anyhow::Error::from);
            append_watch_probe(&mut body, &probe, response)?;
        }

        if is_eden {
            body.push_str("\nsanity check: skipped");
            body.push_str("\nreason: EdenFS root; filesystem/query diff would be noisy and is intentionally omitted");
            return Ok(body);
        }
        match classify_watcher_name(resolved.watcher()) {
            WatcherNameStatus::Supported => {
                let report = run_audit_sanity_check(
                    client,
                    &prepared,
                    &AuditOption::default(),
                    Some(DIAG_SANITY_CRAWL_LIMIT),
                )
                .await?;
                body.push_str("\nsanity check: ok");
                write!(
                    &mut body,
                    "\nsanity mode: bounded crawl (max {DIAG_SANITY_CRAWL_LIMIT} entries)"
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
}

/// Asks the daemon for `debug-status` and keeps its counters: the rest of the
/// response describes roots and clients, which the report withholds.
async fn debug_status_section(client: &Client) -> anyhow::Result<String> {
    let status = client
        .generic_request::<_, Value>(&["debug-status"])
        .await?;
    if let Some(error) = status.get("error").and_then(Value::as_str) {
        anyhow::bail!("{error}");
    }
    let mut body = String::from("status: ok");
    for field in ["connections", "threads"] {
        if let Some(count) = status.get(field).and_then(Value::as_u64) {
            write!(&mut body, "\n{field}: {count}")?;
        }
    }
    if let Some(roots) = status.get("roots").and_then(Value::as_array) {
        write!(&mut body, "\nroots: {}", roots.len())?;
    }
    Ok(body)
}

fn discovery_section(endpoint: &Endpoint) -> String {
    format!(
        "status: ok\nendpoint: {} (path withheld)",
        endpoint_kind(endpoint),
    )
}

fn system_section() -> String {
    format!(
        "status: ok\nplatform: {}\narch: {}\npackage version: {}\nprocess id: {}{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        crate::PACKAGE_VERSION,
        std::process::id(),
        process_identity(),
    )
}

fn watch_list_section(
    watches: &Result<watchman_client::pdu::WatchListResponse, watchman_client::Error>,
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

fn watchman_env_section() -> anyhow::Result<String> {
    let vars = std::env::vars()
        .filter(|(key, _)| key.starts_with("WATCHMAN_"))
        .map(|(key, _)| key)
        .collect::<BTreeSet<_>>();

    if vars.is_empty() {
        return Ok(String::from("status: ok\nvariables: (none)"));
    }

    let mut body = format!("status: ok\nvariables set: {}\nvariable names:", vars.len());
    for key in vars {
        write!(&mut body, "\n- {key} (value withheld)")?;
    }
    Ok(body)
}

enum ProbeSummary {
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

const WATCH_PROBES: [WatchProbe; 4] = [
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

/// Whether the files this daemon writes beside its socket exist, without their
/// contents or paths. With no socket discovered, the default daemon's.
fn state_log_section(endpoint: Option<&Endpoint>) -> String {
    #[cfg(unix)]
    {
        let socket = endpoint.map_or_else(crate::daemon::default_socket_path, |endpoint| {
            endpoint.path().to_path_buf()
        });
        let (state, log) = crate::daemon::default_state_and_log_files(&socket);
        let state = state.map_or_else(
            || String::from("not saved"),
            |state| file_status(&state).to_string(),
        );
        format!("status: ok\nstate: {state}\nlog: {}", file_status(&log))
    }
    #[cfg(not(unix))]
    {
        let _ = endpoint;
        String::from("status: ok\nstate and log files: location not derived on this platform")
    }
}

#[cfg(unix)]
fn file_status(path: &Path) -> &'static str {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => "present",
        Err(err) if err.kind() == io::ErrorKind::NotFound => "absent",
        _ => "unavailable",
    }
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

    #[cfg(unix)]
    use test_support::tempdir;

    fn diag_report(out: &mut Vec<u8>) -> DiagReport<'_, Vec<u8>> {
        DiagReport {
            out,
            progress: None,
            connector: Connector::new(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn diag_report_skips_eden_watch_sanity_check() {
        use test_support::spawn_fake_daemon;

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
        cmd.run_to_with_progress(&mut out, None).await.unwrap();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn debug_status_keeps_the_daemons_counters_and_nothing_else() {
        use test_support::spawn_fake_daemon;

        let dir = tempdir();
        let root = dir.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let sock = dir.path().join("diag.sock");
        let server = spawn_fake_daemon(&sock, &root, "inotify", 1);
        let client = Connector::default()
            .unix_domain_socket(&sock)
            .connect()
            .await
            .unwrap();

        let section = debug_status_section(&client).await.unwrap();

        assert_eq!(section, "status: ok\nconnections: 3\nthreads: 7\nroots: 1");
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

    #[cfg(unix)]
    #[test]
    fn state_and_log_are_found_where_the_daemon_writes_them() {
        let dir = tempdir();
        let socket = dir.path().join("diag.sock");
        let endpoint = Endpoint::from_path(&socket);

        assert_eq!(
            state_log_section(Some(&endpoint)),
            "status: ok\nstate: absent\nlog: absent"
        );

        fs::write(
            dir.path().join("diag.sock.state"),
            "auth_token=secret-state",
        )
        .unwrap();
        fs::write(dir.path().join("diag.sock.log"), "cookie=secret-log").unwrap();
        let section = state_log_section(Some(&endpoint));

        assert_eq!(section, "status: ok\nstate: present\nlog: present");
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
        assert_eq!(
            redact_line(r#"token="abc\"def" next=1"#),
            r#"token="<redacted>" next=1"#
        );
        assert_eq!(
            redact_line(r#"token="abc\\" next=1"#),
            r#"token="<redacted>" next=1"#
        );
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
}
