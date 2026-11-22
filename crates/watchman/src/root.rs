/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::file_metadata::PlatformMetadataExt;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::config::Configuration;
use crate::cookie_sync::{CookieSync, SyncResult};
use crate::fs_detect::{detect_case_sensitivity, detect_watchman_filesystem_type};
use crate::view::{ExpensiveFieldCacheStats, IgnoreRules, InMemoryView, QueryableView};
#[cfg(test)]
use crate::watcher::WatcherEventSender;
use crate::watcher::{
    WatcherBackendRuntime, WatcherNameStatus, WatcherOutcome,
    attach_watcher_backend_with_pending_events, classify_watcher_name,
};

const WATCHER_CONFIG_KEY: &str = "watcher";
const MIN_SYNC_TIMEOUT: Duration = Duration::from_millis(10);
// Upstream Watchman 4.9 defaults the local `settle` period to 20ms.
const DEFAULT_SETTLE_PERIOD_MS: u64 = 20;
const DEFAULT_CONTENT_HASH_MAX_ITEMS: usize = 128 * 1024;
const DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS: u64 = 2_000;
const DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE: usize = 1_024;
const DEFAULT_SYMLINK_TARGET_MAX_ITEMS: usize = 32 * 1024;
const CRAWL_PENDING: u8 = 0;
const CRAWL_RUNNING: u8 = 1;
const CRAWL_RECRAWLING: u8 = 2;
const CRAWL_IDLE: u8 = 3;

fn default_watcher() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootCacheConfig {
    pub content_hash_max_items: usize,
    pub content_hash_negative_cache_ttl: Duration,
    pub content_hash_warming: bool,
    pub content_hash_max_warm_per_settle: usize,
    pub content_hash_warm_wait_before_settle: bool,
    pub symlink_target_max_items: usize,
    pub settle_period: Duration,
}

impl Default for RootCacheConfig {
    fn default() -> Self {
        Self {
            content_hash_max_items: DEFAULT_CONTENT_HASH_MAX_ITEMS,
            content_hash_negative_cache_ttl: Duration::from_millis(
                DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS,
            ),
            content_hash_warming: false,
            content_hash_max_warm_per_settle: DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE,
            content_hash_warm_wait_before_settle: false,
            symlink_target_max_items: DEFAULT_SYMLINK_TARGET_MAX_ITEMS,
            settle_period: Duration::from_millis(DEFAULT_SETTLE_PERIOD_MS),
        }
    }
}

impl RootCacheConfig {
    fn from_config(config: &Configuration) -> io::Result<Self> {
        Ok(Self {
            content_hash_max_items: usize_from_nonnegative_u64(
                "content_hash_max_items",
                get_nonnegative_u64(
                    config,
                    "content_hash_max_items",
                    "content_hash_max_items",
                    DEFAULT_CONTENT_HASH_MAX_ITEMS as u64,
                )?,
            )?,
            content_hash_negative_cache_ttl: Duration::from_millis(get_nonnegative_u64(
                config,
                "content_hash_negative_cache_ttl_ms",
                "content_hash_negative_cache_ttl_ms",
                DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS,
            )?),
            content_hash_warming: config.get_bool("content_hash_warming", false)?,
            content_hash_max_warm_per_settle: usize_from_nonnegative_u64(
                "content_hash_max_warm_per_settle",
                get_nonnegative_u64(
                    config,
                    "content_hash_max_warm_per_settle",
                    "content_hash_max_warm_per_settle",
                    DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE as u64,
                )?,
            )?,
            content_hash_warm_wait_before_settle: config
                .get_bool("content_hash_warm_wait_before_settle", false)?,
            symlink_target_max_items: usize_from_nonnegative_u64(
                "symlink_target_max_items",
                get_nonnegative_u64(
                    config,
                    "symlink_target_max_items",
                    "symlink_target_max_items",
                    DEFAULT_SYMLINK_TARGET_MAX_ITEMS as u64,
                )?,
            )?,
            // Upstream scopes `settle` to the local `.watchmanconfig`; a global
            // value is not a fallback for it.
            settle_period: Duration::from_millis(get_local_nonnegative_u64(
                config,
                "settle",
                DEFAULT_SETTLE_PERIOD_MS,
            )?),
        })
    }
}

fn validate_watcher_name(watcher: &str) -> io::Result<()> {
    if watcher == "auto" {
        return Ok(());
    }

    match classify_watcher_name(watcher) {
        WatcherNameStatus::Supported => Ok(()),
        WatcherNameStatus::PlatformIncompatible => Err(io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "{WATCHER_CONFIG_KEY} refers to unsupported watcher backend `{watcher}` on this platform"
            ),
        )),
        WatcherNameStatus::KnownButUnimplemented => Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("{WATCHER_CONFIG_KEY} refers to unsupported watcher backend `{watcher}`"),
        )),
        WatcherNameStatus::Unknown => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{WATCHER_CONFIG_KEY} must be one of `auto`, `inotify`, `fsevents`, `eden`, `kqueue`, or `win32`; got `{watcher}`"
            ),
        )),
    }
}

