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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::config::{Configuration, VCS_DIRS};
use crate::cookie_sync::CookieSync;
use crate::fs_detect::{detect_case_sensitivity, detect_watchman_filesystem_type};
use crate::query::normalize_relative_root;
use crate::sync::lock;
use crate::view::{ExpensiveFieldCacheStats, IgnoreRules, InMemoryView, QueryableView};
#[cfg(test)]
use crate::watcher::WatcherEventSender;
use crate::watcher::{
    FSEVENTS, WatcherBackendRuntime, WatcherNameStatus, WatcherOutcome, attach_watcher_backend,
    classify_watcher_name, default_watcher, is_notify_failure_reason, known_watcher_names,
};

const WATCHER_CONFIG_KEY: &str = "watcher";
const MIN_SYNC_TIMEOUT: Duration = Duration::from_millis(10);
// Upstream Watchman 4.9 defaults the local `settle` period to 20ms.
const DEFAULT_SETTLE_PERIOD_MS: u64 = 20;
const DEFAULT_CONTENT_HASH_MAX_ITEMS: usize = 128 * 1024;
const DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS: u64 = 2_000;
const DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE: usize = 1_024;
const DEFAULT_SYMLINK_TARGET_MAX_ITEMS: usize = 32 * 1024;

#[derive(Clone, Copy, Debug)]
enum CrawlStatus {
    Pending,
    Crawling,
    Recrawling,
    Idle,
}

