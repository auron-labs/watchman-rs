/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The in-memory view of a watched tree: one record per path ever seen, the
//! clock that orders their changes, and the snapshots queries read.

mod clock;
pub(crate) mod crawl;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::file_metadata::PlatformMetadataExt;
use crate::root_relative::relative_to_root;
use crate::watcher::{FileChange, FileChangeKind};
use clock::ClockState;
pub use clock::RecrawlInfo;
pub(crate) use clock::{ParsedClock, now_unix_seconds, parse_clock, render_clock};
pub use crawl::IgnoreRules;
use crawl::crawl_directory;

/// Whether a view compares names case-sensitively until told otherwise; the
/// filesystem the root lives on decides in production.
pub const DEFAULT_CASE_SENSITIVE: bool = !cfg!(any(target_os = "macos", windows));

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

    /// Records that the path exists as of `tick`; it is newly created when
    /// it was absent.
    fn mark_present(&mut self, tick: u64, timestamp: i64) {
        if !self.exists {
            self.created_tick = tick;
            self.created_timestamp = timestamp;
        }
        self.exists = true;
        self.observe(tick, timestamp);
    }

    fn mark_deleted(&mut self, tick: u64, timestamp: i64) {
        self.exists = false;
        self.observe(tick, timestamp);
    }

    fn observe(&mut self, tick: u64, timestamp: i64) {
        self.observed_tick = tick;
        self.observed_timestamp = timestamp;
    }

    fn refresh_metadata(&mut self, root: &Path) {
        self.set_metadata(std::fs::symlink_metadata(root.join(&self.path)).ok());
    }

    fn set_metadata(&mut self, metadata: Option<std::fs::Metadata>) {
        if metadata.is_some() {
            self.metadata = metadata;
        }
    }
}

#[derive(Clone, Debug)]
pub struct QuerySnapshot {
    pub root_path: PathBuf,
    pub clock_prefix: String,
    pub current_tick: u64,
    pub is_fresh_instance: bool,
    pub since_tick: Option<u64>,
    pub files: Vec<FileRecord>,
}

impl QuerySnapshot {
    pub fn current_clock(&self) -> String {
        render_clock(&self.clock_prefix, self.current_tick)
    }
}

#[derive(Debug)]
struct ViewState {
    clock: ClockState,
    files: BTreeMap<PathBuf, FileRecord>,
    /// Watcher changes applied since the last recrawl or debug clear.
    applied_changes: usize,
    last_age_out_timestamp: i64,
}

#[derive(Debug)]
pub struct InMemoryView {
    root_path: PathBuf,
    case_sensitive: bool,
    ignore_rules: IgnoreRules,
    ready: OnceLock<()>,
    state: Mutex<ViewState>,
    /// Recrawl details readable while a recrawl holds `state`.
    diagnostic_recrawl_info: Mutex<Option<RecrawlInfo>>,
}

impl InMemoryView {
    pub fn new(root_path: impl Into<PathBuf>, root_number: u64) -> Self {
        Self {
            root_path: root_path.into(),
            case_sensitive: DEFAULT_CASE_SENSITIVE,
            ignore_rules: IgnoreRules::default(),
            ready: OnceLock::new(),
            state: Mutex::new(ViewState {
                clock: ClockState::new(root_number),
                files: BTreeMap::new(),
                applied_changes: 0,
                last_age_out_timestamp: now_unix_seconds(),
            }),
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

    pub(crate) fn ignore_rules(&self) -> &IgnoreRules {
        &self.ignore_rules
    }

    pub fn wait_until_ready(&self) {
        self.ready.wait();
    }

    /// Performs the initial crawl unless it already ran. Returns the first
    /// directory the crawl was not allowed to read.
    pub fn mark_ready(&self) -> Option<PathBuf> {
        if self.ready.get().is_some() {
            return None;
        }

        let started_at = Instant::now();
        crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("crawl started for {}", self.root_path.display()),
        );
        let permission_denied = self.crawl_root();
        crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!(
                "crawl finished for {} in {:?}",
                self.root_path.display(),
                started_at.elapsed()
            ),
        );

        let _ = self.ready.set(());
        permission_denied
    }

    pub fn advance_tick(&self) -> u64 {
        self.state.lock().clock.advance_tick()
    }

    pub fn current_clock_string(&self) -> String {
        self.state.lock().clock.current_clock_string()
    }

    pub fn current_tick(&self) -> u64 {
        self.state.lock().clock.tick()
    }

    pub fn is_fresh_instance(&self) -> bool {
        self.state.lock().clock.is_fresh_instance()
    }

    pub fn recrawl_info(&self) -> Option<RecrawlInfo> {
        self.diagnostic_recrawl_info.lock().clone()
    }

