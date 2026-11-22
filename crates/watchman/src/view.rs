/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::file_metadata::PlatformMetadataExt;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cookie_sync::CookieSync;
use crate::state::{ClockState, ParsedClock, RecrawlInfo, parse_clock};
use crate::watcher::{FileChange, FileChangeKind, WatcherOutcome};

pub trait QueryableView: Send + Sync {
    fn name(&self) -> &str;
    fn wait_until_ready(&self);
    fn current_clock_string(&self) -> String;
    fn current_tick(&self) -> u64;
    fn is_fresh_instance(&self) -> bool;
    fn recrawl_info(&self) -> Option<RecrawlInfo>;
}

#[derive(Clone, Debug)]
pub struct FileRecord {
    pub path: PathBuf,
    pub exists: bool,
    pub created_tick: u64,
    pub observed_tick: u64,
    pub created_timestamp: i64,
    pub observed_timestamp: i64,
    // Preserve the last successful lstat for incremental deletion results.
    pub metadata: Option<std::fs::Metadata>,
}

impl FileRecord {
    fn refresh_metadata(&mut self, root: &Path) {
        if let Ok(metadata) = std::fs::symlink_metadata(root.join(&self.path)) {
            self.metadata = Some(metadata);
        }
    }
}

#[derive(Clone, Debug)]
pub struct QuerySnapshot {
    pub root_path: PathBuf,
    pub current_clock: String,
    pub clock_prefix: String,
    pub is_fresh_instance: bool,
    pub since_tick: Option<u64>,
    pub files: Vec<FileRecord>,
    pub expensive_field_caches: Arc<RootScopedExpensiveFieldCaches>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ExpensiveFieldCacheKey {
    pub path: PathBuf,
    pub file_size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

impl ExpensiveFieldCacheKey {
    pub fn from_metadata(path: PathBuf, metadata: &std::fs::Metadata) -> Self {
        Self {
            path,
            file_size: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExpensiveFieldCacheStats {
    pub items: usize,
    pub max_items: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

#[derive(Debug)]
struct BoundedCache<V> {
    max_items: usize,
    entries: HashMap<ExpensiveFieldCacheKey, V>,
    usage_order: VecDeque<ExpensiveFieldCacheKey>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<V> BoundedCache<V> {
    fn new(max_items: usize) -> Self {
        Self {
            max_items,
            entries: HashMap::new(),
            usage_order: VecDeque::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
    }

    fn insert(&mut self, key: ExpensiveFieldCacheKey, value: V) {
        if self.max_items == 0 {
            return;
        }
        self.touch(&key);
        self.entries.insert(key, value);
        while self.entries.len() > self.max_items {
            let Some(oldest) = self.usage_order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    fn stats(&self) -> ExpensiveFieldCacheStats {
        ExpensiveFieldCacheStats {
            items: self.entries.len(),
            max_items: self.max_items,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    fn touch(&mut self, key: &ExpensiveFieldCacheKey) {
        self.usage_order.retain(|existing| existing != key);
        self.usage_order.push_back(key.clone());
    }
}

impl<V: Clone> BoundedCache<V> {
    fn get(&mut self, key: &ExpensiveFieldCacheKey) -> Option<V> {
        if let Some(value) = self.entries.get(key).cloned() {
            self.hits = self.hits.saturating_add(1);
            self.touch(key);
            return Some(value);
        }
        self.record_miss();
        None
    }
}

#[derive(Debug)]
struct RootScopedExpensiveFieldCacheState {
    sha1hex: BoundedCache<Value>,
    symlink_target: BoundedCache<Value>,
}

#[derive(Debug)]
pub struct RootScopedExpensiveFieldCaches {
    state: Mutex<RootScopedExpensiveFieldCacheState>,
}

impl RootScopedExpensiveFieldCaches {
    pub fn new(sha1hex_max_items: usize, symlink_target_max_items: usize) -> Self {
        Self {
            state: Mutex::new(RootScopedExpensiveFieldCacheState {
                sha1hex: BoundedCache::new(sha1hex_max_items),
                symlink_target: BoundedCache::new(symlink_target_max_items),
            }),
        }
    }

    pub fn get_sha1hex(&self, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .get(key)
    }

    pub fn get_symlink_target(&self, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .get(key)
    }

    pub fn record_sha1hex_miss(&self) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .record_miss();
    }

    pub fn record_symlink_target_miss(&self) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .record_miss();
    }

    pub fn insert_sha1hex(&self, key: ExpensiveFieldCacheKey, value: Value) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .insert(key, value);
    }

    pub fn insert_symlink_target(&self, key: ExpensiveFieldCacheKey, value: Value) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .insert(key, value);
    }

    pub fn sha1hex_stats(&self) -> ExpensiveFieldCacheStats {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .stats()
    }

    pub fn symlink_target_stats(&self) -> ExpensiveFieldCacheStats {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .stats()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IgnoreRules {
    ignored_dirs: Vec<PathBuf>,
    ignored_vcs_dirs: Vec<PathBuf>,
}

impl IgnoreRules {
    pub fn new(ignored_dirs: Vec<PathBuf>, ignored_vcs_dirs: Vec<PathBuf>) -> Self {
        Self {
            ignored_dirs,
            ignored_vcs_dirs,
        }
    }

    fn ignores_path(&self, path: &Path) -> bool {
        self.ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            || self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) > 2)
    }

    fn includes_directory_entry(&self, path: &Path) -> bool {
        !self
            .ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            && !self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) > 2)
    }

    fn should_recurse_into_dir(&self, path: &Path) -> bool {
        !self
            .ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            && !self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) >= 2)
    }
}

#[derive(Debug)]
struct ViewState {
    clock: ClockState,
    files: BTreeMap<PathBuf, FileRecord>,
    pending: Vec<FileChange>,
    cursors: BTreeMap<String, u64>,
    last_age_out_timestamp: i64,
    last_age_out_tick: u64,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            clock: ClockState::new(1),
            files: BTreeMap::new(),
            pending: Vec::new(),
            cursors: BTreeMap::new(),
            last_age_out_timestamp: 0,
            last_age_out_tick: 0,
        }
    }
}

#[derive(Debug)]
pub struct InMemoryView {
    name: String,
    root_path: PathBuf,
    case_sensitive: bool,
    ignore_rules: IgnoreRules,
    expensive_field_caches: Arc<RootScopedExpensiveFieldCaches>,
    ready: Mutex<bool>,
    ready_cv: Condvar,
    state: Mutex<ViewState>,
    diagnostic_recrawl_info: Mutex<Option<RecrawlInfo>>,
}

impl InMemoryView {
    pub fn new_pending(
        root_path: impl Into<PathBuf>,
        name: impl Into<String>,
        root_number: u64,
    ) -> Self {
        Self::new_pending_with_cache_limits(root_path, name, root_number, 256, 256)
    }

    pub fn new_pending_with_cache_limits(
        root_path: impl Into<PathBuf>,
        name: impl Into<String>,
        root_number: u64,
        sha1hex_max_items: usize,
        symlink_target_max_items: usize,
    ) -> Self {
        let mut state = ViewState {
            clock: ClockState::new(root_number),
            ..ViewState::default()
        };
        state.last_age_out_timestamp = now_unix_seconds();
        Self {
            name: name.into(),
            root_path: root_path.into(),
            case_sensitive: default_case_sensitivity(),
            ignore_rules: IgnoreRules::default(),
            expensive_field_caches: Arc::new(RootScopedExpensiveFieldCaches::new(
                sha1hex_max_items,
                symlink_target_max_items,
            )),
            ready: Mutex::new(false),
            ready_cv: Condvar::new(),
            state: Mutex::new(state),
            diagnostic_recrawl_info: Mutex::new(None),
        }
    }

    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    pub fn set_case_sensitive(&mut self, case_sensitive: bool) {
        self.case_sensitive = case_sensitive;
    }

    pub fn set_ignore_rules(&mut self, ignore_rules: IgnoreRules) {
        self.ignore_rules = ignore_rules;
    }

    pub fn expensive_field_caches(&self) -> Arc<RootScopedExpensiveFieldCaches> {
        Arc::clone(&self.expensive_field_caches)
    }

    pub fn mark_ready(&self) {
        let already_ready = {
            let ready = self.ready.lock().expect("ready lock poisoned");
            *ready
        };
        if already_ready {
            return;
        }

        let started_at = Instant::now();
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("crawl started for {}", self.root_path.display()),
        );
        self.crawl_root();
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!(
                "crawl finished for {} in {:?}",
                self.root_path.display(),
                started_at.elapsed()
            ),
        );

        let mut ready = self.ready.lock().expect("ready lock poisoned");
        if *ready {
            return;
        }
        *ready = true;
        self.ready_cv.notify_all();
    }

