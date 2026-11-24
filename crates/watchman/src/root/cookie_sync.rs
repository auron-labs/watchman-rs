/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::sync;

pub(crate) const COOKIE_NAME_PREFIX: &str = ".watchman-cookie-";

/// Whether `path` names a cookie file of any daemon, host or process.
pub(crate) fn is_cookie_name(path: &Path) -> bool {
    file_name_starts_with(path, COOKIE_NAME_PREFIX)
}

fn file_name_starts_with(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(prefix))
}

const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub struct CookieSync {
    root_path: PathBuf,
    /// Directories to create cookie files in, in preference order.
    ignore_vcs: Vec<PathBuf>,
    cookie_prefix: String,
    serial: AtomicU32,
    pending: Mutex<HashMap<PathBuf, Arc<PendingCookie>>>,
}

#[derive(Debug, Default)]
struct PendingCookie {
    state: Mutex<PendingState>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct PendingState {
    done: bool,
    aborted: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SyncWaitOutcome {
    Observed,
    Aborted,
}

impl CookieSync {
    pub fn new(root_path: impl Into<PathBuf>, ignore_vcs: Vec<PathBuf>) -> Self {
        let hostname = get_hostname();
        let pid = std::process::id();
        Self {
            root_path: root_path.into(),
            ignore_vcs,
            cookie_prefix: format!("{COOKIE_NAME_PREFIX}{hostname}-{pid}-"),
            serial: AtomicU32::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_cookie_path(&self, path: &Path) -> bool {
        file_name_starts_with(path, &self.cookie_prefix)
    }

    pub fn sync_to_now<F>(&self, timeout: Duration, mut drain: F) -> io::Result<()>
    where
        F: FnMut() -> io::Result<()>,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let pending = self.sync()?;
            loop {
                // Apply the watcher batch before checking for observation so
                // that the view holds every event queued ahead of the cookie
                // notification, and so a recrawl abort is fully applied before
                // the abandoned cookie releases its waiter.
                drain()?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                match pending.wait(std::cmp::min(remaining, SYNC_POLL_INTERVAL)) {
                    Ok(SyncWaitOutcome::Observed) => return Ok(()),
                    Ok(SyncWaitOutcome::Aborted) => break,
                    Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                        if remaining.is_zero() {
                            return Err(sync_timeout_error(timeout));
                        }
                    }
                    Err(err) => return Err(err),
                }
            }

            // A recrawl aborts the pending cookie. Retry with a fresh cookie
            // while the original deadline still has time left.
            if Instant::now() >= deadline {
                return Err(sync_timeout_error(timeout));
            }
        }
    }

    /// Creates a cookie file for the watcher to observe. The file is removed
    /// when the returned [`CookieWait`] is dropped.
    pub fn sync(&self) -> io::Result<CookieWait> {
        let name = format!(
            "{}{}",
            self.cookie_prefix,
            self.serial.fetch_add(1, Ordering::AcqRel)
        );
        let preferred = self
            .ignore_vcs
            .iter()
            .map(|vcs| self.root_path.join(vcs))
            .find(|candidate| candidate.is_dir());
        if let Some(dir) = preferred {
            // The preferred directory can vanish between the check and the
            // create; the root itself is the fallback.
            match self.create_cookie(dir.join(&name)) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                result => return result,
            }
        }
        validate_root_dir(&self.root_path)?;
        self.create_cookie(self.root_path.join(name))
    }

    pub fn notify_cookie(&self, path: &Path) {
        let cookie = {
            let mut pending = sync::lock(&self.pending);
            pending.remove(path)
        };
        if let Some(cookie) = cookie {
            cookie.notify();
            let _ = fs::remove_file(path);
        }
    }

    pub fn abort_all_cookies(&self) {
        let cookies = {
            let mut pending = sync::lock(&self.pending);
            std::mem::take(&mut *pending)
        };
        for cookie in cookies.values() {
            cookie.abort();
        }
    }

    /// Creates the cookie file and registers it before the watcher can report
    /// it, which is why the registry stays locked across the create.
    fn create_cookie(&self, path: PathBuf) -> io::Result<CookieWait> {
        let mut pending_map = sync::lock(&self.pending);
        fs::File::create(&path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("sync: creat({}) failed: {err}", path.display()),
            )
        })?;
        let pending = Arc::new(PendingCookie::default());
        pending_map.insert(path.clone(), Arc::clone(&pending));
        Ok(CookieWait { pending, path })
    }
}

/// A cookie waiting to be observed. Dropping it removes the cookie file, so a
/// synchronization that never observed it leaves nothing for a later crawl.
#[derive(Debug)]
pub struct CookieWait {
    pending: Arc<PendingCookie>,
    path: PathBuf,
}

impl CookieWait {
    pub fn wait(&self, timeout: Duration) -> io::Result<SyncWaitOutcome> {
        self.pending.wait(timeout).map(|done| {
            if done {
                SyncWaitOutcome::Observed
            } else {
                SyncWaitOutcome::Aborted
            }
        })
    }

