//! `version` and `list-capabilities`: what this daemon says it supports.

use serde_json::{Map, Value, json};

use super::request::Request;
use super::{COMMANDS, CommandError, CommandResult, ProtocolState, reply};
use crate::watcher::WatcherKind;

/// The capabilities that are not commands, fields, terms or watchers.
/// docs/compatibility-profile.json lists what is advertised.
const STATIC_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "clock-sync-timeout",
    "dedup_results",
    "glob_generator",
    "relative_root",
    "suffix-set",
    "wildmatch",
    "wildmatch-multislash",
];

/// The static capabilities plus the command, `field-*` and `term-*` ones
/// derived from what this daemon implements, and its watcher.
fn capability_list() -> Vec<String> {
    STATIC_CAPABILITIES
        .iter()
        .map(|capability| (*capability).to_string())
        .chain(
            COMMANDS
                .iter()
                .filter(|command| command.advertised)
                .map(|command| format!("cmd-{}", command.name)),
        )
        .chain(crate::query::field_capabilities())
        .chain(crate::query::term_capabilities())
        .chain([format!(
            "watcher-{}",
            WatcherKind::platform_default().name()
        )])
        .collect()
}

pub(super) fn list_capabilities(
    _state: &mut ProtocolState,
    _request: &Request<'_>,
) -> CommandResult {
    reply(json!({"version": crate::PROTOCOL_VERSION, "capabilities": capability_list()}))
}

pub(super) fn version(_state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let options = request.args.get(1).and_then(Value::as_object);
    let entries = |key: &str| -> &[Value] {
        options
            .and_then(|options| options.get(key))
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    };
    let (optional, required) = (entries("optional"), entries("required"));
    let names = |entries: &'_ [Value]| -> Vec<String> {
        entries
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect()
    };
    let supported = capability_list();
    let is_supported = |name: &str| supported.iter().any(|capability| capability == name);

    let mut response = Map::new();
    response.insert("version".to_string(), json!(crate::PROTOCOL_VERSION));
    if !optional.is_empty() || !required.is_empty() {
        let capabilities = names(optional)
            .into_iter()
            .chain(names(required))
            .map(|name| {
                let supported = is_supported(&name);
                (name, json!(supported))
            })
            .collect();
        response.insert("capabilities".to_string(), Value::Object(capabilities));
    }
    if let Some(unsupported) = names(required).into_iter().find(|name| !is_supported(name)) {
        response.insert(
            "error".to_string(),
            json!(CommandError::RequiredCapabilities(unsupported).to_string()),
        );
    }
    reply(Value::Object(response))
}
