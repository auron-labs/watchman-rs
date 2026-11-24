/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Client sessions: the subscriptions, asserted states and pending unilateral
//! output each connected client owns.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::SubscriptionRegistry;

/// How many unilateral envelopes a session may leave unread before it is
/// disconnected.
const MAX_PENDING_UNILATERAL: usize = 256;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SessionId(u64);

/// A client's session as the connection that serves it holds it. It exists
/// before the daemon-wide lock is ever taken, so a connection can report on
/// itself while that lock is stuck.
#[derive(Clone, Debug)]
pub struct SessionHandle {
    id: SessionId,
    status: Arc<SessionStatus>,
}

impl SessionHandle {
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            id: SessionId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            status: Arc::default(),
        }
    }

    pub(crate) fn id(&self) -> SessionId {
        self.id
    }

    pub(crate) fn status(&self) -> &SessionStatus {
        &self.status
    }
}

impl Default for SessionHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// A session that fell more than [`MAX_PENDING_UNILATERAL`] envelopes behind.
#[derive(Debug)]
pub struct OutputLimitExceeded;

/// What `debug-status` reports about a session. It is readable without the
/// daemon-wide lock, so it is kept apart from the session itself.
#[derive(Debug)]
pub(crate) struct SessionStatus {
    privileged: AtomicBool,
    subscriptions: AtomicUsize,
}

impl Default for SessionStatus {
    /// A new session is its connection's owner until it drops privileges.
    fn default() -> Self {
        Self {
            privileged: AtomicBool::new(true),
            subscriptions: AtomicUsize::new(0),
        }
    }
}

impl SessionStatus {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "state": "idle",
            "owner": self.privileged.load(Ordering::Relaxed),
            "subscriptions": self.subscriptions.load(Ordering::Relaxed),
        })
    }
}

#[derive(Debug)]
pub(crate) struct Session {
    owner: bool,
    subscriptions: SubscriptionRegistry,
    asserted_states: BTreeMap<PathBuf, BTreeSet<String>>,
    unilateral: Vec<Value>,
    overflowed: bool,
    status: Arc<SessionStatus>,
}

impl Session {
    fn new(status: Arc<SessionStatus>) -> Self {
        let session = Self {
            owner: true,
            subscriptions: SubscriptionRegistry::new(),
            asserted_states: BTreeMap::new(),
            unilateral: Vec::new(),
            overflowed: false,
            status,
        };
        session.publish_status();
        session
    }

    pub(crate) fn is_owner(&self) -> bool {
        self.owner
    }

    pub(crate) fn drop_privileges(&mut self) {
        self.owner = false;
        self.publish_status();
    }

    pub(crate) fn subscriptions(&self) -> &SubscriptionRegistry {
        &self.subscriptions
    }

    pub(crate) fn subscriptions_mut(&mut self) -> &mut SubscriptionRegistry {
        &mut self.subscriptions
    }

    pub(crate) fn status(&self) -> &SessionStatus {
        &self.status
    }

    pub(crate) fn pending_unilateral(&self) -> usize {
        self.unilateral.len()
    }

    /// Makes the lock-free status reflect the session's current state.
    pub(crate) fn publish_status(&self) {
        self.status.privileged.store(self.owner, Ordering::Relaxed);
        self.status
            .subscriptions
            .store(self.subscriptions.len(), Ordering::Relaxed);
    }

    pub(crate) fn owns_asserted_state(&self, root: &Path, name: &str) -> bool {
        self.asserted_states
            .get(root)
            .is_some_and(|states| states.contains(name))
    }

    pub(crate) fn remember_asserted_state(&mut self, root: &Path, name: &str) {
        self.asserted_states
            .entry(root.to_path_buf())
            .or_default()
            .insert(name.to_string());
    }

    pub(crate) fn forget_asserted_state(&mut self, root: &Path, name: &str) {
        if let Some(states) = self.asserted_states.get_mut(root) {
            states.remove(name);
            if states.is_empty() {
                self.asserted_states.remove(root);
            }
        }
    }

    /// Queues unilateral output. A session that falls too far behind loses
    /// its subscriptions and is reported by [`Sessions::take_unilateral`].
    pub(crate) fn deliver(&mut self, envelopes: impl IntoIterator<Item = Value>) {
        if self.overflowed {
            return;
        }
        let room = MAX_PENDING_UNILATERAL - self.unilateral.len();
        self.unilateral.extend(envelopes.into_iter().take(room + 1));
        if self.unilateral.len() > MAX_PENDING_UNILATERAL {
            self.overflowed = true;
            self.unilateral.clear();
            self.subscriptions.clear();
            self.publish_status();
        }
    }
}