    pub fn mark_recrawl_with_warning(&self, reason: impl Into<String>, warning: Option<String>) {
        let reason = reason.into();
        let started_at = Instant::now();
        crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("recrawl started for {}: {reason}", self.root_path.display()),
        );
        let mut state = self.state.lock();
        state.clock.mark_recrawl(reason, warning);
        *self.diagnostic_recrawl_info.lock() = state.clock.recrawl_info();
        let tick = state.clock.tick();
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);
        let observed_timestamp = now_unix_seconds();
        for record in state.files.values_mut().filter(|record| record.exists) {
            record.mark_deleted(tick, observed_timestamp);
        }
        for path in discovered.paths {
            let (timestamp, metadata) = stat_for_record(&self.root_path.join(&path));
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path, false, tick, timestamp));
            entry.mark_present(tick, timestamp);
            entry.set_metadata(metadata);
        }
        state.files.retain(|_, entry| entry.exists);
        state.applied_changes = 0;
        drop(state);
        crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!(
                "recrawl finished for {} in {:?}",
                self.root_path.display(),
                started_at.elapsed()
            ),
        );
    }

    pub fn named_cursors(&self) -> BTreeMap<String, u64> {
        self.state.lock().clock.named_cursors()
    }

    pub fn consider_age_out(&self, gc_age_secs: i64, gc_interval_secs: i64) {
        if gc_interval_secs <= 0 {
            return;
        }
        let last = self.state.lock().last_age_out_timestamp;
        if now_unix_seconds() <= last + gc_interval_secs {
            return;
        }
        self.perform_age_out(gc_age_secs);
    }

    pub fn perform_age_out(&self, gc_age_secs: i64) {
        let now = now_unix_seconds();
        let cutoff = now.saturating_sub(gc_age_secs.max(0));
        let mut state = self.state.lock();
        state
            .files
            .retain(|_, record| record.exists || record.observed_timestamp > cutoff);
        state.last_age_out_timestamp = now;
        state.clock.age_out();
    }

    /// A copy of the view for one query. Fails when another thread holds the
    /// view for longer than `timeout`.
    pub fn query_snapshot_with_timeout(
        &self,
        since: Option<&str>,
        timeout: Duration,
    ) -> Result<QuerySnapshot, String> {
        let Some(mut state) = self.state.try_lock_for(timeout) else {
            return Err(format!(
                "timed out waiting for view lock after {} ms",
                timeout.as_millis()
            ));
        };
        let boundary = state.clock.resolve_since(since);
        Ok(QuerySnapshot {
            root_path: self.root_path.clone(),
            clock_prefix: state.clock.clock_prefix(),
            current_tick: state.clock.tick(),
            is_fresh_instance: boundary.is_fresh_instance,
            since_tick: boundary.tick,
            files: state.files.values().cloned().collect(),
        })
    }

    #[cfg(test)]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers move both channel ends into the holding thread"
    )]
    pub(crate) fn hold_query_lock(
        &self,
        ready: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        let _state = self.state.lock();
        let _ = ready.send(());
        let _ = release.recv();
    }

    pub fn sync_clock_string(&self) -> String {
        let mut state = self.state.lock();
        let tick = state.clock.advance_tick();
        render_clock(&state.clock.clock_prefix(), tick)
    }

    pub fn snapshot_files(&self) -> Vec<FileRecord> {
        self.state.lock().files.values().cloned().collect()
    }

    pub fn pending_change_count(&self) -> usize {
        self.state.lock().applied_changes
    }

    pub fn clear_watcher_debug_info(&self) {
        self.state.lock().applied_changes = 0;
    }

    /// Brings the view in line with the disk: reports created, modified and
    /// deleted paths since the last look.
    pub fn reconcile_with_disk(&self) {
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);

        let mut state = self.state.lock();
        let tick = state.clock.advance_tick();
        let observed_timestamp = now_unix_seconds();
        let mut changed = 0;

        for path in discovered.paths {
            let (timestamp, metadata) = stat_for_record(&self.root_path.join(&path));
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path, false, tick, timestamp));

            if !entry.exists {
                entry.mark_present(tick, timestamp);
                changed += 1;
            } else if entry.observed_timestamp != timestamp {
                entry.observe(tick, timestamp);
                changed += 1;
            }
            entry.set_metadata(metadata);
        }

        for (path, record) in &mut state.files {
            if record.exists && self.root_path.join(path).symlink_metadata().is_err() {
                record.mark_deleted(tick, observed_timestamp);
                changed += 1;
            }
        }
        state.applied_changes += changed;
    }

    fn crawl_root(&self) -> Option<PathBuf> {
        let discovered = crawl_directory(&self.root_path, &self.root_path, &self.ignore_rules);

        let mut state = self.state.lock();
        for path in discovered.paths {
            let (timestamp, metadata) = stat_for_record(&self.root_path.join(&path));
            let entry = state
                .files
                .entry(path.clone())
                .or_insert_with(|| FileRecord::first_seen(path, true, 0, timestamp));
            entry.set_metadata(metadata);
        }
        discovered.permission_denied
    }

    /// Applies watcher changes as one tick. Paths outside the root or under
    /// an ignore rule are skipped.
    pub fn apply_changes(&self, changes: &[FileChange]) {
        let mut state = self.state.lock();
        let tick = state.clock.advance_tick();
        let files = &mut state.files;
        let mut applied = 0;
        let mut case_index = CaseInsensitiveIndex::default();
        for change in changes {
            let Some(mut path) = relative_to_root(&self.root_path, &change.path) else {
                continue;
            };
            if self.ignore_rules.ignores_path(&path) {
                continue;
            }

            let observed_timestamp = now_unix_seconds();
            if !self.case_sensitive {
                if let Some(existing_path) = case_index.find_existing(files, &path) {
                    match change.kind {
                        FileChangeKind::Delete => {
                            path = existing_path;
                        }
                        FileChangeKind::Create | FileChangeKind::Modify
                            if existing_path != path =>
                        {
                            if let Some(existing) = files.get_mut(&existing_path) {
                                existing.mark_deleted(tick, observed_timestamp);
                            }
                            mark_descendants_deleted(
                                files,
                                &existing_path,
                                tick,
                                observed_timestamp,
                            );
                        }
                        FileChangeKind::Create | FileChangeKind::Modify => {}
                    }
                }
            }

            let files_len_before = files.len();
            let inserted = !files.contains_key(&path);
            let entry = files.entry(path.clone()).or_insert_with(|| {
                FileRecord::first_seen(path.clone(), false, tick, observed_timestamp)
            });
            match change.kind {
                FileChangeKind::Create | FileChangeKind::Modify => {
                    entry.mark_present(tick, observed_timestamp);
                    entry.refresh_metadata(&self.root_path);
                }
                FileChangeKind::Delete => {
                    entry.mark_deleted(tick, observed_timestamp);
                    mark_descendants_deleted(files, &path, tick, observed_timestamp);
                }
            }
            if inserted {
                case_index.note_inserted(files_len_before, &path);
            }
            if matches!(change.kind, FileChangeKind::Create | FileChangeKind::Modify) {
                materialize_directory_descendants(
                    files,
                    &self.root_path,
                    &path,
                    &self.ignore_rules,
                    tick,
                    observed_timestamp,
                );
            }
            if matches!(change.kind, FileChangeKind::Create | FileChangeKind::Delete) {
                touch_parent_directory(files, &self.root_path, &path, tick);
            }
            applied += 1;
        }
        state.applied_changes += applied;
    }
}

