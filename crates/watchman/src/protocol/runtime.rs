//! What the daemon does between requests: draining watchers, running
//! triggers, aging roots out, and keeping the statefile current.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{CommandError, ProtocolState};
use crate::config;
use crate::persistence;
use crate::root::WatchedRoot;
use crate::signals;
use crate::subscription::SessionId;

impl ProtocolState {
    pub fn persist_state(&self) -> std::io::Result<()> {
        if !self.statefile_writable {
            return Ok(());
        }
        let Some(path) = self.statefile.as_ref() else {
            return Ok(());
        };
        persistence::save_statefile(path, &self.roots, &self.triggers)
    }

    /// Persists the statefile for a command, whose failure is its error.
    pub(super) fn persist(&self) -> Result<(), CommandError> {
        self.persist_state()
            .map_err(|err| format!("failed to persist statefile: {err}").into())
    }

    /// Drops what a root that is no longer watched leaves behind: its pending
    /// subscription wake-ups, triggers and subscriptions.
    pub(super) fn forget_root(&mut self, root: &Path) {
        self.pending_subscription_roots.remove(root);
        self.triggers.retain_roots(&self.roots);
        self.sessions.cancel_root(root);
    }

    /// Forgets a root that stopped being watched and records that on disk.
    pub(super) fn retire_root(&mut self, root: &Path, reason: &str) -> Result<(), String> {
        self.forget_root(root);
        self.persist_state().map_err(|err| {
            format!(
                "failed to persist statefile after {reason} for {}: {err}",
                root.display()
            )
        })
    }

    /// Applies the events `root`'s watcher has queued and hands what was
    /// observed since the last call, wherever it was drained, to triggers and
    /// subscriptions. Returns whether the root is still watched.
    pub(super) fn absorb_root_activity(&mut self, root: &WatchedRoot) -> Result<bool, String> {
        root.sync_from_backend();
        self.absorb_recorded_activity(root)
    }

    /// As [`Self::absorb_root_activity`], for what the root has already
    /// applied.
    fn absorb_recorded_activity(&mut self, root: &WatchedRoot) -> Result<bool, String> {
        let activity = root.take_activity();
        if root.is_canceled() {
            self.retire_root(root.canonical_path(), "cancel")?;
            return Ok(false);
        }
        if activity.changed {
            self.pending_subscription_roots
                .insert(root.canonical_path().to_path_buf());
        }
        if activity.triggers_dirty {
            self.triggers.mark_dirty(root.canonical_path());
        }
        Ok(true)
    }

    fn run_pending_triggers(&mut self, root: &WatchedRoot) -> Result<(), String> {
        let root_path = root.canonical_path();
        self.triggers
            .execute_pending(root_path, self.sockname.as_deref(), root.query_target())
            .map_err(|err| {
                format!(
                    "trigger execution failed for {}: {err}",
                    root_path.display()
                )
            })
    }

    /// Applies the events a request's root has queued, ahead of answering.
    pub(super) fn sync_root_for_request(&mut self, root: &WatchedRoot) -> Result<(), CommandError> {
        if !self.absorb_root_activity(root)? {
            return Ok(());
        }
        let root_path = root.canonical_path();
        if self.triggers.has_pending(root_path) && self.triggers.has_running(root_path) {
            self.run_pending_triggers(root)?;
        }
        self.queue_live_subscription_updates_for_root(root);
        Ok(())
    }

    /// Gives watchers, triggers and subscriptions a turn, returning what
    /// failed.
    pub fn poll_runtime_activity(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if signals::consume_reload_request() {
            if let Err(err) = config::reload_global_config() {
                errors.push(format!("failed to reload global config: {err}"));
            }
        }
        for root in self.roots.active_roots() {
            errors.extend(self.poll_root(&root));
        }
        errors
    }

    fn poll_root(&mut self, root: &WatchedRoot) -> Vec<String> {
        let root_path = root.canonical_path();
        let mut errors = Vec::new();
        if let Err(err) = self.triggers.reap_finished(root_path) {
            errors.push(format!(
                "failed to reap trigger processes for {}: {err}",
                root_path.display()
            ));
        }
        match self.absorb_root_activity(root) {
            Ok(true) => {}
            Ok(false) => return errors,
            Err(err) => {
                errors.push(err);
                return errors;
            }
        }

        let has_triggers = !self.triggers.list(root_path).is_empty();
        let has_subscribers = self.sessions.has_subscribers_for_root(root_path);
        let should_reap_idle = match root.should_reap_idle(has_triggers, has_subscribers) {
            Ok(should_reap_idle) => should_reap_idle,
            Err(err) => {
                errors.push(format!(
                    "failed to read idle reap config for {}: {err}",
                    root_path.display()
                ));
                return errors;
            }
        };
        if should_reap_idle {
            root.cancel_with_failure_reason(
                "root was idle for longer than idle_reap_age_seconds".to_string(),
            );
            errors.extend(self.retire_root(root_path, "idle reap").err());
            return errors;
        }

        let gc_age = match root.gc_age_seconds() {
            Ok(gc_age) => gc_age,
            Err(err) => {
                errors.push(format!(
                    "failed to read gc_age_seconds config for {}: {err}",
                    root_path.display()
                ));
                return errors;
            }
        };
        let gc_interval = match root.gc_interval_seconds() {
            Ok(gc_interval) => gc_interval,
            Err(err) => {
                errors.push(format!(
                    "failed to read gc_interval_seconds config for {}: {err}",
                    root_path.display()
                ));
                return errors;
            }
        };
        root.view().consider_age_out(gc_age, gc_interval);

        // Every watcher event updates the root's activity timestamp, so a
        // trigger batch is dispatched only once the watcher has been quiet
        // for the configured settle period.
        let settle_ready = root.poll_settle_ready(root.settle_period());
        let trigger_overlap_ready =
            self.triggers.has_pending(root_path) && self.triggers.has_running(root_path);
        let execute_triggers = settle_ready || trigger_overlap_ready;
        if execute_triggers {
            errors.extend(self.run_pending_triggers(root).err());
        }
        self.queue_live_subscription_updates_for_root(root);
        errors
    }