    pub fn advance_tick(&self) -> u64 {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .advance_tick()
    }

    pub fn mark_recrawl(&self, reason: impl Into<String>) {
        self.mark_recrawl_with_warning(reason, None);
    }

    pub fn mark_recrawl_with_warning(&self, reason: impl Into<String>, warning: Option<String>) {
        let reason = reason.into();
        let started_at = Instant::now();
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("recrawl started for {}: {reason}", self.root_path.display()),
        );
        let mut state = self.state.lock().expect("state lock poisoned");
        state.clock.mark_recrawl(reason, warning);
        *self
            .diagnostic_recrawl_info
            .lock()
            .expect("recrawl diagnostic lock poisoned") = state.clock.recrawl_info();
        state.cursors.clear();
        state.last_age_out_tick = 0;
        let tick = state.clock.tick();
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );
        let observed_timestamp = now_unix_seconds();
        for record in state.files.values_mut() {
            if record.exists {
                record.exists = false;
                record.observed_tick = tick;
                record.observed_timestamp = observed_timestamp;
            }
        }
        for path in discovered.into_keys() {
            let timestamp = timestamp_for_path(&self.root_path.join(&path));
            let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                path,
                exists: false,
                created_tick: tick,
                observed_tick: tick,
                created_timestamp: timestamp,
                observed_timestamp: timestamp,
                metadata: None,
            });
            if !entry.exists {
                entry.created_tick = tick;
                entry.created_timestamp = timestamp;
            }
            entry.exists = true;
            entry.observed_tick = tick;
            entry.observed_timestamp = timestamp;
            entry.refresh_metadata(&self.root_path);
        }
        state.files.retain(|_, entry| entry.exists);
        state.pending.clear();
        drop(state);
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!(
                "recrawl finished for {} in {:?}",
                self.root_path.display(),
                started_at.elapsed()
            ),
        );
    }

    pub fn set_named_cursor(&self, name: impl Into<String>, tick: u64) {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .insert(name.into(), tick);
    }

    pub fn named_cursor(&self, name: &str) -> Option<u64> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .get(name)
            .copied()
    }

    pub fn named_cursors(&self) -> BTreeMap<String, u64> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .clone()
    }

    pub fn consider_age_out(&self, gc_age_secs: i64, gc_interval_secs: i64) {
        if gc_interval_secs <= 0 {
            return;
        }
        let now = now_unix_seconds();
        let last = self
            .state
            .lock()
            .expect("state lock poisoned")
            .last_age_out_timestamp;
        if now <= last + gc_interval_secs {
            return;
        }
        self.perform_age_out(gc_age_secs);
    }

    pub fn perform_age_out(&self, gc_age_secs: i64) {
        let now = now_unix_seconds();
        let cutoff = now.saturating_sub(gc_age_secs.max(0));
        let mut state = self.state.lock().expect("state lock poisoned");
        state
            .files
            .retain(|_, record| record.exists || record.observed_timestamp > cutoff);
        state.last_age_out_timestamp = now;
        state.last_age_out_tick = state.clock.tick();
        let last_age_out_tick = state.last_age_out_tick;
        state.cursors.retain(|_, tick| *tick >= last_age_out_tick);
    }

    pub fn query_is_fresh_instance(&self, since: Option<&str>) -> bool {
        let state = self.state.lock().expect("state lock poisoned");
        resolve_since_boundary(&state.clock, state.last_age_out_tick, &state.cursors, since)
            .is_fresh_instance
    }

    pub fn query_snapshot(&self, since: Option<&str>) -> QuerySnapshot {
        let mut state = self.state.lock().expect("state lock poisoned");
        self.build_query_snapshot(&mut state, since)
    }

    pub fn query_snapshot_with_timeout(
        &self,
        since: Option<&str>,
        timeout: Duration,
    ) -> Result<QuerySnapshot, String> {
        let start = Instant::now();
        loop {
            match self.state.try_lock() {
                Ok(mut state) => return Ok(self.build_query_snapshot(&mut state, since)),
                Err(TryLockError::WouldBlock) => {
                    if start.elapsed() >= timeout {
                        return Err(format!(
                            "timed out waiting for view lock after {} ms",
                            timeout.as_millis()
                        ));
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::Poisoned(err)) => {
                    let mut state = err.into_inner();
                    return Ok(self.build_query_snapshot(&mut state, since));
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn hold_query_lock_for_test(
        &self,
        ready: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        let _state = self.state.lock().expect("state lock poisoned");
        let _ = ready.send(());
        let _ = release.recv();
    }

    pub fn sync_clock_string(&self) -> String {
        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        state.clock.render_tick_clock(tick)
    }

    pub fn apply_watcher_outcome(&self, outcome: &WatcherOutcome) {
        match outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.apply_changes(changes);
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                self.mark_recrawl(reason.clone());
            }
            WatcherOutcome::CancelRoot => {}
        }
    }

    pub fn snapshot_files(&self) -> Vec<FileRecord> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .files
            .values()
            .cloned()
            .collect()
    }

    fn build_query_snapshot(&self, state: &mut ViewState, since: Option<&str>) -> QuerySnapshot {
        let clock = state.clock.clone();
        let last_age_out_tick = state.last_age_out_tick;
        let since_boundary =
            resolve_since_boundary_mut(&clock, last_age_out_tick, &mut state.cursors, since);
        QuerySnapshot {
            root_path: self.root_path.clone(),
            current_clock: state.clock.current_clock_string(),
            clock_prefix: state.clock.clock_prefix(),
            is_fresh_instance: since_boundary.is_fresh_instance,
            since_tick: since_boundary.tick,
            files: state.files.values().cloned().collect(),
            expensive_field_caches: Arc::clone(&self.expensive_field_caches),
        }
    }

    pub fn pending_changes(&self) -> Vec<FileChange> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .clone()
    }

    pub fn clear_watcher_debug_info(&self) {
        let mut state = self.state.lock().expect("state lock poisoned");
        state.pending.clear();
    }

    pub fn reconcile_with_disk(&self) {
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );

        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        let observed_timestamp = now_unix_seconds();
        let mut changes = Vec::new();

        for path in discovered.into_keys() {
            let absolute_path = self.root_path.join(&path);
            let timestamp = timestamp_for_path(&absolute_path);
            let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                path: path.clone(),
                exists: false,
                created_tick: tick,
                observed_tick: tick,
                created_timestamp: timestamp,
                observed_timestamp: timestamp,
                metadata: None,
            });

            if !entry.exists {
                entry.created_tick = tick;
                entry.created_timestamp = timestamp;
                changes.push(FileChange {
                    path: absolute_path,
                    kind: FileChangeKind::Create,
                });
                entry.observed_tick = tick;
                entry.observed_timestamp = timestamp;
            } else if entry.observed_timestamp != timestamp {
                changes.push(FileChange {
                    path: absolute_path,
                    kind: FileChangeKind::Modify,
                });
                entry.observed_tick = tick;
                entry.observed_timestamp = timestamp;
            }
            entry.exists = true;
            entry.refresh_metadata(&self.root_path);
        }

        let existing_paths = state
            .files
            .iter()
            .filter_map(|(path, record)| record.exists.then_some(path.clone()))
            .collect::<Vec<_>>();
        for path in existing_paths {
            if self.root_path.join(&path).symlink_metadata().is_err() {
                if let Some(record) = state.files.get_mut(&path) {
                    record.exists = false;
                    record.observed_tick = tick;
                    record.observed_timestamp = observed_timestamp;
                }
                changes.push(FileChange {
                    path: self.root_path.join(path),
                    kind: FileChangeKind::Delete,
                });
            }
        }

        state.pending.extend(changes);
    }

    pub fn drain_pending_changes(&self) -> Vec<FileChange> {
        let mut state = self.state.lock().expect("state lock poisoned");
        std::mem::take(&mut state.pending)
    }

    pub fn is_settled(&self) -> bool {
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .is_empty()
    }

    fn crawl_root(&self) {
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );

        let mut state = self.state.lock().expect("state lock poisoned");
        for path in discovered.into_keys() {
            let absolute_path = self.root_path.join(&path);
            let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                path,
                exists: true,
                created_tick: 0,
                observed_tick: 0,
                created_timestamp: timestamp_for_path(&absolute_path),
                observed_timestamp: timestamp_for_path(&absolute_path),
                metadata: None,
            });
            entry.refresh_metadata(&self.root_path);
        }
    }

    fn apply_changes(&self, changes: &[FileChange]) {
        self.apply_changes_with_cookie_sync(changes, None);
    }

    pub fn apply_changes_with_cookie_sync(
        &self,
        changes: &[FileChange],
        cookie_sync: Option<&CookieSync>,
    ) {
        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        let mut observed_cookies = Vec::new();
        let mut case_index = CaseInsensitiveIndex::default();
        for change in changes {
            if cookie_sync.is_some_and(|sync| sync.is_cookie_path(&change.path)) {
                observed_cookies.push(change.path.clone());
                continue;
            }

            let Some(mut path) = relative_change_path(&self.root_path, &change.path) else {
                continue;
            };
            if self.ignore_rules.ignores_path(&path) {
                continue;
            }

            let observed_timestamp = now_unix_seconds();
            if !self.case_sensitive {
                if let Some(existing_path) = case_index.find_existing(&state.files, &path) {
                    match change.kind {
                        FileChangeKind::Delete => {
                            path = existing_path;
                        }
                        FileChangeKind::Create | FileChangeKind::Modify
                            if existing_path != path =>
                        {
                            if let Some(existing) = state.files.get_mut(&existing_path) {
                                existing.exists = false;
                                existing.observed_tick = tick;
                                existing.observed_timestamp = observed_timestamp;
                            }
                            mark_descendants_deleted(
                                &mut state.files,
                                &existing_path,
                                tick,
                                observed_timestamp,
                            );
                        }
                        FileChangeKind::Create | FileChangeKind::Modify => {}
                    }
                }
            }

            let should_materialize_descendants = {
                let files_len_before = state.files.len();
                if !state.files.contains_key(&path) {
                    case_index.note_inserted(files_len_before, &path);
                }
                let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                    path: path.clone(),
                    exists: false,
                    created_tick: tick,
                    observed_tick: tick,
                    created_timestamp: observed_timestamp,
                    observed_timestamp,
                    metadata: None,
                });

                entry.observed_tick = tick;
                entry.observed_timestamp = observed_timestamp;
                match change.kind {
                    FileChangeKind::Create | FileChangeKind::Modify => {
                        if !entry.exists {
                            entry.created_tick = tick;
                            entry.created_timestamp = entry.observed_timestamp;
                        }
                        entry.exists = true;
                        entry.refresh_metadata(&self.root_path);
                        true
                    }
                    FileChangeKind::Delete => {
                        entry.exists = false;
                        mark_descendants_deleted(&mut state.files, &path, tick, observed_timestamp);
                        false
                    }
                }
            };
            if should_materialize_descendants {
                materialize_directory_descendants(
                    &mut state.files,
                    &self.root_path,
                    &path,
                    &self.ignore_rules,
                    tick,
                    observed_timestamp,
                );
            }
            if matches!(change.kind, FileChangeKind::Create | FileChangeKind::Delete) {
                touch_parent_directory(&mut state.files, &self.root_path, &path, tick);
            }
            state.pending.push(change.clone());
        }
        drop(state);

        if let Some(sync) = cookie_sync {
            for cookie in observed_cookies {
                sync.notify_cookie(&cookie);
            }
        }
    }
}