fn resolve_configured_watcher(config: &Configuration, watcher: &str) -> io::Result<String> {
    validate_watcher_name(watcher)?;

    let resolved = if watcher == "auto" {
        config.get_string(WATCHER_CONFIG_KEY, watcher)?
    } else {
        watcher.to_string()
    };

    validate_watcher_name(&resolved)?;
    if resolved == "auto" {
        Ok(default_watcher().to_string())
    } else {
        Ok(resolved)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RootIdentity {
    dev: u64,
    ino: u64,
}

impl RootIdentity {
    fn for_path(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}

#[derive(Debug)]
pub struct WatchedRoot {
    canonical_path: PathBuf,
    watcher: String,
    config: Configuration,
    cache_config: RootCacheConfig,
    root_identity: Option<RootIdentity>,
    view: Arc<InMemoryView>,
    cookie_sync: CookieSync,
    backend: Mutex<Option<WatcherBackendRuntime>>,
    backend_attached: AtomicBool,
    pending_watcher_events: Arc<AtomicUsize>,
    canceled: AtomicBool,
    crawl_status: AtomicU8,
    done_initial: AtomicBool,
    asserted_states: Mutex<BTreeSet<String>>,
    created_at: Instant,
    last_activity: Mutex<Instant>,
    last_watcher_activity: Mutex<Instant>,
    warning: Mutex<Option<String>>,
    failure_reason: Mutex<Option<String>>,
    recrawl_count: Mutex<u64>,
    last_reap_timestamp: Mutex<Instant>,
    enable_parallel_crawl: Mutex<bool>,
}

impl WatchedRoot {
    pub fn new(
        canonical_path: PathBuf,
        watcher: impl Into<String>,
        root_number: u64,
        config: Configuration,
        cache_config: RootCacheConfig,
        case_sensitive: bool,
    ) -> Self {
        let watcher = watcher.into();
        let root_identity = RootIdentity::for_path(&canonical_path);
        let mut view = InMemoryView::new_pending_with_cache_limits(
            canonical_path.clone(),
            watcher.clone(),
            root_number,
            cache_config.content_hash_max_items,
            cache_config.symlink_target_max_items,
        );
        view.set_case_sensitive(case_sensitive);
        if let Ok(ignore_rules) = ignore_rules_for_config(&config) {
            view.set_ignore_rules(ignore_rules);
        }
        Self {
            canonical_path: canonical_path.clone(),
            config,
            cache_config,
            root_identity,
            view: Arc::new(view),
            cookie_sync: CookieSync::new(canonical_path.clone()),
            watcher,
            backend: Mutex::new(None),
            backend_attached: AtomicBool::new(false),
            pending_watcher_events: Arc::new(AtomicUsize::new(0)),
            canceled: AtomicBool::new(false),
            crawl_status: AtomicU8::new(CRAWL_PENDING),
            done_initial: AtomicBool::new(false),
            asserted_states: Mutex::new(BTreeSet::new()),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
            last_watcher_activity: Mutex::new(Instant::now()),
            warning: Mutex::new(None),
            failure_reason: Mutex::new(None),
            recrawl_count: Mutex::new(0),
            last_reap_timestamp: Mutex::new(Instant::now()),
            enable_parallel_crawl: Mutex::new(true),
        }
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn watcher(&self) -> &str {
        &self.watcher
    }

    pub fn wait_until_ready(&self) {
        self.view.wait_until_ready();
    }

    pub fn mark_ready(&self) {
        self.crawl_status.store(CRAWL_RUNNING, Ordering::Release);
        self.view.mark_ready();
        self.done_initial.store(true, Ordering::Release);
        self.crawl_status.store(CRAWL_IDLE, Ordering::Release);
    }

    pub fn crawl_status(&self) -> &'static str {
        match self.crawl_status.load(Ordering::Acquire) {
            CRAWL_RUNNING => "crawling",
            CRAWL_RECRAWLING => "recrawling",
            CRAWL_IDLE => "idle",
            _ => "pending",
        }
    }

    pub fn done_initial(&self) -> bool {
        self.done_initial.load(Ordering::Acquire)
    }

    pub fn health(&self) -> &'static str {
        if self.is_canceled() || self.failure_reason().is_some() {
            return "unhealthy";
        }
        if !self.done_initial() {
            return "starting";
        }
        if self.warning().is_some() {
            return "degraded";
        }
        if self.backend_attached.load(Ordering::Acquire) {
            "healthy"
        } else {
            "unknown"
        }
    }

    pub fn pending_watcher_events(&self) -> usize {
        self.pending_watcher_events.load(Ordering::Acquire)
    }

    pub fn has_backend(&self) -> bool {
        self.backend
            .lock()
            .expect("backend lock poisoned")
            .is_some()
    }

    pub fn backend_name(&self) -> Option<String> {
        self.backend
            .lock()
            .expect("backend lock poisoned")
            .as_ref()
            .map(|backend| backend.watcher_name().to_string())
    }

    pub fn prepare_for_use(&self) -> io::Result<()> {
        if !self.has_backend() {
            let backend = match attach_watcher_backend_with_pending_events(
                self.watcher(),
                self.canonical_path(),
                Some(Arc::clone(&self.pending_watcher_events)),
            ) {
                Ok(backend) => backend,
                Err(err) => {
                    self.set_failure_reason(Some(format!(
                        "failed to attach watcher backend: {err}"
                    )));
                    let _ = crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!(
                            "watcher error attaching to {}: {err}",
                            self.canonical_path().display()
                        ),
                    );
                    return Err(err);
                }
            };
            let installed = {
                let mut slot = self.backend.lock().expect("backend lock poisoned");
                if slot.is_none() {
                    *slot = Some(backend);
                    self.backend_attached.store(true, Ordering::Release);
                    true
                } else {
                    false
                }
            };
            if installed {
                self.set_failure_reason(None);
                self.mark_ready();
                self.set_permission_warning_from_tree();
            }
        }
        self.wait_until_ready();
        Ok(())
    }

    pub fn current_clock_string(&self) -> String {
        self.view.current_clock_string()
    }

    pub fn is_fresh_instance(&self) -> bool {
        self.view.is_fresh_instance()
    }

    pub fn view(&self) -> Arc<InMemoryView> {
        Arc::clone(&self.view)
    }

    pub fn cache_config(&self) -> &RootCacheConfig {
        &self.cache_config
    }

    /// Local `settle` period in milliseconds from `.watchmanconfig`.
    pub fn settle_period(&self) -> Duration {
        self.cache_config.settle_period
    }

    pub fn expensive_field_caches(&self) -> Arc<crate::view::RootScopedExpensiveFieldCaches> {
        self.view.expensive_field_caches()
    }

    pub fn content_hash_cache_stats(&self) -> ExpensiveFieldCacheStats {
        self.expensive_field_caches().sha1hex_stats()
    }

    pub fn symlink_target_cache_stats(&self) -> ExpensiveFieldCacheStats {
        self.expensive_field_caches().symlink_target_stats()
    }

    pub fn apply_watcher_outcome(&self, outcome: WatcherOutcome) {
        let mut should_touch_activity = false;
        match &outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.view
                        .apply_changes_with_cookie_sync(changes, Some(&self.cookie_sync));
                    should_touch_activity = true;
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                if reason.starts_with("notify error:") || reason == "notify channel disconnected" {
                    let _ = crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!(
                            "watcher error for {}: {reason}",
                            self.canonical_path.display()
                        ),
                    );
                }
                let warning = self.schedule_recrawl_warning(reason);
                self.mark_recrawl_with_warning(reason.clone(), warning);
                self.cookie_sync.abort_all_cookies();
                should_touch_activity = true;
            }
            WatcherOutcome::CancelRoot => {}
        }
        if should_touch_activity {
            let now = Instant::now();
            *self.last_activity.lock().expect("activity lock poisoned") = now;
            *self
                .last_watcher_activity
                .lock()
                .expect("watcher activity lock poisoned") = now;
        }
        if matches!(outcome, WatcherOutcome::CancelRoot) {
            self.cancel();
        }
    }

    pub fn mark_debug_recrawl(&self) {
        let warning = self.schedule_recrawl_warning("debug-recrawl");
        self.mark_recrawl_with_warning("debug-recrawl", warning);
        self.cookie_sync.abort_all_cookies();
        let now = Instant::now();
        *self.last_activity.lock().expect("activity lock poisoned") = now;
        *self
            .last_watcher_activity
            .lock()
            .expect("watcher activity lock poisoned") = now;
    }

    pub fn mark_recrawl_with_warning(&self, reason: impl Into<String>, warning: Option<String>) {
        self.crawl_status.store(CRAWL_RECRAWLING, Ordering::Release);
        self.view.mark_recrawl_with_warning(reason, warning);
        self.crawl_status.store(CRAWL_IDLE, Ordering::Release);
    }

    pub fn set_asserted_state(&self, name: &str, enter: bool) {
        let mut asserted = self
            .asserted_states
            .lock()
            .expect("asserted states lock poisoned");
        if enter {
            asserted.insert(name.to_string());
        } else {
            asserted.remove(name);
        }
    }

    pub fn asserted_states(&self) -> BTreeSet<String> {
        self.asserted_states
            .lock()
            .expect("asserted states lock poisoned")
            .clone()
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    pub fn filesystem_type(&self) -> String {
        detect_watchman_filesystem_type(&self.canonical_path)
            .unwrap_or_else(|_| "unknown".to_string())
    }

    pub fn set_parallel_crawl(&self, enabled: bool) {
        *self
            .enable_parallel_crawl
            .lock()
            .expect("parallel crawl lock poisoned") = enabled;
    }

    pub fn parallel_crawl_enabled(&self) -> bool {
        *self
            .enable_parallel_crawl
            .lock()
            .expect("parallel crawl lock poisoned")
    }

    /// Reports whether the watcher has been quiet for `quiet_period`. Client
    /// commands do not count as watcher activity here.
    pub fn poll_settle_ready(&self, quiet_period: Duration) -> bool {
        let last = *self
            .last_watcher_activity
            .lock()
            .expect("watcher activity lock poisoned");
        last.elapsed() >= quiet_period
    }

    pub fn sync_from_backend(&self) -> io::Result<Vec<WatcherOutcome>> {
        if self.backend_name().as_deref() == Some("fsevents") && self.root_identity_changed() {
            let outcome = WatcherOutcome::CancelRoot;
            self.apply_watcher_outcome(outcome.clone());
            return Ok(vec![outcome]);
        }

        let outcomes = {
            let slot = self.backend.lock().expect("backend lock poisoned");
            let Some(backend) = slot.as_ref() else {
                return Ok(Vec::new());
            };
            backend.drain_outcomes_with_pending_events(
                self.canonical_path(),
                &self.pending_watcher_events,
            )?
        };

        // Apply each run of consecutive event batches as one view update so a
        // burst of watcher events costs one pass instead of one per event.
        let mut batched_changes = Vec::new();
        for outcome in &outcomes {
            match outcome {
                WatcherOutcome::ApplyEvents(changes) => batched_changes.extend_from_slice(changes),
                _ => {
                    if !batched_changes.is_empty() {
                        self.apply_watcher_outcome(WatcherOutcome::ApplyEvents(std::mem::take(
                            &mut batched_changes,
                        )));
                    }
                    self.apply_watcher_outcome(outcome.clone());
                }
            }
        }
        if !batched_changes.is_empty() {
            self.apply_watcher_outcome(WatcherOutcome::ApplyEvents(batched_changes));
        }
        Ok(outcomes)
    }

    /// Replaces the live backend with a watcher that never emits an event.
    /// Tests use this to make cookie observation depend on the deadline.
    #[cfg(test)]
    pub(crate) fn install_silent_backend_for_test(&self) -> WatcherEventSender {
        use notify::Watcher;

        let (tx, rx) = std::sync::mpsc::channel();
        let driver = WatcherEventSender::new(tx, Some(Arc::clone(&self.pending_watcher_events)));
        let callback_sender = driver.clone();
        let watcher = notify::RecommendedWatcher::new(
            move |result: Result<notify::Event, notify::Error>| {
                let _ = callback_sender.send(result);
            },
            notify::Config::default(),
        )
        .expect("failed to create silent watcher");
        let old_backend = self
            .backend
            .lock()
            .expect("backend lock poisoned")
            .replace(WatcherBackendRuntime::new_inotify(watcher, rx));
        self.backend_attached.store(true, Ordering::Release);
        drop(old_backend);
        self.pending_watcher_events.store(0, Ordering::Release);
        driver
    }

    pub fn sync_to_now(&self, timeout: Duration) -> io::Result<SyncResult> {
        if self.has_backend() {
            if self.backend_name().as_deref() == Some("fsevents") && self.root_identity_changed() {
                self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
                return Err(io::Error::new(
                    ErrorKind::NotFound,
                    "root dir was removed and replaced",
                ));
            }
            if timeout.is_zero() {
                // A zero timeout is an explicit bypass: it is never expected
                // to observe the watcher and must not wait for one.
                return self.bypass_cookie_sync(timeout);
            }

            // Give short positive timeouts at least one poll interval to let
            // the watcher genuinely observe the cookie, but never manufacture
            // an observation. Success below always comes from the backend.
            let effective_timeout = timeout.max(MIN_SYNC_TIMEOUT);
            let result = match self
                .cookie_sync
                .sync_to_now(effective_timeout, || self.sync_from_backend().map(|_| ()))
            {
                Ok(result) => result,
                Err(err) if err.kind() == ErrorKind::TimedOut => {
                    return Err(crate::cookie_sync::sync_timeout_error(timeout));
                }
                Err(err) => return Err(err),
            };

            if self.backend_name().as_deref() == Some("fsevents") {
                if self.root_identity_changed() {
                    self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
                    return Err(io::Error::new(
                        ErrorKind::NotFound,
                        "root dir was removed and replaced",
                    ));
                }
                self.view.reconcile_with_disk();
            }
            return Ok(result);
        }

        self.bypass_cookie_sync(timeout)
    }

    fn bypass_cookie_sync(&self, timeout: Duration) -> io::Result<SyncResult> {
        let pending = self.cookie_sync.sync()?;
        let cookie_paths = pending.cookie_file_names().to_vec();
        for cookie_path in cookie_paths {
            self.cookie_sync.notify_cookie(&cookie_path);
        }
        match pending.wait(timeout)? {
            crate::cookie_sync::SyncWaitOutcome::Observed(result) => Ok(result),
            crate::cookie_sync::SyncWaitOutcome::Aborted => Err(io::Error::new(
                ErrorKind::Interrupted,
                "syncToNow aborted while waiting for cookie observation",
            )),
        }
    }

    fn root_identity_changed(&self) -> bool {
        self.root_identity
            .is_some_and(|identity| RootIdentity::for_path(&self.canonical_path) != Some(identity))
    }

    pub fn cookie_sync(&self) -> &CookieSync {
        &self.cookie_sync
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.canceled.store(true, Ordering::Release);
    }

    pub fn cancel_with_failure_reason(&self, reason: String) {
        self.set_failure_reason(Some(reason));
        self.cancel();
    }

    pub fn note_client_activity(&self) {
        *self.last_activity.lock().expect("activity lock poisoned") = Instant::now();
    }

    pub fn should_reap_idle(&self, has_triggers: bool, has_subscribers: bool) -> io::Result<bool> {
        let idle_reap_age = self.idle_reap_age()?;
        if idle_reap_age.is_zero() {
            return Ok(false);
        }

        let now = Instant::now();
        let last_activity = *self.last_activity.lock().expect("activity lock poisoned");
        let mut last_reap = self
            .last_reap_timestamp
            .lock()
            .expect("last reap lock poisoned");

        let should_reap = now > last_activity + idle_reap_age
            && !has_triggers
            && !has_subscribers
            && now > *last_reap;
        *last_reap = now;
        Ok(should_reap)
    }

    pub fn gc_age_seconds(&self) -> io::Result<i64> {
        get_int_with_legacy_fallback(&self.config, "gc_age_seconds", "gc_age", 43_200)
    }

    pub fn gc_interval_seconds(&self) -> io::Result<i64> {
        get_int_with_legacy_fallback(&self.config, "gc_interval_seconds", "gc_interval", 86_400)
    }

    pub fn local_config_object(&self) -> Option<serde_json::Value> {
        self.config.local_object()
    }

    pub fn enforce_unique_subscription_names(&self) -> io::Result<bool> {
        self.config
            .get_bool("enforce_unique_subscription_names", false)
    }

    pub fn set_warning(&self, warning: Option<String>) {
        *self.warning.lock().expect("warning lock poisoned") = warning;
    }

    pub fn warning(&self) -> Option<String> {
        self.warning.lock().expect("warning lock poisoned").clone()
    }

    fn set_permission_warning_from_tree(&self) {
        if self.warning().is_some() {
            return;
        }
        if let Some(path) = first_permission_denied_directory(&self.canonical_path) {
            self.set_warning(Some(format!(
                "opendir({}) -> Permission denied. Marking this portion of the tree deleted\nTo clear this warning, run:\n`watchman watch-del '{}' ; watchman watch-project '{}'`\n",
                path.display(),
                self.canonical_path.display(),
                self.canonical_path.display()
            )));
        }
    }

    fn schedule_recrawl_warning(&self, reason: &str) -> Option<String> {
        let mut count = self
            .recrawl_count
            .lock()
            .expect("recrawl count lock poisoned");
        *count += 1;

        let warning = match self.config.get_bool("suppress_recrawl_warnings", false) {
            Ok(true) => None,
            Ok(false) | Err(_) => Some(format!(
                "Recrawled this watch {} time{}, most recently because:\n{}\
To resolve, please review the information on\n{}#recrawl",
                *count,
                if *count == 1 { "" } else { "s" },
                reason,
                trouble_url()
            )),
        };
        self.set_warning(warning.clone());
        warning
    }

    pub fn set_failure_reason(&self, failure_reason: Option<String>) {
        *self
            .failure_reason
            .lock()
            .expect("failure reason lock poisoned") = failure_reason;
    }

    pub fn failure_reason(&self) -> Option<String> {
        self.failure_reason
            .lock()
            .expect("failure reason lock poisoned")
            .clone()
    }

    fn idle_reap_age(&self) -> io::Result<Duration> {
        Ok(Duration::from_secs(get_nonnegative_u64(
            &self.config,
            "idle_reap_age_seconds",
            "idle_reap_age",
            0,
        )?))
    }
}

