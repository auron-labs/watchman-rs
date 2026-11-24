//! The commands that read and change the daemon's logging.

use serde_json::{Value, json};

use super::request::Request;
use super::{CommandError, CommandResult, ProtocolState, reply};
use crate::logging::{self, LogLevel};

fn level_arg(request: &Request<'_>, command: &str) -> Result<LogLevel, CommandError> {
    request
        .args
        .get(1)
        .and_then(Value::as_str)
        .and_then(LogLevel::parse)
        .ok_or_else(|| format!("invalid log level for '{command}'").into())
}

/// Handles both `log-level` and `global-log-level`.
pub(super) fn log_level(_state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    let command = request.name;
    if request.args.len() != 2 {
        return Err(format!("wrong number of arguments to '{command}'").into());
    }
    let level = level_arg(request, command)?;
    logging::set_log_level(level);
    reply(json!({"version": crate::PROTOCOL_VERSION, "log_level": level.as_str()}))
}

pub(super) fn log(_state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() != 3 {
        return Err("wrong number of arguments to 'log'".into());
    }
    let level = level_arg(request, "log")?;
    let text = request.str_arg(2, "expected argument 2 to be a string")?;
    logging::try_write_log(level, text).map_err(|err| format!("failed to write log: {err}"))?;
    reply(json!({"version": crate::PROTOCOL_VERSION, "logged": true}))
}

pub(super) fn get_log(_state: &mut ProtocolState, request: &Request<'_>) -> CommandResult {
    if request.args.len() != 1 {
        return Err("wrong number of arguments to 'get-log'".into());
    }
    reply(json!({
        "version": crate::PROTOCOL_VERSION,
        "log": logging::log_path().map_or_default(|path| path.display().to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::protocol::ProtocolState;

    #[test]
    fn global_log_level_matches_upstream_surface() {
        let _lock = test_support::env_lock();
        crate::logging::reset_for_test();
        let mut state = ProtocolState::default();
        let responses = state.handle_request(&[json!("global-log-level"), json!("off")]);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["log_level"], "off");
        assert_eq!(crate::logging::log_level(), crate::logging::LogLevel::Off);
    }

    #[test]
    fn log_commands_validate_and_write_to_the_configured_logfile() {
        let _lock = test_support::env_lock();
        crate::logging::reset_for_test();
        let (_dir, log_dir) = test_support::temp_root();
        let log_path = log_dir.join("watchman.log");
        crate::logging::initialize(Some(&log_path), crate::logging::LogLevel::Err, false, false)
            .unwrap();

        let mut state = ProtocolState::default();

        let wrong_arity = state.handle_request(&[json!("log-level")]);
        assert!(
            wrong_arity[0]["error"]
                .as_str()
                .unwrap()
                .contains("wrong number of arguments")
        );

        let invalid_level = state.handle_request(&[json!("log-level"), json!("invalid")]);
        assert!(
            invalid_level[0]["error"]
                .as_str()
                .unwrap()
                .contains("invalid log level")
        );

        let set_level = state.handle_request(&[json!("log-level"), json!("debug")]);
        assert_eq!(set_level[0]["log_level"], "debug");
        assert_eq!(crate::logging::log_level(), crate::logging::LogLevel::Debug);

        let get_log = state.handle_request(&[json!("get-log")]);
        assert_eq!(get_log[0]["log"], json!(log_path.display().to_string()));

        let logged =
            state.handle_request(&[json!("log"), json!("debug"), json!("log surface test line")]);
        assert_eq!(logged[0]["logged"], true);
        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("log surface test line"));

        let off = state.handle_request(&[json!("log-level"), json!("off")]);
        assert_eq!(off[0]["log_level"], "off");
        assert_eq!(crate::logging::log_level(), crate::logging::LogLevel::Off);

        let logged_while_off =
            state.handle_request(&[json!("log"), json!("debug"), json!("suppressed line")]);
        assert_eq!(logged_while_off[0]["logged"], true);
        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(!contents.contains("suppressed line"));
    }

    #[test]
    fn global_log_level_errors_use_global_command_name() {
        let _lock = test_support::env_lock();
        crate::logging::reset_for_test();

        let mut state = ProtocolState::default();

        let wrong_arity = state.handle_request(&[json!("global-log-level")]);
        assert_eq!(
            wrong_arity[0]["error"],
            json!("wrong number of arguments to 'global-log-level'")
        );

        let invalid_level = state.handle_request(&[json!("global-log-level"), json!("invalid")]);
        assert_eq!(
            invalid_level[0]["error"],
            json!("invalid log level for 'global-log-level'")
        );
    }
}
