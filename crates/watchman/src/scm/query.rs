/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Resolution of a query's `since: {scm: ...}` clock: the merge base, the
//! files changed since it, and any matching local saved state.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::repo::ScmRepo;
use super::saved_state::lookup_local_saved_state;

pub(crate) fn query_requests_scm(query: &Value) -> bool {
    query.pointer("/since/scm").is_some()
}

/// Why a source control `since` could not be resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ScmError {
    /// The `since` is malformed or source control failed.
    Resolve(String),
    /// The query asked to fail rather than fall back when no saved state matches.
    NoSavedState,
}

impl std::fmt::Display for ScmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resolve(message) => f.write_str(message),
            Self::NoSavedState => f.write_str(
                "The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error",
            ),
        }
    }
}

pub(crate) struct ResolvedScmQuery {
    pub(crate) clock: Value,
    pub(crate) saved_state_info: Option<Value>,
    pub(crate) changed_files: Option<BTreeSet<PathBuf>>,
    pub(crate) since_clock_override: Option<String>,
}

impl From<String> for ScmError {
    fn from(message: String) -> Self {
        Self::Resolve(message)
    }
}

impl From<&str> for ScmError {
    fn from(message: &str) -> Self {
        Self::Resolve(message.to_string())
    }
}

pub(crate) fn resolve_scm_query(
    watched_root: &Path,
    query: &Value,
    current_clock: &str,
    daemon_socket: Option<&OsStr>,
) -> Result<ResolvedScmQuery, ScmError> {
    let query_object = query.as_object().ok_or("query must be an object")?;
    let since = query_object
        .get("since")
        .and_then(|since| since.as_object())
        .ok_or("source control clock must be an object")?;
    let scm = since
        .get("scm")
        .and_then(|scm| scm.as_object())
        .ok_or("source control clock must be an object")?;
    let prior_clock = since
        .get("clock")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let prior_mergebase = scm.get("mergebase").and_then(Value::as_str);
    let mergebase_with = scm
        .get("mergebase-with")
        .and_then(Value::as_str)
        .ok_or("key 'mergebase-with' is not present in this json object")?;
    let request_id = match query_object.get("request_id") {
        Some(Value::String(request_id)) => Some(request_id.as_str()),
        Some(_) => return Err("'request_id' must be a string".into()),
        None => None,
    };
    let repo = ScmRepo::detect(watched_root, daemon_socket)?;
    let mergebase = repo.merge_base(mergebase_with, request_id)?;
    let mut changed_files = Some(repo.changed_files(&mergebase, request_id)?);

    let mut saved_state_info = None;
    let mut saved_state_clock = None;
    if let Some(saved_state) = scm.get("saved-state").and_then(Value::as_object) {
        let lookup = lookup_local_saved_state(&repo, saved_state, &mergebase)?;
        if let Some(commit_id) = lookup.commit_id.as_deref() {
            changed_files = Some(repo.changed_files(commit_id, None)?);
        } else if query_object
            .get("fail_if_no_saved_state")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(ScmError::NoSavedState);
        } else {
            changed_files = None;
        }
        saved_state_clock = Some(lookup.clock_saved_state);
        saved_state_info = Some(lookup.info);
    }

    let since_clock_override =
        if saved_state_info.is_none() && prior_mergebase == Some(mergebase.as_str()) {
            prior_clock
        } else {
            None
        };
    if since_clock_override.is_some() {
        changed_files = None;
    }

    let mut scm_payload = serde_json::Map::new();
    scm_payload.insert("mergebase".to_string(), json!(mergebase));
    scm_payload.insert("mergebase-with".to_string(), json!(mergebase_with));
    if let Some(saved_state_clock) = saved_state_clock {
        scm_payload.insert("saved-state".to_string(), saved_state_clock);
    }

    Ok(ResolvedScmQuery {
        clock: json!({"clock": current_clock, "scm": scm_payload}),
        saved_state_info,
        changed_files,
        since_clock_override,
    })
}

/// The query the view answers for a source control `since`: it follows the
/// prior clock when there is one, and has no `since` otherwise because the
/// changed files come from source control.
pub(crate) fn scm_view_query(query: &Value, since_clock: Option<&str>) -> Value {
    let mut view_query = query.clone();
    if let Some(object) = view_query.as_object_mut() {
        match since_clock {
            Some(clock) => object.insert("since".to_string(), json!(clock)),
            None => object.remove("since"),
        };
    }
    view_query
}

pub(crate) fn scm_initial_since(clock: &Value) -> Value {
    let scm = clock
        .get("scm")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut initial_scm = serde_json::Map::new();
    if let Some(mergebase_with) = scm.get("mergebase-with") {
        initial_scm.insert("mergebase-with".to_string(), mergebase_with.clone());
    }
    initial_scm.insert("mergebase".to_string(), json!(""));
    json!({
        "clock": clock.get("clock").cloned().unwrap_or_else(|| json!("")),
        "scm": initial_scm,
    })
}
