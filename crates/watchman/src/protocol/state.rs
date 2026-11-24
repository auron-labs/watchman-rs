//! `state-enter` and `state-leave`: named states a client asserts on a root,
//! which subscriptions can ask to be held back during.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::request::{Request, check_sync_timeout_bound};
use super::{CommandError, CommandResult, ProtocolState};
use crate::root::WatchedRoot;
use crate::subscription::{Session, SessionId};
use crate::wire_value::path_value;

struct StateArgument {
    name: String,
    metadata: Option<Value>,
    sync_timeout: Option<u64>,
    /// Whether the transition is announced as asked. Upstream answers a
    /// `state-enter` whose `sync_timeout` is present but not an integer as if
    /// the state had been left, and tells no other subscriber.
    announced: bool,
}

impl StateArgument {
    fn parse(request: &[Value], command: &str) -> Result<Self, String> {
        if request.len() != 3 {
            return Err(format!(
                "invalid number of arguments, expected 3, got {}",
                request.len()
            ));
        }
        let argument = &request[2];

        if let Some(name) = argument.as_str() {
            return Ok(Self {
                name: name.to_string(),
                metadata: None,
                sync_timeout: None,
                announced: true,
            });
        }

        let name = argument
            .get("name")
            .and_then(Value::as_str)
            .ok_or("state name is required")?;
        let sync_timeout = argument.get("sync_timeout");
        let not_an_integer = sync_timeout.is_some_and(|value| !value.is_i64() && !value.is_u64());
        if sync_timeout
            .and_then(Value::as_i64)
            .is_some_and(|timeout| timeout < 0)
        {
            return Err("sync_timeout must be >= 0".to_string());
        }
        Ok(Self {
            name: name.to_string(),
            metadata: argument.get("metadata").cloned(),
            sync_timeout: sync_timeout.and_then(Value::as_u64),
            announced: !(command == "state-enter" && not_an_integer),
        })
    }

    /// The upper bound is checked once the command has validated the state,
    /// after which the wait in milliseconds (if any) remains.
    fn wait(&self, command: &str) -> Result<Option<Duration>, CommandError> {
        self.sync_timeout
            .map(|timeout| check_sync_timeout_bound(timeout, command))
            .transpose()
            .map(|timeout| timeout.filter(|ms| *ms > 0).map(Duration::from_millis))
    }
}

pub(super) fn state_enter(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    transition(state, request, true)
}

pub(super) fn state_leave(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    transition(state, request, false)
}

fn transition(state: &mut ProtocolState, request: &Request<'_>, entering: bool) -> CommandResult {
    let command = request.name;
    let resolution = state.require_root(request)?;
    let root = &resolution.root;
    let argument = StateArgument::parse(request.args, command)?;
    let root_path = root.canonical_path();

    if entering {
        if root.asserted_states().contains(&argument.name) {
            return Err(format!("state {} is already asserted", argument.name).into());
        }
    } else if !state
        .sessions
        .session(request.session)
        .owns_asserted_state(root_path, &argument.name)
    {
        return Err(format!("state {} is not asserted", argument.name).into());
    }
    let wait = argument.wait(command)?;

    root.set_asserted_state(&argument.name, entering);
    let owner = state.sessions.session(request.session);
    if entering {
        owner.remember_asserted_state(root_path, &argument.name);
    } else {
        owner.forget_asserted_state(root_path, &argument.name);
    }
    // The requester's own subscriptions hold back before the sync. Everyone
    // else's are recomputed when the transition is announced, after the sync,
    // so a `drop` subscription skips what the sync observed.
    let asserted = root.asserted_states();
    state
        .sessions
        .session(request.session)
        .subscriptions_mut()
        .recompute_policies_for_root(root_path, &asserted, &root.view().current_clock_string());
    if let Some(wait) = wait {
        state.request_root_sync(root, wait)?;
    }

    let clock = root.view().current_clock_string();
    let announced_entering = entering && argument.announced;
    let own_pdus = tracking_pdus(
        state.sessions.session(request.session),
        root_path,
        &clock,
        &argument.name,
        argument.metadata.as_ref(),
        announced_entering,
    );
    if !entering || argument.announced {
        state.announce_state_transition(
            root,
            &argument.name,
            argument.metadata.as_ref(),
            entering,
            Some(request.session),
        );
    }

    let acknowledgement = if announced_entering {
        json!({"version": crate::PROTOCOL_VERSION, "state-enter": argument.name})
    } else {
        json!({"version": crate::PROTOCOL_VERSION, "state-leave": argument.name})
    };
    let mut responses = vec![acknowledgement];
    responses.extend(own_pdus);
    Ok(responses)
}