/// Case-folded lookup over the keys of `files`, built at most once per batch
/// of watcher changes instead of scanning every record for each change. It
/// detects keys added behind its back by the size of `files`, which is sound
/// because a batch never removes keys.
#[derive(Default)]
struct CaseInsensitiveIndex {
    paths: HashMap<std::ffi::OsString, Vec<PathBuf>>,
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
                    .entry(candidate.as_os_str().to_ascii_lowercase())
                    .or_default()
                    .push(candidate.clone());
            }
            self.covered_len = Some(files.len());
        }
        self.paths
            .get(&path.as_os_str().to_ascii_lowercase())?
            .iter()
            .filter(|candidate| {
                candidate.as_os_str().eq_ignore_ascii_case(path.as_os_str())
                    && files
                        .get(candidate.as_path())
                        .is_some_and(|record| record.exists)
            })
            .min()
            .cloned()
    }

    fn note_inserted(&mut self, files_len_before: usize, path: &Path) {
        if self.covered_len == Some(files_len_before) {
            self.paths
                .entry(path.as_os_str().to_ascii_lowercase())
                .or_default()
                .push(path.to_path_buf());
            self.covered_len = Some(files_len_before + 1);
        }
    }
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
    entry.mark_present(tick, observed_timestamp);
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

    for descendant in crawl_directory(root_path, &absolute, ignore_rules).paths {
        let entry = files
            .entry(descendant.clone())
            .or_insert_with(|| FileRecord::first_seen(descendant, false, tick, observed_timestamp));
        if !entry.exists {
            entry.mark_present(tick, observed_timestamp);
        }
        entry.refresh_metadata(root_path);
    }
}

/// Marks every record below `path` deleted. A path's descendants sort right
/// after it, so the scan starts there and stops at the first non-descendant.
fn mark_descendants_deleted(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    path: &Path,
    tick: u64,
    observed_timestamp: i64,
) {
    for (descendant, record) in files.range_mut(path.to_path_buf()..) {
        if !descendant.starts_with(path) {
            break;
        }
        if descendant != path {
            record.mark_deleted(tick, observed_timestamp);
        }
    }
}

/// One lstat of `path`: its modification time in Unix seconds (now, when it
/// cannot be read) and its metadata.
fn stat_for_record(path: &Path) -> (i64, Option<std::fs::Metadata>) {
    let metadata = std::fs::symlink_metadata(path).ok();
    let timestamp = metadata
        .as_ref()
        .map_or_else(now_unix_seconds, PlatformMetadataExt::mtime);
    (timestamp, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    #[test]
    fn wait_until_ready_blocks_until_the_view_is_marked_ready() {
        let view = Arc::new(InMemoryView::new(PathBuf::from("/tmp/test"), 1));
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let waiter = {
            let view = Arc::clone(&view);
            std::thread::spawn(move || {
                waiting_tx.send(()).unwrap();
                view.wait_until_ready();
                done_tx.send(()).unwrap();
            })
        };

        waiting_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "wait_until_ready returned before the view was marked ready"
        );
        view.mark_ready();

        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        waiter.join().unwrap();
    }
}
