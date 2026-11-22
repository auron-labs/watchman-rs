/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use serde_json::json;

use crate::root::RootRegistry;
use crate::trigger::TriggerRegistry;

#[derive(Clone, Debug)]
pub struct CppDelegate {
    binary: String,
    socket_path: PathBuf,
    statefile: PathBuf,
    pidfile: PathBuf,
    logfile: PathBuf,
    config_file: Option<PathBuf>,
}

impl CppDelegate {
    pub fn for_rust_daemon(
        unix_listener_path: &Path,
        statefile: Option<&Path>,
        pidfile: Option<&Path>,
        logfile: Option<&Path>,
    ) -> Self {
        Self {
            binary: std::env::var("WATCHMAN_CPP_BINARY")
                .or_else(|_| std::env::var("WATCHMAN_BINARY"))
                .unwrap_or_else(|_| "watchman".to_string()),
            socket_path: suffixed_path(unix_listener_path, "cpp"),
            statefile: suffixed_path(statefile.unwrap_or(unix_listener_path), "cpp-state"),
            pidfile: suffixed_path(pidfile.unwrap_or(unix_listener_path), "cpp-pid"),
            logfile: suffixed_path(logfile.unwrap_or(unix_listener_path), "cpp-log"),
            config_file: std::env::var_os("WATCHMAN_CONFIG_FILE").map(PathBuf::from),
        }
    }

    pub fn sync(&self, roots: &RootRegistry, triggers: &TriggerRegistry) -> io::Result<()> {
        let _ = self.request(&[json!("watch-del-all")])?;
        let watched = roots.list_roots();
        for root in &watched {
            let _ = self.request(&[json!("watch-project"), json!(root)])?;
        }
        for root in &watched {
            for trigger in triggers.list(root) {
                let _ = self.request(&[json!("trigger"), json!(root), trigger])?;
            }
        }
        Ok(())
    }

    pub fn request(&self, request: &[Value]) -> io::Result<Vec<Value>> {
        let mut stream = self.connect()?;
        crate::daemon::set_unix_stream_read_timeout(&stream, Some(Duration::from_millis(50)))
            .map_err(io::Error::other)?;
        let mut payload = serde_json::to_vec(request)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        payload.push(b'\n');
        stream.write_all(&payload)?;

        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    if !buffer.is_empty() {
                        break;
                    }
                }
                Err(err) => return Err(err),
            }
        }

        let mut responses = Vec::new();
        for line in buffer.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let value = serde_json::from_slice(line)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            responses.push(value);
        }
        Ok(responses)
    }

    pub fn connect(&self) -> io::Result<UnixStream> {
        self.ensure_running()?;
        UnixStream::connect(&self.socket_path)
    }

    fn ensure_running(&self) -> io::Result<()> {
        if UnixStream::connect(&self.socket_path).is_ok() {
            return Ok(());
        }

        self.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if UnixStream::connect(&self.socket_path).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for delegated C++ daemon at {}",
                        self.socket_path.display()
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn spawn(&self) -> io::Result<()> {
        for path in [
            &self.socket_path,
            &self.statefile,
            &self.pidfile,
            &self.logfile,
        ] {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let _ = std::fs::remove_file(&self.socket_path);

        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.logfile)?;
        let stderr = stdout.try_clone()?;
        let mut command = Command::new(&self.binary);
        command
            .arg("--foreground")
            .arg(format!("--sockname={}", self.socket_path.display()))
            .arg(format!("--statefile={}", self.statefile.display()))
            .arg(format!("--pidfile={}", self.pidfile.display()))
            .arg(format!("--logfile={}", self.logfile.display()))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.env_remove("WATCHMAN_USE_RUST");
        command.env_remove("WATCHMAN_RUST_BINARY");
        if let Some(config_file) = self.config_file.as_ref() {
            command.env("WATCHMAN_CONFIG_FILE", config_file);
        }
        let _ = command.spawn()?;
        Ok(())
    }
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("watchman");
    path.with_file_name(format!("{file_name}.{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::CppDelegate;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn cpp_delegate_spawn_uses_cpp_sockname_flag() {
        let dir_guard = crate::test_support::tempdir();
        let dir = dir_guard.path();
        let log_path = dir.join("captured-args.txt");
        let binary_path = dir.join("fake-watchman.sh");
        fs::write(
            &binary_path,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$@\" > \"{}\"\n",
                log_path.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&binary_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).unwrap();

        let delegate = CppDelegate {
            binary: binary_path.display().to_string(),
            socket_path: dir.join("sock"),
            statefile: dir.join("state"),
            pidfile: dir.join("pid"),
            logfile: dir.join("delegate.log"),
            config_file: None,
        };

        delegate.spawn().unwrap();
        crate::test_support::wait_until(
            "the delegate to write its arguments",
            Duration::from_secs(2),
            || log_path.exists(),
        );

        let args = fs::read_to_string(&log_path).unwrap();
        assert!(args.contains("--foreground\n"), "unexpected args: {args}");
        assert!(
            args.contains(&format!("--sockname={}\n", delegate.socket_path.display())),
            "unexpected args: {args}"
        );
        assert!(
            !args.contains("--unix-listener-path="),
            "unexpected args: {args}"
        );
    }
}
