/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use structopt::StructOpt;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde_json::Value;

use crate::audit::{AuditOption, prepare_audit_repo, run_audit_sanity_check};
use crate::watcher::{WatcherNameStatus, classify_watcher_name};
use crate::{Client, Connector, Endpoint};

const DIAG_SANITY_CRAWL_LIMIT: usize = 256;

pub(crate) fn connector_from_cli_overrides(
    socket: Option<&Path>,
    watchman_cli_path: Option<&Path>,
) -> Connector {
    let mut connector = if let Some(socket) = socket {
        Connector::default().endpoint(endpoint_from_socket_path(socket))
    } else {
        Connector::new()
    };
    if let Some(path) = watchman_cli_path {
        connector = connector.watchman_cli_path(path);
    }
    connector
}

fn endpoint_from_socket_path(socket: &Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::UnixSocket(socket.to_path_buf())
    }

    #[cfg(windows)]
    {
        Endpoint::NamedPipe(socket.to_path_buf())
    }
}

fn endpoint_path(endpoint: &Endpoint) -> &Path {
    match endpoint {
        #[cfg(unix)]
        Endpoint::UnixSocket(path) => path,
        #[cfg(windows)]
        Endpoint::NamedPipe(path) => path,
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WatchmanCli {
    watchman_cli_path: Option<PathBuf>,
}

impl WatchmanCli {
    pub(crate) fn new(watchman_cli_path: Option<&Path>) -> Self {
        Self {
            watchman_cli_path: watchman_cli_path.map(Path::to_path_buf),
        }
    }

    pub(crate) async fn run_with_socket<I, S>(
        &self,
        socket: &Path,
        args: I,
    ) -> anyhow::Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let watchman_path = self
            .watchman_cli_path
            .as_deref()
            .unwrap_or_else(|| Path::new("watchman"));
        let args = args
            .into_iter()
            .map(|arg| arg.as_ref().to_os_string())
            .collect::<Vec<OsString>>();

        let mut cmd = tokio::process::Command::new(watchman_path);
        cmd.args(&args);
        cmd.env("WATCHMAN_SOCK", socket);

        #[cfg(windows)]
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);

        let rendered_args = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();

        let output = cmd.output().await.with_context(|| {
            format!(
                "failed to execute {} {}",
                watchman_path.display(),
                rendered_args.join(" ")
            )
        })?;

        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
        }

        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = redact_sample_text(&stdout);
        let stderr = redact_sample_text(&stderr);
        anyhow::bail!(
            "command `{}` failed with status {:?}{}{}",
            format!("{} {}", watchman_path.display(), rendered_args.join(" ")).trim(),
            output.status.code(),
            if stdout.is_empty() {
                String::new()
            } else {
                format!("\nstdout: {stdout}")
            },
            if stderr.is_empty() {
                String::new()
            } else {
                format!("\nstderr: {stderr}")
            }
        )
    }
}

#[derive(Debug, StructOpt)]
#[structopt(
    name = "diag",
    bin_name = "watchman diag",
    about = "Collect a diagnostic report from the running Watchman service"
)]
pub struct DiagCmd {
    #[structopt(long = "socket", parse(from_os_str))]
    socket: Option<PathBuf>,

    #[structopt(long = "watchman-cli-path", parse(from_os_str))]
    watchman_cli_path: Option<PathBuf>,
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

    fn connector(&self) -> Connector {
        connector_from_cli_overrides(self.socket.as_deref(), self.watchman_cli_path.as_deref())
    }

    #[cfg(test)]
    pub(crate) fn socket_override(&self) -> Option<&Path> {
        self.socket.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn watchman_cli_path_override(&self) -> Option<&Path> {
        self.watchman_cli_path.as_deref()
    }

    #[cfg(test)]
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
            connector: self.connector(),
            watchman_cli_path: self.watchman_cli_path.clone(),
        };
        report.run().await
    }
}