#[derive(Clone)]
pub struct RootResolution {
    pub root: Arc<WatchedRoot>,
    pub relative_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct RootDiagnosticsSnapshot {
    roots: RwLock<Vec<Arc<WatchedRoot>>>,
}

impl RootDiagnosticsSnapshot {
    pub(crate) fn active_roots(&self) -> Vec<Arc<WatchedRoot>> {
        self.roots
            .read()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .filter(|root| !root.is_canceled())
            .cloned()
            .collect()
    }
}

#[derive(Debug, Default)]
pub struct RootRegistry {
    roots: BTreeMap<PathBuf, Arc<WatchedRoot>>,
    next_root_number: u64,
    diagnostic_snapshot: Arc<RootDiagnosticsSnapshot>,
}

impl RootRegistry {
    pub(crate) fn diagnostic_snapshot(&self) -> Arc<RootDiagnosticsSnapshot> {
        Arc::clone(&self.diagnostic_snapshot)
    }

    pub fn watch_path(&mut self, path: impl AsRef<Path>) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = canonicalize_path(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, "auto")
    }

    pub fn watch_path_with_watcher(
        &mut self,
        path: impl AsRef<Path>,
        watcher: &str,
    ) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = canonicalize_path(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, watcher)
    }

    pub fn watch_project_path(
        &mut self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<RootResolution> {
        let canonical = canonicalize_path(path.as_ref())?;
        if let Some((root, relative_path)) = self
            .find_enclosing_root(&canonical)
            .filter(|(root, _)| !root.is_canceled())
        {
            return Ok(RootResolution {
                root,
                relative_path,
            });
        }

        if let Some(project_root) = find_project_root(&canonical)? {
            validate_root_admission(&project_root)?;
            let root = self.get_or_create(project_root.clone(), "auto")?;
            let relative_path = relative_path(&project_root, &canonical);
            return Ok(RootResolution {
                root,
                relative_path,
            });
        }

        Ok(RootResolution {
            root: {
                validate_root_admission(&canonical)?;
                self.get_or_create(canonical, "auto")?
            },
            relative_path: None,
        })
    }

    pub fn resolve_existing(
        &self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<Option<RootResolution>> {
        let canonical = canonicalize_path(path.as_ref())?;
        Ok(self
            .find_enclosing_root(&canonical)
            .filter(|(root, _)| !root.is_canceled())
            .map(|(root, relative_path)| RootResolution {
                root,
                relative_path,
            }))
    }

    pub fn resolve_exact(&self, path: impl AsRef<Path>) -> std::io::Result<Option<RootResolution>> {
        let canonical = canonicalize_path(path.as_ref())?;
        Ok(self.roots.get(&canonical).and_then(|root| {
            if root.is_canceled() {
                None
            } else {
                Some(RootResolution {
                    root: Arc::clone(root),
                    relative_path: None,
                })
            }
        }))
    }

    pub fn list_roots(&self) -> Vec<PathBuf> {
        self.roots
            .values()
            .filter(|root| !root.is_canceled())
            .map(|root| root.canonical_path().to_path_buf())
            .collect()
    }

    pub fn active_roots(&self) -> Vec<Arc<WatchedRoot>> {
        self.roots
            .values()
            .filter(|root| !root.is_canceled())
            .cloned()
            .collect()
    }

    pub fn remove(&mut self, path: impl AsRef<Path>) -> std::io::Result<Option<Arc<WatchedRoot>>> {
        let canonical = canonicalize_path(path.as_ref())?;
        let key = self
            .find_enclosing_root(&canonical)
            .map(|(root, _)| root.canonical_path().to_path_buf());
        let removed = key.and_then(|root| self.roots.remove(&root));
        self.refresh_diagnostic_snapshot();
        Ok(removed)
    }

    pub fn remove_all(&mut self) -> Vec<PathBuf> {
        let roots = self.list_roots();
        self.roots.clear();
        self.refresh_diagnostic_snapshot();
        roots
    }

    fn get_or_create(&mut self, canonical: PathBuf, watcher: &str) -> io::Result<Arc<WatchedRoot>> {
        if let Some(existing) = self.roots.get(&canonical) {
            if !existing.is_canceled() {
                return Ok(Arc::clone(existing));
            }
        }

        let config = Configuration::for_root(&canonical)?;
        validate_ignore_config(&config)?;
        let cache_config = RootCacheConfig::from_config(&config)?;
        let watcher = if watcher == "auto" {
            resolve_configured_watcher(&config, watcher)?
        } else {
            watcher.to_string()
        };
        let case_sensitive = query_case_sensitivity_for_root(&canonical, &config)?;
        let root = Arc::new(WatchedRoot::new(
            canonical.clone(),
            watcher,
            self.allocate_root_number(),
            config,
            cache_config,
            case_sensitive,
        ));
        self.roots.insert(canonical, Arc::clone(&root));
        self.refresh_diagnostic_snapshot();
        Ok(root)
    }

    fn refresh_diagnostic_snapshot(&self) {
        *self
            .diagnostic_snapshot
            .roots
            .write()
            .unwrap_or_else(|err| err.into_inner()) = self.roots.values().cloned().collect();
    }

    fn allocate_root_number(&mut self) -> u64 {
        let next = if self.next_root_number == 0 {
            1
        } else {
            self.next_root_number
        };
        self.next_root_number = next + 1;
        next
    }

    fn find_enclosing_root(&self, path: &Path) -> Option<(Arc<WatchedRoot>, Option<PathBuf>)> {
        self.roots
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, watched)| (Arc::clone(watched), relative_path(root, path)))
    }
}

