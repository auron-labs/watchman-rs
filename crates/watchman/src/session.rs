/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::Value;

use crate::subscription::SubscriptionRegistry;

pub(crate) const MAX_PENDING_UNILATERAL: usize = 256;

#[derive(Debug)]
pub struct ClientSession {
    seen_subscriptions: HashSet<String>,
    subscriptions: SubscriptionRegistry,
    asserted_states: BTreeMap<String, BTreeSet<String>>,
    unilateral_queue: Vec<Value>,
    client_is_owner: bool,
}

impl Default for ClientSession {
    fn default() -> Self {
        Self {
            seen_subscriptions: HashSet::new(),
            subscriptions: SubscriptionRegistry::default(),
            asserted_states: BTreeMap::new(),
            unilateral_queue: Vec::new(),
            client_is_owner: true,
        }
    }
}

impl ClientSession {
    pub fn has_seen_subscription(&self, name: &str) -> bool {
        self.seen_subscriptions.contains(name)
    }

    pub fn remember_subscription(&mut self, name: &str) {
        self.seen_subscriptions.insert(name.to_string());
    }

    pub fn forget_subscription(&mut self, name: &str) {
        self.seen_subscriptions.remove(name);
    }

    pub fn subscriptions(&self) -> &SubscriptionRegistry {
        &self.subscriptions
    }

    pub fn subscriptions_mut(&mut self) -> &mut SubscriptionRegistry {
        &mut self.subscriptions
    }

    pub fn replace_subscriptions(&mut self, subscriptions: SubscriptionRegistry) {
        self.seen_subscriptions
            .retain(|name| subscriptions.subscriptions.contains_key(name));
        self.subscriptions = subscriptions;
    }

    pub fn remove_subscriptions_for_root(&mut self, root: &std::path::Path) {
        let removed = self
            .subscriptions
            .subscriptions
            .iter()
            .filter(|(_, entry)| entry.root.as_path() == root)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        self.subscriptions
            .subscriptions
            .retain(|_, entry| entry.root.as_path() != root);
        for name in removed {
            self.forget_subscription(&name);
        }
    }

    pub fn asserted_states(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.asserted_states
    }

    pub fn owns_asserted_state(&self, root: &str, name: &str) -> bool {
        self.asserted_states
            .get(root)
            .is_some_and(|states| states.contains(name))
    }

    pub fn remember_asserted_state(&mut self, root: &str, name: &str) {
        self.asserted_states
            .entry(root.to_string())
            .or_default()
            .insert(name.to_string());
    }

    pub fn forget_asserted_state(&mut self, root: &str, name: &str) {
        if let Some(states) = self.asserted_states.get_mut(root) {
            states.remove(name);
            if states.is_empty() {
                self.asserted_states.remove(root);
            }
        }
    }

    pub fn queue_unilateral(&mut self, payload: Value) {
        let _ = self.try_queue_unilateral(payload);
    }

    pub(crate) fn try_queue_unilateral(&mut self, payload: Value) -> bool {
        if self.unilateral_queue.len() >= MAX_PENDING_UNILATERAL {
            return false;
        }
        self.unilateral_queue.push(payload);
        true
    }

    pub fn poll_unilateral(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.unilateral_queue)
    }

    pub fn drop_privileges(&mut self) -> bool {
        self.client_is_owner = false;
        self.client_is_owner
    }

    pub fn is_owner(&self) -> bool {
        self.client_is_owner
    }

    pub fn debug_status(&self) -> serde_json::Value {
        serde_json::json!({
            "state": "idle",
            "owner": self.client_is_owner,
            "subscriptions": self.subscriptions.subscriptions.len(),
        })
    }
}

#[derive(Debug, Default)]
pub struct SessionResponse {
    immediate: Vec<Value>,
}

impl SessionResponse {
    pub fn immediate(immediate: Vec<Value>) -> Self {
        Self { immediate }
    }

    pub fn envelopes(self) -> Vec<Value> {
        self.immediate
    }
}