/// Every open session, by id.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    open: BTreeMap<SessionId, Session>,
}

impl Sessions {
    /// The session `handle` names, which the first request opens.
    pub(crate) fn ensure(&mut self, handle: &SessionHandle) -> &mut Session {
        self.open
            .entry(handle.id)
            .or_insert_with(|| Session::new(Arc::clone(&handle.status)))
    }

    /// Closes `id`, returning the states it still had asserted.
    pub(crate) fn close(&mut self, id: SessionId) -> BTreeMap<PathBuf, BTreeSet<String>> {
        self.open
            .remove(&id)
            .map_or_default(|session| session.asserted_states)
    }

    pub(crate) fn get(&self, id: SessionId) -> Option<&Session> {
        self.open.get(&id)
    }

    pub(crate) fn get_mut(&mut self, id: SessionId) -> Option<&mut Session> {
        self.open.get_mut(&id)
    }

    /// The session `id`, which every request has opened by the time a command
    /// runs.
    pub(crate) fn session(&mut self, id: SessionId) -> &mut Session {
        self.open
            .entry(id)
            .or_insert_with(|| Session::new(Arc::default()))
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (SessionId, &mut Session)> {
        self.open.iter_mut().map(|(id, session)| (*id, session))
    }

    pub(crate) fn has_subscribers_for_root(&self, root: &Path) -> bool {
        self.open
            .values()
            .any(|session| session.subscriptions.watches_root(root))
    }

    /// Takes the unilateral output waiting for `id`.
    pub(crate) fn take_unilateral(
        &mut self,
        id: SessionId,
    ) -> Result<Vec<Value>, OutputLimitExceeded> {
        let Some(session) = self.get_mut(id) else {
            return Ok(Vec::new());
        };
        if session.overflowed {
            return Err(OutputLimitExceeded);
        }
        Ok(std::mem::take(&mut session.unilateral))
    }

    /// Cancels every subscription on `root`, telling their owners.
    pub(crate) fn cancel_root(&mut self, root: &Path) {
        for session in self.open.values_mut() {
            let canceled = session.subscriptions.remove_root(root);
            if canceled.is_empty() {
                continue;
            }
            session.deliver(canceled.into_iter().map(|name| {
                json!({
                    "version": crate::PROTOCOL_VERSION,
                    "subscription": name,
                    "unilateral": true,
                    "canceled": true,
                })
            }));
            session.publish_status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_limit_matches_the_compatibility_profile() {
        let profile: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/compatibility-profile.json"))
                .unwrap();
        assert_eq!(
            profile["relevant_defaults"]["pending_unilateral_events"],
            MAX_PENDING_UNILATERAL
        );
    }

    #[test]
    fn a_new_session_reports_itself_as_the_idle_owner() {
        let status = SessionHandle::new().status().to_json();
        assert_eq!(status["owner"], json!(true));
        assert_eq!(status["state"], json!("idle"));
    }

    fn open(sessions: &mut Sessions) -> SessionId {
        let handle = SessionHandle::new();
        sessions.ensure(&handle);
        handle.id()
    }

    fn deliver(sessions: &mut Sessions, id: SessionId, envelopes: impl IntoIterator<Item = Value>) {
        if let Some(session) = sessions.get_mut(id) {
            session.deliver(envelopes);
        }
    }

    #[test]
    fn a_session_that_overflows_is_dropped_without_affecting_others() {
        let mut sessions = Sessions::default();
        let slow = open(&mut sessions);
        let healthy = open(&mut sessions);

        deliver(
            &mut sessions,
            slow,
            (0..MAX_PENDING_UNILATERAL).map(|index| json!({"index": index})),
        );
        deliver(&mut sessions, healthy, [json!({"index": 1})]);
        deliver(&mut sessions, slow, [json!({"index": 256})]);

        assert!(sessions.take_unilateral(slow).is_err());
        deliver(&mut sessions, healthy, [json!({"index": 2})]);
        assert_eq!(sessions.take_unilateral(healthy).unwrap().len(), 2);
    }

    #[test]
    fn a_session_filling_its_queue_exactly_is_not_dropped() {
        let mut sessions = Sessions::default();
        let id = open(&mut sessions);

        deliver(
            &mut sessions,
            id,
            (0..MAX_PENDING_UNILATERAL).map(|index| json!({"index": index})),
        );

        assert_eq!(
            sessions.take_unilateral(id).unwrap().len(),
            MAX_PENDING_UNILATERAL
        );
    }
}