fn validate_root_admission(canonical: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if canonical.parent().is_none() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("cannot watch {}", canonical.display()),
        ));
    }

    let config = Configuration::global()?;
    validate_allowed_fs(canonical, &config)?;
    validate_root_restrictions(canonical, &config)?;
    Ok(())
}

fn first_permission_denied_directory(path: &Path) -> Option<PathBuf> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => return Some(path.to_path_buf()),
        Err(_) => return None,
    };

    for entry in entries.flatten() {
        let child = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Some(denied) = first_permission_denied_directory(&child) {
            return Some(denied);
        }
    }
    None
}

fn validate_allowed_fs(path: &Path, config: &Configuration) -> io::Result<()> {
    let Some(illegal) = config.get_string_array("illegal_fstypes")? else {
        return Ok(());
    };
    let detected = detect_watchman_filesystem_type(path)?;
    if illegal.iter().any(|name| name == &detected) {
        let advice = config.get_string(
            "illegal_fstypes_advice",
            "relocate the dir to an allowed filesystem type",
        )?;
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "path uses the \"{detected}\" filesystem and is disallowed by global config illegal_fstypes: {advice}"
            ),
        ));
    }
    Ok(())
}

fn validate_root_restrictions(path: &Path, config: &Configuration) -> io::Result<()> {
    let computed = config.compute_root_files()?;
    if !computed.enforcing {
        return Ok(());
    }

    let root_files = computed.root_files;
    if root_files.iter().any(|name| path.join(name).exists()) {
        return Ok(());
    }

    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        "Your watchman administrator has configured watchman to prevent watching this path.  None of the files listed in global config root_files are present and enforce_root_files is set to true",
    ))
}

