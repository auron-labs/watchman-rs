//! Commands that read the file tree: `clock`, `find`, `since` and `query`, and
//! the legacy command-line forms of the first three.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};
use watchman_client::pdu::DEFAULT_SYNC_TIMEOUT_MS;

use super::request::{Request, bounded_sync_timeout};
use super::{CommandError, CommandResult, ProtocolState, reply};
use crate::query::{
    QueryResult, execute_query, parse_for_target, parse_query_sync_timeout, run_query,
};
use crate::root::{RootResolution, WatchedRoot};
use crate::scm::{query_requests_scm, resolve_scm_query, scm_view_query};
use crate::wire_value::{path_from_value, path_value};

const DEFAULT_SINCE_FIELDS: &[&str] = &[
    "name", "exists", "new", "size", "mode", "uid", "gid", "ino", "dev", "nlink", "cclock",
    "oclock", "ctime", "mtime",
];

/// A `clock` request's `sync_timeout`, in milliseconds.
fn clock_sync_timeout(args: &[Value]) -> Result<Option<u64>, CommandError> {
    if !(args.len() == 2 || args.len() == 3) {
        return Err("wrong number of arguments to 'clock'".into());
    }
    let options = args.get(2);
    if options.is_some_and(|options| !options.is_object()) {
        return Err("the third argument to 'clock' must be an optional object".into());
    }
    let Some(timeout) = options.and_then(|options| options.get("sync_timeout")) else {
        return Ok(None);
    };
    bounded_sync_timeout(timeout, "clock")
        .ok_or("the sync_timeout option passed to 'clock' must be an integer")?
        .map(Some)
}

pub(super) fn clock_pre_sync(args: &[Value]) -> Option<u64> {
    clock_sync_timeout(args).ok().flatten()
}

pub(super) fn clock(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let sync_timeout = clock_sync_timeout(request.args)?;
    let root = state.require_root(request)?;
    state.sync_root_for_request(&root.root)?;
    let clock = match sync_timeout.filter(|timeout| *timeout > 0) {
        Some(timeout) => {
            state.request_root_sync(&root.root, Duration::from_millis(timeout))?;
            root.root.view().sync_clock_string()
        }
        None => root.root.view().current_clock_string(),
    };
    reply(json!({"version": crate::PROTOCOL_VERSION, "clock": clock}))
}

pub(super) fn find_pre_sync(args: &[Value]) -> Option<u64> {
    legacy_find_query(args, 2).ok()?;
    Some(DEFAULT_SYNC_TIMEOUT_MS)
}

pub(super) fn find(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() < 2 {
        return Err("not enough arguments for 'find'".into());
    }
    let root = state.require_root(request)?;
    state.sync_root_for_request(&root.root)?;

    let query = inject_relative_root(
        &Value::Object(legacy_find_query(request.args, 2)?),
        root.relative_path.as_deref(),
    );
    state.sync_for_query(&root, DEFAULT_SYNC_TIMEOUT_MS)?;

    let result = execute_query(root.root.query_target(), &query, None)?;
    let mut response = json!({
        "version": crate::PROTOCOL_VERSION,
        "clock": result.clock,
        "files": result.files,
    });
    attach_root_warning(&mut response, &root.root);
    reply(response)
}

pub(super) fn since_pre_sync(args: &[Value]) -> Option<u64> {
    since_query(args).ok()?;
    Some(DEFAULT_SYNC_TIMEOUT_MS)
}

fn since_query(args: &[Value]) -> Result<Value, CommandError> {
    if args.len() < 3 {
        return Err("not enough arguments for 'since'".into());
    }
    let clockspec = args[2]
        .as_str()
        .ok_or("expected argument 2 to be a valid clockspec")?;
    let mut query = legacy_find_query(args, 3)?;
    query.insert("since".to_string(), json!(clockspec));
    Ok(Value::Object(query))
}

pub(super) fn since(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() < 3 {
        return Err("not enough arguments for 'since'".into());
    }
    let root = state.require_root(request)?;
    state.sync_root_for_request(&root.root)?;
    let query = inject_relative_root(&since_query(request.args)?, root.relative_path.as_deref());
    state.request_root_sync(&root.root, Duration::from_millis(DEFAULT_SYNC_TIMEOUT_MS))?;
    let mut response = execute_query(root.root.query_target(), &query, None)?.into_response();
    attach_root_warning(&mut response, &root.root);
    reply(response)
}

pub(super) fn query_pre_sync(args: &[Value]) -> Option<u64> {
    let [_, _, query] = args else {
        return None;
    };
    if query_requests_scm(query) {
        return None;
    }
    let timeout = parse_query_sync_timeout(query).ok()?;
    Some(timeout.unwrap_or(DEFAULT_SYNC_TIMEOUT_MS))
}

