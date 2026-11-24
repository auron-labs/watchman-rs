/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Subscriptions: what each client asked to be told about, and the state
//! policies that hold notifications back.

mod session;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::query::parse_bool_param;

pub use session::{OutputLimitExceeded, SessionHandle, SessionId};
pub(crate) use session::{Session, SessionStatus, Sessions};

/// The names in `entries`, or `None` when any entry is not a string.
pub(crate) fn string_set(entries: &[Value]) -> Option<BTreeSet<String>> {
    entries
        .iter()
        .map(|entry| entry.as_str().map(ToOwned::to_owned))
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent per-subscription flags reported by the protocol"
)]
pub struct SubscriptionEntry {
    root: PathBuf,
    query: Value,
    since: Value,
    deferred: bool,
    dropped: bool,
    debug_paused: bool,
    defer: BTreeSet<String>,
    drop: BTreeSet<String>,
    defer_vcs: bool,
}

impl SubscriptionEntry {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn query(&self) -> &Value {
        &self.query
    }

    pub fn since(&self) -> &Value {
        &self.since
    }

    /// The text form of [`Self::since`].
    pub fn since_clock(&self) -> String {
        self.since
            .as_str()
            .map_or_else(|| self.since.to_string(), ToOwned::to_owned)
    }

    pub(crate) fn is_dropped(&self) -> bool {
        self.dropped
    }

    /// Whether notifications are held back, by state policy or `debug_paused`.
    pub(crate) fn is_held_back(&self) -> bool {
        self.dropped || self.deferred || self.debug_paused
    }

    pub(crate) fn defers_vcs(&self) -> bool {
        self.defer_vcs
    }

    /// Whether entering or leaving state `name` is reported to this subscription.
    pub(crate) fn tracks_state(&self, name: &str) -> bool {
        self.defer.contains(name) || self.drop.contains(name)
    }

    /// The query to run for the next notification: the subscription's query
    /// resuming from where it last reported.
    pub(crate) fn resumed_query(&self) -> Value {
        let mut query = self.query.as_object().cloned().unwrap_or_default();
        query.insert("since".to_string(), self.since.clone());
        Value::Object(query)
    }

    pub(crate) fn advance_since(&mut self, since: Value) {
        self.since = since;
    }

    pub(crate) fn set_deferred(&mut self, deferred: bool) {
        self.deferred = deferred;
    }
}

/// The state names a subscription defers or drops on, and whether it waits
/// out a source control lock.
#[derive(Clone, Debug)]
pub(crate) struct SubscriptionPolicies {
    defer: BTreeSet<String>,
    drop: BTreeSet<String>,
    defer_vcs: bool,
}