impl<'a, W: Write> DiagReport<'a, W> {
    async fn run(&mut self) -> anyhow::Result<()> {
        writeln!(self.out, "watchman diag report")?;
        writeln!(self.out)?;

        self.progress("discovery")?;
        let endpoint = match self.connector.resolve_endpoint().await {
            Ok(endpoint) => {
                self.write_section(
                    "discovery",
                    Ok(self.discovery_section(endpoint_path(&endpoint))),
                )?;
                Some(endpoint)
            }
            Err(err) => {
                self.write_section("discovery", Err(err.into()))?;
                None
            }
        };

        self.progress("system")?;
        self.write_section("system", Ok(self.system_section()?))?;

        self.progress("environment")?;
        self.write_section("environment", Ok(self.watchman_env_section()))?;

        self.progress("state-log")?;
        self.write_section(
            "state-log",
            self.state_log_section(endpoint.as_ref().map(endpoint_path)),
        )?;

        if let Some(endpoint) = endpoint {
            let socket = endpoint_path(&endpoint);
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
                    self.write_section("watch-list", self.watch_list_section(&watches))?;
                    if let Ok(watches) = watches {
                        for root in watches.roots {
                            let title = format!("watch: {}", root.display());
                            self.progress(&title)?;
                            self.write_section(&title, self.watch_section(&client, &root).await)?;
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
            Err(err) => writeln!(self.out, "status: failed\n{err:#}")?,
        }
        writeln!(self.out)?;
        Ok(())
    }

    fn discovery_section(&self, socket: &Path) -> String {
        format!(
            "status: ok\nresolved socket: {}\ncli version: {}\ncli buildinfo: {}",
            socket.display(),
            crate::PACKAGE_VERSION,
            crate::BUILDINFO,
        )
    }

    fn system_section(&self) -> anyhow::Result<String> {
        let mut body = format!(
            "status: ok\nplatform: {}\narch: {}\npackage version: {}\nbuildinfo: {}\nprocess id: {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            crate::PACKAGE_VERSION,
            crate::BUILDINFO,
            std::process::id(),
        );

        if let Ok(exe) = std::env::current_exe() {
            write!(&mut body, "\nexecutable: {}", exe.display())?;
        }

        #[cfg(unix)]
        {
            write!(
                &mut body,
                "\nreal uid: {}\neffective uid: {}\nreal gid: {}\neffective gid: {}",
                nix::unistd::getuid(),
                nix::unistd::geteuid(),
                nix::unistd::getgid(),
                nix::unistd::getegid(),
            )?;
        }

        Ok(body)
    }

    async fn version_section(&self, client: &Client) -> anyhow::Result<String> {
        let version = client.version().await?;
        let mut body = format!("status: ok\nversion: {}", version.version);
        if let Some(buildinfo) = version.buildinfo {
            write!(&mut body, "\nbuildinfo: {buildinfo}")?;
        }
        Ok(body)
    }

    fn watch_list_section(
        &self,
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

        body.push_str("\nroots:");
        for root in &watches.roots {
            write!(&mut body, "\n- {}", root.display())?;
        }
        Ok(body)
    }

    fn watchman_env_section(&self) -> String {
        let mut vars = std::env::vars()
            .filter(|(key, _)| key.starts_with("WATCHMAN_"))
            .collect::<BTreeMap<_, _>>();

        if vars.is_empty() {
            return String::from("status: ok\nvariables: (none)");
        }

        let mut body = String::from("status: ok\nvariables:");
        for (key, value) in vars.iter_mut() {
            let rendered = redact_watchman_env_value(key, value);
            let _ = write!(&mut body, "\n- {key}={rendered}");
        }
        body
    }

    fn state_log_section(&self, socket: Option<&Path>) -> anyhow::Result<String> {
        let mut body = String::from("status: ok");
        let mut found_any = false;

        for root in state_log_runtime_roots(socket) {
            if !root.exists() {
                continue;
            }

            let state_dirs = match state_log_probe_dirs(&root, socket) {
                Ok(state_dirs) => state_dirs,
                Err(err) => {
                    found_any = true;
                    write!(
                        &mut body,
                        "\nruntime root: {}\nprobe: failed\nerror: {}",
                        root.display(),
                        err
                    )?;
                    continue;
                }
            };

            for state_dir in state_dirs {
                found_any = true;
                self.append_state_log_probe(&mut body, &state_dir)?;
            }
        }

        if !found_any {
            body.push_str("\nsamples: (none)");
        }

        Ok(body)
    }

    fn append_state_log_probe(&self, body: &mut String, state_dir: &Path) -> anyhow::Result<()> {
        write!(body, "\nlocation: {}", state_dir.display())?;
        append_utf8_sample(body, "state", &state_dir.join("state"))?;
        append_log_sample(body, "log", &state_dir.join("log"))?;
        Ok(())
    }

    async fn watch_section(&self, client: &Client, root: &Path) -> anyhow::Result<String> {
        let prepared = prepare_audit_repo(client, root).await?;
        let resolved = prepared.resolved();
        let project_root = resolved.project_root();
        let is_eden = resolved.watcher() == "eden";

        let mut body = String::from("status: ok");
        write!(&mut body, "\nrequested root: {}", root.display())?;
        write!(
            &mut body,
            "\nproject root: {}",
            resolved.project_root().display()
        )?;
        write!(&mut body, "\nresolved path: {}", resolved.path().display())?;
        match resolved.project_relative_path() {
            Some(relative) => write!(&mut body, "\nproject relative path: {}", relative.display())?,
            None => body.push_str("\nproject relative path: (none)"),
        }
        write!(&mut body, "\nwatcher: {}", resolved.watcher())?;
        body.push_str("\nignore_dirs:");
        for ignore_dir in prepared.ignore_dirs() {
            write!(&mut body, "\n- {}", ignore_dir.display())?;
        }

        self.append_watch_json_detail(
            &mut body,
            "get-config",
            self.watch_debug_value(
                client,
                &[
                    serde_json::json!("get-config"),
                    serde_json::json!(project_root),
                ],
            )
            .await,
        )?;
        self.append_watch_json_detail(
            &mut body,
            "subscriptions",
            self.watch_debug_value(
                client,
                &[
                    serde_json::json!("debug-get-subscriptions"),
                    serde_json::json!(project_root),
                ],
            )
            .await,
        )?;
        self.append_watch_json_detail(
            &mut body,
            "asserted states",
            self.watch_debug_value(
                client,
                &[
                    serde_json::json!("debug-get-asserted-states"),
                    serde_json::json!(project_root),
                ],
            )
            .await,
        )?;
        if is_eden {
            self.append_watch_skip(
                &mut body,
                "content-hash cache stats",
                "EdenFS root; cache sampling is intentionally omitted",
            )?;
            self.append_watch_skip(
                &mut body,
                "symlink-target cache stats",
                "EdenFS root; cache sampling is intentionally omitted",
            )?;
        } else {
            self.append_watch_json_detail(
                &mut body,
                "content-hash cache stats",
                self.watch_debug_value(
                    client,
                    &[
                        serde_json::json!("debug-contenthash"),
                        serde_json::json!(project_root),
                    ],
                )
                .await,
            )?;
            self.append_watch_json_detail(
                &mut body,
                "symlink-target cache stats",
                self.watch_debug_value(
                    client,
                    &[
                        serde_json::json!("debug-symlink-target-cache"),
                        serde_json::json!(project_root),
                    ],
                )
                .await,
            )?;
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
                if report.crawl_truncated {
                    body.push_str("\nfilesystem crawl truncated: yes");
                } else {
                    body.push_str("\nfilesystem crawl truncated: no");
                }
                write!(
                    &mut body,
                    "\nwatchman query: {} entries in {:?}",
                    report.watchman_entries, report.query_duration
                )?;
                write!(
                    &mut body,
                    "\nquery metadata: fresh_instance={} clock={} version={}",
                    report.is_fresh_instance, report.clock, report.version
                )?;
                if report.cookie_files.is_empty() {
                    body.push_str("\nquery debug cookie files: (none)");
                } else {
                    body.push_str("\nquery debug cookie files:");
                    for cookie in report.cookie_files {
                        write!(&mut body, "\n- {}", cookie.display())?;
                    }
                }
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
                    if !report.missing.is_empty() {
                        body.push_str("\nmissing from watchman:");
                        for path in report.missing {
                            write!(&mut body, "\n- {}", path.display())?;
                        }
                    }
                    if !report.phantoms.is_empty() {
                        body.push_str("\nphantom watchman entries:");
                        for path in report.phantoms {
                            write!(&mut body, "\n- {}", path.display())?;
                        }
                    }
                    if !report.mismatches.is_empty() {
                        body.push_str("\nmetadata mismatches:");
                        for mismatch in report.mismatches {
                            write!(&mut body, "\n- {}", mismatch.path.display())?;
                            for diff in mismatch.diffs {
                                write!(&mut body, "\n  - {}", diff)?;
                            }
                            write!(&mut body, "\n  - oclock {}", mismatch.oclock)?;
                        }
                    }
                }
            }
            WatcherNameStatus::KnownButUnimplemented if resolved.watcher() == "eden" => {
                body.push_str("\nsanity check: skipped");
                body.push_str("\nreason: EdenFS root; filesystem/query diff would be noisy and is intentionally omitted");
            }
            WatcherNameStatus::PlatformIncompatible => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{}` is not supported on this platform by this binary",
                    resolved.watcher()
                )?;
            }
            WatcherNameStatus::KnownButUnimplemented => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{}` is known but not implemented in this binary",
                    resolved.watcher()
                )?;
            }
            WatcherNameStatus::Unknown => {
                body.push_str("\nsanity check: skipped");
                write!(
                    &mut body,
                    "\nreason: watcher backend `{}` is unknown to this binary",
                    resolved.watcher()
                )?;
            }
        }

        Ok(body)
    }

    async fn run_cli_probe(&self, socket: &Path, args: &[&str]) -> anyhow::Result<String> {
        let stdout = WatchmanCli::new(self.watchman_cli_path.as_deref())
            .run_with_socket(socket, args.iter().copied())
            .await?;
        Ok(format!("status: ok\n{stdout}"))
    }

    async fn watch_debug_value(&self, client: &Client, request: &[Value]) -> anyhow::Result<Value> {
        client
            .generic_request::<_, Value>(request)
            .await
            .map_err(Into::into)
    }

    fn append_watch_json_detail(
        &self,
        body: &mut String,
        label: &str,
        result: anyhow::Result<Value>,
    ) -> anyhow::Result<()> {
        match result {
            Ok(mut value) => {
                write!(body, "\n{label}: ok")?;
                redact_json_value(&mut value);
                let rendered = serde_json::to_string_pretty(&value)?;
                for line in rendered.lines() {
                    write!(body, "\n  {line}")?;
                }
            }
            Err(err) => {
                write!(body, "\n{label}: failed")?;
                write!(body, "\n{label} error: {err:#}")?;
            }
        }
        Ok(())
    }

    fn append_watch_skip(
        &self,
        body: &mut String,
        label: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        write!(body, "\n{label}: skipped")?;
        write!(body, "\n{label} reason: {reason}")?;
        Ok(())
    }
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

        if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR") {
            push_unique(PathBuf::from(path).join("watchman"));
        }

        push_unique(std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() })));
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
        .map(|name| {
            let name = name.to_ascii_lowercase();
            name == "watchman" || name.starts_with("watchman-")
        })
        .unwrap_or(false)
}

