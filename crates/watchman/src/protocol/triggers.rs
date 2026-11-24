//! `trigger`, `trigger-del` and `trigger-list`, and the legacy command-line
//! form of `trigger`.

use serde_json::{Value, json};

use super::query::anyof;
use super::request::Request;
use super::{CommandError, CommandResult, ProtocolState, reply};

pub(super) fn trigger(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let root = state.require_root(request)?;
    state.require_owner(request)?;
    let raw_trigger = request
        .args
        .get(2)
        .ok_or("not enough arguments for 'trigger'")?;
    let definition = if raw_trigger.is_string() {
        legacy_trigger_definition(request.args)?
    } else {
        raw_trigger.clone()
    };
    let (name, disposition) = state
        .triggers
        .register(root.root.canonical_path(), definition)?;
    state.persist()?;
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "triggerid": name,
        "disposition": disposition.as_str(),
    }))
}

pub(super) fn trigger_del(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let root = state.require_root(request)?;
    let name = request.str_arg(2, "expected 2nd parameter to be trigger name")?;
    let deleted = state.triggers.remove(root.root.canonical_path(), name);
    if deleted {
        state.persist()?;
    }
    reply(json!({"version": crate::PROTOCOL_VERSION, "deleted": deleted, "trigger": name}))
}

pub(super) fn trigger_list(state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let root = state.require_root(request)?;
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "triggers": state.triggers.list(root.root.canonical_path()),
    }))
}

/// The trigger definition `watchman -- trigger <root> <name> <patterns> -- <command>`
/// spells.
fn legacy_trigger_definition(args: &[Value]) -> Result<Value, String> {
    let name = args
        .get(2)
        .and_then(Value::as_str)
        .ok_or("expected trigger name as third argument")?;
    let separator = args
        .iter()
        .enumerate()
        .skip(3)
        .find_map(|(index, value)| (value.as_str() == Some("--")).then_some(index))
        .ok_or("no command was specified")?;
    let terms = args[3..separator]
        .iter()
        .map(|value| {
            let pattern = value
                .as_str()
                .ok_or("legacy trigger patterns must be strings")?;
            Ok(json!(["match", pattern, "wholename"]))
        })
        .collect::<Result<Vec<_>, &str>>()?;

    if separator + 1 >= args.len() {
        return Err("no command was specified".to_string());
    }
    let command = args[separator + 1..]
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(|arg| Value::String(arg.to_string()))
                .ok_or_else(|| {
                    CommandError::QueryParse("rule @ position 4 is not a string value".into())
                        .to_string()
                })
        })
        .collect::<Result<Vec<_>, String>>()?;

    Ok(json!({
        "name": name,
        "append_files": true,
        "stdin": crate::query::DEFAULT_QUERY_FIELDS,
        "expression": anyof(terms),
        "command": command,
    }))
}