impl CrawlStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Crawling => "crawling",
            Self::Recrawling => "recrawling",
            Self::Idle => "idle",
        }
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
            content_hash_max_items: config
                .get_usize("content_hash_max_items", DEFAULT_CONTENT_HASH_MAX_ITEMS)?,
            content_hash_negative_cache_ttl: Duration::from_millis(config.get_u64(
                "content_hash_negative_cache_ttl_ms",
                DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS,
            )?),
            content_hash_warming: config.get_bool("content_hash_warming", false)?,
            content_hash_max_warm_per_settle: config.get_usize(
                "content_hash_max_warm_per_settle",
                DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE,
            )?,
            content_hash_warm_wait_before_settle: config
                .get_bool("content_hash_warm_wait_before_settle", false)?,
            symlink_target_max_items: config
                .get_usize("symlink_target_max_items", DEFAULT_SYMLINK_TARGET_MAX_ITEMS)?,
            // Upstream scopes `settle` to the local `.watchmanconfig`; a global
            // value is not a fallback for it.
            settle_period: Duration::from_millis(if config.has_local("settle") {
                config.get_u64("settle", DEFAULT_SETTLE_PERIOD_MS)?
            } else {
                DEFAULT_SETTLE_PERIOD_MS
            }),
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
        WatcherNameStatus::Unknown => {
            let names: Vec<String> = std::iter::once("auto")
                .chain(known_watcher_names())
                .map(|name| format!("`{name}`"))
                .collect();
            #[expect(clippy::expect_used, reason = "the list always starts with `auto`")]
            let (last, rest) = names.split_last().expect("watcher names are never empty");
            Err(io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "{WATCHER_CONFIG_KEY} must be one of {}, or {last}; got `{watcher}`",
                    rest.join(", ")
                ),
            ))
        }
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
    crawl_status: Mutex<CrawlStatus>,
    done_initial: AtomicBool,
    asserted_states: Mutex<BTreeSet<String>>,
    created_at: Instant,
    last_activity: Mutex<Instant>,
    last_watcher_activity: Mutex<Instant>,
    warning: Mutex<Option<String>>,
    failure_reason: Mutex<Option<String>>,
    recrawl_count: Mutex<u64>,
    last_reap_timestamp: Mutex<Instant>,
    enable_parallel_crawl: AtomicBool,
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
            cookie_sync: CookieSync::new(canonical_path),
            watcher,
            backend: Mutex::new(None),
            backend_attached: AtomicBool::new(false),
            pending_watcher_events: Arc::new(AtomicUsize::new(0)),
            canceled: AtomicBool::new(false),
            crawl_status: Mutex::new(CrawlStatus::Pending),
            done_initial: AtomicBool::new(false),
            asserted_states: Mutex::new(BTreeSet::new()),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
            last_watcher_activity: Mutex::new(Instant::now()),
            warning: Mutex::new(None),
            failure_reason: Mutex::new(None),
            recrawl_count: Mutex::new(0),
            last_reap_timestamp: Mutex::new(Instant::now()),
            enable_parallel_crawl: AtomicBool::new(true),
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
        self.set_crawl_status(CrawlStatus::Crawling);
        self.view.mark_ready();
        self.done_initial.store(true, Ordering::Release);
        self.set_crawl_status(CrawlStatus::Idle);
    }

    fn set_crawl_status(&self, status: CrawlStatus) {
        *lock(&self.crawl_status) = status;
    }

    pub fn crawl_status(&self) -> &'static str {
        lock(&self.crawl_status).as_str()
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
        lock(&self.backend).is_some()
    }

    pub fn backend_name(&self) -> Option<String> {
        lock(&self.backend)
            .as_ref()
            .map(|backend| backend.watcher_name().to_string())
    }

    pub fn prepare_for_use(&self) -> io::Result<()> {
        if !self.has_backend() {
            let backend = match attach_watcher_backend(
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
                let mut slot = lock(&self.backend);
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

    /// Local `settle` period from `.watchmanconfig`.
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
        match outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.view
                        .apply_changes_with_cookie_sync(&changes, Some(&self.cookie_sync));
                    self.touch_activity();
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                if is_notify_failure_reason(&reason) {
                    let _ = crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!(
                            "watcher error for {}: {reason}",
                            self.canonical_path.display()
                        ),
                    );
                }
                let warning = self.schedule_recrawl_warning(&reason);
                self.mark_recrawl_with_warning(reason, warning);
                self.cookie_sync.abort_all_cookies();
                self.touch_activity();
            }
            WatcherOutcome::CancelRoot => self.cancel(),
        }
    }

    pub fn mark_debug_recrawl(&self) {
        let warning = self.schedule_recrawl_warning("debug-recrawl");
        self.mark_recrawl_with_warning("debug-recrawl", warning);
        self.cookie_sync.abort_all_cookies();
        self.touch_activity();
    }

    fn touch_activity(&self) {
        let now = Instant::now();
        *lock(&self.last_activity) = now;
        *lock(&self.last_watcher_activity) = now;
    }

    pub fn mark_recrawl_with_warning(&self, reason: impl Into<String>, warning: Option<String>) {
        self.set_crawl_status(CrawlStatus::Recrawling);
        self.view.mark_recrawl_with_warning(reason, warning);
        self.set_crawl_status(CrawlStatus::Idle);
    }

    pub fn set_asserted_state(&self, name: &str, enter: bool) {
        let mut asserted = lock(&self.asserted_states);
        if enter {
            asserted.insert(name.to_string());
        } else {
            asserted.remove(name);
        }
    }

    pub fn asserted_states(&self) -> BTreeSet<String> {
        lock(&self.asserted_states).clone()
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    pub fn filesystem_type(&self) -> String {
        detect_watchman_filesystem_type(&self.canonical_path)
            .unwrap_or_else(|_| "unknown".to_string())
    }

    pub fn set_parallel_crawl(&self, enabled: bool) {
        self.enable_parallel_crawl.store(enabled, Ordering::Relaxed);
    }

    pub fn parallel_crawl_enabled(&self) -> bool {
        self.enable_parallel_crawl.load(Ordering::Relaxed)
    }

    /// Reports whether the watcher has been quiet for `quiet_period`. Client
    /// commands do not count as watcher activity here.
    pub fn poll_settle_ready(&self, quiet_period: Duration) -> bool {
        let last = *lock(&self.last_watcher_activity);
        last.elapsed() >= quiet_period
    }

    pub fn sync_from_backend(&self) -> io::Result<Vec<WatcherOutcome>> {
        if self.cancel_if_fsevents_root_replaced() {
            return Ok(vec![WatcherOutcome::CancelRoot]);
        }

        let outcomes = {
            let slot = lock(&self.backend);
            let Some(backend) = slot.as_ref() else {
                return Ok(Vec::new());
            };
            backend.drain_outcomes(self.canonical_path(), &self.pending_watcher_events)?
        };

        // Apply each run of consecutive event batches as one view update so a
        // burst of watcher events costs one pass instead of one per event.
        let mut batched_changes = Vec::new();
        for outcome in &outcomes {
            if let WatcherOutcome::ApplyEvents(changes) = outcome {
                batched_changes.extend_from_slice(changes);
                continue;
            }
            if !batched_changes.is_empty() {
                self.apply_watcher_outcome(WatcherOutcome::ApplyEvents(std::mem::take(
                    &mut batched_changes,
                )));
            }
            self.apply_watcher_outcome(outcome.clone());
        }
        if !batched_changes.is_empty() {
            self.apply_watcher_outcome(WatcherOutcome::ApplyEvents(batched_changes));
        }
        Ok(outcomes)
    }

    /// Replaces the live backend with a watcher that never emits an event, so
    /// cookie observation depends on the deadline.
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
        let old_backend = lock(&self.backend).replace(WatcherBackendRuntime::new(
            crate::watcher::INOTIFY,
            watcher,
            rx,
        ));
        self.backend_attached.store(true, Ordering::Release);
        drop(old_backend);
        self.pending_watcher_events.store(0, Ordering::Release);
        driver
    }

    pub fn sync_to_now(&self, timeout: Duration) -> io::Result<()> {
        if self.has_backend() {
            self.fail_if_fsevents_root_replaced()?;
            if timeout.is_zero() {
                // A zero timeout is an explicit bypass: it is never expected
                // to observe the watcher and must not wait for one.
                return self.bypass_cookie_sync(timeout);
            }

            // Give short positive timeouts at least one poll interval to let
            // the watcher genuinely observe the cookie, but never manufacture
            // an observation. Success below always comes from the backend.
            let effective_timeout = timeout.max(MIN_SYNC_TIMEOUT);
            match self
                .cookie_sync
                .sync_to_now(effective_timeout, || self.sync_from_backend().map(|_| ()))
            {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::TimedOut => {
                    return Err(crate::cookie_sync::sync_timeout_error(timeout));
                }
                Err(err) => return Err(err),
            }

            if self.backend_name().as_deref() == Some(FSEVENTS) {
                self.fail_if_fsevents_root_replaced()?;
                self.view.reconcile_with_disk();
            }
            return Ok(());
        }

        self.bypass_cookie_sync(timeout)
    }

    fn bypass_cookie_sync(&self, timeout: Duration) -> io::Result<()> {
        let pending = self.cookie_sync.sync()?;
        let cookie_paths = pending.cookie_file_names().to_vec();
        for cookie_path in cookie_paths {
            self.cookie_sync.notify_cookie(&cookie_path);
        }
        match pending.wait(timeout)? {
            crate::cookie_sync::SyncWaitOutcome::Observed => Ok(()),
            crate::cookie_sync::SyncWaitOutcome::Aborted => Err(io::Error::new(
                ErrorKind::Interrupted,
                "syncToNow aborted while waiting for cookie observation",
            )),
        }
    }

    /// Cancels the root and returns true when an FSEvents-watched root
    /// directory was removed and replaced.
    fn cancel_if_fsevents_root_replaced(&self) -> bool {
        let replaced =
            self.backend_name().as_deref() == Some(FSEVENTS) && self.root_identity_changed();
        if replaced {
            self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
        }
        replaced
    }

    fn fail_if_fsevents_root_replaced(&self) -> io::Result<()> {
        if self.cancel_if_fsevents_root_replaced() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "root dir was removed and replaced",
            ));
        }
        Ok(())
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
        *lock(&self.last_activity) = Instant::now();
    }

    pub fn should_reap_idle(&self, has_triggers: bool, has_subscribers: bool) -> io::Result<bool> {
        let idle_reap_age = self.idle_reap_age()?;
        if idle_reap_age.is_zero() {
            return Ok(false);
        }

        let now = Instant::now();
        let last_activity = *lock(&self.last_activity);
        let mut last_reap = lock(&self.last_reap_timestamp);

        let should_reap = now > last_activity + idle_reap_age
            && !has_triggers
            && !has_subscribers
            && now > *last_reap;
        *last_reap = now;
        Ok(should_reap)
    }

    pub fn gc_age_seconds(&self) -> io::Result<i64> {
        let name = self
            .config
            .key_with_legacy_fallback("gc_age_seconds", "gc_age")?;
        self.config.get_int(name, 43_200)
    }

    pub fn gc_interval_seconds(&self) -> io::Result<i64> {
        let name = self
            .config
            .key_with_legacy_fallback("gc_interval_seconds", "gc_interval")?;
        self.config.get_int(name, 86_400)
    }

    pub fn local_config_object(&self) -> Option<serde_json::Value> {
        self.config.local_object()
    }

    pub fn enforce_unique_subscription_names(&self) -> io::Result<bool> {
        self.config
            .get_bool("enforce_unique_subscription_names", false)
    }

    pub fn set_warning(&self, warning: Option<String>) {
        *lock(&self.warning) = warning;
    }

    pub fn warning(&self) -> Option<String> {
        lock(&self.warning).clone()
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
        let mut count = lock(&self.recrawl_count);
        *count += 1;

        let warning = match self.config.get_bool("suppress_recrawl_warnings", false) {
            Ok(true) => None,
            Ok(false) | Err(_) => Some(format!(
                "Recrawled this watch {} time{}, most recently because:\n{}\
To resolve, please review the information on\n{}#recrawl",
                *count,
                if *count == 1 { "" } else { "s" },
                reason,
                crate::poison::trouble_url()
            )),
        };
        self.set_warning(warning.clone());
        warning
    }

    pub fn set_failure_reason(&self, failure_reason: Option<String>) {
        *lock(&self.failure_reason) = failure_reason;
    }

    pub fn failure_reason(&self) -> Option<String> {
        lock(&self.failure_reason).clone()
    }

    fn idle_reap_age(&self) -> io::Result<Duration> {
        let name = self
            .config
            .key_with_legacy_fallback("idle_reap_age_seconds", "idle_reap_age")?;
        Ok(Duration::from_secs(self.config.get_u64(name, 0)?))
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        let canonical = std::fs::canonicalize(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, "auto")
    }

    pub fn watch_path_with_watcher(
        &mut self,
        path: impl AsRef<Path>,
        watcher: &str,
    ) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, watcher)
    }

    pub fn watch_project_path(
        &mut self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<RootResolution> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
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
        let canonical = std::fs::canonicalize(path.as_ref())?;
        Ok(self
            .find_enclosing_root(&canonical)
            .filter(|(root, _)| !root.is_canceled())
            .map(|(root, relative_path)| RootResolution {
                root,
                relative_path,
            }))
    }

    pub fn resolve_exact(&self, path: impl AsRef<Path>) -> std::io::Result<Option<RootResolution>> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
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
        let canonical = std::fs::canonicalize(path.as_ref())?;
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
        let case_sensitive = detect_case_sensitivity(&canonical)?;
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
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            self.roots.values().cloned().collect();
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

    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .find_map(|entry| first_permission_denied_directory(&entry.path()))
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
    let ignored_dirs = config
        .get_string_array("ignore_dirs")?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| normalize_relative_root(&entry))
        .collect();
    let ignored_vcs_dirs = config
        .get_string_array("ignore_vcs")?
        .unwrap_or_else(|| VCS_DIRS.iter().map(|entry| (*entry).to_string()).collect())
        .into_iter()
        .filter_map(|entry| normalize_relative_root(&entry))
        .collect();

    Ok(IgnoreRules::new(ignored_dirs, ignored_vcs_dirs))
}

