/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub struct ProcessLock {
    lock_file: std::fs::File,
}

#[cfg(not(unix))]
pub struct ProcessLock;

#[cfg(unix)]
impl ProcessLock {
    pub fn try_acquire(pidfile: &Path) -> anyhow::Result<Self> {
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pidfile)?;

        let result = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let mut owner = String::new();
            let mut file_for_read = lock_file;
            file_for_read.seek(SeekFrom::Start(0))?;
            let _ = file_for_read.read_to_string(&mut owner);
            let errno = std::io::Error::last_os_error();
            anyhow::bail!(
                "failed to lock pidfile {}: process {} owns it: {}, and my pid = {}",
                pidfile.display(),
                owner.trim(),
                errno,
                std::process::id()
            );
        }

        Ok(Self { lock_file })
    }

    pub fn write_pid(&self) -> anyhow::Result<()> {
        self.lock_file.set_len(0)?;
        (&self.lock_file).write_all(std::process::id().to_string().as_bytes())?;
        self.lock_file.sync_all()?;
        Ok(())
    }

    /// Clear close-on-exec so a re-exec'd background daemon inherits this
    /// descriptor and therefore keeps the pidfile lock held across `exec`.
    pub(crate) fn make_inheritable(&self) -> anyhow::Result<RawFd> {
        set_close_on_exec(self.lock_file.as_raw_fd(), false)?;
        Ok(self.lock_file.as_raw_fd())
    }

    /// Adopt a lock descriptor inherited from the spawning process. The
    /// descriptor is marked close-on-exec so daemon-spawned children cannot
    /// keep the pidfile locked after the daemon exits.
    pub(crate) fn from_inherited_fd(fd: RawFd) -> anyhow::Result<Self> {
        let lock_file = unsafe { std::fs::File::from_raw_fd(fd) };
        set_close_on_exec(fd, true)?;
        Ok(Self { lock_file })
    }
}

#[cfg(unix)]
fn set_close_on_exec(fd: RawFd, enabled: bool) -> anyhow::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error())
            .context("reading pidfile lock descriptor flags");
    }
    let updated = if enabled {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, updated) } == -1 {
        return Err(std::io::Error::last_os_error())
            .context("updating pidfile lock descriptor flags");
    }
    Ok(())
}

#[cfg(not(unix))]
impl ProcessLock {
    pub fn try_acquire(_pidfile: &Path) -> anyhow::Result<Self> {
        anyhow::bail!("pidfile locks are not supported on this platform")
    }

    pub fn write_pid(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn read_pidfile(path: &PathBuf) -> anyhow::Result<String> {
    Ok(std::fs::read_to_string(path)?)
}