    pub fn cookie_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CookieWait {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl PendingCookie {
    #[expect(
        clippy::expect_used,
        reason = "a poisoned lock means another thread panicked mid-update"
    )]
    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        let state = sync::lock(&self.state);
        let (state, _) = self
            .cv
            .wait_timeout_while(state, timeout, |state| !state.done && !state.aborted)
            .expect("pending state wait lock poisoned");
        if state.done {
            Ok(true)
        } else if state.aborted {
            Ok(false)
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "cookie wait timed out",
            ))
        }
    }

    fn notify(&self) {
        let mut state = sync::lock(&self.state);
        state.done = true;
        self.cv.notify_all();
    }

    fn abort(&self) {
        let mut state = sync::lock(&self.state);
        state.aborted = true;
        self.cv.notify_all();
    }
}

pub(crate) fn sync_timeout_error(timeout: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "syncToNow: timed out waiting for cookie file to be observed by watcher within {} milliseconds",
            timeout.as_millis()
        ),
    )
}

fn validate_root_dir(root_path: &Path) -> io::Result<()> {
    if !root_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("watch root {} is missing", root_path.display()),
        ));
    }
    if !root_path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("watch root {} is not a directory", root_path.display()),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn get_hostname() -> String {
    nix::unistd::gethostname().map_or_else(
        |_| "localhost".to_string(),
        |hostname| hostname.to_string_lossy().into_owned(),
    )
}

#[cfg(windows)]
fn get_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_support::tempdir;

    fn vcs_dirs() -> Vec<PathBuf> {
        crate::config::VCS_DIRS.iter().map(PathBuf::from).collect()
    }

    fn first_pending_cookie(root: &Path) -> Option<PathBuf> {
        std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(COOKIE_NAME_PREFIX))
            })
    }

    #[test]
    fn cookie_sync_prefers_first_existing_ignore_vcs_dir() {
        let root = tempdir();
        std::fs::create_dir_all(root.path().join(".hg")).unwrap();

        let sync = CookieSync::new(root.path(), vcs_dirs());
        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_path();
        assert!(cookie_path.starts_with(root.path().join(".hg")));
    }

    #[test]
    fn cookie_sync_retries_on_root_when_preferred_dir_disappears() {
        let root = tempdir();
        let preferred = root.path().join(".git");
        std::fs::create_dir_all(&preferred).unwrap();

        let sync = CookieSync::new(root.path(), vcs_dirs());
        std::fs::remove_dir_all(&preferred).unwrap();

        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_path();
        assert!(cookie_path.starts_with(root.path()));
        assert!(!cookie_path.starts_with(&preferred));
    }

    #[test]
    fn cookie_sync_returns_error_when_root_is_missing() {
        let root = tempdir();

        let sync = CookieSync::new(root.path().join("missing"), vcs_dirs());
        let err = sync.sync().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn cookie_sync_sync_to_now_retries_after_abort_before_timeout() {
        let root = tempdir();
        let sync = CookieSync::new(root.path(), vcs_dirs());
        let mut drained_once = false;

        sync.sync_to_now(Duration::from_millis(500), || {
            if !drained_once {
                drained_once = true;
                sync.abort_all_cookies();
                return Ok(());
            }
            if let Some(path) = first_pending_cookie(root.path()) {
                sync.notify_cookie(&path);
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn cookie_sync_sync_to_now_waits_for_delayed_watcher_observation() {
        let root = tempdir();
        let sync = CookieSync::new(root.path(), vcs_dirs());
        let mut drains = 0;

        sync.sync_to_now(Duration::from_millis(500), || {
            drains += 1;
            if drains >= 2 {
                if let Some(path) = first_pending_cookie(root.path()) {
                    sync.notify_cookie(&path);
                }
            }
            Ok(())
        })
        .unwrap();

        assert!(
            drains >= 2,
            "observation should be polled, not drained once"
        );
    }

    #[test]
    fn cookie_sync_sync_to_now_times_out_without_observation() {
        let root = tempdir();
        let sync = CookieSync::new(root.path(), vcs_dirs());
        let start = Instant::now();

        let err = sync
            .sync_to_now(Duration::from_millis(30), || Ok(()))
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(30));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn cookie_sync_timed_out_cookies_are_removed_from_disk() {
        let root = tempdir();
        let sync = CookieSync::new(root.path(), vcs_dirs());
        let mut cookie_path = None;

        let err = sync
            .sync_to_now(Duration::from_millis(30), || {
                cookie_path = cookie_path
                    .take()
                    .or_else(|| first_pending_cookie(root.path()));
                Ok(())
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        let cookie_path = cookie_path.expect("sync_to_now should have created a cookie");
        assert!(
            !cookie_path.exists(),
            "a timed-out synchronization must not leave its cookie behind to be recrawled"
        );
    }

    #[test]
    fn cookie_sync_sync_to_now_abort_retries_share_one_deadline() {
        let root = tempdir();
        let sync = CookieSync::new(root.path(), vcs_dirs());
        let start = Instant::now();

        let err = sync
            .sync_to_now(Duration::from_millis(30), || {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "aborted cookies must not restart the deadline"
                );
                sync.abort_all_cookies();
                Ok(())
            })
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