    /// Runs the subscriptions that moved to a state asserted by a session that
    /// has ended, so they hear it was left.
    pub(super) fn release_states(&mut self, released: BTreeMap<PathBuf, BTreeSet<String>>) {
        for (root_path, states) in released {
            let Ok(Some(resolution)) = self.roots.resolve_existing(&root_path) else {
                continue;
            };
            for state in states {
                resolution.root.set_asserted_state(&state, false);
                self.announce_state_transition(&resolution.root, &state, None, false, None);
            }
        }
    }

    /// Applies one watcher outcome to a watched root as the daemon would have
    /// read it from the root's watcher, so tests can feed exact change sets
    /// (including rescans and failures) without racing a native watcher.
    /// Built only for this crate's tests (feature `test-hooks`).
    #[cfg(any(test, feature = "test-hooks"))]
    #[expect(clippy::expect_used, reason = "test-only entry point")]
    pub fn apply_watcher_outcome(
        &mut self,
        path: &Path,
        outcome: crate::watcher::WatcherOutcome,
    ) -> bool {
        let Ok(Some(resolution)) = self.roots.resolve_existing(path) else {
            return false;
        };
        let root = &resolution.root;
        root.apply_watcher_outcome(outcome);
        if !self
            .absorb_recorded_activity(root)
            .expect("failed to apply watcher outcome")
        {
            return true;
        }
        // A root with no watcher never reaches the settle poll, so its
        // triggers run now.
        if !root.has_backend() {
            if let Err(err) = self.triggers.execute_pending(
                root.canonical_path(),
                self.sockname.as_deref(),
                root.query_target(),
            ) {
                crate::logging::write_log(
                    crate::logging::LogLevel::Err,
                    &format!(
                        "trigger execution failed for {}: {err}",
                        root.canonical_path().display()
                    ),
                );
            }
        }
        self.queue_live_subscription_updates_for_root(root);
        true
    }

    /// Removes subscriptions of `session` on roots that are no longer watched.
    pub(super) fn drop_inactive_subscriptions(&mut self, session: SessionId) {
        let inactive: Vec<_> = self
            .sessions
            .get(session)
            .into_iter()
            .flat_map(|session| session.subscriptions().roots())
            .filter(|root| self.roots.resolve_existing(root).ok().flatten().is_none())
            .map(Path::to_path_buf)
            .collect();
        for root in inactive {
            self.sessions
                .session(session)
                .subscriptions_mut()
                .remove_root(&root);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn poll_runtime_activity_runs_age_out_on_configured_cadence() {
        let (_dir, root) = test_support::temp_root();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
        )
        .unwrap();
        let deleted = root.join("deleted.txt");
        std::fs::write(&deleted, b"gone soon").unwrap();

        let mut state = crate::protocol::ProtocolState::default();
        let watch = state.handle_request(&[json!("watch-project"), json!(root)]);
        assert_eq!(watch.len(), 1);

        let root_resolution = state.roots().resolve_existing(&root).unwrap().unwrap();
        let view = root_resolution.root.view();

        state.handle_request(&[
            json!("query"),
            json!(root),
            json!({"since": "n:stale", "fields": ["name"]}),
        ]);
        let stale_tick = view.named_cursors()["n:stale"];

        std::fs::remove_file(&deleted).unwrap();
        state.apply_watcher_outcome(
            &root,
            crate::watcher::WatcherOutcome::ApplyEvents(vec![crate::watcher::FileChange {
                path: deleted,
                kind: crate::watcher::FileChangeKind::Delete,
            }]),
        );

        assert!(
            view.snapshot_files()
                .iter()
                .any(|record| record.path == std::path::Path::new("deleted.txt") && !record.exists)
        );
        assert_eq!(view.named_cursors().get("n:stale"), Some(&stale_tick));

        test_support::wait_until("the delete record to age out", || {
            let errors = state.poll_runtime_activity();
            assert!(errors.is_empty(), "poll errors: {errors:?}");
            !view
                .snapshot_files()
                .iter()
                .any(|record| record.path == std::path::Path::new("deleted.txt"))
        });
        assert_eq!(view.named_cursors().get("n:stale"), None);
    }
}
