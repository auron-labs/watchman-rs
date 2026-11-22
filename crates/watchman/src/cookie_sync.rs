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
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::config::{Configuration, VCS_DIRS};
use crate::sync;
/// Every cookie file name starts with this, followed by the host and pid.
pub(crate) const COOKIE_NAME_PREFIX: &str = ".watchman-cookie-";
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub struct CookieSync {
    root_path: PathBuf,
    cookie_prefix: String,
    serial: AtomicU32,
    pending: Mutex<HashMap<PathBuf, Arc<PendingCookie>>>,
}

#[derive(Debug)]
struct PendingCookie {
    remaining: AtomicUsize,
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
    pub fn new(root_path: impl Into<PathBuf>) -> Self {
        let hostname = get_hostname();
        let pid = std::process::id();
        Self {
            root_path: root_path.into(),
            cookie_prefix: format!("{COOKIE_NAME_PREFIX}{hostname}-{pid}-"),
            serial: AtomicU32::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_cookie_path(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&self.cookie_prefix))
    }

    pub fn sync_to_now<F>(&self, timeout: Duration, mut drain: F) -> io::Result<()>
    where
        F: FnMut() -> io::Result<()>,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let sync_result = self.sync()?;
            loop {
                // Apply the watcher batch before checking for observation so
                // that events observed by the watcher are never lost behind a
                // cookie notification, and so a recrawl abort is fully applied
                // before the abandoned cookie releases its waiter.
                drain()?;
                let remaining = deadline.saturating_duration_since(Instant::now());
                match sync_result.wait(std::cmp::min(remaining, SYNC_POLL_INTERVAL)) {
                    Ok(SyncWaitOutcome::Observed) => return Ok(()),
                    Ok(SyncWaitOutcome::Aborted) => break,
                    Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                        if remaining.is_zero() {
                            sync_result.discard();
                            return Err(sync_timeout_error(timeout));
                        }
                    }
                    Err(err) => {
                        sync_result.discard();
                        return Err(err);
                    }
                }
            }

            // A recrawl aborts the pending cookie. Retry with a fresh cookie
            // while the original deadline still has time left.
            sync_result.discard();
            if Instant::now() >= deadline {
                return Err(sync_timeout_error(timeout));
            }
        }
    }

    pub fn sync(&self) -> io::Result<PendingSync> {
        self.sync_impl(false)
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

    fn sync_impl(&self, fallback_only_root: bool) -> io::Result<PendingSync> {
        let cookie_dirs = self.cookie_dirs(fallback_only_root)?;
        let serial = self.serial.fetch_add(1, Ordering::AcqRel);
        let pending_cookie = Arc::new(PendingCookie::new(cookie_dirs.len()));
        let mut cookie_file_names = Vec::with_capacity(cookie_dirs.len());

        let mut pending_map = sync::lock(&self.pending);
        for dir in &cookie_dirs {
            let cookie_path = dir.join(format!("{}{}", self.cookie_prefix, serial));
            if let Err(err) = fs::File::create(&cookie_path) {
                let missing_preferred_dir = err.kind() == io::ErrorKind::NotFound
                    && dir != &self.root_path
                    && !fallback_only_root;
                if missing_preferred_dir {
                    for path in &cookie_file_names {
                        pending_map.remove(path);
                        let _ = fs::remove_file(path);
                    }
                    drop(pending_map);
                    return self.sync_impl(true);
                }
                return Err(io::Error::new(
                    err.kind(),
                    format!("sync: creat({}) failed: {err}", cookie_path.display()),
                ));
            }

            pending_map.insert(cookie_path.clone(), Arc::clone(&pending_cookie));
            cookie_file_names.push(cookie_path);
        }
        drop(pending_map);

        Ok(PendingSync {
            pending: pending_cookie,
            cookie_file_names,
        })
    }

    fn cookie_dirs(&self, fallback_only_root: bool) -> io::Result<Vec<PathBuf>> {
        if fallback_only_root {
            return validate_root_dir(&self.root_path).map(|()| vec![self.root_path.clone()]);
        }

        let ignore_vcs = read_ignore_vcs(&self.root_path)?;
        for vcs in ignore_vcs {
            let candidate = self.root_path.join(vcs);
            if candidate.is_dir() {
                return Ok(vec![candidate]);
            }
        }
        validate_root_dir(&self.root_path).map(|()| vec![self.root_path.clone()])
    }
}

#[derive(Debug)]
pub struct PendingSync {
    pending: Arc<PendingCookie>,
    cookie_file_names: Vec<PathBuf>,
}

