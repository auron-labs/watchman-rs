/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::file_metadata::PlatformMetadataExt;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use lru::LruCache;
use serde_json::Value;

use crate::cookie_sync::CookieSync;
use crate::state::{ClockState, ParsedClock, RecrawlInfo, parse_clock};
use crate::sync::lock;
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
    /// A record first seen at `tick`, observed at `timestamp` (Unix seconds).
    pub(crate) fn first_seen(path: PathBuf, exists: bool, tick: u64, timestamp: i64) -> Self {
        Self {
            path,
            exists,
            created_tick: tick,
            observed_tick: tick,
            created_timestamp: timestamp,
            observed_timestamp: timestamp,
            metadata: None,
        }
    }

    fn refresh_metadata(&mut self, root: &Path) {
        self.set_metadata(std::fs::symlink_metadata(root.join(&self.path)).ok());
    }

    /// Keeps the previous metadata when the file could not be read.
    fn set_metadata(&mut self, metadata: Option<std::fs::Metadata>) {
        if metadata.is_some() {
            self.metadata = metadata;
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

/// Which expensive query field a cache entry belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpensiveField {
    Sha1Hex,
    SymlinkTarget,
}

/// An LRU cache that counts hits, misses and evictions. A capacity of zero
/// disables caching: nothing is stored and every lookup is a miss.
#[derive(Debug)]
struct BoundedCache {
    max_items: usize,
    entries: Option<LruCache<ExpensiveFieldCacheKey, Value>>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl BoundedCache {
    fn new(max_items: usize) -> Self {
        Self {
            max_items,
            entries: NonZeroUsize::new(max_items).map(LruCache::new),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn get(&mut self, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        let value = self
            .entries
            .as_mut()
            .and_then(|entries| entries.get(key).cloned());
        if value.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        value
    }

    fn insert(&mut self, key: ExpensiveFieldCacheKey, value: Value) {
        let Some(entries) = self.entries.as_mut() else {
            return;
        };
        // `push` also returns the previous entry when `key` was already cached;
        // only a new key can evict another for capacity.
        let replaced = entries.contains(&key);
        if entries.push(key, value).is_some() && !replaced {
            self.evictions += 1;
        }
    }

    fn stats(&self) -> ExpensiveFieldCacheStats {
        ExpensiveFieldCacheStats {
            items: self.entries.as_ref().map_or(0, LruCache::len),
            max_items: self.max_items,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }
}

#[derive(Debug)]
pub struct RootScopedExpensiveFieldCaches {
    sha1hex: Mutex<BoundedCache>,
    symlink_target: Mutex<BoundedCache>,
}

impl RootScopedExpensiveFieldCaches {
    pub fn new(sha1hex_max_items: usize, symlink_target_max_items: usize) -> Self {
        Self {
            sha1hex: Mutex::new(BoundedCache::new(sha1hex_max_items)),
            symlink_target: Mutex::new(BoundedCache::new(symlink_target_max_items)),
        }
    }

    fn cache(&self, field: ExpensiveField) -> std::sync::MutexGuard<'_, BoundedCache> {
        let cache = match field {
            ExpensiveField::Sha1Hex => &self.sha1hex,
            ExpensiveField::SymlinkTarget => &self.symlink_target,
        };
        lock(cache)
    }

    pub fn get(&self, field: ExpensiveField, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        self.cache(field).get(key)
    }

    pub fn insert(&self, field: ExpensiveField, key: ExpensiveFieldCacheKey, value: Value) {
        self.cache(field).insert(key, value);
    }

    /// Counts a lookup that could not be keyed (no metadata) as a miss.
    pub fn record_miss(&self, field: ExpensiveField) {
        self.cache(field).misses += 1;
    }

    pub fn sha1hex_stats(&self) -> ExpensiveFieldCacheStats {
        self.cache(ExpensiveField::Sha1Hex).stats()
    }

    pub fn symlink_target_stats(&self) -> ExpensiveFieldCacheStats {
        self.cache(ExpensiveField::SymlinkTarget).stats()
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
            let ready = lock(&self.ready);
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

        let mut ready = lock(&self.ready);
        if *ready {
            return;
        }
        *ready = true;
        self.ready_cv.notify_all();
    }

    pub fn advance_tick(&self) -> u64 {
        lock(&self.state).clock.advance_tick()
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
        let mut state = lock(&self.state);
        state.clock.mark_recrawl(reason, warning);
        *lock(&self.diagnostic_recrawl_info) = state.clock.recrawl_info();
        state.cursors.clear();
        state.last_age_out_tick = 0;
        let tick = state.clock.tick();
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);
        let observed_timestamp = now_unix_seconds();
        for record in state.files.values_mut() {
            if record.exists {
                record.exists = false;
                record.observed_tick = tick;
                record.observed_timestamp = observed_timestamp;
            }
        }
        for path in discovered {
            let (timestamp, metadata) = stat_for_record(&self.root_path.join(&path));
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path, false, tick, timestamp));
            if !entry.exists {
                entry.created_tick = tick;
                entry.created_timestamp = timestamp;
            }
            entry.exists = true;
            entry.observed_tick = tick;
            entry.observed_timestamp = timestamp;
            entry.set_metadata(metadata);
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
        lock(&self.state).cursors.insert(name.into(), tick);
    }

    pub fn named_cursor(&self, name: &str) -> Option<u64> {
        lock(&self.state).cursors.get(name).copied()
    }

    pub fn named_cursors(&self) -> BTreeMap<String, u64> {
        lock(&self.state).cursors.clone()
    }

    pub fn consider_age_out(&self, gc_age_secs: i64, gc_interval_secs: i64) {
        if gc_interval_secs <= 0 {
            return;
        }
        let now = now_unix_seconds();
        let last = lock(&self.state).last_age_out_timestamp;
        if now <= last + gc_interval_secs {
            return;
        }
        self.perform_age_out(gc_age_secs);
    }

    pub fn perform_age_out(&self, gc_age_secs: i64) {
        let now = now_unix_seconds();
        let cutoff = now.saturating_sub(gc_age_secs.max(0));
        let mut state = lock(&self.state);
        state
            .files
            .retain(|_, record| record.exists || record.observed_timestamp > cutoff);
        state.last_age_out_timestamp = now;
        state.last_age_out_tick = state.clock.tick();
        let last_age_out_tick = state.last_age_out_tick;
        state.cursors.retain(|_, tick| *tick >= last_age_out_tick);
    }

    pub fn query_is_fresh_instance(&self, since: Option<&str>) -> bool {
        let state = lock(&self.state);
        resolve_since_boundary(&state.clock, state.last_age_out_tick, &state.cursors, since)
            .is_fresh_instance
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
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers move both channel ends into the holding thread"
    )]
    pub fn hold_query_lock_for_test(
        &self,
        ready: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        let _state = lock(&self.state);
        let _ = ready.send(());
        let _ = release.recv();
    }

    pub fn sync_clock_string(&self) -> String {
        let mut state = lock(&self.state);
        let tick = state.clock.advance_tick();
        state.clock.render_tick_clock(tick)
    }

    pub fn apply_watcher_outcome(&self, outcome: &WatcherOutcome) {
        match outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.apply_changes_with_cookie_sync(changes, None);
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                self.mark_recrawl(reason.clone());
            }
            WatcherOutcome::CancelRoot => {}
        }
    }

    pub fn snapshot_files(&self) -> Vec<FileRecord> {
        lock(&self.state).files.values().cloned().collect()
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
        lock(&self.state).pending.clone()
    }

    pub fn clear_watcher_debug_info(&self) {
        let mut state = lock(&self.state);
        state.pending.clear();
    }

    pub fn reconcile_with_disk(&self) {
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);

        let mut state = lock(&self.state);
        let tick = state.clock.advance_tick();
        let observed_timestamp = now_unix_seconds();
        let mut changes = Vec::new();

        for path in discovered {
            let absolute_path = self.root_path.join(&path);
            let (timestamp, metadata) = stat_for_record(&absolute_path);
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path.clone(), false, tick, timestamp));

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
            entry.set_metadata(metadata);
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
        let mut state = lock(&self.state);
        std::mem::take(&mut state.pending)
    }

    pub fn is_settled(&self) -> bool {
        lock(&self.state).pending.is_empty()
    }

    fn crawl_root(&self) {
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);

        let mut state = lock(&self.state);
        for path in discovered {
            let (timestamp, metadata) = stat_for_record(&self.root_path.join(&path));
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path, true, 0, timestamp));
            entry.set_metadata(metadata);
        }
    }

    pub fn apply_changes_with_cookie_sync(
        &self,
        changes: &[FileChange],
        cookie_sync: Option<&CookieSync>,
    ) {
        let mut state = lock(&self.state);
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
                let entry = state.files.entry(path.clone()).or_insert_with(|| {
                    FileRecord::first_seen(path.clone(), false, tick, observed_timestamp)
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
                    && files
                        .get(candidate.as_path())
                        .is_some_and(|record| record.exists)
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

    let (observed_timestamp, metadata) = stat_for_record(&root_path.join(parent));
    let entry = files.entry(parent.to_path_buf()).or_insert_with(|| {
        FileRecord::first_seen(parent.to_path_buf(), true, tick, observed_timestamp)
    });
    entry.exists = true;
    entry.observed_tick = tick;
    entry.observed_timestamp = observed_timestamp;
    entry.set_metadata(metadata);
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

    for descendant in crawl_directory(root_path, &absolute, ignore_rules) {
        let entry = files
            .entry(descendant.clone())
            .or_insert_with(|| FileRecord::first_seen(descendant, false, tick, observed_timestamp));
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

    #[expect(
        clippy::expect_used,
        reason = "a poisoned lock means another thread panicked mid-update"
    )]
    fn wait_until_ready(&self) {
        let mut ready = lock(&self.ready);
        while !*ready {
            ready = self.ready_cv.wait(ready).expect("ready wait poisoned");
        }
    }

    fn current_clock_string(&self) -> String {
        lock(&self.state).clock.current_clock_string()
    }

    fn current_tick(&self) -> u64 {
        lock(&self.state).clock.tick()
    }

    fn is_fresh_instance(&self) -> bool {
        lock(&self.state).clock.is_fresh_instance()
    }

    fn recrawl_info(&self) -> Option<RecrawlInfo> {
        lock(&self.diagnostic_recrawl_info).clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SinceBoundary {
    tick: Option<u64>,
    is_fresh_instance: bool,
}

/// Key under which a named cursor is stored; it is the clock spelling the
/// client sent.
fn named_cursor_key(name: &str) -> String {
    format!("n:{name}")
}

fn resolve_since_boundary(
    clock: &ClockState,
    last_age_out_tick: u64,
    cursors: &BTreeMap<String, u64>,
    since: Option<&str>,
) -> SinceBoundary {
    let named_cursor_tick = since.and_then(parse_clock).and_then(|parsed| match parsed {
        ParsedClock::NamedCursor(name) => cursors.get(&named_cursor_key(&name)).copied(),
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
        let previous = cursors.insert(named_cursor_key(&name), clock.tick());
        let (tick, is_fresh_instance) =
            clock.resolve_since_boundary(Some(since), last_age_out_tick, previous);
        return SinceBoundary {
            tick,
            is_fresh_instance,
        };
    }

    resolve_since_boundary(clock, last_age_out_tick, cursors, Some(since))
}

/// The paths, relative to `root`, of every file and directory under `dir` that
/// the ignore rules let the view track. Symlinks are entries, not traversed.
fn crawl_directory(root: &Path, dir: &Path, ignore_rules: &IgnoreRules) -> BTreeSet<PathBuf> {
    let root = root.to_path_buf();
    let rules = ignore_rules.clone();
    let tracked_path = {
        let root = root.clone();
        move |entry: &jwalk::DirEntry<((), ())>| relative_change_path(&root, &entry.path())
    };
    let walker = jwalk::WalkDir::new(dir)
        .parallelism(jwalk::Parallelism::Serial)
        .skip_hidden(false)
        .process_read_dir({
            let tracked_path = tracked_path.clone();
            move |depth, _, (), children| {
                // jwalk first offers the walk root itself as a one-entry listing.
                if depth.is_none() {
                    return;
                }
                children.retain(|child| {
                    child.as_ref().is_ok_and(|entry| {
                        tracked_path(entry).is_some_and(|path| !rules.ignores_path(&path))
                    })
                });
                for entry in children.iter_mut().flatten() {
                    if let Some(path) = tracked_path(entry) {
                        if !rules.should_recurse_into_dir(&path) {
                            entry.read_children = None;
                        }
                    }
                }
            }
        });

    walker
        .into_iter()
        .flatten()
        .filter(|entry| entry.depth() > 0)
        .filter_map(|entry| tracked_path(&entry))
        .collect()
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// One lstat of `path`: its modification time in Unix seconds (now, when it
/// cannot be read) and its metadata.
fn stat_for_record(path: &Path) -> (i64, Option<std::fs::Metadata>) {
    let metadata = std::fs::symlink_metadata(path).ok();
    let timestamp = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(now_unix_seconds, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    (timestamp, metadata)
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
    let root = crate::watcher::prefer_private_var(root);
    let path = crate::watcher::prefer_private_var(path);
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

#[cfg(not(target_os = "macos"))]
fn macos_alias_relative_path(_root: &Path, _path: &Path) -> Option<PathBuf> {
    None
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

    fn cache_key(name: &str) -> ExpensiveFieldCacheKey {
        ExpensiveFieldCacheKey {
            path: PathBuf::from(name),
            file_size: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
        }
    }

    #[test]
    fn expensive_field_cache_evicts_the_least_recently_used_entry() {
        let caches = RootScopedExpensiveFieldCaches::new(2, 2);
        let field = ExpensiveField::Sha1Hex;
        caches.insert(field, cache_key("a"), Value::from("a"));
        caches.insert(field, cache_key("b"), Value::from("b"));

        assert_eq!(caches.get(field, &cache_key("a")), Some(Value::from("a")));
        caches.insert(field, cache_key("c"), Value::from("c"));

        assert_eq!(
            caches.get(field, &cache_key("b")),
            None,
            "b was least recent"
        );
        assert_eq!(caches.get(field, &cache_key("a")), Some(Value::from("a")));
        assert_eq!(caches.get(field, &cache_key("c")), Some(Value::from("c")));
        assert_eq!(
            caches.sha1hex_stats(),
            ExpensiveFieldCacheStats {
                items: 2,
                max_items: 2,
                hits: 3,
                misses: 1,
                evictions: 1,
            }
        );
        assert_eq!(
            caches.symlink_target_stats(),
            ExpensiveFieldCacheStats {
                max_items: 2,
                ..Default::default()
            },
            "each field has its own cache"
        );
    }

    #[test]
    fn expensive_field_cache_replacing_an_entry_is_not_an_eviction() {
        let caches = RootScopedExpensiveFieldCaches::new(1, 1);
        let field = ExpensiveField::SymlinkTarget;
        caches.insert(field, cache_key("a"), Value::from("old"));
        caches.insert(field, cache_key("a"), Value::from("new"));

        assert_eq!(caches.get(field, &cache_key("a")), Some(Value::from("new")));
        assert_eq!(caches.symlink_target_stats().evictions, 0);
    }

    #[test]
    fn crawl_tracks_files_and_applies_ignore_rules() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["src", "node_modules", ".git/objects/pack"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        for file in [
            "a.txt",
            "src/lib.rs",
            "node_modules/x.js",
            ".git/HEAD",
            ".git/objects/pack/p",
        ] {
            std::fs::write(root.path().join(file), "").unwrap();
        }
        let rules = IgnoreRules::new(
            vec![PathBuf::from("node_modules")],
            vec![PathBuf::from(".git")],
        );

        let tracked: Vec<PathBuf> = crawl_directory(root.path(), root.path(), &rules)
            .into_iter()
            .collect();

        // VCS directories are tracked two levels deep; ignored directories not at all.
        assert_eq!(
            tracked,
            [
                ".git",
                ".git/HEAD",
                ".git/objects",
                "a.txt",
                "src",
                "src/lib.rs"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn crawl_of_a_subdirectory_reports_paths_relative_to_the_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/c.txt"), "").unwrap();
        std::fs::write(root.path().join("top.txt"), "").unwrap();

        let tracked = crawl_directory(root.path(), &root.path().join("a"), &IgnoreRules::default());

        assert_eq!(
            tracked.into_iter().collect::<Vec<_>>(),
            ["a/b", "a/b/c.txt"].map(PathBuf::from)
        );
    }

    #[test]
    fn cookie_sync_filters_cookie_paths_from_view_state() {
        let root = tempfile::tempdir().unwrap();
        let view = InMemoryView::new_pending(root.path(), "inotify", 1);
        let sync = CookieSync::new(root.path());
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.path().join("visible.txt"),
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
    }

    #[test]
    fn cookie_sync_notifies_only_after_batch_is_applied() {
        let root = tempfile::tempdir().unwrap();
        let view = InMemoryView::new_pending(root.path(), "inotify", 1);
        let sync = CookieSync::new(root.path());
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.path().join("before-cookie.txt"),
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
            SyncWaitOutcome::Observed => {
                let paths: Vec<PathBuf> = view
                    .snapshot_files()
                    .into_iter()
                    .map(|entry| entry.path)
                    .collect();
                assert!(paths.contains(&PathBuf::from("before-cookie.txt")));
            }
            SyncWaitOutcome::Aborted => panic!("cookie sync should have been observed"),
        }
    }
}