pub(super) fn query(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() != 3 {
        return Err("wrong number of arguments for 'query', expected 3".into());
    }
    if request.args.get(2).is_some_and(query_requests_scm) {
        return scm_query(state, request);
    }
    let root = state.require_root(request)?;
    state.sync_root_for_request(&root.root)?;
    let query = inject_relative_root(&request.args[2], root.relative_path.as_deref());
    let target = root.root.query_target();
    let parsed = parse_for_target(target, &query)?;
    state.sync_for_query(
        &root,
        parsed.sync_timeout.unwrap_or(DEFAULT_SYNC_TIMEOUT_MS),
    )?;

    let mut response = run_query(target, &parsed, None)?.into_response();
    attach_root_warning(&mut response, &root.root);
    reply(response)
}

/// A `query` whose `since` names a source control merge base. It answers from
/// saved state and source control data and does no cookie synchronization,
/// so it cannot block on a stalled watcher.
fn scm_query(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let root = state.require_root(request)?;
    state.sync_root_for_request(&root.root)?;
    let query = &request.args[2];
    let has_prior_clock = query.pointer("/since/clock").is_some_and(Value::is_string);
    let query = inject_relative_root(query, root.relative_path.as_deref());
    let run = run_scm_query(&root.root, &query, state.sockname.as_deref(), true)?;

    let mut response = run.result.into_response();
    if has_prior_clock {
        response["is_fresh_instance"] = json!(false);
    }
    response["clock"] = run.clock;
    if let Some(saved_state_info) = run.saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    attach_root_warning(&mut response, &root.root);
    reply(response)
}

/// A query whose `since` names a source control merge base, answered over the
/// files source control says changed.
pub(super) struct ScmRun {
    pub(super) result: QueryResult,
    /// The clock the query reports, carrying the merge base.
    pub(super) clock: Value,
    pub(super) saved_state_info: Option<Value>,
}

/// Resolves `query`'s source control `since` and runs it. With
/// `follow_prior_clock` a prior clock on the same merge base selects the
/// changes since that clock rather than since the merge base.
pub(super) fn run_scm_query(
    root: &WatchedRoot,
    query: &Value,
    daemon_socket: Option<&OsStr>,
    follow_prior_clock: bool,
) -> Result<ScmRun, CommandError> {
    let scm = resolve_scm_query(
        root.canonical_path(),
        query,
        &root.view().current_clock_string(),
        daemon_socket,
    )?;
    let since_clock = scm
        .since_clock_override
        .as_deref()
        .filter(|_| follow_prior_clock);
    let result = execute_query(
        root.query_target(),
        &scm_view_query(query, since_clock),
        scm.changed_files.as_ref(),
    )?;
    Ok(ScmRun {
        result,
        clock: scm.clock,
        saved_state_info: scm.saved_state_info,
    })
}

impl ProtocolState {
    /// Waits for the root's watcher to catch up to now, once the wait is
    /// requested.
    fn sync_for_query(
        &mut self,
        root: &RootResolution,
        timeout_ms: u64,
    ) -> Result<(), CommandError> {
        if timeout_ms == 0 {
            return Ok(());
        }
        self.request_root_sync(&root.root, Duration::from_millis(timeout_ms))?;
        self.queue_live_subscription_updates_for_root(&root.root);
        Ok(())
    }

    /// Synchronizes with the root's watcher, using the observation the daemon
    /// prepared outside the state lock when it covers the same root and
    /// timeout, and synchronizing inline otherwise. What the sync observed is
    /// recorded for triggers and subscriptions, which act on it at the next
    /// turn.
    pub(super) fn request_root_sync(
        &mut self,
        root: &std::sync::Arc<WatchedRoot>,
        timeout: Duration,
    ) -> Result<(), CommandError> {
        if self.daemonless {
            return Ok(());
        }
        let result = match self.prepared_sync.take() {
            Some(prepared)
                if std::sync::Arc::ptr_eq(&prepared.root, root) && prepared.timeout == timeout =>
            {
                prepared.result
            }
            other => {
                self.prepared_sync = other;
                root.sync_to_now(timeout)
            }
        };
        result.map_err(|err| CommandError::from(err.to_string()))?;
        self.absorb_root_activity(root)?;
        Ok(())
    }
}

/// Adds the project-relative path of a `watch-project` request to the query's
/// `relative_root`.
pub(super) fn inject_relative_root(query: &Value, relative_path: Option<&Path>) -> Value {
    let (Some(relative_path), Some(query)) = (relative_path, query.as_object()) else {
        return query.clone();
    };
    let relative_root = query
        .get("relative_root")
        .and_then(path_from_value)
        .map_or_else(
            || relative_path.to_path_buf(),
            |existing| relative_path.join(existing),
        );
    let mut query = query.clone();
    query.insert("relative_root".to_string(), path_value(&relative_root));
    Value::Object(query)
}

pub(super) fn attach_root_warning(response: &mut Value, root: &WatchedRoot) {
    if let (Some(warning), Some(response)) = (root.warning(), response.as_object_mut()) {
        response.insert("warning".to_string(), json!(warning));
    }
}

