/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Daemon fixtures: managed runtime directories and background or foreground
//! daemon processes with the paths a test needs.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, Uid};
use tempfile::TempDir;
use watchman::daemon::DaemonOptions;
use watchman::daemon::ensure_runtime_directory;

use super::{
    connect_unix_stream, marked_dir, poll_until, temp_root, wait_for_absence, wait_for_path,
    wait_for_socket, wait_until_for, watchman_command,
};

/// A watchman-managed runtime directory (the daemon refuses to place its
/// socket in any other pre-existing directory) inside a private temp dir.
pub fn runtime_dir(parent: &Path) -> PathBuf {
    let dir = parent.join("run");
    ensure_runtime_directory(&dir, Uid::effective()).unwrap();
    dir
}

pub fn socket_args(socket: PathBuf, pidfile: PathBuf) -> DaemonOptions {
    DaemonOptions {
        foreground: true,
        listener: socket,
        pidfile: Some(pidfile),
        ..DaemonOptions::default()
    }
}

pub fn send_shutdown_server(path: &Path) {
    let mut stream = connect_unix_stream(path);
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("stream timeout should be configurable");
    stream
        .write_all(b"[\"shutdown-server\"]\n")
        .expect("shutdown command write should succeed");
    let mut response = vec![0_u8; 4096];
    let n = stream
        .read(&mut response)
        .expect("shutdown acknowledgement");
    let text = String::from_utf8_lossy(&response[..n]);
    assert!(text.contains("\"shutdown-server\""), "{text}");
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

    pub fn watch_root(&self) -> PathBuf {
        marked_dir(&self.dir.join("watched-root"))
    }

    pub fn logfile_arg(&self) -> String {
        format!("--logfile={}", self.logfile.display())
    }

    pub fn statefile_arg(&self) -> String {
        format!("--statefile={}", self.statefile.display())
    }

    pub fn start(&self) -> RunningDaemon {
        self.start_with(&[self.logfile_arg(), self.statefile_arg()])
    }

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

    /// Runs the daemon binary in the foreground with only the listener and
    /// pidfile arguments.
    pub fn spawn_foreground(&self) -> ForegroundDaemon {
        self.spawn_foreground_with(&[])
    }

    /// As [`Self::spawn_foreground`], with `extra` daemon arguments.
    pub fn spawn_foreground_with(&self, extra: &[&str]) -> ForegroundDaemon {
        ForegroundDaemon::spawn(&self.socket, &self.pidfile, extra)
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
    poll_until(Duration::from_secs(2), || !socket.exists());
}

/// The daemon binary running with `--foreground` as a child of the test.
pub struct ForegroundDaemon {
    socket: PathBuf,
    pidfile: PathBuf,
    child: Child,
    exited: bool,
}

impl ForegroundDaemon {
    pub fn spawn(socket: &Path, pidfile: &Path, extra: &[&str]) -> Self {
        let mut command = watchman_command();
        command
            .arg("--foreground")
            .arg(format!("--unix-listener-path={}", socket.display()))
            .arg(format!("--pidfile={}", pidfile.display()))
            .args(extra);
        Self::start(command, socket, pidfile)
    }

    /// Runs `command`, a foreground daemon that listens on `socket`, until
    /// the socket accepts connections.
    pub fn start(mut command: Command, socket: &Path, pidfile: &Path) -> Self {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("watchman binary should launch");
        wait_until_for(
            "the daemon socket to accept connections",
            Duration::from_secs(10),
            || {
                if let Some(status) = child.try_wait().expect("daemon should be waitable") {
                    panic!("daemon exited during startup: {status}");
                }
                UnixStream::connect(socket).is_ok()
            },
        );
        Self {
            socket: socket.to_path_buf(),
            pidfile: pidfile.to_path_buf(),
            child,
            exited: false,
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Delivers `signal` to the daemon process.
    pub fn signal(&self, signal: Signal) {
        let pid = Pid::from_raw(i32::try_from(self.child.id()).expect("pid fits in i32"));
        kill(pid, signal).expect("signal should be delivered");
    }

    pub fn shutdown(mut self) {
        send_shutdown_server(&self.socket);
        self.join();
    }

    /// Waits for the daemon to exit on its own (for example after a signal)
    /// and checks it exited cleanly and removed its artifacts.
    pub fn join(&mut self) {
        let mut status = None;
        wait_until_for("the daemon to exit", Duration::from_secs(10), || {
            status = self.child.try_wait().expect("daemon should be waitable");
            status.is_some()
        });
        self.exited = true;
        let status = status.unwrap();
        assert!(status.success(), "daemon exited with {status}");
        wait_for_absence(&self.socket);
        wait_for_absence(&self.pidfile);
    }
}

impl Drop for ForegroundDaemon {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
