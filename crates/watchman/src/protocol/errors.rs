//! The errors a command can fail with, and the exact wording clients see.

use std::fmt;
use std::path::Path;

use serde_json::{Value, json};

/// A failed command. `Display` is the text that goes on the wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CommandError {
    /// Reported as is.
    Message(String),
    /// The command name is not one this daemon implements.
    UnknownCommand(String),
    /// The request is malformed.
    CommandValidation(String),
    QueryParse(String),
    QueryExec(String),
    /// No watched root matches the path the request named.
    RootNotWatched {
        path: String,
        missing: bool,
    },
    /// The root could not be resolved for a reason other than not being watched.
    RootResolve {
        path: String,
        reason: String,
    },
    /// The client's `version` request required capabilities this server lacks.
    RequiredCapabilities(String),
}

impl CommandError {
    pub(crate) fn root_not_watched(path: Option<&Path>) -> Self {
        Self::RootNotWatched {
            path: path.map_or_else(
                || "<unknown>".to_string(),
                |path| path.display().to_string(),
            ),
            missing: path.is_none_or(|path| !path.exists()),
        }
    }

    pub(crate) fn root_resolve(path: &Path, reason: impl fmt::Display) -> Self {
        Self::RootResolve {
            path: path.display().to_string(),
            reason: reason.to_string(),
        }
    }

    /// The response envelope carrying this error.
    pub(crate) fn into_envelope(self) -> Value {
        json!({"version": crate::PROTOCOL_VERSION, "error": self.to_string()})
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => f.write_str(message),
            Self::UnknownCommand(name) => write!(f, "unknown command {name}"),
            Self::CommandValidation(message) => {
                f.write_str(&crate::wire_codec::command_validation_error(message))
            }
            Self::QueryParse(message) => write!(f, "failed to parse query: {message}"),
            Self::QueryExec(message) => {
                write!(f, "watchman::QueryExecError: query failed: {message}")
            }
            Self::RootNotWatched { path, missing } => {
                let missing = if *missing {
                    ": No such file or directory"
                } else {
                    ""
                };
                write!(
                    f,
                    "unable to resolve root {path}{missing}: directory {path} is not watched"
                )
            }
            Self::RootResolve { path, reason } => write!(
                f,
                "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {reason}"
            ),
            Self::RequiredCapabilities(capability) => write!(
                f,
                "client required capability `{capability}` is not supported by this server"
            ),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_string())
    }
}

impl From<crate::query::QueryError> for CommandError {
    fn from(error: crate::query::QueryError) -> Self {
        match error {
            crate::query::QueryError::Parse(message) => Self::QueryParse(message),
            crate::query::QueryError::Exec(message) => Self::QueryExec(message),
        }
    }
}

impl From<crate::scm::ScmError> for CommandError {
    fn from(error: crate::scm::ScmError) -> Self {
        match error {
            crate::scm::ScmError::Resolve(message) => Self::Message(message),
            crate::scm::ScmError::NoSavedState => Self::QueryExec(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_text_of_each_error_class() {
        let cases = [
            (
                CommandError::UnknownCommand("bogus".into()),
                "unknown command bogus",
            ),
            (
                CommandError::CommandValidation("wrong number of arguments".into()),
                "watchman::CommandValidationError: failed to validate command: wrong number of arguments",
            ),
            (
                CommandError::QueryParse("unknown field name 'x'".into()),
                "failed to parse query: unknown field name 'x'",
            ),
            (
                CommandError::QueryExec("lock timeout".into()),
                "watchman::QueryExecError: query failed: lock timeout",
            ),
            (
                CommandError::RootNotWatched {
                    path: "/r".into(),
                    missing: false,
                },
                "unable to resolve root /r: directory /r is not watched",
            ),
            (
                CommandError::RootNotWatched {
                    path: "/r".into(),
                    missing: true,
                },
                "unable to resolve root /r: No such file or directory: directory /r is not watched",
            ),
            (
                CommandError::root_resolve(Path::new("/r"), "opendir(/r) -> Permission denied"),
                "watchman::RootResolveError: failed to resolve root: unable to resolve root /r: failed to resolve root: opendir(/r) -> Permission denied",
            ),
            (
                CommandError::RequiredCapabilities("a".into()),
                "client required capability `a` is not supported by this server",
            ),
            (CommandError::Message("plain".into()), "plain"),
        ];
        for (error, wire) in cases {
            assert_eq!(error.to_string(), wire);
        }
    }
}
