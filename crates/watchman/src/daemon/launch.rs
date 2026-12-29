/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Starting the daemon process: the pidfile lock, the foreground entry point,
//! and the launcher/daemon contract of a background start.
//!
//! A background start re-execs this binary with `--foreground` instead of
//! forking. The launcher hands the child a status pipe (`WATCHMAN_RUST_BACKGROUND_STATUS_FD`)
//! and the still-locked pidfile descriptor (`WATCHMAN_RUST_BACKGROUND_LOCK_FD`)
//! through inherited file descriptors named in the environment. The child
//! writes one line to the status pipe, `ok` or `err:<message>`, once it is
//! serving or has failed to start.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::Path;

use anyhow::Context;

use super::DaemonOptions;

use super::serve;

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::process::Stdio;

#[cfg(unix)]
use anyhow::anyhow;

#[cfg(unix)]
use crate::logging;

#[cfg(unix)]
const STATUS_FD_ENV: &str = "WATCHMAN_RUST_BACKGROUND_STATUS_FD";
#[cfg(unix)]
const LOCK_FD_ENV: &str = "WATCHMAN_RUST_BACKGROUND_LOCK_FD";

pub struct ProcessLock {
    lock_file: File,
}

impl ProcessLock {
    pub fn try_acquire(pidfile: &Path) -> anyhow::Result<Self> {
        let mut lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pidfile)?;

        match lock_file.try_lock() {
            Ok(()) => Ok(Self { lock_file }),
            Err(TryLockError::WouldBlock) => {
                let mut owner = String::new();
                // Windows denies reads of the locked file, so the pid is unknown there.
                let _ = lock_file.read_to_string(&mut owner);
                let owner = match owner.trim() {
                    "" => String::from("another process"),
                    pid => format!("process {pid}"),
                };
                anyhow::bail!(
                    "failed to lock pidfile {}: {owner} owns it, and my pid = {}",
                    pidfile.display(),
                    std::process::id()
                );
            }
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("locking pidfile {}", pidfile.display()))
            }
        }
    }

    pub fn write_pid(&self) -> anyhow::Result<()> {
        self.lock_file.set_len(0)?;
        (&self.lock_file).write_all(std::process::id().to_string().as_bytes())?;
        self.lock_file.sync_all()?;
        Ok(())
    }

    /// Clears close-on-exec so the re-exec'd daemon inherits the descriptor and
    /// keeps the pidfile lock held across `exec`.
    #[cfg(unix)]
    fn make_inheritable(&self) -> anyhow::Result<RawFd> {
        set_close_on_exec(&self.lock_file, false)?;
        Ok(self.lock_file.as_raw_fd())
    }

    /// Adopts the descriptor inherited from the launcher. It is marked
    /// close-on-exec again so processes the daemon spawns cannot keep the
    /// pidfile locked after the daemon exits.
    #[cfg(unix)]
    fn from_inherited_fd(fd: OwnedFd) -> anyhow::Result<Self> {
        let lock_file = File::from(fd);
        set_close_on_exec(&lock_file, true)?;
        Ok(Self { lock_file })
    }
}

#[cfg(unix)]
fn set_close_on_exec(fd: impl AsFd, enabled: bool) -> anyhow::Result<()> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    let mut flags = FdFlag::from_bits_retain(
        fcntl(&fd, FcntlArg::F_GETFD).context("reading descriptor flags")?,
    );
    flags.set(FdFlag::FD_CLOEXEC, enabled);
    fcntl(&fd, FcntlArg::F_SETFD(flags)).context("updating descriptor flags")?;
    Ok(())
}

fn acquire_lock(args: &DaemonOptions) -> anyhow::Result<Option<ProcessLock>> {
    args.pidfile
        .as_deref()
        .map(ProcessLock::try_acquire)
        .transpose()
}

fn publish_pid(process_lock: Option<&ProcessLock>) -> anyhow::Result<()> {
    process_lock.map_or(Ok(()), ProcessLock::write_pid)
}

#[cfg_attr(
    windows,
    expect(
        clippy::needless_pass_by_value,
        reason = "the unix implementation consumes `args`"
    )
)]
pub fn run_foreground(args: DaemonOptions) -> anyhow::Result<()> {
    // Forking the live client process would abort on Darwin once
    // CoreFoundation/FSEvents has been initialized, so a background daemon is
    // always a freshly executed process.
    #[cfg(unix)]
    if let Some(startup) = BackgroundStartup::from_env()? {
        return run_background_daemon(args, startup);
    }

    let process_lock = acquire_lock(&args)?;
    publish_pid(process_lock.as_ref())?;
    serve(&args, || Ok(()))
}

