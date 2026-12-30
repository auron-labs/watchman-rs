/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A watched root: its live state, and the registry of every root the daemon
//! watches.

mod admission;
pub mod cookie_sync;
pub mod fs_detect;
mod ignore;

pub use admission::RootAdmissionError;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::config::Configuration;
use crate::query::{ExpensiveFieldCaches, QueryTarget};
use crate::root_relative::relative_to_root;
use crate::sync::{lock, read, write};
use crate::view::InMemoryView;
#[cfg(test)]
use crate::watcher::WatcherEventSender;
use crate::watcher::{
    WatcherBackendRuntime, WatcherKind, WatcherNameStatus, WatcherOutcome, attach_watcher_backend,
    classify_watcher_name, is_notify_failure_reason, known_watcher_names,
};
use cookie_sync::CookieSync;
use fs_detect::{detect_case_sensitivity, detect_watchman_filesystem_type};
use ignore::RootIgnore;

const WATCHER_CONFIG_KEY: &str = "watcher";
const MIN_SYNC_TIMEOUT: Duration = Duration::from_millis(10);
// Upstream Watchman 4.9 defaults the local `settle` period to 20ms.
const DEFAULT_SETTLE_PERIOD_MS: u64 = 20;
const DEFAULT_CONTENT_HASH_MAX_ITEMS: usize = 128 * 1024;
const DEFAULT_SYMLINK_TARGET_MAX_ITEMS: usize = 32 * 1024;
const DEFAULT_GC_AGE_SECONDS: u64 = 43_200;
const DEFAULT_GC_INTERVAL_SECONDS: u64 = 86_400;
const DEFAULT_IDLE_REAP_AGE_SECONDS: u64 = 0;
/// How long a root that failed to attach reports that failure again before the
/// next request tries to attach it afresh.
const ATTACH_RETRY_DELAY: Duration = Duration::from_secs(60);

/// The settings read when a root is created. They stay fixed for the life of
/// the root; the settings read per call (`gc_*`, `idle_reap_age*`,
/// `suppress_recrawl_warnings`, `enforce_unique_subscription_names`) follow
/// global configuration reloads.
struct RootSettings {
    content_hash_max_items: usize,
    symlink_target_max_items: usize,
    settle_period: Duration,
    ignore: RootIgnore,
}

