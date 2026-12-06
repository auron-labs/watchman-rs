//! `subscribe`, `unsubscribe` and `flush-subscriptions`, and the delivery of
//! live results to subscribed sessions.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::query::{inject_relative_root, run_scm_query};
use super::request::{Request, bounded_sync_timeout};
use super::{CommandError, CommandResult, ProtocolState, reply};
use crate::logging::{self, LogLevel};
use crate::query::execute_query;
use crate::root::WatchedRoot;
use crate::scm::{query_requests_scm, scm_initial_since};
use crate::subscription::{SubscriptionEntry, SubscriptionPolicies, string_set};
use crate::wire_value::{as_byte_string, path_value};

fn not_unique_message(name: &str) -> String {
    format!("subscription name '{name}' is not unique")
}

/// What a subscription's query found.
struct Delivery {
    clock: Value,
    files: Vec<Value>,
    is_fresh_instance: bool,
}

impl Delivery {
    fn has_files(&self) -> bool {
        !self.files.is_empty()
    }
}

/// Runs `entry`'s query from where it last reported.
fn evaluate(
    root: &WatchedRoot,
    entry: &SubscriptionEntry,
    daemon_socket: Option<&OsStr>,
) -> Result<Delivery, CommandError> {
    let query = entry.resumed_query();
    if !query_requests_scm(&query) {
        let result = execute_query(root.query_target(), &query, None)?;
        return Ok(Delivery {
            clock: json!(result.clock),
            files: result.files,
            is_fresh_instance: result.is_fresh_instance,
        });
    }
    let run = run_scm_query(root, &query, daemon_socket, true)?;
    Ok(Delivery {
        clock: run.clock,
        files: name_objects(run.result.files),
        is_fresh_instance: run.result.is_fresh_instance,
    })
}

/// Wraps bare names, which a query selecting only `name` renders as strings,
/// in the `{"name": ...}` objects a source control delivery lists.
fn name_objects(files: Vec<Value>) -> Vec<Value> {
    files
        .into_iter()
        .map(|file| {
            if file.is_string() || as_byte_string(&file).is_some() {
                json!({"name": file})
            } else {
                file
            }
        })
        .collect()
}

/// What a new subscription reports first.
struct Initial {
    clock: Value,
    unilateral_since: Option<Value>,
    saved_state_info: Option<Value>,
    delivery: Delivery,
}

fn initial(
    root: &WatchedRoot,
    query: &Value,
    daemon_socket: Option<&OsStr>,
) -> Result<Initial, CommandError> {
    if !query_requests_scm(query) {
        let result = execute_query(root.query_target(), query, None)?;
        // The query's own snapshot clock: cookie syncs apply watcher events
        // outside the protocol lock, so the view's current clock may already
        // include changes this result does not.
        let clock = json!(result.clock);
        return Ok(Initial {
            clock: clock.clone(),
            unilateral_since: None,
            saved_state_info: None,
            delivery: Delivery {
                clock,
                files: result.files,
                is_fresh_instance: result.is_fresh_instance,
            },
        });
    }
    let run = run_scm_query(root, query, daemon_socket, false)?;
    Ok(Initial {
        unilateral_since: Some(scm_initial_since(&run.clock)),
        delivery: Delivery {
            clock: run.clock.clone(),
            files: run.result.files,
            is_fresh_instance: run.result.is_fresh_instance,
        },
        clock: run.clock,
        saved_state_info: run.saved_state_info,
    })
}

pub(super) fn subscribe(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let [_, _, name, query] = request.args else {
        return Err("wrong number of arguments for subscribe".into());
    };
    let resolution = state.require_root(request)?;
    let root = &resolution.root;
    let name = name
        .as_str()
        .ok_or("expected 2nd parameter to be subscription name")?;
    let query = inject_relative_root(query, resolution.relative_path.as_deref());
    let policies = SubscriptionPolicies::from_query(&query).map_err(CommandError::QueryParse)?;
    let initial = initial(root, &query, state.sockname.as_deref())?;

    // Upstream subscribe.cpp checks duplicate names in the client-local
    // subscription map before root association, so uniqueness is scoped to a
    // single client session (across all watched roots), not per root and not
    // daemon-wide.
    let session = state.sessions.session(request.session);
    let duplicate_warning = if session.subscriptions().contains(name) {
        // A warning still accepts the new query and replays its since range.
        // Django uses this to refresh watches after requests.
        Some(duplicate_name_warning(root, name)?)
    } else {
        None
    };
    session.subscriptions_mut().insert(
        name,
        root.canonical_path().to_path_buf(),
        query,
        initial.clock.clone(),
        policies,
    );

    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
        "subscribe": name,
        "clock": initial.clock,
        "asserted-states": root.asserted_states().into_iter().collect::<Vec<_>>(),
    });
    if let Some(saved_state_info) = &initial.saved_state_info {
        response["saved-state-info"] = saved_state_info.clone();
    }
    if let Some(warning) = duplicate_warning {
        response["warning"] = json!(warning);
    }
    Ok(vec![
        response,
        unilateral_response(
            name,
            root.canonical_path(),
            &initial.delivery,
            initial.unilateral_since,
            initial.saved_state_info,
        ),
    ])
}