/// The query a legacy `find`/`since` command line spells, from `args[start..]`.
pub(super) fn legacy_find_query(
    args: &[Value],
    start: usize,
) -> Result<Map<String, Value>, CommandError> {
    let mut include = true;
    let mut negated = false;
    let mut term_name = "match";
    let mut included_terms = Vec::new();
    let mut excluded_terms = Vec::new();

    let patterns = args
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, value)| {
            value.as_str().ok_or_else(|| {
                CommandError::QueryParse(format!("rule @ position {index} is not a string value"))
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    for arg in patterns {
        match arg {
            "--" => break,
            "-X" => include = false,
            "-I" => include = true,
            "!" => negated = true,
            "-P" => term_name = "ipcre",
            "-p" => term_name = "pcre",
            pattern => {
                let mut term = json!([term_name, pattern, "wholename"]);
                if negated {
                    term = json!(["not", term]);
                }
                if include {
                    included_terms.push(term);
                } else {
                    excluded_terms.push(term);
                }
                negated = false;
                term_name = "match";
            }
        }
    }

    let expression = match (included_terms.is_empty(), excluded_terms.is_empty()) {
        (true, true) => None,
        (false, true) => Some(anyof(included_terms)),
        (true, false) => Some(json!(["not", anyof(excluded_terms)])),
        (false, false) => Some(json!([
            "allof",
            ["not", anyof(excluded_terms)],
            anyof(included_terms)
        ])),
    };

    let mut query = Map::new();
    if let Some(expression) = expression {
        query.insert("expression".to_string(), expression);
    }
    query.insert("fields".to_string(), json!(DEFAULT_SINCE_FIELDS));
    Ok(query)
}

pub(super) fn anyof(terms: Vec<Value>) -> Value {
    let mut expression = vec![json!("anyof")];
    expression.extend(terms);
    Value::Array(expression)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::protocol::handle_client_mode_request;

    #[test]
    fn query_requires_exactly_a_root_and_a_query_object() {
        let root = std::env::temp_dir();
        for request in [
            json!(["query"]),
            json!(["query", root]),
            json!(["query", root, {}, {}]),
        ] {
            let responses = handle_client_mode_request(request.as_array().unwrap(), "/tmp/sock")
                .expect("query is answered without a daemon");
            assert_eq!(
                responses[0]["error"],
                json!("wrong number of arguments for 'query', expected 3"),
                "{request}"
            );
        }
    }

    #[test]
    fn client_mode_query_lists_files_without_a_daemon() {
        let root_dir = tempfile::tempdir().unwrap();
        let root = root_dir.path().to_path_buf();
        std::fs::write(root.join("file.txt"), b"contents").unwrap();

        let responses = handle_client_mode_request(
            &[json!("query"), json!(root), json!({"fields": ["name"]})],
            "/tmp/watchman.sock",
        )
        .unwrap();

        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["files"], json!(["file.txt"]));
    }

    #[test]
    fn legacy_find_arguments_build_the_expected_expression() {
        let query = super::legacy_find_query(
            &[
                json!("find"),
                json!("/root"),
                json!("*.rs"),
                json!("-X"),
                json!("!"),
                json!("-p"),
                json!("gen"),
            ],
            2,
        )
        .unwrap();

        assert_eq!(
            query["expression"],
            json!([
                "allof",
                ["not", ["anyof", ["not", ["pcre", "gen", "wholename"]]]],
                ["anyof", ["match", "*.rs", "wholename"]]
            ])
        );
    }

    #[test]
    fn query_lock_timeout_controls_snapshot_lock_waits() {
        let (_root_dir, root) = test_support::temp_root();
        std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
        let mut state = crate::protocol::ProtocolState::default();
        let _ = state.handle_request(&[json!("watch"), json!(root.clone())]);

        let root_resolution = state.roots().resolve_existing(&root).unwrap().unwrap();
        let view = root_resolution.root.view();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked_view = view.clone();
        let blocker =
            std::thread::spawn(move || blocked_view.hold_query_lock(ready_tx, release_rx));
        ready_rx.recv().unwrap();

        let zero_timeout = state.handle_request(&[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "lock_timeout": 0, "sync_timeout": 0}),
        ]);
        assert!(
            zero_timeout[0]["error"]
                .as_str()
                .unwrap()
                .contains("timed out waiting for view lock after 0 ms")
        );

        let short_timeout = state.handle_request(&[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "lock_timeout": 10, "sync_timeout": 0}),
        ]);
        assert!(
            short_timeout[0]["error"]
                .as_str()
                .unwrap()
                .contains("timed out waiting for view lock after 10 ms")
        );

        release_tx.send(()).unwrap();
        blocker.join().unwrap();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked_view = view.clone();
        let blocker =
            std::thread::spawn(move || blocked_view.hold_query_lock(ready_tx, release_rx));
        ready_rx.recv().unwrap();

        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            release_tx.send(()).unwrap();
        });
        let default_timeout = state.handle_request(&[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": 0}),
        ]);
        assert!(
            default_timeout[0].get("error").is_none(),
            "{default_timeout:?}"
        );
        assert_eq!(default_timeout[0]["files"], json!(["tracked.txt"]));

        releaser.join().unwrap();
        blocker.join().unwrap();
    }
}