impl PendingSync {
    pub fn wait(&self, timeout: Duration) -> io::Result<SyncWaitOutcome> {
        self.pending.wait(timeout).map(|done| {
            if done {
                SyncWaitOutcome::Observed
            } else {
                SyncWaitOutcome::Aborted
            }
        })
    }

    pub fn cookie_file_names(&self) -> &[PathBuf] {
        &self.cookie_file_names
    }

    /// Removes the cookie files for a synchronization that never observed them.
    /// This releases the on-disk artifacts without manufacturing an
    /// observation, so a later crawl cannot surface them as real files.
    pub fn discard(&self) {
        for cookie_path in &self.cookie_file_names {
            let _ = fs::remove_file(cookie_path);
        }
    }
}

impl PendingCookie {
    fn new(num_cookies: usize) -> Self {
        Self {
            remaining: AtomicUsize::new(num_cookies),
            state: Mutex::new(PendingState::default()),
            cv: Condvar::new(),
        }
    }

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
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut state = sync::lock(&self.state);
            state.done = true;
            self.cv.notify_all();
        }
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

fn read_ignore_vcs(root_path: &Path) -> io::Result<Vec<String>> {
    let config = Configuration::for_root(root_path)?;
    let Some(ignore_vcs) = config.get_string_array("ignore_vcs")? else {
        return Ok(VCS_DIRS
            .iter()
            .map(std::string::ToString::to_string)
            .collect());
    };
    Ok(ignore_vcs)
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

#[cfg(not(any(unix, windows)))]
fn get_hostname() -> String {
    "localhost".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tempdir;

    fn first_pending_cookie(sync: &CookieSync) -> Option<PathBuf> {
        sync::lock(&sync.pending).keys().next().cloned()
    }

    #[test]
    fn cookie_sync_prefers_first_existing_ignore_vcs_dir() {
        let root = tempdir();
        std::fs::create_dir_all(root.path().join(".hg")).unwrap();
        std::fs::write(root.path().join(".watchmanconfig"), "{}").unwrap();

        let sync = CookieSync::new(root.path());
        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_file_names().first().unwrap();
        assert!(cookie_path.starts_with(root.path().join(".hg")));
    }

    #[test]
    fn cookie_sync_retries_on_root_when_preferred_dir_disappears() {
        let root = tempdir();
        let preferred = root.path().join(".git");
        std::fs::create_dir_all(&preferred).unwrap();

        let sync = CookieSync::new(root.path());
        std::fs::remove_dir_all(&preferred).unwrap();

        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_file_names().first().unwrap();
        assert!(cookie_path.starts_with(root.path()));
        assert!(!cookie_path.starts_with(&preferred));
    }

    #[test]
    fn cookie_sync_returns_error_when_root_is_missing() {
        let root = tempdir();

        let sync = CookieSync::new(root.path().join("missing"));
        let err = sync.sync().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn cookie_sync_sync_to_now_retries_after_abort_before_timeout() {
        let root = tempdir();
        let sync = CookieSync::new(root.path());
        let mut drained_once = false;

        sync.sync_to_now(Duration::from_millis(500), || {
            if !drained_once {
                drained_once = true;
                sync.abort_all_cookies();
                return Ok(());
            }
            if let Some(path) = first_pending_cookie(&sync) {
                sync.notify_cookie(&path);
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn cookie_sync_sync_to_now_waits_for_delayed_watcher_observation() {
        let root = tempdir();
        let sync = CookieSync::new(root.path());
        let mut drains = 0;

        sync.sync_to_now(Duration::from_millis(500), || {
            drains += 1;
            if drains >= 2 {
                if let Some(path) = first_pending_cookie(&sync) {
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
        let sync = CookieSync::new(root.path());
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
        let sync = CookieSync::new(root.path());
        let mut cookie_path = None;

        let err = sync
            .sync_to_now(Duration::from_millis(30), || {
                cookie_path = cookie_path.take().or_else(|| first_pending_cookie(&sync));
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
        let sync = CookieSync::new(root.path());
        let start = Instant::now();
        let timeout = Duration::from_millis(30);
        let mut aborts = 0;

        let err = sync
            .sync_to_now(timeout, || {
                if aborts < 10 {
                    aborts += 1;
                    sync.abort_all_cookies();
                }
                Ok(())
            })
            .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(aborts, 10);
        assert!(start.elapsed() >= timeout);
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "abort retries must share one original deadline, elapsed {:?}",
            start.elapsed()
        );
    }
}