/// Case-folded lookup over the keys of `files`, built at most once per batch
/// of watcher changes instead of scanning every record for each change.
#[derive(Default)]
struct CaseInsensitiveIndex {
    paths: HashMap<Vec<u8>, Vec<PathBuf>>,
    covered_len: Option<usize>,
}

impl CaseInsensitiveIndex {
    fn find_existing(
        &mut self,
        files: &BTreeMap<PathBuf, FileRecord>,
        path: &Path,
    ) -> Option<PathBuf> {
        if self.covered_len != Some(files.len()) {
            self.paths.clear();
            for candidate in files.keys() {
                self.paths
                    .entry(case_fold_key(candidate))
                    .or_default()
                    .push(candidate.clone());
            }
            self.covered_len = Some(files.len());
        }
        self.paths
            .get(&case_fold_key(path))?
            .iter()
            .filter(|candidate| {
                path_eq_ignore_ascii_case(candidate, path)
                    && files.get(*candidate).is_some_and(|record| record.exists)
            })
            .min()
            .cloned()
    }

    /// Records a key just added to `files`, keeping a built index current.
    fn note_inserted(&mut self, files_len_before: usize, path: &Path) {
        if self.covered_len == Some(files_len_before) {
            self.paths
                .entry(case_fold_key(path))
                .or_default()
                .push(path.to_path_buf());
            self.covered_len = Some(files_len_before + 1);
        }
    }
}