impl SubscriptionPolicies {
    pub(crate) fn from_query(query: &Value) -> Result<Self, String> {
        let query = query
            .as_object()
            .ok_or_else(|| "query must be an object".to_string())?;
        let state_names = |name: &str| -> Result<BTreeSet<String>, String> {
            let Some(value) = query.get(name) else {
                return Ok(BTreeSet::new());
            };
            value
                .as_array()
                .and_then(|entries| string_set(entries))
                .ok_or_else(|| format!("{name} field must be an array of strings"))
        };
        Ok(Self {
            defer: state_names("defer")?,
            drop: state_names("drop")?,
            defer_vcs: parse_bool_param(query.get("defer_vcs"), "defer_vcs")?.unwrap_or(true),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct SubscriptionRegistry {
    subscriptions: BTreeMap<String, SubscriptionEntry>,
}

impl SubscriptionRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            subscriptions: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.subscriptions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.subscriptions.is_empty()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.subscriptions.contains_key(name)
    }

    pub fn get(&self, name: &str) -> Option<&SubscriptionEntry> {
        self.subscriptions.get(name)
    }

    /// Registers `name`, replacing any subscription already using it.
    pub(crate) fn insert(
        &mut self,
        name: &str,
        root: PathBuf,
        query: Value,
        since: Value,
        policies: SubscriptionPolicies,
    ) {
        self.subscriptions.insert(
            name.to_string(),
            SubscriptionEntry {
                root,
                query,
                since,
                deferred: false,
                dropped: false,
                debug_paused: false,
                defer: policies.defer,
                drop: policies.drop,
                defer_vcs: policies.defer_vcs,
            },
        );
    }

    pub(crate) fn remove(&mut self, name: &str) -> bool {
        self.subscriptions.remove(name).is_some()
    }

    /// Removes every subscription on `root`, returning their names.
    pub(crate) fn remove_root(&mut self, root: &Path) -> Vec<String> {
        let removed = self.names_on_root(root);
        self.subscriptions.retain(|_, entry| entry.root != root);
        removed
    }

    pub(crate) fn clear(&mut self) {
        self.subscriptions.clear();
    }

    pub(crate) fn roots(&self) -> BTreeSet<&Path> {
        self.subscriptions
            .values()
            .map(|entry| entry.root.as_path())
            .collect()
    }

    pub(crate) fn watches_root(&self, root: &Path) -> bool {
        self.subscriptions.values().any(|entry| entry.root == root)
    }

    pub(crate) fn names_on_root(&self, root: &Path) -> Vec<String> {
        self.on_root(root).map(|(name, _)| name.clone()).collect()
    }

    pub(crate) fn on_root<'a>(
        &'a self,
        root: &'a Path,
    ) -> impl Iterator<Item = (&'a String, &'a SubscriptionEntry)> {
        self.subscriptions
            .iter()
            .filter(move |(_, entry)| entry.root == root)
    }

    pub(crate) fn get_mut(&mut self, name: &str) -> Option<&mut SubscriptionEntry> {
        self.subscriptions.get_mut(name)
    }

    pub(crate) fn recompute_policies_for_root(
        &mut self,
        root: &Path,
        asserted_states: &BTreeSet<String>,
        current_clock: &str,
    ) {
        for sub in self
            .subscriptions
            .values_mut()
            .filter(|entry| entry.root == root)
        {
            let should_drop = sub.drop.iter().any(|state| asserted_states.contains(state));
            let should_defer = !should_drop
                && sub
                    .defer
                    .iter()
                    .any(|state| asserted_states.contains(state));

            if should_drop {
                if !sub.dropped {
                    sub.advance_since(json!(current_clock));
                }
                sub.dropped = true;
                sub.deferred = false;
                continue;
            }

            if sub.dropped {
                sub.advance_since(json!(current_clock));
            }

            sub.dropped = false;
            sub.deferred = should_defer;
        }
    }

    pub(crate) fn debug_set_paused(
        &mut self,
        paused: &serde_json::Map<String, Value>,
    ) -> Result<Value, String> {
        let mut updates = Vec::with_capacity(paused.len());
        for (name, value) in paused {
            if !self.subscriptions.contains_key(name) {
                return Err(format!(
                    "this client does not have a subscription named '{name}'"
                ));
            }
            let Some(new) = value.as_bool() else {
                return Err(format!("new value for subscription '{name}' not a boolean"));
            };
            updates.push((name, new));
        }

        let mut states = serde_json::Map::new();
        for (name, new) in updates {
            let Some(entry) = self.subscriptions.get_mut(name) else {
                continue;
            };
            let old = entry.debug_paused;
            entry.debug_paused = new;
            states.insert(name.clone(), json!({"old": old, "new": new}));
        }
        Ok(Value::Object(states))
    }

    pub(crate) fn debug_subscriptions_for_root(&self, root: &Path) -> Value {
        Value::Array(
            self.on_root(root)
                .map(|(name, entry)| {
                    json!({
                        "name": name,
                        "root": crate::wire_value::path_value(&entry.root),
                        "since_clock": entry.since_clock(),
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
