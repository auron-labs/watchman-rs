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

use crate::Connector;
use crate::prelude::*;
use ahash::AHashMap;
use jwalk::WalkDir;
use serde::Deserialize;
use structopt::StructOpt;

#[derive(StructOpt, Debug)]
#[structopt(
    name = "audit",
    bin_name = "watchman audit",
    about = "Audit Watchman's in-memory database with the filesystem"
)]
pub struct AuditCmd {
    #[structopt(name = "path", parse(from_os_str))]
    path: PathBuf,

    #[structopt(long = "socket", parse(from_os_str))]
    socket: Option<PathBuf>,

    #[structopt(long = "watchman-cli-path", parse(from_os_str))]
    watchman_cli_path: Option<PathBuf>,

    #[structopt(
        long = "settle_period",
        about = "milliseconds to wait for filesystem change notifications to settle"
    )]
    settle_period_ms: Option<u64>,

    #[structopt(
        long = "settle_timeout",
        about = "fail query if settle_timeout milliseconds elapses before settle_period is reached"
    )]
    settle_timeout_ms: Option<u64>,

    #[structopt(
        long = "sync_timeout",
        about = "seconds to wait for Watchman query result",
        default_value = "120"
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

// Skip cookies when diffing.
fn is_cookie<T: AsRef<Path>>(name: T) -> bool {
    name.as_ref()
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with(".watchman-cookie-"))
}

#[cfg(windows)]
/// Windows epoch starts at 1601-01-01 00:00:00 UTC. This function converts
/// Windows epoch time to Unix epoch time. 0x019DB1DED53E8000 is Windows epoch
/// fo 1970-01-01 00:00:00 UTC.
fn from_windows_epoch(epoch: i64) -> i64 {
    (epoch - 0x019DB1DED53E8000) / 10_000_000
}

#[derive(Debug)]
pub struct AuditOption {
    pub settle_period_ms: Option<u64>,
    pub settle_timeout_ms: Option<u64>,
    pub sync_timeout_secs: u64,
    pub silent: bool,
}

impl Default for AuditOption {
    fn default() -> Self {
        AuditOption {
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: 120,
            silent: false,
        }
    }
}

