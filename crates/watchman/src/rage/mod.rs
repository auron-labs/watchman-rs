/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(feature = "fb")]
use std::ffi::OsString;
#[cfg(feature = "fb")]
use std::fs::DirEntry;
#[cfg(feature = "fb")]
use std::fs::File;
#[cfg(feature = "fb")]
use std::io;
#[cfg(feature = "fb")]
use std::io::BufRead;
#[cfg(feature = "fb")]
use std::io::BufReader;
#[cfg(feature = "fb")]
use std::io::Write;
#[cfg(feature = "fb")]
use std::path::Path;
use std::path::PathBuf;

#[cfg(feature = "fb")]
use crate::CanonicalPath;
#[cfg(feature = "fb")]
use crate::Client;
#[cfg(feature = "fb")]
use crate::Connector;
#[cfg(feature = "fb")]
use crate::Endpoint;
#[cfg(feature = "fb")]
use crate::ResolvedRoot;
#[cfg(feature = "fb")]
use crate::diag::WatchmanCli;
#[cfg(feature = "fb")]
use crate::diag::connector_from_cli_overrides;
#[cfg(feature = "fb")]
use crate::prelude::GetConfigRequest;
use anyhow::Result;
#[cfg(feature = "fb")]
use duct::Expression;
use structopt::StructOpt;
#[cfg(feature = "fb")]
use sysinfo::System;
#[cfg(all(feature = "fb", target_os = "linux"))]
use tabular::Table;
#[cfg(all(feature = "fb", target_os = "linux"))]
use tabular::row;

#[cfg(feature = "fb")]
mod facebook;
#[cfg(feature = "fb")]
mod stream;

#[cfg(feature = "fb")]
use self::stream::Stream;
#[cfg(feature = "fb")]
use crate::audit::AuditOption;

#[cfg(feature = "fb")]
// Wrapper type around [`duct::Expression`] to provide better error messages
struct RageExpression {
    expr: Expression,
    cmd: &'static str,
}

#[cfg(feature = "fb")]
impl RageExpression {
    fn new(expr: Expression, cmd: &'static str) -> Self {
        Self {
            expr: expr.stderr_to_stdout(),
            cmd,
        }
    }

    fn config<T: FnOnce(Expression) -> Expression>(mut self, fun: T) -> Self {
        self.expr = fun(self.expr);
        self
    }

    fn read(&self) -> String {
        self.expr.read().map_or_else(
            |e| format!("Failed to run '{}': {:?}", self.cmd, e),
            |x| x.trim().to_string(),
        )
    }

    fn read_unchecked(&self) -> String {
        self.expr.unchecked().read().map_or_else(
            |e| format!("Failed to run '{}': {:?}", self.cmd, e),
            |x| x.trim().to_string(),
        )
    }
}

#[cfg(feature = "fb")]
macro_rules! cmd {
    ($program:expr $(, $arg:expr )* $(,)? ) => {
        RageExpression::new(duct::cmd!($program, $($arg),*), stringify!($program $($arg)*))
    };
}

#[cfg(unix)]
#[cfg(feature = "fb")]
fn getuid() -> nix::unistd::Uid {
    nix::unistd::getuid()
}

#[cfg(feature = "fb")]
struct WatchmanRage {
    stream: Stream,
    connector: Connector,
    watchman_cli: WatchmanCli,
}

#[cfg(feature = "fb")]
impl WatchmanRage {
    async fn new(connector: Connector, watchman_cli: WatchmanCli) -> Self {
        let hostname = System::host_name();
        let stream = Stream::new(hostname);

        Self {
            stream,
            connector,
            watchman_cli,
        }
    }

    fn empty_line(&mut self) -> Result<()> {
        writeln!(self.stream)?;
        Ok(())
    }

