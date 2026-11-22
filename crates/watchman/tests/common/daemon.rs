/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Daemon fixtures: managed runtime directories and background or in-process
//! daemons with the paths a test needs.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use nix::unistd::Uid;
use watchman::args::Args;
use watchman::daemon::run_foreground;
use watchman::socket_perms::ensure_runtime_directory;

use super::{temp_root, wait_for_absence, wait_for_path, watchman_command};

/// A watchman-managed runtime directory (the daemon refuses to place its
/// socket in any other pre-existing directory) inside a private temp dir.
pub fn runtime_dir(parent: &Path) -> PathBuf {
    let dir = parent.join("run");
    ensure_runtime_directory(&dir, Uid::effective()).unwrap();
    dir
}

pub fn socket_args(socket: PathBuf, pidfile: PathBuf) -> Args {
    Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile),
    }
}

pub fn connect_unix_stream(path: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(error) => assert!(
                Instant::now() < deadline,
                "daemon socket did not accept connections: {} ({error})",
                path.display()
            ),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Waits until something accepts connections on `path`. A socket file appears
/// at bind, before the listen call, so existence alone is not readiness.
pub fn wait_for_socket(path: &Path) {
    drop(connect_unix_stream(path));
}

pub fn send_shutdown_server(path: &Path) {
    let mut stream = connect_unix_stream(path);
    stream
        .write_all(b"[\"shutdown-server\"]\n")
        .expect("shutdown command write should succeed");
    let mut response = vec![0_u8; 4096];
    if let Ok(n) = stream.read(&mut response) {
        let text = String::from_utf8_lossy(&response[..n]);
        assert!(text.contains("\"shutdown-server\""), "{text}");
    }
}

/// Paths for one daemon, all inside a managed runtime directory of its own
/// temp dir so they stay short and are removed together.
pub struct Daemon {
    _tmp: TempDir,
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub pidfile: PathBuf,
    pub logfile: PathBuf,
    pub statefile: PathBuf,
}

impl Daemon {
    pub fn new() -> Self {
        let (tmp, root) = temp_root();
        let dir = runtime_dir(&root);
        Self {
            socket: dir.join("watchman.sock"),
            pidfile: dir.join("watchman.pid"),
            logfile: dir.join("watchman.log"),
            statefile: dir.join("watchman.state"),
            dir,
            _tmp: tmp,
        }
    }

    /// A watched-root directory with an empty `.watchmanconfig`.
    pub fn watch_root(&self) -> PathBuf {
        let root = self.dir.join("watched-root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        root
    }

    pub fn logfile_arg(&self) -> String {
        format!("--logfile={}", self.logfile.display())
    }

    pub fn statefile_arg(&self) -> String {
        format!("--statefile={}", self.statefile.display())
    }

    /// Starts a background daemon with an explicit logfile and statefile.
    pub fn start(&self) -> RunningDaemon {
        self.start_with(&[self.logfile_arg(), self.statefile_arg()])
    }

    /// Starts a background daemon with only the listener and pidfile
    /// arguments plus `extra`.
    pub fn start_with(&self, extra: &[String]) -> RunningDaemon {
        let status = watchman_command()
            .env("XDG_RUNTIME_DIR", &self.dir)
            .env_remove("WATCHMAN_SOCK")
            .arg(format!("--unix-listener-path={}", self.socket.display()))
            .arg(format!("--pidfile={}", self.pidfile.display()))
            .args(extra)
            .status()
            .expect("watchman binary should launch");
        assert!(status.success(), "daemon launcher failed: {status}");
        wait_for_socket(&self.socket);
        wait_for_path(&self.pidfile);
        RunningDaemon::attach(&self.socket, Some(&self.pidfile))
    }

    /// Runs the daemon in this process on a thread.
    pub fn spawn_foreground(&self) -> ForegroundDaemon {
        ForegroundDaemon::spawn(socket_args(self.socket.clone(), self.pidfile.clone()))
    }
}

/// A launched background daemon that is shut down on drop if the test did
/// not already do so.
pub struct RunningDaemon {
    socket: PathBuf,
    pidfile: Option<PathBuf>,
    stopped: bool,
}

impl RunningDaemon {
    /// Takes responsibility for a daemon that a CLI invocation spawned.
    pub fn attach(socket: &Path, pidfile: Option<&Path>) -> Self {
        Self {
            socket: socket.to_path_buf(),
            pidfile: pidfile.map(Path::to_path_buf),
            stopped: false,
        }
    }

    pub fn shutdown(mut self) {
        send_shutdown_server(&self.socket);
        wait_for_absence(&self.socket);
        if let Some(pidfile) = &self.pidfile {
            wait_for_absence(pidfile);
        }
        self.stopped = true;
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        if !self.stopped {
            best_effort_shutdown(&self.socket);
        }
    }
}

fn best_effort_shutdown(socket: &Path) {
    if let Ok(mut stream) = UnixStream::connect(socket) {
        let _ = stream.write_all(b"[\"shutdown-server\"]\n");
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// A daemon running `run_foreground` on a thread of the test process.
pub struct ForegroundDaemon {
    socket: PathBuf,
    pidfile: PathBuf,
    handle: Option<JoinHandle<anyhow::Result<()>>>,
}

impl ForegroundDaemon {
    pub fn spawn(args: Args) -> Self {
        let socket = args.unix_listener_path.clone();
        let pidfile = args.pidfile.clone().expect("pidfile argument");
        let handle = std::thread::spawn(move || run_foreground(args));
        wait_for_socket(&socket);
        Self {
            socket,
            pidfile,
            handle: Some(handle),
        }
    }

    /// Sends `shutdown-server` and waits for a clean exit.
    pub fn shutdown(mut self) {
        send_shutdown_server(&self.socket);
        self.join();
    }

    /// Waits for the daemon thread to exit on its own (for example after a
    /// signal) and checks it cleaned up its artifacts.
    pub fn join(&mut self) {
        self.handle
            .take()
            .expect("daemon already joined")
            .join()
            .expect("foreground thread join should succeed")
            .expect("foreground run should shut down cleanly");
        wait_for_absence(&self.socket);
        wait_for_absence(&self.pidfile);
    }
}

impl Drop for ForegroundDaemon {
    fn drop(&mut self) {
        if self.handle.is_some() {
            best_effort_shutdown(&self.socket);
        }
    }
}
