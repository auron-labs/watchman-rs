/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;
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
    pub root: PathBuf,
    pub query: Value,
    pub since_clock: String,
    pub since: Value,
    pub deferred: bool,
    pub dropped: bool,
    pub debug_paused: bool,
    pub defer: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub defer_vcs: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SubscriptionPolicies {
    pub defer: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub defer_vcs: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SubscriptionRegistry {
    pub subscriptions: BTreeMap<String, SubscriptionEntry>,
}

impl SubscriptionRegistry {
    pub fn register(
        &mut self,
        name: &str,
        root: PathBuf,
        query: Value,
        since: Value,
        policies: SubscriptionPolicies,
    ) -> Result<(), String> {
        if self.subscriptions.contains_key(name) {
            return Err(format!("subscription name '{}' is not unique", name));
        }
        let since_clock = since
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| since.to_string());
        self.subscriptions.insert(
            name.to_string(),
            SubscriptionEntry {
                root,
                query,
                since_clock,
                since,
                deferred: false,
                dropped: false,
                debug_paused: false,
                defer: policies.defer,
                drop: policies.drop,
                defer_vcs: policies.defer_vcs,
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
                    sub.since = json!(current_clock);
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

    pub fn set_since_clock(&mut self, name: &str, clock: &str) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            sub.since_clock = clock.to_string();
            sub.since = json!(clock);
        }
    }

    pub fn set_since_value(&mut self, name: &str, since: Value) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            sub.since_clock = since
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| since.to_string());
            sub.since = since;
        }
    }

    pub fn recompute_policies_for_root(
        &mut self,
        root: &Path,
        asserted_states: &BTreeSet<String>,
        current_clock: &str,
    ) {
        for sub in self
            .subscriptions
            .values_mut()
            .filter(|entry| entry.root.as_path() == root)
        {
            let should_drop = sub.drop.iter().any(|state| asserted_states.contains(state));
            let should_defer = !should_drop
                && sub
                    .defer
                    .iter()
                    .any(|state| asserted_states.contains(state));

            if should_drop {
                if !sub.dropped {
                    sub.since_clock = current_clock.to_string();
                    sub.since = json!(current_clock);
                }
                sub.dropped = true;
                sub.deferred = false;
                continue;
            }

            if sub.dropped {
                sub.since_clock = current_clock.to_string();
                sub.since = json!(current_clock);
            }

            sub.dropped = false;
            sub.deferred = should_defer;
        }
    }

    pub fn flush_summary(
        &mut self,
        root: &Path,
        selected: Option<&BTreeSet<String>>,
    ) -> serde_json::Value {
        let mut synced = Vec::new();
        let mut no_sync_needed = Vec::new();
        let dropped: Vec<String> = self
            .subscriptions
            .iter_mut()
            .filter_map(|(name, sub)| {
                if sub.root.as_path() != root {
                    return None;
                }
                if let Some(names) = selected {
                    if !names.contains(name) {
                        return None;
                    }
                }
                let was_dropped = sub.dropped;
                if !was_dropped && sub.deferred {
                    synced.push(name.clone());
                } else if !was_dropped {
                    no_sync_needed.push(name.clone());
                }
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

    pub fn debug_subscriptions_for_root(&self, root: &Path) -> serde_json::Value {
        serde_json::Value::Array(
            self.subscriptions
                .iter()
                .filter(|(_, entry)| entry.root.as_path() == root)
                .map(|(name, entry)| {
                    json!({
                        "name": name,
                        "root": crate::protocol_value::path_value(&entry.root),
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