#[cfg(unix)]
fn case_fold_key(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    path.as_os_str().as_bytes().to_ascii_lowercase()
}

#[cfg(not(unix))]
fn case_fold_key(path: &Path) -> Vec<u8> {
    path.to_string_lossy().to_ascii_lowercase().into_bytes()
}

#[cfg(unix)]
fn path_eq_ignore_ascii_case(left: &Path, right: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    left.as_os_str()
        .as_bytes()
        .eq_ignore_ascii_case(right.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_eq_ignore_ascii_case(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn touch_parent_directory(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    root_path: &Path,
    path: &Path,
    tick: u64,
) {
    let Some(parent) = path.parent() else {
        return;
    };
    if parent.as_os_str().is_empty() {
        return;
    }

    let observed_timestamp = timestamp_for_path(&root_path.join(parent));
    let entry = files.entry(parent.to_path_buf()).or_insert(FileRecord {
        path: parent.to_path_buf(),
        exists: true,
        created_tick: tick,
        observed_tick: tick,
        created_timestamp: observed_timestamp,
        observed_timestamp,
        metadata: None,
    });
    entry.exists = true;
    entry.observed_tick = tick;
    entry.observed_timestamp = observed_timestamp;
    entry.refresh_metadata(root_path);
}

fn materialize_directory_descendants(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    root_path: &Path,
    path: &Path,
    ignore_rules: &IgnoreRules,
    tick: u64,
    observed_timestamp: i64,
) {
    let absolute = root_path.join(path);
    let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }

    let mut discovered = BTreeMap::new();
    crawl_directory(root_path, &absolute, ignore_rules, &mut discovered);
    for descendant in discovered.into_keys() {
        let entry = files.entry(descendant.clone()).or_insert(FileRecord {
            path: descendant,
            exists: false,
            created_tick: tick,
            observed_tick: tick,
            created_timestamp: observed_timestamp,
            observed_timestamp,
            metadata: None,
        });
        if !entry.exists {
            entry.created_tick = tick;
            entry.created_timestamp = observed_timestamp;
            entry.observed_tick = tick;
            entry.observed_timestamp = observed_timestamp;
        }
        entry.exists = true;
        entry.refresh_metadata(root_path);
    }
}

fn mark_descendants_deleted(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    path: &Path,
    tick: u64,
    observed_timestamp: i64,
) {
    for (descendant, record) in files.iter_mut() {
        if descendant != path && descendant.starts_with(path) {
            record.exists = false;
            record.observed_tick = tick;
            record.observed_timestamp = observed_timestamp;
        }
    }
}

impl QueryableView for InMemoryView {
    fn name(&self) -> &str {
        &self.name
    }

    fn wait_until_ready(&self) {
        let mut ready = self.ready.lock().expect("ready lock poisoned");
        while !*ready {
            ready = self.ready_cv.wait(ready).expect("ready wait poisoned");
        }
    }

    fn current_clock_string(&self) -> String {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .current_clock_string()
    }

    fn current_tick(&self) -> u64 {
        self.state.lock().expect("state lock poisoned").clock.tick()
    }

    fn is_fresh_instance(&self) -> bool {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .is_fresh_instance()
    }

    fn recrawl_info(&self) -> Option<RecrawlInfo> {
        self.diagnostic_recrawl_info
            .lock()
            .expect("recrawl diagnostic lock poisoned")
            .clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SinceBoundary {
    tick: Option<u64>,
    is_fresh_instance: bool,
}

fn resolve_since_boundary(
    clock: &ClockState,
    last_age_out_tick: u64,
    cursors: &BTreeMap<String, u64>,
    since: Option<&str>,
) -> SinceBoundary {
    let named_cursor_tick = since.and_then(parse_clock).and_then(|parsed| match parsed {
        ParsedClock::NamedCursor(name) => cursors.get(&format!("n:{name}")).copied(),
        _ => None,
    });
    let (tick, is_fresh_instance) =
        clock.resolve_since_boundary(since, last_age_out_tick, named_cursor_tick);
    SinceBoundary {
        tick,
        is_fresh_instance,
    }
}

fn resolve_since_boundary_mut(
    clock: &ClockState,
    last_age_out_tick: u64,
    cursors: &mut BTreeMap<String, u64>,
    since: Option<&str>,
) -> SinceBoundary {
    let Some(since) = since else {
        return SinceBoundary {
            tick: None,
            is_fresh_instance: true,
        };
    };

    if let Some(ParsedClock::NamedCursor(name)) = parse_clock(since) {
        let previous = cursors.insert(format!("n:{name}"), clock.tick());
        let (tick, is_fresh_instance) =
            clock.resolve_since_boundary(Some(since), last_age_out_tick, previous);
        return SinceBoundary {
            tick,
            is_fresh_instance,
        };
    }

    resolve_since_boundary(clock, last_age_out_tick, cursors, Some(since))
}

fn crawl_directory(
    root: &Path,
    path: &Path,
    ignore_rules: &IgnoreRules,
    files: &mut BTreeMap<PathBuf, ()>,
) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };

    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if file_type.is_dir() {
            if let Some(relative) = relative_change_path(root, &child) {
                if ignore_rules.includes_directory_entry(&relative) {
                    files.insert(relative.clone(), ());
                }
                if ignore_rules.should_recurse_into_dir(&relative) {
                    crawl_directory(root, &child, ignore_rules, files);
                }
                continue;
            }
            continue;
        }

        let Some(relative) = relative_change_path(root, &child) else {
            continue;
        };
        if ignore_rules.ignores_path(&relative) {
            continue;
        }
        files.insert(relative, ());
    }
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn timestamp_for_path(path: &Path) -> i64 {
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(now_unix_seconds)
}

fn default_case_sensitivity() -> bool {
    !cfg!(target_os = "macos")
}

fn relative_change_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| macos_alias_relative_path(root, path))?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    Some(relative.components().collect())
}

