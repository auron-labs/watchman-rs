/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubscriptionAction {
    NoSyncNeeded,
    Execute,
    Defer,
    Drop,
}

#[derive(Clone, Debug)]
pub struct SubscriptionEntry {
    pub root: String,
    pub since_clock: String,
    pub deferred: bool,
    pub dropped: bool,
    pub debug_paused: bool,
    pub defer: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub defer_vcs: bool,
}

#[derive(Debug, Default)]
pub struct SubscriptionRegistry {
    pub subscriptions: BTreeMap<String, SubscriptionEntry>,
}

impl SubscriptionRegistry {
    pub fn register(
        &mut self,
        name: &str,
        root: String,
        clock: String,
        defer: BTreeSet<String>,
        drop: BTreeSet<String>,
        defer_vcs: bool,
    ) -> Result<(), String> {
        if self.subscriptions.contains_key(name) {
            return Err(format!("subscription name '{}' is not unique", name));
        }
        self.subscriptions.insert(
            name.to_string(),
            SubscriptionEntry {
                root,
                since_clock: clock,
                deferred: false,
                dropped: false,
                debug_paused: false,
                defer,
                drop,
                defer_vcs,
            },
        );
        Ok(())
    }

    pub fn unsubscribe(&mut self, name: &str) {
        self.subscriptions.remove(name);
    }

    pub fn apply_action(&mut self, name: &str, action: SubscriptionAction, current_clock: &str) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            match action {
                SubscriptionAction::Drop => {
                    sub.since_clock = current_clock.to_string();
                    sub.dropped = true;
                }
                SubscriptionAction::Defer => {
                    sub.deferred = true;
                }
                SubscriptionAction::Execute | SubscriptionAction::NoSyncNeeded => {
                    sub.deferred = false;
                }
            }
        }
    }

    pub fn apply_policy(
        &mut self,
        name: &str,
        asserted_states: &BTreeSet<String>,
        current_clock: &str,
    ) {
        let Some(sub) = self.subscriptions.get_mut(name) else {
            return;
        };
        if sub.drop.iter().any(|state| asserted_states.contains(state)) {
            sub.since_clock = current_clock.to_string();
            sub.dropped = true;
            sub.deferred = false;
            return;
        }
        if sub
            .defer
            .iter()
            .any(|state| asserted_states.contains(state))
            || sub.defer_vcs
        {
            sub.deferred = true;
            return;
        }
        sub.deferred = false;
    }

    pub fn flush_summary(
        &mut self,
        root: &str,
        selected: Option<&BTreeSet<String>>,
    ) -> serde_json::Value {
        let mut synced = Vec::new();
        let mut no_sync_needed = Vec::new();
        let dropped: Vec<String> = self
            .subscriptions
            .iter_mut()
            .filter_map(|(name, sub)| {
                if sub.root != root {
                    return None;
                }
                if let Some(names) = selected {
                    if !names.contains(name) {
                        return None;
                    }
                }
                let was_dropped = sub.dropped;
                if !was_dropped {
                    if sub.deferred {
                        synced.push(name.clone());
                    } else {
                        no_sync_needed.push(name.clone());
                    }
                }
                sub.deferred = false;
                sub.dropped = false;
                was_dropped.then(|| name.clone())
            })
            .collect();
        json!({"synced": synced, "no_sync_needed": no_sync_needed, "dropped": dropped})
    }

    pub fn debug_set_paused(
        &mut self,
        paused: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        for (name, value) in paused {
            if !self.subscriptions.contains_key(name) {
                return Err(format!(
                    "this client does not have a subscription named '{}'",
                    name
                ));
            }
            if !value.is_boolean() {
                return Err(format!(
                    "new value for subscription '{}' not a boolean",
                    name
                ));
            }
        }

        let mut states = serde_json::Map::new();
        for (name, value) in paused {
            let entry = self
                .subscriptions
                .get_mut(name)
                .expect("subscription checked above");
            let old = entry.debug_paused;
            let new = value.as_bool().expect("boolean checked above");
            entry.debug_paused = new;
            states.insert(name.clone(), json!({"old": old, "new": new}));
        }
        Ok(serde_json::Value::Object(states))
    }

    pub fn debug_subscriptions_for_root(&self, root: &str) -> serde_json::Value {
        serde_json::Value::Array(
            self.subscriptions
                .iter()
                .filter(|(_, entry)| entry.root == root)
                .map(|(name, entry)| {
                    json!({
                        "name": name,
                        "root": entry.root,
                        "since_clock": entry.since_clock,
                        "deferred": entry.deferred,
                        "dropped": entry.dropped,
                        "debug_paused": entry.debug_paused,
                        "last_responses": [],
                    })
                })
                .collect(),
        )
    }
}