fn validate_ignore_config(config: &Configuration) -> io::Result<()> {
    get_ignore_config_array(config, "ignore_vcs")?;
    get_ignore_config_array(config, "ignore_dirs")?;
    Ok(())
}

fn get_ignore_config_array(config: &Configuration, name: &str) -> io::Result<()> {
    config.get_string_array(name).map(|_| ()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{name} must be an array of strings"),
        )
    })
}

fn ignore_rules_for_config(config: &Configuration) -> io::Result<IgnoreRules> {
    const DEFAULT_IGNORE_VCS: &[&str] = &[".git", ".svn", ".hg", ".jj"];

    let ignored_dirs = config
        .get_string_array("ignore_dirs")?
        .unwrap_or_default()
        .into_iter()
        .map(|entry| normalize_ignore_entry(&entry))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    let ignored_vcs_dirs = config
        .get_string_array("ignore_vcs")?
        .unwrap_or_else(|| {
            DEFAULT_IGNORE_VCS
                .iter()
                .map(|entry| (*entry).to_string())
                .collect()
        })
        .into_iter()
        .map(|entry| normalize_ignore_entry(&entry))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();

    Ok(IgnoreRules::new(ignored_dirs, ignored_vcs_dirs))
}

fn normalize_ignore_entry(entry: &str) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in Path::new(&entry.replace('\\', "/")).components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }
    normalized
}