#[cfg(target_os = "macos")]
fn macos_alias_relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = rewrite_private_var_alias(root);
    let path = rewrite_private_var_alias(path);
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

#[cfg(not(target_os = "macos"))]
fn macos_alias_relative_path(_root: &Path, _path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "macos")]
fn rewrite_private_var_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

fn component_count(path: &Path) -> usize {
    path.components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::cookie_sync::{CookieSync, SyncWaitOutcome};
    use crate::watcher::FileChangeKind;

    fn unique_temp_root(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "watchman-view-cookie-sync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn cookie_sync_filters_cookie_paths_from_view_state() {
        let root = unique_temp_root("filters");
        let view = InMemoryView::new_pending(&root, "inotify", 1);
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.join("visible.txt"),
                    kind: FileChangeKind::Create,
                },
                FileChange {
                    path: cookie.clone(),
                    kind: FileChangeKind::Create,
                },
            ],
            Some(&sync),
        );

        let paths: Vec<PathBuf> = view
            .snapshot_files()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert!(paths.contains(&PathBuf::from("visible.txt")));
        assert!(!paths.iter().any(|path| path == &cookie));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_notifies_only_after_batch_is_applied() {
        let root = unique_temp_root("ordering");
        let view = InMemoryView::new_pending(&root, "inotify", 1);
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.join("before-cookie.txt"),
                    kind: FileChangeKind::Create,
                },
                FileChange {
                    path: cookie,
                    kind: FileChangeKind::Create,
                },
            ],
            Some(&sync),
        );

        let waited = pending.wait(Duration::from_millis(250)).unwrap();
        match waited {
            SyncWaitOutcome::Observed(result) => {
                assert_eq!(result.cookie_file_names.len(), 1);
                let paths: Vec<PathBuf> = view
                    .snapshot_files()
                    .into_iter()
                    .map(|entry| entry.path)
                    .collect();
                assert!(paths.contains(&PathBuf::from("before-cookie.txt")));
            }
            SyncWaitOutcome::Aborted => panic!("cookie sync should have been observed"),
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_abort_releases_waiters_for_retry() {
        let root = unique_temp_root("abort");
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();

        sync.abort_all_cookies();
        let outcome = pending.wait(Duration::from_millis(250)).unwrap();
        assert_eq!(outcome, SyncWaitOutcome::Aborted);

        let _ = std::fs::remove_dir_all(root);
    }
}
