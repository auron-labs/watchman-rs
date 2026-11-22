/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use std::fs::{File, OpenOptions, TryLockError};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::path::Path;

#[cfg(unix)]
pub struct ProcessLock {
    lock_file: File,
}

#[cfg(not(unix))]
pub struct ProcessLock;

#[cfg(unix)]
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
                let _ = lock_file.read_to_string(&mut owner);
                anyhow::bail!(
                    "failed to lock pidfile {}: process {} owns it, and my pid = {}",
                    pidfile.display(),
                    owner.trim(),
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

    /// Clear close-on-exec so a re-exec'd background daemon inherits this
    /// descriptor and therefore keeps the pidfile lock held across `exec`.
    pub(crate) fn make_inheritable(&self) -> anyhow::Result<RawFd> {
        set_close_on_exec(&self.lock_file, false)?;
        Ok(self.lock_file.as_raw_fd())
    }

    /// Adopt a lock descriptor inherited from the spawning process. The
    /// descriptor is marked close-on-exec so daemon-spawned children cannot
    /// keep the pidfile locked after the daemon exits.
    pub(crate) fn from_inherited_fd(fd: OwnedFd) -> anyhow::Result<Self> {
        let lock_file = File::from(fd);
        set_close_on_exec(&lock_file, true)?;
        Ok(Self { lock_file })
    }
}

/// Sets or clears `FD_CLOEXEC`, which decides whether a descriptor survives
/// the `exec` of the background daemon.
#[cfg(unix)]
pub(crate) fn set_close_on_exec(fd: impl AsFd, enabled: bool) -> anyhow::Result<()> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};

    let mut flags = FdFlag::from_bits_retain(
        fcntl(&fd, FcntlArg::F_GETFD).context("reading descriptor flags")?,
    );
    flags.set(FdFlag::FD_CLOEXEC, enabled);
    fcntl(&fd, FcntlArg::F_SETFD(flags)).context("updating descriptor flags")?;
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

pub fn read_pidfile(path: &Path) -> anyhow::Result<String> {
    Ok(std::fs::read_to_string(path)?)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn second_lock_reports_the_owning_pid() {
        let dir = crate::test_support::tempdir();
        let pidfile = dir.path().join("watchman.pid");
        let first = ProcessLock::try_acquire(&pidfile).unwrap();
        first.write_pid().unwrap();

        let err = ProcessLock::try_acquire(&pidfile)
            .err()
            .expect("a held pidfile must not be lockable again");

        assert!(
            err.to_string()
                .contains(&format!("process {} owns it", std::process::id())),
            "{err}"
        );
        drop(first);
        ProcessLock::try_acquire(&pidfile).expect("the lock is released when its owner drops");
    }
}