fn relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        None
    } else {
        Some(rel.components().collect())
    }
}

fn canonicalize_path(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(preferred_input_path(path))
}

#[cfg(target_os = "macos")]
fn preferred_input_path(path: &Path) -> PathBuf {
    rewrite_private_var_alias(path)
}

#[cfg(target_os = "macos")]
fn rewrite_private_var_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

#[cfg(not(target_os = "macos"))]
fn preferred_input_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn find_project_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let root_files = Configuration::global()?.compute_root_files()?.root_files;
    let mut current = Some(path);
    while let Some(candidate) = current {
        if root_files.iter().any(|name| candidate.join(name).exists()) {
            return Ok(Some(candidate.to_path_buf()));
        }
        current = candidate.parent();
    }
    Ok(None)
}

fn get_nonnegative_u64(
    config: &Configuration,
    primary: &str,
    legacy: &str,
    default: u64,
) -> io::Result<u64> {
    let value = if config.has_local(primary)
        || (!config.has_local(legacy) && config.has_global(primary)?)
    {
        config.get_int(primary, default as i64)?
    } else {
        config.get_int(legacy, default as i64)?
    };
    if value < 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Expected config value {} to be a non-negative integer",
                primary
            ),
        ));
    }
    Ok(value as u64)
}

fn get_local_nonnegative_u64(config: &Configuration, name: &str, default: u64) -> io::Result<u64> {
    let value = match config
        .local_object()
        .and_then(|local| local.get(name).cloned())
    {
        Some(value) => value.as_i64().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("Expected config value {name} to be an integer"),
            )
        })?,
        None => default as i64,
    };
    if value < 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("Expected config value {name} to be a non-negative integer"),
        ));
    }
    Ok(value as u64)
}