fn append_utf8_sample(body: &mut String, label: &str, path: &Path) -> anyhow::Result<()> {
    write!(body, "\n{label} file: {}", path.display())?;
    match fs::read_to_string(path) {
        Ok(content) => {
            write!(body, "\n{label}: ok")?;
            append_sample_lines(body, &format!("{label} sample"), content.lines())?;
        }
        Err(err) => {
            write!(body, "\n{label}: failed\n{label} error: {err}")?;
        }
    }
    Ok(())
}

fn append_log_sample(body: &mut String, label: &str, path: &Path) -> anyhow::Result<()> {
    write!(body, "\n{label} file: {}", path.display())?;
    let lines = match File::open(path).and_then(|file| {
        BufReader::new(file)
            .split(b'\n')
            .collect::<io::Result<Vec<_>>>()
    }) {
        Ok(lines) => lines,
        Err(err) => {
            write!(body, "\n{label}: failed\n{label} error: {err}")?;
            return Ok(());
        }
    };

    write!(body, "\n{label}: ok")?;
    let rendered = lines
        .iter()
        .rev()
        .take(40)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| String::from_utf8_lossy(line).trim().to_owned())
        .collect::<Vec<_>>();
    append_sample_lines(body, &format!("{label} sample"), rendered)?;
    Ok(())
}