    async fn run(&mut self) -> Result<()> {
        self.print_system_info()?;
        self.empty_line()?;
        self.print_package_version()?;
        self.empty_line()?;
        self.print_cli_version()?;
        self.empty_line()?;
        self.print_watchman_env()?;
        self.empty_line()?;
        #[cfg(target_os = "linux")]
        {
            self.print_inotify()?;
            self.empty_line()?;
        }
        #[cfg(target_os = "macos")]
        {
            self.print_launchd_info()?;
            self.empty_line()?;
        }
        self.print_state_info()?;
        self.empty_line()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.print_running_watchman()?;
            self.empty_line()?;
        }
        self.print_watchman_service_info().await?;
        self.empty_line()?;
        Ok(())
    }

    fn print_system_info(&mut self) -> Result<()> {
        macro_rules! write_or_unknown {
            ($out: expr, $fmt: expr, $value: expr) => {
                writeln!($out, $fmt, $value.as_deref().unwrap_or("<unknown>"))
            };
        }

        // Note: OS & Arch here are set at compile time, which can be inaccurate in some cases (Apple Silicon)
        writeln!(self.stream, "Platform: {}", std::env::consts::OS)?;
        writeln!(
            self.stream,
            "Arch (Compile Time): {}",
            std::env::consts::ARCH
        )?;
        write_or_unknown!(self.stream, "Hostname: {}", System::host_name())?;
        write_or_unknown!(self.stream, "Release: {}", System::name())?;
        write_or_unknown!(self.stream, "System Version: {}", System::os_version())?;
        write_or_unknown!(self.stream, "Kernel Version: {}", System::kernel_version())?;
        #[cfg(unix)]
        writeln!(self.stream, "Running watchman as UID: {}", getuid())?;

        Ok(())
    }

    #[cfg(unix)]
    fn print_package_version(&mut self) -> Result<()> {
        let rpm_version = package_query(&["watchman", "fb-watchman"], |package| {
            cmd!("rpm", "-q", package).read_unchecked()
        });

        writeln!(
            self.stream,
            "RPM package version (rpm -q watchman): {}",
            rpm_version
        )?;
        Ok(())
    }

    #[cfg(windows)]
    fn print_package_version(&mut self) -> Result<()> {
        let chocolatey_version = package_query(&["watchman", "fb.watchman"], |package| {
            cmd!("clist", "-lr", package).read_unchecked()
        });

        writeln!(
            self.stream,
            "Chocolatey package version (clist -lr watchman): {}",
            chocolatey_version
        )?;
        Ok(())
    }

    fn print_cli_version(&mut self) -> Result<()> {
        let cli = std::env::current_exe()?;
        writeln!(
            self.stream,
            "CLI version (current watchman --no-spawn -V): {}",
            RageExpression::new(
                duct::cmd!(cli, "--no-spawn", "-V"),
                "current watchman --no-spawn -V"
            )
            .read()
        )?;
        Ok(())
    }

    fn print_watchman_env(&mut self) -> Result<()> {
        let vars = std::env::vars()
            .filter(|(k, _)| k.starts_with("WATCHMAN_"))
            .collect::<Vec<_>>();

        if !vars.is_empty() {
            writeln!(
                self.stream,
                "WARNING: The following Watchman related environment variables are set (this is unusual and may cause problems):"
            )?;

            for (k, v) in vars.iter() {
                writeln!(self.stream, "{}={}", k, v)?;
            }
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn print_inotify(&mut self) -> Result<()> {
        let mut table =
            Table::new("{:<} {:<} {:<} {:<}").with_row(row!("PID", "EXE", "FD", "WATCHES"));

        macro_rules! bail {
            ($e: expr) => {
                match $e {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            };
        }
        let procs = match std::fs::read_dir("/proc") {
            Ok(c) => c,
            Err(e) => {
                writeln!(self.stream, "Unable to crawl inotify information: {:?}", e)?;
                return Ok(());
            }
        };
        for proc in procs {
            let proc = bail!(proc).path();
            let content = bail!(std::fs::read_dir(proc.join("fd")));
            let exe = std::fs::read_link(proc.join("exe")).map(|x| x.display().to_string());
            let exe = exe.as_deref().unwrap_or("<unknown>");

            for entry in content {
                let fd = bail!(entry).path();
                let target = bail!(std::fs::read_link(&fd));
                if target.display().to_string() != "anon_inode:inotify" {
                    continue;
                }

                if let Some(fdnum) = fd.file_name() {
                    let fdinfo = proc.join("fdinfo").join(fdnum);
                    let fdinfo = bail!(std::fs::read_to_string(fdinfo));
                    let fdnum = fdnum.to_string_lossy();
                    let pid = proc
                        .file_name()
                        .map_or_else(|| "<unknown>".into(), |x| x.to_string_lossy());

                    if fdinfo.is_empty() {
                        table.add_row(row!(pid, exe, fdnum, "<unknown>"));
                    } else {
                        let watches = fdinfo
                            .lines()
                            .filter(|line| line.starts_with("inotify wd:"))
                            .count();
                        table.add_row(row!(pid, exe, fdnum, watches));
                    }
                }
            }
        }

        writeln!(self.stream, "Inotify watch information")?;
        writeln!(self.stream, "{}", table)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn print_launchd_info(&mut self) -> Result<()> {
        writeln!(self.stream, "Launchd info:")?;
        writeln!(
            self.stream,
            "{}",
            cmd!("launchctl", "list", "com.github.facebook.watchman").read()
        )?;

        writeln!(self.stream, "launchd.log samples:")?;
        match File::open("/var/log/com.apple.xpc.launchd/launchd.log") {
            Ok(file) => {
                let watchman_lines = BufReader::new(file)
                    .lines()
                    .filter_map(|result| {
                        if let Ok(line) = result {
                            if line.contains("com.github.facebook.watchman") {
                                return Some(line);
                            }
                        }
                        None
                    })
                    .take(40); // Limit log entries printed to avoid flooding the rage

                for line in watchman_lines {
                    writeln!(self.stream, "{}", line)?;
                }
            }
            Err(e) => {
                writeln!(self.stream, "Failed to open launchd.log: {}", e)?;
            }
        }

        Ok(())
    }

    fn print_state_info(&mut self) -> Result<()> {
        // construct all possible state directories
        let mut roots: Vec<PathBuf> = vec![
            "/var/facebook/watchman".into(),
            "/opt/facebook/var/run/watchman".into(),
            "/opt/facebook/watchman/var/run/watchman".into(),
        ];

        if let Ok(path) = std::env::var("TEMP") {
            roots.push(path.into());
        }
        if let Ok(path) = std::env::var("TMP") {
            roots.push(path.into());
        }

        /// Are there any file ends with `-state` name in there
        fn get_state_dirs(p: &Path) -> Vec<DirEntry> {
            if let Ok(content) = std::fs::read_dir(p) {
                content
                    .filter_map(|entry| {
                        if let Ok(entry) = entry {
                            if entry.file_name().to_string_lossy().ends_with("-state") {
                                Some(entry)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        }

        fn print_state_dir(out: &mut Stream, state: &Path) -> Result<()> {
            let state_file = state.join("state");
            writeln!(out, "State information from {}\n", state.display())?;
            writeln!(out, "State file: {}", state_file.display())?;

            if let Ok(content) = std::fs::read_to_string(state_file) {
                writeln!(out, "{}", content)?;
            }

            let log_file = state.join("log");
            if let Ok(lines) = {
                File::open(&log_file).and_then(|file| {
                    // We prefer `.split` here instead of `.lines` since the log
                    // file may contain invalid utf-8 characters.
                    BufReader::new(file)
                        .split(b'\n')
                        .collect::<io::Result<Vec<_>>>()
                })
            } {
                writeln!(out, "Log samples: {}", log_file.display())?;

                for line in lines.into_iter().rev().take(300).rev() {
                    writeln!(out, "{}", String::from_utf8_lossy(&line).trim())?;
                }
            }

            Ok(())
        }

        for root in roots.iter() {
            let dirs = get_state_dirs(root);
            for state in dirs {
                print_state_dir(&mut self.stream, &state.path())?;
            }
        }

        #[cfg(windows)]
        if let Ok(path) = std::env::var("LOCALAPPDATA") {
            let windows_state = PathBuf::from(&path).join("watchman");
            print_state_dir(&mut self.stream, &windows_state)?;
        }

        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn print_running_watchman(&mut self) -> Result<()> {
        let lines = duct::cmd!("ps", "-ef").read()?;

        writeln!(self.stream, "Running Watchman Processes")?;
        for line in lines.lines() {
            if line.contains("watchman") {
                writeln!(self.stream, "{}", line)?;
            }
        }

        Ok(())
    }

    async fn print_watchman_service_info(&mut self) -> Result<()> {
        // Do not run if we are in sudo
        #[cfg(unix)]
        if getuid().is_root() && std::env::var("SUDO_UID").is_ok() {
            return Ok(());
        }

        // TODO: connect timeself.stream
        let endpoint = self.connector.resolve_endpoint().await?;
        let socket = endpoint_path(&endpoint);
        let client = Connector::default()
            .endpoint(endpoint.clone())
            .connect()
            .await?;
        let version = client.version().await?;

        writeln!(self.stream, "Watchman service information:")?;
        writeln!(self.stream, "{:?}", version)?;
        writeln!(self.stream, "Status:\n")?;

        writeln!(
            self.stream,
            "{}",
            self.read_watchman_debug_command(socket, ["--pretty", "debug-status"])
                .await
        )?;

        // TODO(zeyi): it's probably better if this can return `ResolvedRoot`
        let watches = client.watch_list().await?.roots;
        writeln!(self.stream, "Watches:")?;
        for watch in watches.iter() {
            writeln!(self.stream, "- {}", watch.display())?;
        }

        for watch in watches.iter() {
            writeln!(self.stream)?;

            let option = AuditOption {
                crawl_limit: Some(256),
                silent: true,
                ..Default::default()
            };
            if let Err(e) = crate::audit::audit_repo(&mut self.stream, &client, watch, option).await
            {
                writeln!(
                    self.stream,
                    "Failed to sanity check {}: {:?}",
                    watch.display(),
                    e
                )?;
            }
            writeln!(self.stream)?;

            self.collect_watch_info(socket, &client, watch).await.ok();
        }

        Ok(())
    }

    async fn check_watchman_config(&mut self, client: &Client, root: &ResolvedRoot) -> Result<()> {
        let repo_root = root.project_root();
        // We are not using `client.get_config()` method to examine the
        // configuration currently used in Watchman server because it is typed
        // and we may need to compare fields that is not yet included in the struct definition.
        let repo_config: serde_json::Value = client
            .generic_request(GetConfigRequest("get-config", repo_root.into()))
            .await?;
        let watchmanconfig_file = repo_root.join(".watchmanconfig");
        let watchmanconfig = std::fs::read_to_string(&watchmanconfig_file)?;
        let watchmanconfig: serde_json::Value = serde_json::from_str(&watchmanconfig)?;

        if let Some(repo_config) = repo_config.get("config") {
            if repo_config != &watchmanconfig {
                writeln!(
                    self.stream,
                    "Watchman root {} is using this configuration:\n {}",
                    repo_root.display(),
                    repo_config
                )?;
                writeln!(
                    self.stream,
                    "'{}' has this configuration:\n{}",
                    watchmanconfig_file.display(),
                    watchmanconfig
                )?;
                writeln!(
                    self.stream,
                    "** You should run: `watchman watch-del {}; watchman watch {}` to reload .watchmanconfig **",
                    repo_root.display(),
                    repo_root.display()
                )?;
            }
        } else {
            writeln!(
                self.stream,
                "Failed to retireve configuration from Watchman. Not checking if configuration matches on-disk setting"
            )?;
        }

        Ok(())
    }

    async fn collect_watch_info(
        &mut self,
        socket: &Path,
        client: &Client,
        repo: &Path,
    ) -> Result<()> {
        let root = match client
            .resolve_root(CanonicalPath::with_canonicalized_path(repo.into()))
            .await
        {
            Ok(root) => root,
            Err(e) => {
                writeln!(
                    self.stream,
                    "Failed to resolve repo root for '{}': {:?}\n",
                    repo.display(),
                    e
                )?;
                return Ok(());
            }
        };

        if let Err(e) = self.check_watchman_config(client, &root).await {
            writeln!(
                self.stream,
                "Failed to check Watchman configuration for '{}': {:?}\n",
                repo.display(),
                e
            )?;
        }

        if root.watcher() != "eden" {
            writeln!(self.stream, "Sparse configuration for {}", repo.display())?;
            writeln!(
                self.stream,
                "{}\n",
                cmd!("hg", "sparse").config(|c| c.dir(repo)).read()
            )?;

            // TODO(zeyi): we could migrate this into using the watchman connection,
            // but we need to define the struct first
            writeln!(
                self.stream,
                "Content hash cache stats for {}",
                repo.display()
            )?;
            writeln!(
                self.stream,
                "{}\n",
                self.read_watchman_debug_command(
                    socket,
                    [
                        OsString::from("debug-contenthash"),
                        repo.as_os_str().to_os_string()
                    ],
                )
                .await
            )?;

            writeln!(
                self.stream,
                "Symlink target cache stats for {}",
                repo.display()
            )?;
            writeln!(
                self.stream,
                "{}\n",
                self.read_watchman_debug_command(
                    socket,
                    [
                        OsString::from("debug-symlink-target-cache"),
                        repo.as_os_str().to_os_string(),
                    ],
                )
                .await
            )?;
        }

        writeln!(self.stream, "Subscriptions for {}", repo.display())?;
        writeln!(
            self.stream,
            "{}\n",
            self.read_watchman_debug_command(
                socket,
                [
                    OsString::from("debug-get-subscriptions"),
                    repo.as_os_str().to_os_string(),
                ],
            )
            .await
        )?;

        writeln!(self.stream, "Asserted states for {}", repo.display())?;
        writeln!(
            self.stream,
            "{}\n",
            self.read_watchman_debug_command(
                socket,
                [
                    OsString::from("debug-get-asserted-states"),
                    repo.as_os_str().to_os_string(),
                ],
            )
            .await
        )?;

        Ok(())
    }

    async fn read_watchman_debug_command<I, S>(&self, socket: &Path, args: I) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.watchman_cli
            .run_with_socket(socket, args)
            .await
            .unwrap_or_else(|e| format!("{e:#}"))
    }

    fn wait(self) {
        self.stream.wait();
    }
}

#[cfg(feature = "fb")]
fn endpoint_path(endpoint: &Endpoint) -> &Path {
    match endpoint {
        #[cfg(unix)]
        Endpoint::UnixSocket(path) => path,
        #[cfg(windows)]
        Endpoint::NamedPipe(path) => path,
    }
}

#[derive(StructOpt, Debug)]
#[structopt(
    name = "rage",
    bin_name = "watchman rage",
    about = "Legacy diagnostic command; use `watchman diag` for shareable diagnostics"
)]
pub struct RageCmd {
    #[structopt(long = "socket", parse(from_os_str))]
    socket: Option<PathBuf>,

    #[structopt(long = "watchman-cli-path", parse(from_os_str))]
    watchman_cli_path: Option<PathBuf>,
}

#[cfg(feature = "fb")]
fn package_query<T>(packages: &[&'static str], query: T) -> String
where
    T: Fn(&'static str) -> String,
{
    for package in packages {
        let result = query(package);
        let missing = result.contains("is not installed")
            || result.contains("No packages found matching")
            || result.contains("Unable to find package");

        if !missing {
            return result;
        }
    }

    query(packages[0])
}

impl RageCmd {
    #[cfg(feature = "fb")]
    fn connector(&self) -> Connector {
        connector_from_cli_overrides(self.socket.as_deref(), self.watchman_cli_path.as_deref())
    }

    #[cfg(not(feature = "fb"))]
    pub async fn run(&self) -> Result<()> {
        let _ = (&self.socket, &self.watchman_cli_path);
        println!(
            "watchman rage is unavailable in this build; use `watchman diag` for shareable diagnostics."
        );
        Ok(())
    }

    #[cfg(feature = "fb")]
    pub async fn run(&self) -> Result<()> {
        let mut rage = WatchmanRage::new(
            self.connector(),
            WatchmanCli::new(self.watchman_cli_path.as_deref()),
        )
        .await;
        rage.run().await?;
        rage.wait();

        Ok(())
    }
}

#[cfg(all(test, feature = "fb"))]
mod tests {
    use super::*;

    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::thread;

    use crate::protocol::{Encoding, ProtocolState};

    struct EnvVarGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
            let old = std::env::var_os(key);
            // Test-local PATH mutation is required to force connector discovery.
            unsafe { std::env::set_var(key, value) };
            Self { key, old }
        }

        fn unset(key: &'static str) -> Self {
            let old = std::env::var_os(key);
            // Test-local env clearing keeps discovery on the public CLI path.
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
    async fn rage_service_info_uses_connector_discovery_and_watch_list() {
        let _lock = crate::test_support::env_lock().lock().unwrap();
        let sock = temp_path("rage.sock");
        let _ = fs::remove_file(&sock);
        let server = spawn_server(&sock, ProtocolState::default(), 2);
        wait_for_socket(&sock);

        let bin_dir = temp_path("rage-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let args_log = temp_path("rage.args");
        let cli_path = bin_dir.join("watchman");
        write_watchman_cli(&cli_path, &sock, &args_log);

        let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");
        let _path_guard = EnvVarGuard::set("PATH", prepend_path(&bin_dir));

        let mut rage = WatchmanRage {
            stream: Stream::new(None),
            connector: RageCmd {
                socket: None,
                watchman_cli_path: Some(cli_path.clone()),
            }
            .connector(),
            watchman_cli: WatchmanCli::new(Some(cli_path.as_path())),
        };
        rage.print_watchman_service_info().await.unwrap();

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
    async fn rage_service_info_explicit_socket_overrides_watchman_sock() {
        let _lock = crate::test_support::env_lock().lock().unwrap();
        let sock = temp_path("rage-explicit.sock");
        let _ = fs::remove_file(&sock);
        let server = spawn_server(&sock, ProtocolState::default(), 2);
        wait_for_socket(&sock);

        let bin_dir = temp_path("rage-explicit-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let args_log = temp_path("rage-explicit.args");
        write_watchman_cli(&bin_dir.join("watchman"), &sock, &args_log);

        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", temp_path("bogus.sock"));
        let _path_guard = EnvVarGuard::set("PATH", prepend_path(&bin_dir));

        let mut rage = WatchmanRage {
            stream: Stream::new(None),
            connector: RageCmd {
                socket: Some(sock.clone()),
                watchman_cli_path: None,
            }
            .connector(),
            watchman_cli: WatchmanCli::new(None),
        };
        rage.print_watchman_service_info().await.unwrap();

        let logged_args = fs::read_to_string(&args_log).unwrap();
        assert_eq!(logged_args.trim(), "--pretty debug-status");

        server.join().unwrap();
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
                "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\nexit 0\nfi\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\nprintf 'debug-status ok\\n'\nexit 0\nfi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
                args_log.display(),
                bytes_to_hex(&payload),
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(cli, perms).unwrap();
    }

    fn spawn_server(
        sock: &Path,
        mut state: ProtocolState,
        expected_requests: usize,
    ) -> thread::JoinHandle<()> {
        let sock = sock.to_path_buf();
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
                let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
                let envelopes = state.handle_request(&request, sock.to_str().unwrap());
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
            "watchman-rage-test-{}-{}",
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
            use std::fmt::Write;
            let _ = write!(&mut out, "{:02x}", b);
        }
        out
    }
}