fn relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        None
    } else {
        Some(rel.components().collect())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::tempdir;
    use std::fs;

    #[test]
    fn configured_watcher_defaults_to_the_platform_watcher() {
        for config_file in [None, Some(r#"{"watcher":"auto"}"#)] {
            let root_dir = tempdir();
            let root = root_dir.path();
            if let Some(contents) = config_file {
                fs::write(root.join(".watchmanconfig"), contents).unwrap();
            }
            let config = Configuration::for_root(root).unwrap();

            assert_eq!(
                resolve_configured_watcher(&config, "auto").unwrap(),
                default_watcher()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn permission_scan_reports_nested_unreadable_directory_only() {
        use std::os::unix::fs::PermissionsExt;

        let root_dir = tempdir();
        let denied = root_dir.path().join("a").join("denied");
        fs::create_dir_all(&denied).unwrap();
        fs::create_dir_all(root_dir.path().join("b")).unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
        // The superuser ignores directory modes, which would make this scan vacuous.
        if fs::read_dir(&denied).is_ok() {
            eprintln!("skipping: directory modes are not enforced for this user");
            fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let found = first_permission_denied_directory(root_dir.path());
        let missing = first_permission_denied_directory(&root_dir.path().join("missing"));
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(found, Some(denied));
        assert_eq!(missing, None);
        assert_eq!(first_permission_denied_directory(root_dir.path()), None);
    }

    #[test]
    fn configured_watcher_preserves_config_key_for_type_errors() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":true}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();

        let err = resolve_configured_watcher(&config, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("watcher"));
    }

    #[test]
    fn new_roots_validate_watcher_from_root_config() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let canonical = std::fs::canonicalize(&root).unwrap();
        let mut registry = RootRegistry::default();
        let err = registry.get_or_create(canonical, "auto").unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains(WATCHER_CONFIG_KEY));
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn new_roots_reject_known_but_unimplemented_watcher_backends() {
        for watcher in ["kqueue", "eden", "win32"] {
            let root_dir = tempdir();
            let root = root_dir.path().to_path_buf();
            fs::write(
                root.join(".watchmanconfig"),
                format!(r#"{{"watcher":"{watcher}"}}"#),
            )
            .unwrap();

            let canonical = std::fs::canonicalize(&root).unwrap();
            let mut registry = RootRegistry::default();
            let err = registry.get_or_create(canonical, "auto").unwrap_err();

            assert_eq!(err.kind(), ErrorKind::Unsupported);
            assert!(
                err.to_string()
                    .contains(&format!("unsupported watcher backend `{watcher}`"))
            );
        }
    }

    #[test]
    fn get_or_create_reuses_active_root_after_config_changes() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = std::fs::canonicalize(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let reused = registry.get_or_create(canonical, "auto").unwrap();
        assert!(Arc::ptr_eq(&initial, &reused));
        assert_eq!(reused.watcher(), initial.watcher());
    }

    #[test]
    fn get_or_create_reloads_config_for_recreated_root() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = std::fs::canonicalize(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();
        initial.cancel();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let err = registry.get_or_create(canonical, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn root_cache_config_uses_defaults() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();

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
    }

    #[test]
    fn root_cache_config_reads_explicit_values_and_zero_disables_cache_limits() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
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
    }

    #[test]
    fn root_cache_config_rejects_negative_integer_values() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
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
    }

    #[test]
    fn root_cache_config_rejects_wrong_types() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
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
        assert!(err.to_string().contains("a non-negative integer"));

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
    }

    #[test]
    fn sync_to_now_short_positive_timeout_requires_watcher_observation() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let _driver = watched.install_silent_backend_for_test();

        for timeout in [Duration::from_millis(1), Duration::from_millis(9)] {
            let err = watched.sync_to_now(timeout).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::TimedOut, "timeout: {timeout:?}");
            assert!(err.to_string().contains("timed out waiting for cookie"));
        }
    }

    #[test]
    fn sync_to_now_zero_timeout_bypasses_watcher_observation() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let _driver = watched.install_silent_backend_for_test();

        watched.sync_to_now(Duration::ZERO).unwrap();
    }

    #[test]
    fn sync_to_now_retries_after_recrawl_abort_until_deadline() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let driver = watched.install_silent_backend_for_test();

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
    }

    #[test]
    fn root_cache_config_reads_local_settle_period() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), r#"{"settle":250}"#).unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config.settle_period, Duration::from_millis(250));

        let watched = WatchedRoot::new(root.clone(), "inotify", 1, config, cache_config, true);
        assert_eq!(watched.settle_period(), Duration::from_millis(250));
    }

    #[test]
    fn root_cache_config_defaults_settle_period_to_upstream_twenty_ms() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config.settle_period, Duration::from_millis(20));
    }

    #[test]
    fn root_cache_config_rejects_invalid_settle_shapes() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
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
    }

    #[test]
    fn poll_settle_ready_requires_quiet_period_after_watcher_activity() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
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
    }

    #[test]
    fn client_activity_does_not_delay_settle_dispatch() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let quiet = Duration::from_millis(80);

        std::thread::sleep(quiet + Duration::from_millis(40));
        watched.note_client_activity();
        assert!(
            watched.poll_settle_ready(quiet),
            "client commands are not watcher activity and must not delay settling"
        );
    }
}