/// The warning for re-subscribing under a name the session already uses, or
/// the error when the root's config enforces unique names.
fn duplicate_name_warning(root: &WatchedRoot, name: &str) -> Result<String, CommandError> {
    match root.enforce_unique_subscription_names() {
        Ok(true) => Err(not_unique_message(name).into()),
        Ok(false) => Ok(not_unique_message(name)),
        Err(err) => Err(format!("failed to load config: {err}").into()),
    }
}

pub(super) fn unsubscribe(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let name = request.str_arg(2, "expected 2nd parameter to be subscription name")?;
    let deleted = state
        .sessions
        .session(request.session)
        .subscriptions_mut()
        .remove(name);
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "unsubscribe": name,
        "deleted": deleted,
    }))
}

pub(super) fn flush_subscriptions(
    state: &mut ProtocolState,
    request: &Request<'_>,
) -> CommandResult {
    if request.args.len() != 3 {
        return Err("wrong number of arguments to 'flush-subscriptions'".into());
    }
    let resolution = state.require_root(request)?;
    let root = &resolution.root;
    let options = &request.args[2];
    let not_an_integer = || CommandError::from("'sync_timeout' must be an integer");
    let sync_timeout = options
        .get("sync_timeout")
        .and_then(|timeout| bounded_sync_timeout(timeout, request.name))
        .ok_or_else(not_an_integer)??;
    let selected = options
        .get("subscriptions")
        .map(selected_subscriptions)
        .transpose()?;

    let session = state.sessions.session(request.session);
    for name in selected.iter().flatten() {
        let Some(entry) = session.subscriptions().get(name) else {
            return Err(format!("this client does not have a subscription named '{name}'").into());
        };
        if entry.root() != root.canonical_path() {
            return Err(format!(
                "subscription '{name}' is on root '{}' different from command root '{}'",
                entry.root().display(),
                root.canonical_path().display(),
            )
            .into());
        }
    }
    if sync_timeout > 0 {
        state.request_root_sync(root, Duration::from_millis(sync_timeout))?;
    }

    let session = state.sessions.session(request.session);
    let names: Vec<String> = session
        .subscriptions()
        .on_root(root.canonical_path())
        .filter(|(name, _)| {
            selected
                .as_ref()
                .is_none_or(|selected| selected.contains(*name))
        })
        .map(|(name, _)| name.clone())
        .collect();

    let (mut synced, mut no_sync_needed, mut dropped) = (Vec::new(), Vec::new(), Vec::new());
    let mut envelopes = Vec::new();
    for name in names {
        let Some(entry) = session.subscriptions().get(&name) else {
            continue;
        };
        if entry.is_dropped() {
            dropped.push(name);
            continue;
        }
        let delivery = match evaluate(root, entry, state.sockname.as_deref()) {
            Ok(delivery) => delivery,
            Err(err) => {
                logging::write_log(
                    LogLevel::Err,
                    &format!(
                        "subscription '{name}' on {} was not flushed: {err}",
                        root.canonical_path().display()
                    ),
                );
                no_sync_needed.push(name);
                continue;
            }
        };
        let since = entry.since().clone();
        if let Some(entry) = session.subscriptions_mut().get_mut(&name) {
            entry.advance_since(delivery.clock.clone());
            entry.set_deferred(false);
        }
        if delivery.has_files() || delivery.is_fresh_instance {
            envelopes.push(unilateral_response(
                &name,
                root.canonical_path(),
                &delivery,
                Some(since),
                None,
            ));
            synced.push(name);
        } else {
            no_sync_needed.push(name);
        }
    }

    envelopes.push(json!({
        "version": crate::PROTOCOL_VERSION,
        "clock": root.view().current_clock_string(),
        "synced": synced,
        "no_sync_needed": no_sync_needed,
        "dropped": dropped,
    }));
    Ok(envelopes)
}

fn selected_subscriptions(raw: &Value) -> Result<BTreeSet<String>, CommandError> {
    let entries = raw
        .as_array()
        .ok_or("the subscriptions option passed to 'flush-subscriptions' must be an array")?;
    Ok(string_set(entries)
        .ok_or("the subscriptions option passed to 'flush-subscriptions' must contain strings")?)
}

fn unilateral_response(
    name: &str,
    root: &Path,
    delivery: &Delivery,
    since: Option<Value>,
    saved_state_info: Option<Value>,
) -> Value {
    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
        "subscription": name,
        "root": path_value(root),
        "unilateral": true,
        "is_fresh_instance": delivery.is_fresh_instance,
        "clock": delivery.clock,
    });
    if !delivery.files.is_empty() {
        response["files"] = json!(delivery.files);
    }
    if let Some(since) = since {
        response["since"] = since;
    }
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

/// Lock files a running Mercurial or Git operation holds; subscriptions with
/// `defer_vcs` wait while one exists.
const VCS_LOCK_FILES: [&str; 2] = [".hg/wlock", ".git/index.lock"];

