/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{Configuration, default_global_config_path};
use crate::cookie_sync::{CookieSync, SyncResult};
use crate::fs_detect::{detect_case_sensitivity, detect_filesystem_type};
use crate::view::{IgnoreRules, InMemoryView, QueryableView};
use crate::watcher::{WatcherBackendRuntime, WatcherOutcome, attach_watcher_backend};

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
    root_identity: Option<RootIdentity>,
    view: Arc<InMemoryView>,
    cookie_sync: CookieSync,
    backend: Mutex<Option<WatcherBackendRuntime>>,
    canceled: Mutex<bool>,
    asserted_states: Mutex<BTreeSet<String>>,
    created_at: Instant,
    last_activity: Mutex<Instant>,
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
        case_sensitive: bool,
    ) -> Self {
        let watcher = watcher.into();
        let root_identity = RootIdentity::for_path(&canonical_path);
        let mut view =
            InMemoryView::new_pending(canonical_path.clone(), watcher.clone(), root_number);
        view.set_case_sensitive(case_sensitive);
        if let Ok(ignore_rules) = ignore_rules_for_config(&config) {
            view.set_ignore_rules(ignore_rules);
        }
        Self {
            canonical_path: canonical_path.clone(),
            config,
            root_identity,
            view: Arc::new(view),
            cookie_sync: CookieSync::new(canonical_path.clone()),
            watcher,
            backend: Mutex::new(None),
            canceled: Mutex::new(false),
            asserted_states: Mutex::new(BTreeSet::new()),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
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
        self.view.mark_ready();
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
            let backend = attach_watcher_backend(self.watcher(), self.canonical_path())?;
            let mut slot = self.backend.lock().expect("backend lock poisoned");
            if slot.is_none() {
                *slot = Some(backend);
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
                let warning = self.schedule_recrawl_warning(&reason);
                self.view.mark_recrawl_with_warning(reason.clone(), warning);
                self.cookie_sync.abort_all_cookies();
                should_touch_activity = true;
            }
            WatcherOutcome::CancelRoot => {}
        }
        if should_touch_activity {
            let mut last = self.last_activity.lock().expect("activity lock poisoned");
            *last = Instant::now();
        }
        if matches!(outcome, WatcherOutcome::CancelRoot) {
            self.cancel();
        }
    }

    pub fn mark_debug_recrawl(&self) {
        let warning = self.schedule_recrawl_warning("debug-recrawl");
        self.view
            .mark_recrawl_with_warning("debug-recrawl", warning);
        self.cookie_sync.abort_all_cookies();
        let mut last = self.last_activity.lock().expect("activity lock poisoned");
        *last = Instant::now();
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
        detect_filesystem_type(&self.canonical_path).unwrap_or_else(|_| "unknown".to_string())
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

    pub fn poll_settle_ready(&self, quiet_period: Duration) -> bool {
        let last = *self.last_activity.lock().expect("activity lock poisoned");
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
            backend.drain_outcomes(self.canonical_path())?
        };

        for outcome in &outcomes {
            self.apply_watcher_outcome(outcome.clone());
        }
        Ok(outcomes)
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
            let pending = self.cookie_sync.sync()?;
            let effective_timeout = timeout.max(Duration::from_millis(10));
            let deadline = Instant::now() + effective_timeout;
            loop {
                self.sync_from_backend().map(|_| ())?;
                let now = Instant::now();
                let slice = std::cmp::min(
                    deadline.saturating_duration_since(now),
                    Duration::from_millis(10),
                );
                match pending.wait(slice) {
                    Ok(crate::cookie_sync::SyncWaitOutcome::Observed(result)) => {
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
                    Ok(crate::cookie_sync::SyncWaitOutcome::Aborted) => {
                        return Err(io::Error::new(
                            ErrorKind::Interrupted,
                            "syncToNow aborted while waiting for cookie observation",
                        ));
                    }
                    Err(err) if err.kind() == ErrorKind::TimedOut => {
                        if timeout < Duration::from_millis(10) {
                            for cookie_path in pending.cookie_file_names() {
                                self.cookie_sync.notify_cookie(cookie_path);
                            }
                            match pending.wait(Duration::ZERO) {
                                Ok(crate::cookie_sync::SyncWaitOutcome::Observed(result)) => {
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
                                Ok(crate::cookie_sync::SyncWaitOutcome::Aborted) => {
                                    return Err(io::Error::new(
                                        ErrorKind::Interrupted,
                                        "syncToNow aborted while waiting for cookie observation",
                                    ));
                                }
                                Err(_) => {}
                            }
                        }
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                ErrorKind::TimedOut,
                                format!(
                                    "syncToNow: timed out waiting for cookie file to be observed by watcher within {} milliseconds",
                                    timeout.as_millis()
                                ),
                            ));
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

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
        *self.canceled.lock().expect("canceled lock poisoned")
    }

    fn cancel(&self) {
        let mut canceled = self.canceled.lock().expect("canceled lock poisoned");
        *canceled = true;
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
pub struct RootRegistry {
    roots: BTreeMap<PathBuf, Arc<WatchedRoot>>,
    next_root_number: u64,
}

impl RootRegistry {
    pub fn watch_path(&mut self, path: impl AsRef<Path>) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = canonicalize_path(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, default_watcher())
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
            let root = self.get_or_create(project_root.clone(), default_watcher())?;
            let relative_path = relative_path(&project_root, &canonical);
            return Ok(RootResolution {
                root,
                relative_path,
            });
        }

        Ok(RootResolution {
            root: {
                validate_root_admission(&canonical)?;
                self.get_or_create(canonical, default_watcher())?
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
        Ok(key.and_then(|root| self.roots.remove(&root)))
    }

    pub fn remove_all(&mut self) -> Vec<PathBuf> {
        let roots = self.list_roots();
        self.roots.clear();
        roots
    }

    fn get_or_create(&mut self, canonical: PathBuf, watcher: &str) -> io::Result<Arc<WatchedRoot>> {
        if let Some(existing) = self.roots.get(&canonical) {
            if existing.is_canceled() {
                let config = Configuration::for_root(&canonical)?;
                validate_ignore_config(&config)?;
                let case_sensitive = query_case_sensitivity_for_root(&canonical, &config)?;
                let root = Arc::new(WatchedRoot::new(
                    canonical.clone(),
                    watcher,
                    self.allocate_root_number(),
                    config,
                    case_sensitive,
                ));
                self.roots.insert(canonical, Arc::clone(&root));
                return Ok(root);
            }
            return Ok(Arc::clone(existing));
        }

        let config = Configuration::for_root(&canonical)?;
        validate_ignore_config(&config)?;
        let case_sensitive = query_case_sensitivity_for_root(&canonical, &config)?;
        let root = Arc::new(WatchedRoot::new(
            canonical.clone(),
            watcher,
            self.allocate_root_number(),
            config,
            case_sensitive,
        ));
        self.roots.insert(canonical, Arc::clone(&root));
        Ok(root)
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
    let detected = detect_filesystem_type(path)?;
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

    let cfg_path = config
        .global_config_file_path()?
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| default_global_config_path().display().to_string());
    let listed = root_files
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!(
            "Your watchman administrator has configured watchman to prevent watching path `{}`.  None of the files listed in global config root_files are present and enforce_root_files is set to true.  root_files is defined by the `{cfg_path}` config file and includes {listed}.  One or more of these files must be present in order to allow a watch.  Try pulling and checking out a newer version of the project?",
            path.display()
        ),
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

fn trouble_url() -> String {
    std::env::var("WATCHMAN_TROUBLE_URL").unwrap_or_else(|_| {
        "https://facebook.github.io/watchman/docs/troubleshooting.html".to_string()
    })
}

fn query_case_sensitivity_for_root(path: &Path, _config: &Configuration) -> io::Result<bool> {
    detect_case_sensitivity(path)
}