pub async fn audit_repo(
    out: &mut (dyn Write + Send + Sync),
    client: &Client,
    repo: &Path,
    option: AuditOption,
) -> anyhow::Result<()> {
    let resolved = Arc::new(
        client
            .resolve_root(CanonicalPath::canonicalize(repo)?)
            .await?,
    );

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

    let config = client.get_config(&resolved).await?;
    let mut ignore_dirs = config.ignore_dirs.unwrap_or_default().clone();

    // TODO: This list is duplicated in the Watchman query below.
    ignore_dirs.push(".hg".into());
    ignore_dirs.push(".git".into());
    ignore_dirs.push(".svn".into());

    let filesystem_state_handle = {
        let resolved = resolved.clone();
        let silent = option.silent;
        tokio::spawn(async move {
            let mut filesystem_state: AHashMap<PathBuf, std::fs::Metadata> = AHashMap::new();

            let start_crawl = Instant::now();

            // Allocate outside the loop to save time.
            let resolved_path = Arc::new(resolved.path());

            let resolved_path_copy = resolved_path.clone();
            let walk_dir = WalkDir::new(&*resolved_path)
                .skip_hidden(false)
                .process_read_dir(move |_depth, path, _read_dir_state, children| {
                    let resolved_path: &Path = resolved_path_copy.as_ref();
                    let from_root = match path.strip_prefix(resolved_path) {
                        Ok(from_root) => from_root,
                        Err(_) => {
                            return;
                        }
                    };

                    if from_root == Path::new("") {
                        children.retain(|child| match child {
                            Ok(child) => {
                                ignore_dirs.iter().all(|i| i.as_os_str() != child.file_name)
                            }
                            Err(_) => true,
                        });
                    }
                });

            for entry in walk_dir {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        if !silent {
                            eprintln!("error while traversing directory: {}", err);
                        }
                        continue;
                    }
                };

                let entry_path = entry.path();
                let relpath = match entry_path.strip_prefix(&*resolved_path) {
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

                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(err) => {
                        if err.io_error().map(|e| e.kind() == ErrorKind::NotFound) != Some(true)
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
            // Watchman doesn't return information about the root, so remove it here.
            filesystem_state.remove(&PathBuf::new());
            if !silent {
                eprintln!("Crawled filesystem in {:?}", start_crawl.elapsed());
            }

            filesystem_state
        })
    };

    let start_query = Instant::now();

    // Do not ignore fresh instance results: the goal is to validate the
    // correctness of query results against the filesystem state, no
    // matter what happened in the crawler.

    use Expr::*;
    let result = client
        .query::<AuditQueryResult>(
            &resolved,
            QueryRequestCommon {
                expression: Some(All(vec![
                    Exists,
                    Not(Box::new(Any(vec![
                        DirName(DirNameTerm {
                            path: ".git".into(),
                            depth: None,
                        }),
                        DirName(DirNameTerm {
                            path: ".hg".into(),
                            depth: None,
                        }),
                        DirName(DirNameTerm {
                            path: ".svn".into(),
                            depth: None,
                        }),
                        Name(NameTerm {
                            paths: vec![".git".into()],
                            wholename: true,
                        }),
                        Name(NameTerm {
                            paths: vec![".svn".into()],
                            wholename: true,
                        }),
                        Name(NameTerm {
                            paths: vec![".hg".into()],
                            wholename: true,
                        }),
                    ]))),
                ])),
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
        .await;

    let result = match result {
        Ok(result) => result,
        Err(err) => {
            writeln!(out, "Error during Watchman query: {}", err)?;
            // Use a different error code for Watchman query errors, including timeouts, so they can be differentiated by audit logging.
            std::process::exit(2);
        }
    };

    writeln!(
        out,
        "Queried Watchman in {:?} (is_fresh_instance = {}, clock = {:?}, version = {})",
        start_query.elapsed(),
        result.is_fresh_instance,
        result.clock,
        result.version
    )?;
    if let Some(debug) = result.debug {
        if let Some(cookie_files) = debug.cookie_files {
            writeln!(out, "    cookie files: {:?}", cookie_files)?;
        }
    }

    let filesystem_state = filesystem_state_handle.await.unwrap();

    let diff_start = Instant::now();

    let watchman_files = match result.files {
        Some(files) => files,
        None => {
            return Err(anyhow::anyhow!("No files set in result"));
        }
    };

    let mut any_differences = false;
    let mut phantoms = vec![];
    let mut missing = vec![];

    let mut watchman_state: AHashMap<&Path, &AuditQueryResult> =
        AHashMap::with_capacity(watchman_files.len());
    for watchman_file in &watchman_files {
        let filename = &*watchman_file.name;
        // Skip cookies when diffing.
        if is_cookie(filename) {
            continue;
        }
        watchman_state.insert(filename, watchman_file);

        let metadata = match filesystem_state.get(filename) {
            Some(metadata) => metadata,
            None => {
                phantoms.push(watchman_file);
                continue;
            }
        };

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

        if !diffs.is_empty() {
            writeln!(
                out,
                "Conflicting information for {}:",
                watchman_file.name.display()
            )?;
            for diff in diffs {
                writeln!(out, "  {}", diff)?;
            }
            writeln!(out, "  oclock is {:?}", *watchman_file.oclock)?;
            any_differences = true;
        }
    }

    for (path, val) in &filesystem_state {
        if is_cookie(path) {
            continue;
        }
        if !watchman_state.contains_key(&path.as_path()) {
            missing.push((path, val));
        }
    }

    phantoms.sort_by(|x, y| x.name.cmp(&y.name));
    missing.sort_by(|x, y| x.0.cmp(y.0));

    if !phantoms.is_empty() {
        writeln!(
            out,
            "There are {} items reported by watchman not on the filesystem:",
            phantoms.len()
        )?;
        for phantom in &phantoms {
            writeln!(out, "  {}", phantom.name.display())?;
        }
        any_differences = true;
    }

    if !missing.is_empty() {
        writeln!(
            out,
            "There are {} items on the filesystem not reported by watchman:",
            missing.len()
        )?;
        for (path, _) in &missing {
            writeln!(out, "  {}", path.display())?;
        }
        any_differences = true;
    }

    if any_differences {
        // This is dumb, but Rust doesn't have a standard way to return
        // nonzero exit codes yet.
        std::process::exit(1);
    }

    writeln!(out, "Diffed in {:#?}", diff_start.elapsed())?;

    Ok(())
}

impl AuditCmd {
    fn connector(&self) -> Connector {
        let mut connector = if let Some(socket) = self.socket.as_ref() {
            Connector::default().unix_domain_socket(socket)
        } else {
            Connector::new()
        };
        if let Some(path) = self.watchman_cli_path.as_ref() {
            connector = connector.watchman_cli_path(path);
        }
        connector
    }

    fn to_audit_option(&self) -> AuditOption {
        AuditOption {
            settle_period_ms: self.settle_period_ms,
            settle_timeout_ms: self.settle_timeout_ms,
            sync_timeout_secs: self.sync_timeout_secs,
            silent: false,
        }
    }

    pub async fn run(&self) -> anyhow::Result<()> {
        let client = self.connector().connect().await?;
        let mut out = std::io::stdout();

        audit_repo(&mut out, &client, &self.path, self.to_audit_option()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::path::{Path, PathBuf};
    use std::thread;

    use crate::protocol::Encoding;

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
    async fn audit_run_uses_connector_get_sockname_discovery() {
        let _lock = crate::test_support::env_lock().lock().unwrap();
        let root = temp_path("audit-root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();

        let sock = temp_path("audit.sock");
        let _ = fs::remove_file(&sock);
        let server = spawn_server(&sock, &root, 3);
        wait_for_socket(&sock);

        let bin_dir = temp_path("audit-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let args_log = temp_path("audit.args");
        write_watchman_cli(&bin_dir.join("watchman"), &sock, &args_log);

        let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");
        let _path_guard = EnvVarGuard::set("PATH", prepend_path(&temp_path("audit-empty-bin")));

        let cmd = AuditCmd {
            path: root,
            socket: None,
            watchman_cli_path: Some(bin_dir.join("watchman")),
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: 120,
        };
        cmd.run().await.unwrap();

        let logged_args = fs::read_to_string(&args_log).unwrap();
        assert_eq!(logged_args.trim(), "--output-encoding bser-v2 get-sockname");

        server.join().unwrap();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn audit_run_explicit_socket_overrides_watchman_sock() {
        let _lock = crate::test_support::env_lock().lock().unwrap();
        let root = temp_path("audit-explicit-socket-root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        fs::write(root.join("hello.txt"), b"hello\n").unwrap();

        let sock = temp_path("audit-explicit.sock");
        let _ = fs::remove_file(&sock);
        let server = spawn_server(&sock, &root, 3);
        wait_for_socket(&sock);

        let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", temp_path("bogus.sock"));

        let cmd = AuditCmd {
            path: root,
            socket: Some(sock.clone()),
            watchman_cli_path: None,
            settle_period_ms: None,
            settle_timeout_ms: None,
            sync_timeout_secs: 120,
        };
        cmd.run().await.unwrap();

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
                "#!/bin/sh\nprintf '%s\n' \"$*\" > \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\nexit 0\nfi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
                args_log.display(),
                bytes_to_hex(&payload),
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(cli).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(cli, perms).unwrap();
    }

    fn spawn_server(sock: &Path, root: &Path, expected_requests: usize) -> thread::JoinHandle<()> {
        let sock = sock.to_path_buf();
        let root = root.to_path_buf();
        thread::spawn(move || {
            let listener = UnixListener::bind(&sock).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            for index in 0..expected_requests {
                let mut buf = vec![0; 64 * 1024];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                let envelopes = match index {
                    0 => vec![serde_json::json!({
                        "version": "<version>",
                        "watch": root,
                        "watcher": "inotify",
                    })],
                    1 => vec![serde_json::json!({
                        "version": "<version>",
                        "config": {},
                    })],
                    _ => vec![audit_query_result(&root)],
                };
                for envelope in envelopes {
                    write_envelope(&mut stream, Encoding::BserV2, &envelope);
                }
            }
        })
    }

    fn audit_query_result(root: &Path) -> serde_json::Value {
        let hello = query_file_entry(root, "hello.txt");
        let config = query_file_entry(root, ".watchmanconfig");

        serde_json::json!({
            "version": "<version>",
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

    fn write_envelope(
        stream: &mut StdUnixStream,
        encoding: Encoding,
        envelope: &serde_json::Value,
    ) {
        match encoding {
            Encoding::Json => {
                let mut text = serde_json::to_vec(envelope).unwrap();
                text.push(b'\n');
                std::io::Write::write_all(stream, &text).unwrap();
            }
            Encoding::BserV1 | Encoding::BserV2 => {
                let bytes = serde_bser::ser::serialize(Vec::new(), envelope).unwrap();
                std::io::Write::write_all(stream, &bytes).unwrap();
            }
        }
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
            "watchman-audit-test-{}-{}",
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