fn append_sample_lines<I, S>(body: &mut String, label: &str, lines: I) -> anyhow::Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let lines = lines.into_iter().take(40).collect::<Vec<_>>();
    if lines.is_empty() {
        write!(body, "\n{label}: (empty)")?;
        return Ok(());
    }

    write!(body, "\n{label}:")?;
    for line in lines {
        let line = redact_sample_line(line.as_ref());
        write!(body, "\n  {line}")?;
    }
    Ok(())
}

fn redact_sample_line(line: &str) -> Cow<'_, str> {
    if let Ok(mut value) = serde_json::from_str::<Value>(line) {
        if redact_json_value(&mut value) {
            return Cow::Owned(
                serde_json::to_string(&value).unwrap_or_else(|_| String::from("<redacted>")),
            );
        }
    }

    let redacted = redact_plaintext_line(line);
    if redacted == line {
        Cow::Borrowed(line)
    } else {
        Cow::Owned(redacted)
    }
}

fn redact_sample_text(text: &str) -> String {
    text.lines()
        .map(|line| redact_sample_line(line).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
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

fn redact_plaintext_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    let bytes = line.as_bytes();

    while cursor < line.len() {
        let Some(relative_delim) = line[cursor..].find(['=', ':']) else {
            out.push_str(&line[cursor..]);
            break;
        };
        let delim = cursor + relative_delim;
        let key_end = line[..delim].trim_end_matches(char::is_whitespace).len();
        let key_start = match plaintext_key_start(line, key_end) {
            Some(index) => index,
            None => {
                out.push_str(&line[cursor..=delim]);
                cursor = delim + 1;
                continue;
            }
        };
        let key = line[key_start..key_end]
            .trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\''));
        if !is_sensitive_name(key) {
            out.push_str(&line[cursor..=delim]);
            cursor = delim + 1;
            continue;
        }

        out.push_str(&line[cursor..=delim]);
        let mut value_start = delim + 1;
        while value_start < line.len() && bytes[value_start].is_ascii_whitespace() {
            out.push(bytes[value_start] as char);
            value_start += 1;
        }

        if value_start >= line.len() {
            cursor = value_start;
            continue;
        }

        let quote = bytes[value_start];
        if quote == b'"' || quote == b'\'' {
            out.push(quote as char);
            out.push_str("<redacted>");
            cursor = quoted_value_end(line, value_start + 1, quote);
            if cursor < line.len() {
                out.push(quote as char);
                cursor += 1;
            }
            continue;
        }

        out.push_str("<redacted>");
        cursor = sensitive_unquoted_value_end(line, value_start);
    }

    out
}

fn plaintext_key_start(line: &str, delim: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut start = delim;
    while start > 0 {
        let prev = bytes[start - 1] as char;
        if prev.is_ascii_alphanumeric() || matches!(prev, '_' | '-' | '.' | '"' | '\'') {
            start -= 1;
        } else {
            break;
        }
    }
    (start < delim).then_some(start)
}

fn quoted_value_end(line: &str, mut index: usize, quote: u8) -> usize {
    let bytes = line.as_bytes();
    while index < line.len() {
        if bytes[index] == quote && (index == 0 || bytes[index - 1] != b'\\') {
            return index;
        }
        index += 1;
    }
    line.len()
}

fn unquoted_value_end(line: &str, mut index: usize) -> usize {
    let bytes = line.as_bytes();
    while index < line.len() {
        let ch = bytes[index] as char;
        if ch.is_whitespace() || matches!(ch, ',' | ';' | '}' | ']') {
            break;
        }
        index += 1;
    }
    index
}

fn sensitive_unquoted_value_end(line: &str, value_start: usize) -> usize {
    let value_end = unquoted_value_end(line, value_start);
    if line[value_start..value_end].eq_ignore_ascii_case("bearer") {
        let credential_start = line[value_end..]
            .find(|ch: char| !ch.is_whitespace())
            .map(|offset| value_end + offset);
        if let Some(credential_start) = credential_start {
            return unquoted_value_end(line, credential_start);
        }
    }
    value_end
}

