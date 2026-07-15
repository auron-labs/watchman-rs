/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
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