impl RootSettings {
    fn from_config(config: &Configuration) -> io::Result<Self> {
        // Read per call after this, so a malformed value is refused here.
        config.get_bool("suppress_recrawl_warnings", false)?;
        Ok(Self {
            ignore: RootIgnore::from_config(config)?,
            content_hash_max_items: config
                .get_usize("content_hash_max_items", DEFAULT_CONTENT_HASH_MAX_ITEMS)?,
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

fn validate_watcher_name(watcher: &str) -> io::Result<WatcherKind> {
    match classify_watcher_name(watcher) {
        WatcherNameStatus::Supported => Ok(WatcherKind::platform_default()),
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

/// The backend a new root uses: the configured `watcher`, with `auto`
/// resolved to the platform default.
fn resolve_watcher(config: &Configuration) -> io::Result<WatcherKind> {
    let configured = config.get_string(WATCHER_CONFIG_KEY, "auto")?;
    if configured == "auto" {
        return Ok(WatcherKind::platform_default());
    }
    validate_watcher_name(&configured)
}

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

/// What the root's watcher reported since the daemon last acted on it.
/// Whoever drains the watcher (a cookie sync as often as the runtime poll)
/// only applies events to the view; triggers and subscriptions learn of them
/// from here.
#[derive(Debug, Default, Clone, Copy)]
pub struct RootActivity {
    /// Anything arrived that subscriptions may need to re-evaluate.
    pub changed: bool,
    /// The view changed or was recrawled, so triggers have work to do.
    pub triggers_dirty: bool,
}

#[derive(Debug)]
struct AttachFailure {
    kind: ErrorKind,
    message: String,
    at: Instant,
}

#[derive(Debug)]
pub struct WatchedRoot {
    canonical_path: PathBuf,
    watcher: WatcherKind,
    config: Configuration,
    settle_period: Duration,
    view: Arc<InMemoryView>,
    expensive_field_caches: Arc<ExpensiveFieldCaches>,
    cookie_sync: CookieSync,
    backend: Mutex<Option<WatcherBackendRuntime>>,
    /// The outcome of the one attempt to attach this root.
    attach: OnceLock<Result<(), AttachFailure>>,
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
    recrawl_count: AtomicU64,
    activity: Mutex<RootActivity>,
}

impl WatchedRoot {
    fn new(
        canonical_path: PathBuf,
        watcher: WatcherKind,
        root_number: u64,
        config: Configuration,
        settings: RootSettings,
        case_sensitive: bool,
    ) -> Self {
        let mut view = InMemoryView::new(canonical_path.clone(), root_number);
        view.set_case_sensitive(case_sensitive);
        view.set_ignore_rules(settings.ignore.rules);
        Self {
            cookie_sync: CookieSync::new(canonical_path.clone(), settings.ignore.vcs_dirs),
            canonical_path,
            config,
            settle_period: settings.settle_period,
            view: Arc::new(view),
            expensive_field_caches: Arc::new(ExpensiveFieldCaches::new(
                settings.content_hash_max_items,
                settings.symlink_target_max_items,
            )),
            watcher,
            backend: Mutex::new(None),
            attach: OnceLock::new(),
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
            recrawl_count: AtomicU64::new(0),
            activity: Mutex::new(RootActivity::default()),
        }
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn watcher(&self) -> &'static str {
        self.watcher.name()
    }

    pub fn mark_ready(&self) {
        self.set_crawl_status(CrawlStatus::Crawling);
        let unreadable = self.view.mark_ready();
        self.done_initial.store(true, Ordering::Release);
        self.set_crawl_status(CrawlStatus::Idle);
        if let Some(path) = unreadable {
            self.set_permission_warning(&path);
        }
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
        if self.has_backend() {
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

    /// Attaches the watcher and crawls the root. This runs once: concurrent
    /// callers wait for it, and later callers get the same result.
    pub fn prepare_for_use(&self) -> io::Result<()> {
        if let Err(failure) = self.attach.get_or_init(|| self.attach_and_crawl()) {
            return Err(io::Error::new(failure.kind, failure.message.clone()));
        }
        self.view.wait_until_ready();
        Ok(())
    }

    fn attach_and_crawl(&self) -> Result<(), AttachFailure> {
        if self.has_backend() {
            return Ok(());
        }
        let backend = match attach_watcher_backend(
            self.watcher,
            self.canonical_path(),
            self.view.ignore_rules(),
            Arc::clone(&self.pending_watcher_events),
        ) {
            Ok(backend) => backend,
            Err(err) => {
                self.set_failure_reason(Some(format!("failed to attach watcher backend: {err}")));
                crate::logging::write_log(
                    crate::logging::LogLevel::Err,
                    &format!(
                        "watcher error attaching to {}: {err}",
                        self.canonical_path().display()
                    ),
                );
                return Err(AttachFailure {
                    kind: err.kind(),
                    message: err.to_string(),
                    at: Instant::now(),
                });
            }
        };
        // The backend is installed after the crawl, so events queued meanwhile
        // are applied on top of it.
        self.mark_ready();
        *lock(&self.backend) = Some(backend);
        self.set_failure_reason(None);
        Ok(())
    }

    /// Whether attaching succeeded, or `None` while it has not finished.
    pub(crate) fn attach_succeeded(&self) -> Option<bool> {
        self.attach.get().map(Result::is_ok)
    }

    fn attach_retry_due(&self) -> bool {
        matches!(self.attach.get(), Some(Err(failure)) if failure.at.elapsed() >= ATTACH_RETRY_DELAY)
    }

    pub fn view(&self) -> Arc<InMemoryView> {
        Arc::clone(&self.view)
    }

    pub fn settle_period(&self) -> Duration {
        self.settle_period
    }

    pub fn query_target(&self) -> QueryTarget<'_> {
        QueryTarget {
            view: &self.view,
            caches: &self.expensive_field_caches,
        }
    }

    pub fn apply_watcher_outcome(&self, outcome: WatcherOutcome) {
        {
            let mut activity = lock(&self.activity);
            match &outcome {
                WatcherOutcome::ApplyEvents(changes) => {
                    activity.changed = true;
                    activity.triggers_dirty |= !changes.is_empty();
                }
                WatcherOutcome::DesyncedRecrawl { .. } => {
                    activity.changed = true;
                    activity.triggers_dirty = true;
                }
                WatcherOutcome::CancelRoot => {}
            }
        }
        match outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    let (cookies, changes): (Vec<_>, Vec<_>) = changes
                        .into_iter()
                        .partition(|change| self.cookie_sync.is_cookie_path(&change.path));
                    self.view.apply_changes(&changes);
                    for cookie in cookies {
                        self.cookie_sync.notify_cookie(&cookie.path);
                    }
                    self.touch_activity();
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                if is_notify_failure_reason(&reason) {
                    crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!(
                            "watcher error for {}: {reason}",
                            self.canonical_path.display()
                        ),
                    );
                }
                self.recrawl(reason);
            }
            WatcherOutcome::CancelRoot => self.cancel(),
        }
    }

    pub fn mark_debug_recrawl(&self) {
        self.recrawl("debug-recrawl".to_string());
    }

    fn recrawl(&self, reason: String) {
        let warning = self.schedule_recrawl_warning(&reason);
        self.mark_recrawl_with_warning(reason, warning);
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

    /// Upstream reports `unknown` when the filesystem type cannot be read.
    pub fn filesystem_type(&self) -> String {
        detect_watchman_filesystem_type(&self.canonical_path)
            .unwrap_or_else(|_| "unknown".to_string())
    }

    pub fn poll_settle_ready(&self, quiet_period: Duration) -> bool {
        let last = *lock(&self.last_watcher_activity);
        last.elapsed() >= quiet_period
    }

    /// Takes the activity recorded since the last call.
    pub fn take_activity(&self) -> RootActivity {
        std::mem::take(&mut *lock(&self.activity))
    }

    /// Applies the events the watcher has queued to the view.
    pub fn sync_from_backend(&self) {
        if self.cancel_if_root_replaced() {
            return;
        }

        let outcomes = {
            let mut slot = lock(&self.backend);
            let Some(backend) = slot.as_mut() else {
                return;
            };
            backend.drain_outcomes(self.canonical_path(), &self.pending_watcher_events)
        };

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
    }

    #[cfg(test)]
    pub(crate) fn install_silent_backend_for_test(&self) -> WatcherEventSender {
        use notify::Watcher;

        let (tx, rx) = std::sync::mpsc::channel();
        let driver = WatcherEventSender::new(tx, Arc::clone(&self.pending_watcher_events));
        let callback_sender = driver.clone();
        let watcher = notify::RecommendedWatcher::new(
            move |result: Result<notify::Event, notify::Error>| {
                let _ = callback_sender.send(result);
            },
            notify::Config::default(),
        )
        .expect("failed to create silent watcher");
        let old_backend = lock(&self.backend).replace(WatcherBackendRuntime::new(
            WatcherKind::Inotify,
            &self.canonical_path,
            self.view.ignore_rules().clone(),
            watcher,
            rx,
        ));
        drop(old_backend);
        self.pending_watcher_events.store(0, Ordering::Release);
        driver
    }

    pub fn sync_to_now(&self, timeout: Duration) -> io::Result<()> {
        if !self.has_backend() {
            return self.bypass_cookie_sync(timeout);
        }
        self.fail_if_root_replaced()?;
        if timeout.is_zero() {
            return self.bypass_cookie_sync(timeout);
        }

        let effective_timeout = timeout.max(MIN_SYNC_TIMEOUT);
        match self.cookie_sync.sync_to_now(effective_timeout, || {
            self.sync_from_backend();
            Ok(())
        }) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::TimedOut => {
                return Err(cookie_sync::sync_timeout_error(timeout));
            }
            Err(err) => return Err(err),
        }

        if lock(&self.backend)
            .as_ref()
            .is_some_and(WatcherBackendRuntime::reconciles_after_sync)
        {
            self.fail_if_root_replaced()?;
            self.view.reconcile_with_disk();
        }
        Ok(())
    }

    fn bypass_cookie_sync(&self, timeout: Duration) -> io::Result<()> {
        let pending = self.cookie_sync.sync()?;
        self.cookie_sync.notify_cookie(pending.cookie_path());
        match pending.wait(timeout)? {
            cookie_sync::SyncWaitOutcome::Observed => Ok(()),
            cookie_sync::SyncWaitOutcome::Aborted => Err(io::Error::new(
                ErrorKind::Interrupted,
                "syncToNow aborted while waiting for cookie observation",
            )),
        }
    }

    fn cancel_if_root_replaced(&self) -> bool {
        let replaced = lock(&self.backend)
            .as_ref()
            .is_some_and(|backend| backend.root_replaced(&self.canonical_path));
        if replaced {
            self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
        }
        replaced
    }

    fn fail_if_root_replaced(&self) -> io::Result<()> {
        if self.cancel_if_root_replaced() {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "root dir was removed and replaced",
            ));
        }
        Ok(())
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
        let idle_reap_age = self.seconds_setting(
            "idle_reap_age_seconds",
            "idle_reap_age",
            DEFAULT_IDLE_REAP_AGE_SECONDS,
        )?;
        if idle_reap_age.is_zero() {
            return Ok(false);
        }

        let now = Instant::now();
        let last_activity = *lock(&self.last_activity);
        Ok(now > last_activity + idle_reap_age && !has_triggers && !has_subscribers)
    }

    pub fn gc_age_seconds(&self) -> io::Result<i64> {
        self.seconds_setting("gc_age_seconds", "gc_age", DEFAULT_GC_AGE_SECONDS)
            .map(|age| i64::try_from(age.as_secs()).unwrap_or(i64::MAX))
    }

    pub fn gc_interval_seconds(&self) -> io::Result<i64> {
        self.seconds_setting(
            "gc_interval_seconds",
            "gc_interval",
            DEFAULT_GC_INTERVAL_SECONDS,
        )
        .map(|interval| i64::try_from(interval.as_secs()).unwrap_or(i64::MAX))
    }

    fn seconds_setting(&self, name: &str, legacy: &str, default: u64) -> io::Result<Duration> {
        let key = self.config.key_with_legacy_fallback(name, legacy)?;
        self.config.get_seconds(key, default)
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

    fn set_permission_warning(&self, unreadable: &Path) {
        if self.warning().is_some() {
            return;
        }
        self.set_warning(Some(format!(
            "opendir({}) -> Permission denied. Marking this portion of the tree deleted\nTo clear this warning, run:\n`watchman watch-del '{}' ; watchman watch-project '{}'`\n",
            unreadable.display(),
            self.canonical_path.display(),
            self.canonical_path.display()
        )));
    }

    fn schedule_recrawl_warning(&self, reason: &str) -> Option<String> {
        let count = self.recrawl_count.fetch_add(1, Ordering::AcqRel) + 1;

        let suppressed = self
            .config
            .get_bool("suppress_recrawl_warnings", false)
            .unwrap_or_else(|err| {
                // A reload can make a value that passed at creation malformed.
                crate::logging::write_log(crate::logging::LogLevel::Err, &err.to_string());
                false
            });
        let warning = if suppressed {
            None
        } else {
            Some(format!(
                "Recrawled this watch {} time{}, most recently because:\n{}\
To resolve, please review the information on\n{}#recrawl",
                count,
                if count == 1 { "" } else { "s" },
                reason,
                crate::poison::trouble_url()
            ))
        };
        self.set_warning(warning.clone());
        warning
    }

    fn set_failure_reason(&self, failure_reason: Option<String>) {
        *lock(&self.failure_reason) = failure_reason;
    }

    pub fn failure_reason(&self) -> Option<String> {
        lock(&self.failure_reason).clone()
    }
}

#[derive(Clone)]
pub struct RootResolution {
    pub root: Arc<WatchedRoot>,
    pub relative_path: Option<PathBuf>,
}

fn active<'a>(roots: impl IntoIterator<Item = &'a Arc<WatchedRoot>>) -> Vec<Arc<WatchedRoot>> {
    roots
        .into_iter()
        .filter(|root| !root.is_canceled())
        .cloned()
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct RootDiagnosticsSnapshot {
    roots: RwLock<Vec<Arc<WatchedRoot>>>,
}

impl RootDiagnosticsSnapshot {
    pub(crate) fn active_roots(&self) -> Vec<Arc<WatchedRoot>> {
        active(read(&self.roots).iter())
    }
}

#[derive(Debug, Default)]
pub struct RootRegistry {
    roots: BTreeMap<PathBuf, Arc<WatchedRoot>>,
    /// Roots that are still attaching, or recently failed to. Requests do not
    /// see them as watched.
    unready: BTreeMap<PathBuf, Arc<WatchedRoot>>,
    roots_created: u64,
    diagnostic_snapshot: Arc<RootDiagnosticsSnapshot>,
}

impl RootRegistry {
    pub(crate) fn diagnostic_snapshot(&self) -> Arc<RootDiagnosticsSnapshot> {
        Arc::clone(&self.diagnostic_snapshot)
    }

    pub fn watch_path(&mut self, path: impl AsRef<Path>) -> io::Result<Arc<WatchedRoot>> {
        let root = self.stage_path(path)?;
        self.promote(&root);
        Ok(root)
    }

    pub fn watch_project_path(&mut self, path: impl AsRef<Path>) -> io::Result<RootResolution> {
        let resolution = self.stage_project_path(path)?;
        self.promote(&resolution.root);
        Ok(resolution)
    }

    /// As [`Self::watch_path`], without making a new root visible as watched.
    pub(crate) fn stage_path(&mut self, path: impl AsRef<Path>) -> io::Result<Arc<WatchedRoot>> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
        admission::validate(&canonical)?;
        self.get_or_create(canonical)
    }

    /// As [`Self::watch_project_path`], without making a new root visible as
    /// watched.
    pub(crate) fn stage_project_path(
        &mut self,
        path: impl AsRef<Path>,
    ) -> io::Result<RootResolution> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
        if let Some(resolution) = self.resolve_enclosing(&canonical) {
            return Ok(resolution);
        }
        let attaching = self
            .unready
            .iter()
            .filter(|(root, watched)| {
                canonical.starts_with(root) && watched.attach_succeeded() != Some(false)
            })
            .max_by_key(|(root, _)| root.components().count());
        if let Some((root, watched)) = attaching {
            return Ok(RootResolution {
                root: Arc::clone(watched),
                relative_path: relative_to_root(root, &canonical),
            });
        }

        let (root_path, relative_path) = match admission::find_project_root(&canonical)? {
            Some(project_root) => {
                let relative_path = relative_to_root(&project_root, &canonical);
                (project_root, relative_path)
            }
            None => (canonical, None),
        };
        admission::validate(&root_path)?;
        Ok(RootResolution {
            root: self.get_or_create(root_path)?,
            relative_path,
        })
    }

    /// The root at `path` that is not yet visible as watched.
    pub(crate) fn unready_root(&self, path: impl AsRef<Path>) -> Option<Arc<WatchedRoot>> {
        let canonical = std::fs::canonicalize(path.as_ref()).ok()?;
        self.unready.get(&canonical).cloned()
    }

    /// Makes `root` visible as watched.
    pub(crate) fn promote(&mut self, root: &Arc<WatchedRoot>) {
        let path = root.canonical_path().to_path_buf();
        self.unready.remove(&path);
        self.roots.insert(path, Arc::clone(root));
        self.refresh_diagnostic_snapshot();
    }

    /// Stops treating `root`, which failed to attach, as watched.
    pub(crate) fn set_aside(&mut self, root: &Arc<WatchedRoot>) {
        let path = root.canonical_path().to_path_buf();
        self.roots.remove(&path);
        self.unready.insert(path, Arc::clone(root));
        self.refresh_diagnostic_snapshot();
    }

    pub fn resolve_existing(&self, path: impl AsRef<Path>) -> io::Result<Option<RootResolution>> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
        Ok(self.resolve_enclosing(&canonical))
    }