fn vcs_lock_exists(root: &Path) -> bool {
    VCS_LOCK_FILES.iter().any(|lock| root.join(lock).exists())
}

impl ProtocolState {
    /// Sends every session's subscriptions on `root` what changed since they
    /// last heard, if the root's watcher reported anything.
    pub(super) fn queue_live_subscription_updates_for_root(&mut self, root: &WatchedRoot) {
        let root_path = root.canonical_path();
        if !self.pending_subscription_roots.remove(root_path) {
            return;
        }
        let vcs_locked = vcs_lock_exists(root_path);
        let warning = root.warning();

        for (_, session) in self.sessions.iter_mut() {
            let mut envelopes = Vec::new();
            for name in session.subscriptions().names_on_root(root_path) {
                let Some(entry) = session.subscriptions().get(&name) else {
                    continue;
                };
                if entry.is_held_back() {
                    continue;
                }
                if entry.defers_vcs() && vcs_locked {
                    if let Some(entry) = session.subscriptions_mut().get_mut(&name) {
                        entry.set_deferred(true);
                    }
                    continue;
                }

                let delivery = match evaluate(root, entry, self.sockname.as_deref()) {
                    Ok(delivery) => delivery,
                    Err(err) => {
                        logging::write_log(
                            LogLevel::Err,
                            &format!(
                                "subscription '{name}' on {} was not delivered: {err}",
                                root_path.display()
                            ),
                        );
                        continue;
                    }
                };
                let since = entry.since().clone();
                if let Some(entry) = session.subscriptions_mut().get_mut(&name) {
                    entry.advance_since(delivery.clock.clone());
                }
                if delivery.has_files() || delivery.is_fresh_instance || warning.is_some() {
                    let mut response =
                        unilateral_response(&name, root_path, &delivery, Some(since), None);
                    if let Some(warning) = &warning {
                        response["warning"] = json!(warning);
                    }
                    envelopes.push(response);
                }
            }
            if !envelopes.is_empty() {
                session.deliver(envelopes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::protocol::fixtures::state_with_silent_watched_root;
    use crate::subscription::SessionHandle;
    use crate::watcher::{FileChange, FileChangeKind, WatcherOutcome};

    #[test]
    fn flush_validates_selection_before_syncing() {
        let (mut state, root_dir) = state_with_silent_watched_root("flush-selection-order");
        let root = root_dir.path().to_path_buf();

        let response = state.handle_request(&[
            json!("flush-subscriptions"),
            json!(root),
            json!({"sync_timeout": 1200, "subscriptions": ["missing"]}),
        ]);

        let error = response[0]["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("does not have a subscription named 'missing'"),
            "unexpected response: {response:?}"
        );
    }

    #[test]
    fn ordinary_watcher_changes_queue_live_subscription_updates() {
        let root_dir = tempfile::tempdir().unwrap();
        std::fs::write(root_dir.path().join(".watchmanconfig"), "{}\n").unwrap();
        // Watch registration canonicalizes the root, so the fixture must emit
        // watcher events under the same canonical path on platforms where the
        // temp dir is a symlink.
        let root = std::fs::canonicalize(root_dir.path()).unwrap();

        let mut state = crate::protocol::ProtocolState::default();
        let session = SessionHandle::new();
        let _ = state.handle_request_for_session(&session, &[json!("watch-project"), json!(root)]);
        let _ = state.handle_request_for_session(
            &session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
        );
        std::fs::write(root.join("changed.txt"), b"changed").unwrap();
        state.apply_watcher_outcome(
            &root,
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: root.join("changed.txt"),
                kind: FileChangeKind::Create,
            }]),
        );
        state.poll_runtime_activity();

        let queued = state.take_unilateral(&session).unwrap();
        // The real native watcher can report the write as well as this
        // explicit outcome. Duplicates are safe; missing the change is not.
        assert!(queued.iter().any(|envelope| {
            envelope["subscription"] == json!("sub") && envelope["files"] == json!(["changed.txt"])
        }));
    }

    #[test]
    fn unsubscribe_names_the_subscription_and_reports_whether_it_existed() {
        let (mut state, root_dir) = state_with_silent_watched_root("unsubscribe");
        let root = root_dir.path().to_path_buf();
        let subscribe = state.handle_request(&[
            json!("subscribe"),
            json!(root),
            json!("sub"),
            json!({"fields": ["name"]}),
        ]);
        assert_eq!(subscribe[0]["subscribe"], json!("sub"));

        let removed = state.handle_request(&[json!("unsubscribe"), json!(root), json!("sub")]);
        assert_eq!(removed[0]["deleted"], json!(true));
        let again = state.handle_request(&[json!("unsubscribe"), json!(root), json!("sub")]);
        assert_eq!(again[0]["deleted"], json!(false));

        let unnamed = state.handle_request(&[json!("unsubscribe"), json!(root)]);
        assert_eq!(
            unnamed[0]["error"],
            json!("expected 2nd parameter to be subscription name")
        );
    }
}