fn is_sensitive_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "AUTH",
        "TOKEN",
        "SECRET",
        "PASS",
        "PASSWORD",
        "KEY",
        "COOKIE",
        "CREDENTIAL",
    ]
    .iter()
    .any(|needle| upper.contains(needle))
}

fn redact_watchman_env_value<'a>(key: &str, value: &'a str) -> Cow<'a, str> {
    if is_sensitive_name(key) {
        Cow::Borrowed("<redacted>")
    } else {
        Cow::Borrowed(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use crate::protocol::Encoding;

    struct EnvVarGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
            let old = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, old }
        }

        fn unset(key: &'static str) -> Self {
            let old = std::env::var_os(key);
            unsafe { std::env::remove_var(key) };
            Self { key, old }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.old.as_ref() {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn diag_report_connects_and_captures_failed_probe_sections() {
        let _lock = crate::test_support::env_lock().lock().unwrap();

        let root = temp_path("diag-root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();
        fs::write(root.join("missing.txt"), b"missing\n").unwrap();

        let sock = temp_path("diag.sock");
        let _ = fs::remove_file(&sock);
        let state_dir = socket_state_dir_for_root(Some(&sock), sock.parent().unwrap()).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(state_dir.join("state"), b"pid=123\nstate=ok\n").unwrap();
        fs::write(state_dir.join("log"), b"first\nsecond\n").unwrap();
        let server = spawn_server(&sock, &root, WatcherKind::Inotify, 10);
        wait_for_socket(&sock);

        let bin_dir = temp_path("diag-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let args_log = temp_path("diag.args");
        write_watchman_cli(&bin_dir.join("watchman"), &sock, &args_log);

        let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");
        let _path_guard = EnvVarGuard::set("PATH", prepend_path(&bin_dir));

        let cmd = DiagCmd {
            socket: None,
            watchman_cli_path: Some(bin_dir.join("watchman")),
        };
        let mut out = Vec::new();
        cmd.run_to(&mut out).await.unwrap();

        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("watchman diag report"), "{report}");
        assert!(report.contains("## discovery"), "{report}");
        assert!(
            report.contains(&format!("resolved socket: {}", sock.display())),
            "{report}"
        );
        assert!(
            report.contains(&format!("cli version: {}", crate::PACKAGE_VERSION)),
            "{report}"
        );
        assert!(report.contains("## system"), "{report}");
        assert!(
            report.contains(&format!("platform: {}", std::env::consts::OS)),
            "{report}"
        );
        assert!(
            report.contains(&format!("package version: {}", crate::PACKAGE_VERSION)),
            "{report}"
        );
        assert!(
            report.contains(&format!("buildinfo: {}", crate::BUILDINFO)),
            "{report}"
        );
        assert!(report.contains("process id: "), "{report}");
        #[cfg(unix)]
        assert!(report.contains("effective uid: "), "{report}");
        assert!(report.contains("## version"), "{report}");
        assert!(report.contains("version: 0.1.0"), "{report}");
        assert!(report.contains("## watch-list"), "{report}");
        assert!(
            report.contains(&format!("- {}", root.display())),
            "{report}"
        );
        assert!(
            report.contains(&format!("## watch: {}", root.display())),
            "{report}"
        );
        assert!(report.contains("watcher: inotify"), "{report}");
        assert!(report.contains("get-config: ok"), "{report}");
        assert!(report.contains("subscriptions: ok"), "{report}");
        assert!(report.contains("sub-main"), "{report}");
        assert!(report.contains("asserted states: ok"), "{report}");
        assert!(report.contains("busy"), "{report}");
        assert!(report.contains("content-hash cache stats: ok"), "{report}");
        assert!(
            report.contains("symlink-target cache stats: ok"),
            "{report}"
        );
        assert!(report.contains("sanity check: ok"), "{report}");
        assert!(report.contains("sanity mode: bounded crawl"), "{report}");
        assert!(
            report.contains("filesystem crawl truncated: no"),
            "{report}"
        );
        assert!(
            report.contains("mismatch summary: missing=1 phantom=0 mismatched=0"),
            "{report}"
        );
        assert!(report.contains("missing from watchman:"), "{report}");
        assert!(report.contains("- missing.txt"), "{report}");
        assert!(report.contains("## debug-status"), "{report}");
        assert!(report.contains("status: failed"), "{report}");
        assert!(
            report.contains("stderr: debug-status probe failed"),
            "{report}"
        );
        assert!(report.contains("## state-log"), "{report}");
        assert!(
            report.contains(&format!("location: {}", state_dir.display())),
            "{report}"
        );
        assert!(report.contains("state sample:"), "{report}");
        assert!(report.contains("pid=123"), "{report}");
        assert!(report.contains("log sample:"), "{report}");
        assert!(report.contains("second"), "{report}");

        let logged_args = fs::read_to_string(&args_log).unwrap();
        let lines = logged_args.lines().collect::<Vec<_>>();
        assert_eq!(
            lines,
            vec![
                "--output-encoding bser-v2 get-sockname",
                "--pretty debug-status"
            ]
        );

        server.join().unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn diag_report_skips_eden_watch_sanity_check() {
        let _lock = crate::test_support::env_lock().lock().unwrap();

        let root = temp_path("diag-eden-root");
        fs::create_dir_all(&root).unwrap();

        let sock = temp_path("diag-eden.sock");
        let _ = fs::remove_file(&sock);
        let server = spawn_server(&sock, &root, WatcherKind::Eden, 7);
        wait_for_socket(&sock);

        let cmd = DiagCmd {
            socket: Some(sock.clone()),
            watchman_cli_path: None,
        };
        let mut out = Vec::new();
        cmd.run_to(&mut out).await.unwrap();

        let report = String::from_utf8(out).unwrap();
        assert!(
            report.contains(&format!("## watch: {}", root.display())),
            "{report}"
        );
        assert!(report.contains("watcher: eden"), "{report}");
        assert!(report.contains("get-config: ok"), "{report}");
        assert!(report.contains("subscriptions: ok"), "{report}");
        assert!(report.contains("asserted states: ok"), "{report}");
        assert!(
            report.contains("content-hash cache stats: skipped"),
            "{report}"
        );
        assert!(
            report.contains("symlink-target cache stats: skipped"),
            "{report}"
        );
        assert!(report.contains("sanity check: skipped"), "{report}");
        assert!(report.contains("reason: EdenFS root"), "{report}");
        assert!(!report.contains("corrupt"), "{report}");
        assert!(!report.contains("missing from watchman:"), "{report}");

        server.join().unwrap();
    }

    #[test]
    fn write_section_formats_empty_success() {
        let mut out = Vec::new();
        let mut report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };

        report.write_section("empty", Ok(String::new())).unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "## empty\n(empty)\n\n");
    }

    #[test]
    fn write_section_formats_failures_without_panicking() {
        let mut out = Vec::new();
        let mut report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };

        report
            .write_section("debug-status", Err(anyhow::anyhow!("probe exploded")))
            .unwrap();

        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("## debug-status"), "{rendered}");
        assert!(rendered.contains("status: failed"), "{rendered}");
        assert!(rendered.contains("probe exploded"), "{rendered}");
    }

    #[test]
    fn watchman_env_section_redacts_sensitive_values() {
        let _lock = crate::test_support::env_lock().lock().unwrap();
        let _token_guard = EnvVarGuard::set("WATCHMAN_AUTH_TOKEN", "super-secret-token");
        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", "/tmp/watchman.sock");

        let mut out = Vec::new();
        let report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };

        let rendered = report.watchman_env_section();
        assert!(rendered.contains("status: ok"), "{rendered}");
        assert!(
            rendered.contains("WATCHMAN_SOCK=/tmp/watchman.sock"),
            "{rendered}"
        );
        assert!(
            rendered.contains("WATCHMAN_AUTH_TOKEN=<redacted>"),
            "{rendered}"
        );
        assert!(!rendered.contains("super-secret-token"), "{rendered}");
    }

    #[test]
    fn redact_watchman_env_value_only_redacts_sensitive_names() {
        assert_eq!(
            redact_watchman_env_value("WATCHMAN_SECRET_KEY", "shh"),
            "<redacted>"
        );
        assert_eq!(
            redact_watchman_env_value("WATCHMAN_SOCK", "/tmp/watchman.sock"),
            "/tmp/watchman.sock"
        );
    }

    #[test]
    fn redact_sample_line_redacts_sensitive_plaintext_and_json_values() {
        let auth_secret = "bearer-abc123";
        let password_secret = "whitespace-password";
        let bearer_secret = "Bearer abc123";
        let session_cookie = "session-cookie-value";
        let plain = format!(
            "auth_token={auth_secret} keep=visible password: hunter2 password = {password_secret} Authorization: {bearer_secret} credential=alpha credentials: beta"
        );
        let json = format!(
            r#"{{"cookie":"{session_cookie}","safe":"ok","nested":{{"apiKey":"xyz","Credential":"alpha","credentials":"beta"}}}}"#
        );

        let plain_redacted = redact_sample_line(&plain).into_owned();
        assert!(plain_redacted.contains("auth_token=<redacted>"));
        assert!(plain_redacted.contains("keep=visible"));
        assert!(plain_redacted.contains("password: <redacted>"));
        assert!(plain_redacted.contains("password = <redacted>"));
        assert!(plain_redacted.contains("Authorization: <redacted>"));
        assert!(plain_redacted.contains("credential=<redacted>"));
        assert!(plain_redacted.contains("credentials: <redacted>"));
        assert!(!plain_redacted.contains(auth_secret));
        assert!(!plain_redacted.contains(password_secret));
        assert!(!plain_redacted.contains(bearer_secret));
        assert!(!plain_redacted.contains("alpha"));
        assert!(!plain_redacted.contains("beta"));

        let json_redacted = redact_sample_line(&json).into_owned();
        assert!(json_redacted.contains(r#""cookie":"<redacted>""#));
        assert!(json_redacted.contains(r#""safe":"ok""#));
        assert!(json_redacted.contains(r#""apiKey":"<redacted>""#));
        assert!(json_redacted.contains(r#""Credential":"<redacted>""#));
        assert!(json_redacted.contains(r#""credentials":"<redacted>""#));
        assert!(!json_redacted.contains(session_cookie));
        assert!(!json_redacted.contains("xyz"));
        assert!(!json_redacted.contains("alpha"));
        assert!(!json_redacted.contains("beta"));
    }

    #[test]
    fn watch_json_details_recursively_redact_sensitive_values() {
        let mut out = Vec::new();
        let report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };
        let secret = "nested-config-secret";
        let mut rendered = String::new();

        report
            .append_watch_json_detail(
                &mut rendered,
                "get-config",
                Ok(serde_json::json!({
                    "config": {
                        "safe": "visible",
                        "nested": [{"api_token": secret}],
                    },
                })),
            )
            .unwrap();

        assert!(rendered.contains("get-config: ok"), "{rendered}");
        assert!(rendered.contains("\"safe\": \"visible\""), "{rendered}");
        assert!(
            rendered.contains("\"api_token\": \"<redacted>\""),
            "{rendered}"
        );
        assert!(!rendered.contains(secret), "{rendered}");
    }

    #[test]
    fn state_log_section_without_socket_samples_files_and_keeps_probe_failures_in_report() {
        let runtime_root =
            std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() }));
        fs::create_dir_all(&runtime_root).unwrap();

        let ok_state_dir = runtime_root.join("watchman-state");
        let _ = fs::remove_dir_all(&ok_state_dir);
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
        let _ = fs::remove_dir_all(&missing_state_dir);
        fs::create_dir_all(&missing_state_dir).unwrap();

        let mut out = Vec::new();
        let report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };

        let rendered = report.state_log_section(None).unwrap();

        assert!(rendered.contains("status: ok"), "{rendered}");
        assert!(
            rendered.contains(&format!("location: {}", ok_state_dir.display())),
            "{rendered}"
        );
        assert!(rendered.contains("state: ok"), "{rendered}");
        assert!(rendered.contains("state sample:"), "{rendered}");
        assert!(rendered.contains("clock=c:1:1"), "{rendered}");
        assert!(rendered.contains("auth_token=<redacted>"), "{rendered}");
        assert!(!rendered.contains(state_secret));
        assert!(rendered.contains("log: ok"), "{rendered}");
        assert!(
            rendered.contains(r#"{"cookie":"<redacted>","safe":"line two"}"#),
            "{rendered}"
        );
        assert!(!rendered.contains(log_secret));
        assert!(
            rendered.contains(&format!("location: {}", missing_state_dir.display())),
            "{rendered}"
        );
        assert!(rendered.contains("state: failed"), "{rendered}");
        assert!(rendered.contains("log: failed"), "{rendered}");
    }

    #[test]
    fn state_log_section_skips_unrelated_sibling_state_dirs_for_shared_runtime_roots() {
        let runtime_root = std::env::temp_dir().join(format!(
            "watchman-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        ));
        let _ = fs::remove_dir_all(&runtime_root);
        fs::create_dir_all(&runtime_root).unwrap();

        let related_state_dir = runtime_root.join("diag-state");
        fs::create_dir_all(&related_state_dir).unwrap();
        fs::write(related_state_dir.join("state"), b"state=ok\n").unwrap();

        let unrelated_state_dir = runtime_root.join("someone-else-state");
        fs::create_dir_all(&unrelated_state_dir).unwrap();
        fs::write(unrelated_state_dir.join("state"), b"secret=other\n").unwrap();

        let mut out = Vec::new();
        let report = DiagReport {
            out: &mut out,
            progress: None,
            connector: Connector::new(),
            watchman_cli_path: None,
        };

        let rendered = report
            .state_log_section(Some(&runtime_root.join("diag.sock")))
            .unwrap();

        assert!(rendered.contains(&format!("location: {}", related_state_dir.display())));
        assert!(!rendered.contains(&format!("location: {}", unrelated_state_dir.display())));
    }

    #[tokio::test]
    async fn failed_cli_probe_redacts_sensitive_stdout_and_stderr() {
        let socket = temp_path("diag-redact-probe.sock");
        let cli = temp_path("diag-redact-probe-watchman");
        fs::write(
            &cli,
            "#!/bin/sh\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\nprintf 'token=abc123\\nkeep=visible\\ncredentials: top-secret\\n'\nprintf '{\"cookie\":\"crumb\",\"safe\":\"stderr ok\"}\\n' >&2\nexit 7\nfi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&cli, perms).unwrap();

        let err = WatchmanCli::new(Some(&cli))
            .run_with_socket(&socket, ["--pretty", "debug-status"])
            .await
            .unwrap_err();
        let rendered = format!("{err:#}");
        assert!(rendered.contains("stdout: token=<redacted>"), "{rendered}");
        assert!(rendered.contains("keep=visible"), "{rendered}");
        assert!(rendered.contains("credentials: <redacted>"), "{rendered}");
        assert!(
            rendered.contains(r#"stderr: {"cookie":"<redacted>","safe":"stderr ok"}"#),
            "{rendered}"
        );
        assert!(!rendered.contains("abc123"), "{rendered}");
        assert!(!rendered.contains("top-secret"), "{rendered}");
        assert!(!rendered.contains("crumb"), "{rendered}");
    }

    #[test]
    fn diag_report_writes_progress_markers_when_configured() {
        let cmd = DiagCmd {
            socket: Some(temp_path("diag-progress.sock")),
            watchman_cli_path: None,
        };
        let mut out = Vec::new();
        let mut progress = Vec::new();

        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(cmd.run_to_with_progress(&mut out, Some(&mut progress)))
            .unwrap();

        let report = String::from_utf8(out).unwrap();
        assert!(report.contains("## discovery"), "{report}");
        assert!(report.contains("status: failed"), "{report}");

        let progress = String::from_utf8(progress).unwrap();
        assert!(progress.contains("[watchman diag] discovery"), "{progress}");
        assert!(progress.contains("[watchman diag] system"), "{progress}");
        assert!(progress.contains("[watchman diag] state-log"), "{progress}");
    }

    fn write_watchman_cli(cli: &Path, sock: &Path, args_log: &Path) {
        let payload = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({"version":"<version>","sockname": sock}),
        )
        .unwrap();
        fs::write(
            cli,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\nexit 0\nfi\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\nprintf 'debug-status probe failed\\n' >&2\nexit 7\nfi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
                args_log.display(),
                bytes_to_hex(&payload),
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(cli, perms).unwrap();
    }

    #[derive(Clone, Copy)]
    enum WatcherKind {
        Inotify,
        Eden,
    }

    impl WatcherKind {
        fn as_str(self) -> &'static str {
            match self {
                WatcherKind::Inotify => "inotify",
                WatcherKind::Eden => "eden",
            }
        }
    }

    fn spawn_server(
        sock: &Path,
        root: &Path,
        watcher: WatcherKind,
        expected_requests: usize,
    ) -> thread::JoinHandle<()> {
        let sock = sock.to_path_buf();
        let root = root.to_path_buf();
        thread::spawn(move || {
            let listener = UnixListener::bind(&sock).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            for _ in 0..expected_requests {
                let mut buf = vec![0; 64 * 1024];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                let request: Vec<serde_bser::value::Value> = serde_bser::from_slice(&buf).unwrap();
                let command = match request.first() {
                    Some(serde_bser::value::Value::ByteString(command)) => {
                        std::str::from_utf8(command.as_ref()).unwrap()
                    }
                    Some(serde_bser::value::Value::Utf8String(command)) => command.as_str(),
                    other => panic!("unexpected request command: {other:?}"),
                };
                let envelopes = match command {
                    "version" => vec![serde_json::json!({"version": "0.1.0"})],
                    "watch-list" => vec![serde_json::json!({"version": "0.1.0", "roots": [root]})],
                    "watch-project" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "watch": root,
                        "watcher": watcher.as_str(),
                    })],
                    "get-config" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "config": {"ignore_dirs": ["buck-out"]}
                    })],
                    "debug-get-subscriptions" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "root": root,
                        "subscriptions": [{"name": "sub-main", "deferred": false}],
                        "unilateral_info": {"queued": 0}
                    })],
                    "debug-get-asserted-states" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "root": root,
                        "states": ["busy"]
                    })],
                    "debug-contenthash" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "items": 1,
                        "maxItems": 256,
                        "hits": 2,
                        "misses": 3,
                        "evictions": 0
                    })],
                    "debug-symlink-target-cache" => vec![serde_json::json!({
                        "version": "0.1.0",
                        "items": 0,
                        "maxItems": 256,
                        "hits": 0,
                        "misses": 1,
                        "evictions": 0
                    })],
                    "query" => vec![diag_query_result(&root)],
                    other => panic!("unexpected request: {other}"),
                };
                for envelope in envelopes {
                    match Encoding::BserV2 {
                        Encoding::Json => unreachable!(),
                        Encoding::BserV1 | Encoding::BserV2 => {
                            let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                            std::io::Write::write_all(&mut stream, &bytes).unwrap();
                        }
                    }
                }
            }
        })
    }

    fn diag_query_result(root: &Path) -> serde_json::Value {
        let hello = query_file_entry(root, "hello.txt");
        let config = query_file_entry(root, ".watchmanconfig");

        serde_json::json!({
            "version": "0.1.0",
            "is_fresh_instance": true,
            "clock": "c:0:1",
            "files": [hello, config],
        })
    }

    fn query_file_entry(root: &Path, name: &str) -> serde_json::Value {
        let metadata = fs::metadata(root.join(name)).unwrap();
        #[cfg(unix)]
        let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
        #[cfg(not(unix))]
        let inode = 0;
        #[cfg(unix)]
        let mode = std::os::unix::fs::MetadataExt::mode(&metadata) as u64;
        #[cfg(not(unix))]
        let mode = 0;
        #[cfg(unix)]
        let mtime = std::os::unix::fs::MetadataExt::mtime(&metadata);
        #[cfg(not(unix))]
        let mtime = 0;

        serde_json::json!({
            "name": name,
            "mode": mode,
            "size": metadata.len(),
            "mtime": mtime,
            "oclock": "c:0:1",
            "ino": inode,
        })
    }

    fn wait_for_socket(sock: &Path) {
        for _ in 0..50 {
            if sock.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("socket was not created: {}", sock.display());
    }

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "watchman-diag-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_file(&path);
        path
    }

    fn prepend_path(bin_dir: &Path) -> OsString {
        let mut paths = vec![bin_dir.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(paths).unwrap()
    }

    fn bytes_to_hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            let _ = write!(&mut out, "{:02x}", b);
        }
        out
    }
}