#[cfg(unix)]
pub fn spawn_background(args: &DaemonOptions) -> anyhow::Result<()> {
    // Acquire the lock in the launcher so a competing instance fails before a
    // daemon is started.
    let process_lock = acquire_lock(args)?;
    let lock_fd = process_lock
        .as_ref()
        .map(ProcessLock::make_inheritable)
        .transpose()?;

    let (status_reader, status_writer) = std::io::pipe().context("pipe failed")?;
    set_close_on_exec(&status_writer, false)?;

    // macOS reports the path the process was exec'd with, which may be
    // relative, and the child chdirs to `/` before the program is resolved.
    let executable = std::path::absolute(
        std::env::current_exe().context("resolving the watchman executable path")?,
    )
    .context("making the watchman executable path absolute")?;
    let mut command = std::process::Command::new(executable);
    command
        .args(args.foreground_argv())
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .env(STATUS_FD_ENV, status_writer.as_raw_fd().to_string());
    command.stderr(if args.verbose {
        Stdio::inherit()
    } else {
        Stdio::null()
    });
    if let Some(lock_fd) = lock_fd {
        command.env(LOCK_FD_ENV, lock_fd.to_string());
    }

    command
        .spawn()
        .context("spawning the background watchman daemon")?;
    drop(status_writer);
    drop(process_lock);

    read_startup_status(status_reader)
}

#[cfg(windows)]
pub fn spawn_background(args: &DaemonOptions) -> anyhow::Result<()> {
    std::process::Command::new(
        std::env::current_exe().context("resolving the watchman executable path")?,
    )
    .args(args.foreground_argv())
    .spawn()
    .context("spawning the Windows watchman daemon")?;
    Ok(())
}

/// The descriptors a launcher hands to the background daemon it re-execs.
#[cfg(unix)]
struct BackgroundStartup {
    status: std::io::PipeWriter,
    lock: Option<ProcessLock>,
}

#[cfg(unix)]
impl BackgroundStartup {
    fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(status_fd) = take_inherited_fd(STATUS_FD_ENV)? else {
            return Ok(None);
        };
        let status = std::io::PipeWriter::from(status_fd);
        set_close_on_exec(&status, true)?;
        let lock = take_inherited_fd(LOCK_FD_ENV)?
            .map(ProcessLock::from_inherited_fd)
            .transpose()?;
        Ok(Some(Self { status, lock }))
    }
}

#[cfg(unix)]
fn take_inherited_fd(key: &str) -> anyhow::Result<Option<OwnedFd>> {
    let Some(value) = std::env::var_os(key) else {
        return Ok(None);
    };
    // Daemon-spawned children must not see a stale descriptor number.
    std::env::remove_var(key);
    let text = value
        .to_str()
        .ok_or_else(|| anyhow!("{key} is not valid UTF-8"))?;
    let fd = text
        .parse::<RawFd>()
        .with_context(|| format!("parsing {key}"))?;
    // SAFETY: the launcher advertised this descriptor for this process alone
    // and it is removed from the environment above, so it is adopted once.
    Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
}

#[cfg(unix)]
fn run_background_daemon(
    mut args: DaemonOptions,
    mut startup: BackgroundStartup,
) -> anyhow::Result<()> {
    let result = (|| -> anyhow::Result<()> {
        nix::unistd::setsid().context("setsid failed")?;
        if args.logfile.is_none() {
            args.logfile = Some(super::paths::default_logfile_path(&args));
            if args.log_level.is_none() {
                args.log_level = Some(logging::LogLevel::Debug);
            }
        }
        publish_pid(startup.lock.as_ref())?;
        serve(&args, || write_startup_status(&mut startup.status, Ok(())))
    })();
    if let Err(err) = &result {
        let _ = write_startup_status(&mut startup.status, Err(&format!("{err:#}")));
    }
    result
}

/// Reports startup to the launcher: `Ok(())` as `ok`, an error as `err:<message>`.
#[cfg(unix)]
pub(super) fn write_startup_status(
    pipe: &mut impl Write,
    result: Result<(), &str>,
) -> anyhow::Result<()> {
    match result {
        Ok(()) => pipe.write_all(b"ok\n")?,
        Err(message) => pipe.write_all(format!("err:{message}\n").as_bytes())?,
    }
    pipe.flush()?;
    Ok(())
}

#[cfg(unix)]
fn read_startup_status(pipe: impl Read) -> anyhow::Result<()> {
    let mut status = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(pipe), &mut status)?;
    match status.trim() {
        "ok" => Ok(()),
        "" => Err(anyhow!(
            "background daemon exited before reporting startup status"
        )),
        message => match message.strip_prefix("err:") {
            Some(err) => Err(anyhow!(err.to_string())),
            None => Err(anyhow!("unexpected startup status: {message}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_reports_the_owning_pid() {
        let dir = test_support::tempdir();
        let pidfile = dir.path().join("watchman.pid");
        let first = ProcessLock::try_acquire(&pidfile).unwrap();
        first.write_pid().unwrap();

        let err = ProcessLock::try_acquire(&pidfile)
            .err()
            .expect("a held pidfile must not be lockable again");

        let owner = if cfg!(windows) {
            String::from("another process owns it")
        } else {
            format!("process {} owns it", std::process::id())
        };
        assert!(err.to_string().contains(&owner), "{err}");
        drop(first);
        ProcessLock::try_acquire(&pidfile).expect("the lock is released when its owner drops");
    }
}