fn get_int_with_legacy_fallback(
    config: &Configuration,
    primary: &str,
    legacy: &str,
    default: i64,
) -> io::Result<i64> {
    if config.has_local(primary) || (!config.has_local(legacy) && config.has_global(primary)?) {
        config.get_int(primary, default)
    } else {
        config.get_int(legacy, default)
    }
}

fn usize_from_nonnegative_u64(name: &str, value: u64) -> io::Result<usize> {
    usize::try_from(value).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("Expected config value {name} to fit within usize"),
        )
    })
}

fn trouble_url() -> String {
    std::env::var("WATCHMAN_TROUBLE_URL").unwrap_or_else(|_| {
        "https://facebook.github.io/watchman/docs/troubleshooting.html".to_string()
    })
}

fn query_case_sensitivity_for_root(path: &Path, _config: &Configuration) -> io::Result<bool> {
    detect_case_sensitivity(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("watchman-root-{name}-{unique}-{nonce}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn configured_watcher_defaults_when_missing() {
        let root = temp_root("watcher-missing");
        let config = Configuration::for_root(&root).unwrap();

        assert_eq!(
            resolve_configured_watcher(&config, "auto").unwrap(),
            default_watcher()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn configured_watcher_maps_auto_to_platform_default() {
        let root = temp_root("watcher-auto");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"auto"}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();

        assert_eq!(
            resolve_configured_watcher(&config, "auto").unwrap(),
            default_watcher()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn configured_watcher_preserves_config_key_for_type_errors() {
        let root = temp_root("watcher-type-error");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":true}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();

        let err = resolve_configured_watcher(&config, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("watcher"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_roots_validate_watcher_from_root_config() {
        let root = temp_root("watcher-invalid-config");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let err = registry.get_or_create(canonical, "auto").unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains(WATCHER_CONFIG_KEY));
        assert!(err.to_string().contains("bogus"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_roots_reject_known_but_unimplemented_watcher_backends() {
        for watcher in ["kqueue", "eden", "win32"] {
            let root = temp_root(watcher);
            fs::write(
                root.join(".watchmanconfig"),
                format!(r#"{{"watcher":"{watcher}"}}"#),
            )
            .unwrap();

            let canonical = canonicalize_path(&root).unwrap();
            let mut registry = RootRegistry::default();
            let err = registry.get_or_create(canonical, "auto").unwrap_err();

            assert_eq!(err.kind(), ErrorKind::Unsupported);
            assert!(
                err.to_string()
                    .contains(&format!("unsupported watcher backend `{watcher}`"))
            );

            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn get_or_create_reuses_active_root_after_config_changes() {
        let root = temp_root("stable-root");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let reused = registry.get_or_create(canonical, "auto").unwrap();
        assert!(Arc::ptr_eq(&initial, &reused));
        assert_eq!(reused.watcher(), initial.watcher());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn get_or_create_reloads_config_for_recreated_root() {
        let root = temp_root("recreated-root");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();
        initial.cancel();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let err = registry.get_or_create(canonical, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("bogus"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_uses_defaults() {
        let root = temp_root("cache-defaults");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config, RootCacheConfig::default());

        let watched = WatchedRoot::new(
            root.clone(),
            "inotify",
            1,
            config,
            cache_config.clone(),
            true,
        );
        assert_eq!(watched.cache_config(), &cache_config);
        assert_eq!(
            watched.expensive_field_caches().sha1hex_stats().max_items,
            DEFAULT_CONTENT_HASH_MAX_ITEMS
        );
        assert_eq!(
            watched
                .expensive_field_caches()
                .symlink_target_stats()
                .max_items,
            DEFAULT_SYMLINK_TARGET_MAX_ITEMS
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_reads_explicit_values_and_zero_disables_cache_limits() {
        let root = temp_root("cache-explicit-values");
        fs::write(
            root.join(".watchmanconfig"),
            concat!(
                "{",
                "\"content_hash_max_items\":0,",
                "\"content_hash_negative_cache_ttl_ms\":7,",
                "\"content_hash_warming\":true,",
                "\"content_hash_max_warm_per_settle\":9,",
                "\"content_hash_warm_wait_before_settle\":true,",
                "\"symlink_target_max_items\":11",
                "}",
            ),
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(
            cache_config,
            RootCacheConfig {
                content_hash_max_items: 0,
                content_hash_negative_cache_ttl: Duration::from_millis(7),
                content_hash_warming: true,
                content_hash_max_warm_per_settle: 9,
                content_hash_warm_wait_before_settle: true,
                symlink_target_max_items: 11,
                settle_period: Duration::from_millis(20),
            }
        );

        let watched = WatchedRoot::new(
            root.clone(),
            "inotify",
            1,
            config,
            cache_config.clone(),
            true,
        );
        assert_eq!(
            watched.expensive_field_caches().sha1hex_stats().max_items,
            0
        );
        assert_eq!(
            watched
                .expensive_field_caches()
                .symlink_target_stats()
                .max_items,
            11
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_rejects_negative_integer_values() {
        let root = temp_root("cache-negative");
        fs::write(
            root.join(".watchmanconfig"),
            r#"{"content_hash_negative_cache_ttl_ms":-1}"#,
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(
            err.to_string()
                .contains("content_hash_negative_cache_ttl_ms")
        );
        assert!(err.to_string().contains("non-negative integer"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_rejects_wrong_types() {
        let root = temp_root("cache-wrong-types");
        fs::write(
            root.join(".watchmanconfig"),
            concat!(
                "{",
                "\"content_hash_max_items\":true,",
                "\"content_hash_warming\":\"yes\"",
                "}",
            ),
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("content_hash_max_items"));
        assert!(err.to_string().contains("an integer"));

        fs::write(
            root.join(".watchmanconfig"),
            r#"{"content_hash_warming":"yes"}"#,
        )
        .unwrap();
        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("content_hash_warming"));
        assert!(err.to_string().contains("a boolean"));

        let _ = fs::remove_dir_all(root);
    }

    fn install_silent_backend(root: &WatchedRoot) -> crate::watcher::WatcherEventSender {
        root.install_silent_backend_for_test()
    }

    #[test]
    fn sync_to_now_short_positive_timeout_requires_watcher_observation() {
        let root = temp_root("sync-short-timeout");
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let _driver = install_silent_backend(&watched);

        for timeout in [Duration::from_millis(1), Duration::from_millis(9)] {
            let err = watched.sync_to_now(timeout).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::TimedOut, "timeout: {timeout:?}");
            assert!(err.to_string().contains("timed out waiting for cookie"));
        }

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_to_now_zero_timeout_bypasses_watcher_observation() {
        let root = temp_root("sync-zero-timeout");
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let _driver = install_silent_backend(&watched);

        let result = watched.sync_to_now(Duration::ZERO).unwrap();
        assert_eq!(result.cookie_file_names.len(), 1);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sync_to_now_retries_after_recrawl_abort_until_deadline() {
        let root = temp_root("sync-recrawl-retry");
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let driver = install_silent_backend(&watched);

        driver
            .send(Err(notify::Error::generic("recrawl")))
            .expect("send recrawl");

        let timeout = Duration::from_millis(50);
        let start = Instant::now();
        let err = watched.sync_to_now(timeout).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(
            watched.is_fresh_instance(),
            "recrawl must be applied before the aborted cookie is observed"
        );
        assert!(start.elapsed() >= timeout);
        assert!(start.elapsed() < Duration::from_secs(2));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_reads_local_settle_period() {
        let root = temp_root("settle-period");
        fs::write(root.join(".watchmanconfig"), r#"{"settle":250}"#).unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config.settle_period, Duration::from_millis(250));

        let watched = WatchedRoot::new(root.clone(), "inotify", 1, config, cache_config, true);
        assert_eq!(watched.settle_period(), Duration::from_millis(250));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_defaults_settle_period_to_upstream_twenty_ms() {
        let root = temp_root("settle-default");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config.settle_period, Duration::from_millis(20));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_rejects_invalid_settle_shapes() {
        let root = temp_root("settle-invalid");
        fs::write(root.join(".watchmanconfig"), r#"{"settle":-1}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("settle"));

        fs::write(root.join(".watchmanconfig"), r#"{"settle":"soon"}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("settle"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn poll_settle_ready_requires_quiet_period_after_watcher_activity() {
        let root = temp_root("settle-quiet-period");
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let quiet = Duration::from_millis(120);
        let activity = |name: &str| {
            let path = root.join(name);
            fs::write(&path, b"x").unwrap();
            watched.apply_watcher_outcome(WatcherOutcome::ApplyEvents(vec![
                crate::watcher::FileChange {
                    path,
                    kind: crate::watcher::FileChangeKind::Modify,
                },
            ]));
        };

        activity("first.txt");
        assert!(
            !watched.poll_settle_ready(quiet),
            "watcher activity must reset the quiet period"
        );

        std::thread::sleep(Duration::from_millis(60));
        activity("second.txt");
        assert!(
            !watched.poll_settle_ready(quiet),
            "a later watcher event must restart the quiet period"
        );

        std::thread::sleep(quiet + Duration::from_millis(40));
        assert!(
            watched.poll_settle_ready(quiet),
            "completion requires a full quiet period with no watcher activity"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn client_activity_does_not_delay_settle_dispatch() {
        let root = temp_root("settle-client-activity");
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let quiet = Duration::from_millis(80);

        std::thread::sleep(quiet + Duration::from_millis(40));
        watched.note_client_activity();
        assert!(
            watched.poll_settle_ready(quiet),
            "client commands are not watcher activity and must not delay settling"
        );

        let _ = fs::remove_dir_all(root);
    }
}