    pub fn resolve_exact(&self, path: impl AsRef<Path>) -> io::Result<Option<RootResolution>> {
        let canonical = std::fs::canonicalize(path.as_ref())?;
        Ok(self
            .roots
            .get(&canonical)
            .filter(|root| !root.is_canceled())
            .map(|root| RootResolution {
                root: Arc::clone(root),
                relative_path: None,
            }))
    }

    pub fn list_roots(&self) -> Vec<PathBuf> {
        self.active_roots()
            .iter()
            .map(|root| root.canonical_path().to_path_buf())
            .collect()
    }

    pub fn active_roots(&self) -> Vec<Arc<WatchedRoot>> {
        active(self.roots.values())
    }

    pub fn remove(&mut self, path: impl AsRef<Path>) -> io::Result<Option<Arc<WatchedRoot>>> {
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

    fn get_or_create(&mut self, canonical: PathBuf) -> io::Result<Arc<WatchedRoot>> {
        if let Some(existing) = self.roots.get(&canonical) {
            if !existing.is_canceled() {
                return Ok(Arc::clone(existing));
            }
        }
        if let Some(existing) = self.unready.get(&canonical) {
            if !existing.attach_retry_due() {
                return Ok(Arc::clone(existing));
            }
        }

        let config = Configuration::for_root(&canonical)?;
        let settings = RootSettings::from_config(&config)?;
        let watcher = resolve_watcher(&config)?;
        let case_sensitive = detect_case_sensitivity(&canonical)?;
        self.roots_created += 1;
        let root = Arc::new(WatchedRoot::new(
            canonical.clone(),
            watcher,
            self.roots_created,
            config,
            settings,
            case_sensitive,
        ));
        self.unready.insert(canonical, Arc::clone(&root));
        self.refresh_diagnostic_snapshot();
        Ok(root)
    }

    fn refresh_diagnostic_snapshot(&self) {
        *write(&self.diagnostic_snapshot.roots) = self
            .roots
            .values()
            .chain(self.unready.values())
            .cloned()
            .collect();
    }

    fn resolve_enclosing(&self, path: &Path) -> Option<RootResolution> {
        self.find_enclosing_root(path)
            .filter(|(root, _)| !root.is_canceled())
            .map(|(root, relative_path)| RootResolution {
                root,
                relative_path,
            })
    }

    fn find_enclosing_root(&self, path: &Path) -> Option<(Arc<WatchedRoot>, Option<PathBuf>)> {
        self.roots
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, watched)| (Arc::clone(watched), relative_to_root(root, path)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::query::{ExpensiveField, ExpensiveFieldCacheStats};
    use std::fs;
    use test_support::{temp_root, tempdir};

    fn watch_error_for_config(contents: &str) -> io::Error {
        let root_dir = tempdir();
        fs::write(root_dir.path().join(".watchmanconfig"), contents).unwrap();
        RootRegistry::default()
            .watch_path(root_dir.path())
            .unwrap_err()
    }

    #[test]
    fn a_non_string_watcher_setting_is_rejected_naming_the_key() {
        let err = watch_error_for_config(r#"{"watcher":true}"#);

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains(WATCHER_CONFIG_KEY), "{err}");
    }

    #[test]
    fn an_unknown_watcher_setting_is_rejected() {
        let err = watch_error_for_config(r#"{"watcher":"bogus"}"#);

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains(WATCHER_CONFIG_KEY), "{err}");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn known_but_unimplemented_watcher_backends_are_rejected() {
        for watcher in ["kqueue", "eden", "win32"] {
            let err = watch_error_for_config(&format!(r#"{{"watcher":"{watcher}"}}"#));

            assert_eq!(err.kind(), ErrorKind::Unsupported, "{watcher}");
            assert!(
                err.to_string()
                    .contains(&format!("unsupported watcher backend `{watcher}`")),
                "{err}"
            );
        }
    }

    #[test]
    fn an_active_root_is_reused_after_its_config_changes() {
        let root_dir = tempdir();
        fs::write(root_dir.path().join(".watchmanconfig"), b"{}\n").unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.watch_path(root_dir.path()).unwrap();

        fs::write(
            root_dir.path().join(".watchmanconfig"),
            r#"{"watcher":"bogus"}"#,
        )
        .unwrap();

        let reused = registry.watch_path(root_dir.path()).unwrap();
        assert!(Arc::ptr_eq(&initial, &reused));
    }

    #[test]
    fn a_cancelled_root_is_recreated_from_its_current_config() {
        let root_dir = tempdir();
        fs::write(root_dir.path().join(".watchmanconfig"), b"{}\n").unwrap();
        let mut registry = RootRegistry::default();
        registry.watch_path(root_dir.path()).unwrap().cancel();

        fs::write(
            root_dir.path().join(".watchmanconfig"),
            r#"{"watcher":"bogus"}"#,
        )
        .unwrap();

        let err = registry.watch_path(root_dir.path()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    fn watch_with_config(contents: &str) -> (tempfile::TempDir, Arc<WatchedRoot>) {
        let root_dir = tempdir();
        fs::write(root_dir.path().join(".watchmanconfig"), contents).unwrap();
        let watched = RootRegistry::default().watch_path(root_dir.path()).unwrap();
        (root_dir, watched)
    }

    #[test]
    fn the_legacy_gc_spelling_is_read_only_when_the_root_sets_just_it() {
        let (_dir, legacy_only) = watch_with_config(r#"{"gc_age": 10}"#);
        assert_eq!(legacy_only.gc_age_seconds().unwrap(), 10);

        let (_dir, both) = watch_with_config(r#"{"gc_age": 10, "gc_age_seconds": 20}"#);
        assert_eq!(both.gc_age_seconds().unwrap(), 20);
    }

    fn stats(root: &WatchedRoot, field: ExpensiveField) -> ExpensiveFieldCacheStats {
        root.query_target().caches.stats(field)
    }

    #[test]
    fn cache_limits_default_to_the_upstream_sizes() {
        let (_root_dir, watched) = watch_with_config("{}\n");

        assert_eq!(
            stats(&watched, ExpensiveField::Sha1Hex).max_items,
            128 * 1024
        );
        assert_eq!(
            stats(&watched, ExpensiveField::SymlinkTarget).max_items,
            32 * 1024
        );
    }

    #[test]
    fn explicit_cache_limits_apply_and_zero_is_accepted() {
        let (_root_dir, watched) =
            watch_with_config(r#"{"content_hash_max_items":0,"symlink_target_max_items":11}"#);

        assert_eq!(stats(&watched, ExpensiveField::Sha1Hex).max_items, 0);
        assert_eq!(stats(&watched, ExpensiveField::SymlinkTarget).max_items, 11);
    }

    #[test]
    fn cache_limits_reject_negative_values() {
        let err = watch_error_for_config(r#"{"symlink_target_max_items":-1}"#);
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("symlink_target_max_items"));
        assert!(err.to_string().contains("non-negative integer"));
    }

    #[test]
    fn cache_limits_reject_wrong_types() {
        let err = watch_error_for_config(r#"{"content_hash_max_items":true}"#);
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("content_hash_max_items"));
        assert!(err.to_string().contains("a non-negative integer"));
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
            watched.view().is_fresh_instance(),
            "recrawl must be applied before the aborted cookie is observed"
        );
        assert!(start.elapsed() >= timeout);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn settle_period_comes_from_the_local_config() {
        let (_root_dir, watched) = watch_with_config(r#"{"settle":250}"#);
        assert_eq!(watched.settle_period(), Duration::from_millis(250));
    }

    #[test]
    fn settle_period_defaults_to_upstream_twenty_ms() {
        let (_root_dir, watched) = watch_with_config("{}\n");
        assert_eq!(watched.settle_period(), Duration::from_millis(20));
    }

    #[test]
    fn invalid_settle_shapes_are_rejected() {
        for settle in ["-1", r#""soon""#] {
            let err = watch_error_for_config(&format!(r#"{{"settle":{settle}}}"#));
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert!(err.to_string().contains("settle"));
        }
    }

    #[test]
    fn poll_settle_ready_requires_quiet_period_after_watcher_activity() {
        let root_dir = tempdir();
        let root = root_dir.path().to_path_buf();
        let mut registry = RootRegistry::default();
        let watched = registry.watch_path(&root).unwrap();
        let quiet = Duration::from_secs(60);
        // Ages the last activity instead of sleeping, which can overshoot.
        let let_time_pass = |elapsed: Duration| {
            *lock(&watched.last_watcher_activity) -= elapsed;
        };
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

        // Just inside the first quiet period, a second event restarts it: a
        // full quiet period after the first event is still not quiet.
        let_time_pass(quiet * 3 / 4);
        activity("second.txt");
        let_time_pass(quiet * 3 / 4);
        assert!(
            !watched.poll_settle_ready(quiet),
            "a later watcher event must restart the quiet period"
        );

        let_time_pass(quiet);
        assert!(
            watched.poll_settle_ready(quiet),
            "completion requires a full quiet period with no watcher activity"
        );
    }

    #[test]
    fn cookie_files_complete_a_sync_without_entering_the_view() {
        let (_dir, root) = temp_root();
        let watched = RootRegistry::default().watch_path(&root).unwrap();
        let pending = watched.cookie_sync.sync().unwrap();
        let cookie = pending.cookie_path().to_path_buf();

        watched.apply_watcher_outcome(WatcherOutcome::ApplyEvents(vec![
            crate::watcher::FileChange {
                path: root.join("visible.txt"),
                kind: crate::watcher::FileChangeKind::Create,
            },
            crate::watcher::FileChange {
                path: cookie,
                kind: crate::watcher::FileChangeKind::Create,
            },
        ]));

        assert!(matches!(
            pending.wait(Duration::from_secs(5)).unwrap(),
            cookie_sync::SyncWaitOutcome::Observed
        ));
        let names: Vec<String> = watched
            .view()
            .snapshot_files()
            .iter()
            .map(|file| file.path.to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|name| name == "visible.txt"));
        assert!(
            !names
                .iter()
                .any(|name| name.starts_with(cookie_sync::COOKIE_NAME_PREFIX))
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