impl ProtocolState {
    /// Re-evaluates the subscriptions on `root` of every session but `except`
    /// against the states now asserted, and tells them that `name` was
    /// entered or left. The `except` session's own response carries it.
    pub(super) fn announce_state_transition(
        &mut self,
        root: &WatchedRoot,
        name: &str,
        metadata: Option<&Value>,
        entering: bool,
        except: Option<SessionId>,
    ) {
        let clock = root.view().current_clock_string();
        let asserted = root.asserted_states();
        for (id, session) in self.sessions.iter_mut() {
            if Some(id) == except {
                continue;
            }
            session.subscriptions_mut().recompute_policies_for_root(
                root.canonical_path(),
                &asserted,
                &clock,
            );
            let pdus = tracking_pdus(
                session,
                root.canonical_path(),
                &clock,
                name,
                metadata,
                entering,
            );
            if !pdus.is_empty() {
                session.deliver(pdus);
            }
        }
    }
}

/// The unilateral PDUs telling `session`'s subscriptions on `root` that state
/// `name` was entered or left.
fn tracking_pdus(
    session: &Session,
    root: &Path,
    clock: &str,
    name: &str,
    metadata: Option<&Value>,
    entering: bool,
) -> Vec<Value> {
    session
        .subscriptions()
        .on_root(root)
        .filter(|(_, entry)| entry.tracks_state(name))
        .map(|(subscription, _)| {
            let mut pdu = json!({
                "version": crate::PROTOCOL_VERSION,
                "subscription": subscription,
                "root": path_value(root),
                "clock": clock,
                "unilateral": true,
            });
            pdu[if entering {
                "state-enter"
            } else {
                "state-leave"
            }] = json!(name);
            if let Some(metadata) = metadata {
                pdu["metadata"] = metadata.clone();
            }
            pdu
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::protocol::fixtures::state_with_silent_watched_root;
    use crate::subscription::SessionHandle;

    #[test]
    fn state_enter_already_asserted_error_precedes_synchronization() {
        let (mut state, root_dir) = state_with_silent_watched_root("state-enter-order");
        let root = root_dir.path().to_path_buf();

        let entered =
            state.handle_request(&[json!("state-enter"), json!(root), json!({"name": "busy"})]);
        assert_eq!(entered[0]["state-enter"], json!("busy"));

        let repeated = state.handle_request(&[
            json!("state-enter"),
            json!(root),
            json!({"name": "busy", "sync_timeout": 1200}),
        ]);
        let error = repeated[0]["error"].as_str().unwrap_or_default();
        assert!(error.contains("already asserted"), "{repeated:?}");
    }

    #[test]
    fn state_enter_with_a_non_integer_sync_timeout_is_acknowledged_as_a_leave() {
        let (mut state, root_dir) = state_with_silent_watched_root("state-enter-bad-timeout");
        let root = root_dir.path().to_path_buf();

        let entered = state.handle_request(&[
            json!("state-enter"),
            json!(root),
            json!({"name": "busy", "sync_timeout": "bad"}),
        ]);

        assert_eq!(entered[0]["state-leave"], json!("busy"));
        assert!(entered[0].get("state-enter").is_none());
    }

    fn subscriber_and_owner_on_a_watched_root() -> (
        crate::protocol::ProtocolState,
        SessionHandle,
        SessionHandle,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().to_path_buf();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = crate::protocol::ProtocolState::default();
        let subscriber = SessionHandle::new();
        let owner = SessionHandle::new();
        let _ =
            state.handle_request_for_session(&subscriber, &[json!("watch-project"), json!(root)]);
        let _ = state.handle_request_for_session(
            &subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"], "defer": ["busy"]}),
            ],
        );
        (state, subscriber, owner, root, root_dir)
    }

    #[test]
    fn state_enter_queues_subscription_event_for_other_session() {
        let (mut state, subscriber, owner, root, _dir) = subscriber_and_owner_on_a_watched_root();

        let enter = state.handle_request_for_session(
            &owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
        );
        assert_eq!(enter[0]["state-enter"], json!("busy"));
        assert_eq!(enter.len(), 1);

        let queued = state.take_unilateral(&subscriber).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-enter"], json!("busy"));
    }

    #[test]
    fn a_session_hears_its_own_transition_once() {
        let (mut state, subscriber, _owner, root, _dir) = subscriber_and_owner_on_a_watched_root();

        let enter = state.handle_request_for_session(
            &subscriber,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
        );

        assert_eq!(enter.len(), 2);
        assert_eq!(enter[1]["subscription"], json!("sub"));
        assert_eq!(
            state.take_unilateral(&subscriber).unwrap(),
            Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn abandoned_state_queues_leave_event_for_other_session() {
        let (mut state, subscriber, owner, root, _dir) = subscriber_and_owner_on_a_watched_root();
        let _ = state.handle_request_for_session(
            &owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
        );
        let _ = state.take_unilateral(&subscriber).unwrap();

        state.close_session(&owner);

        let queued = state.take_unilateral(&subscriber).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-leave"], json!("busy"));
    }
}
